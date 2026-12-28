//! Facts, conditions, and conditional resolution — the engine behind `when`.
//!
//! A **fact** is a `key → value` string the run knows about itself: a survey
//! answer, a `variables` entry, or an auto-detected hardware trait (`gpu`,
//! `cpu`, `virt`, `is_vm`, `firmware`). A [`Condition`] (a manifest `when`)
//! is checked against the [`Facts`]; [`resolve`] then folds every matching
//! conditional overlay — and drops every `when`-gated file that doesn't match —
//! into a plain [`Manifest`] the rest of the pipeline applies unchanged.
//!
//! Detection is read-only (`/sys/bus/pci`, `/proc/cpuinfo`, `systemd-detect-virt`,
//! `/sys/firmware/efi`), so it runs the same in `--dry-run` — a preview shows
//! exactly which conditionals would fire. On a non-Linux dev box the probes
//! find nothing and every hardware fact reads `unknown`/`none`/`bios`.

use crate::manifest::{Condition, Manifest};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// The run's known facts — survey answers, `variables`, and detected hardware —
/// as lowercase strings, the single map every condition evaluates against.
#[derive(Debug, Default, Clone)]
pub struct Facts {
    map: BTreeMap<String, String>,
    /// Facts whose value is a list of picked items, space-separated: a
    /// multiselect answer. A condition on one matches when any item does.
    lists: std::collections::BTreeSet<String>,
}

impl Facts {
    /// Auto-detect the standard hardware facts, then apply manifest `detect`
    /// overrides (any value other than `"auto"` pins that fact to a literal —
    /// used to test a manifest as if on different hardware).
    pub fn detect(overrides: &BTreeMap<String, String>) -> Facts {
        let mut map = BTreeMap::new();
        map.insert("gpu".into(), detect_gpu());
        map.insert("nvidia_driver".into(), crate::graphics::detect().map_or("none", |d| d.key()).into());
        map.insert("cpu".into(), detect_cpu());
        let virt = detect_virt();
        map.insert("is_vm".into(), (virt != "none").to_string());
        map.insert("virt".into(), virt);
        map.insert("scale".into(), detect_scale());
        map.insert(
            "firmware".into(),
            if Path::new("/sys/firmware/efi").exists() { "uefi" } else { "bios" }.into(),
        );
        for (k, v) in overrides {
            if v != "auto" && !v.trim().is_empty() {
                map.insert(k.clone(), v.to_ascii_lowercase());
            }
        }
        Facts { map, lists: Default::default() }
    }

    /// A fact's value, lowercased.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(String::as_str)
    }

    /// Every fact as an owned `(id, value)` pair — for seeding the substitution
    /// map so `{{gpu}}`, `{{scale}}`, … resolve like survey answers do.
    pub fn pairs(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.map.iter().map(|(k, v)| (k.clone(), v.clone()))
    }

    /// Add facts (survey answers / variables), overriding auto-detected values
    /// with the same key so a manifest can shadow a detected fact deliberately.
    pub fn overlay(&mut self, entries: impl IntoIterator<Item = (String, String)>) {
        for (k, v) in entries {
            self.map.insert(k, v.to_ascii_lowercase());
        }
    }

    /// Mark facts as lists of picked items (multiselect answers), so that
    /// `{ "apps": "obs" }` or `apps == obs` holds when `obs` is among them,
    /// and `apps != obs` when it isn't.
    pub fn mark_lists(&mut self, ids: impl IntoIterator<Item = String>) {
        self.lists.extend(ids);
    }

    /// Whether the fact `key` matches `want` (a scalar, or an array of
    /// alternatives). `None` when there's no such fact.
    fn matches(&self, key: &str, want: &serde_json::Value) -> Option<bool> {
        let got = self.get(key)?;
        Some(if self.lists.contains(key) {
            got.split_whitespace().any(|item| value_matches(want, item))
        } else {
            value_matches(want, got)
        })
    }

    #[cfg(test)]
    fn from_pairs(pairs: &[(&str, &str)]) -> Facts {
        let mut f = Facts::default();
        f.overlay(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        f
    }
}

impl Condition {
    /// Whether this condition holds given the run's facts. An object condition
    /// is an AND over its keys; an array value is an OR for that key. Both
    /// sides are compared case-insensitively. A referenced fact that doesn't
    /// exist makes the condition false (rather than erroring).
    pub fn holds(&self, facts: &Facts) -> bool {
        match self {
            Condition::Match(map) => map.iter().all(|(key, want)| facts.matches(key, want).unwrap_or(false)),
            Condition::Expr(expr) => eval_expr(expr, facts),
        }
    }
}

/// Settle, in a manifest's JSON, every part of a `when` that names one of
/// `ids` (survey answers and variables), by `facts`, and leave the rest.
///
/// This is for the manifest an install records. A rollback re-applies it on
/// whatever machine it's on, re-detecting the hardware, but it has no survey
/// answers to go on, so whatever an answer decided has to be decided in the
/// record itself. A `conditional` whose answer part fails is dropped; one
/// whose answer part holds keeps only its hardware part (`{}` if none is
/// left, which always holds). Files' `when`s, overlays' files' included, are
/// settled the same way. `{ "gpu": "nvidia", "gaming": true }` with gaming
/// on becomes `{ "gpu": "nvidia" }`, still checked against the GPU.
pub fn settle(manifest: &mut serde_json::Value, facts: &Facts, ids: &std::collections::BTreeSet<String>) {
    fn files(list: Option<&mut serde_json::Value>, facts: &Facts, ids: &std::collections::BTreeSet<String>) {
        let Some(serde_json::Value::Array(files)) = list else { return };
        files.retain_mut(|file| {
            let Some(when) = file.get("when") else { return true };
            match settle_when(when, facts, ids) {
                None => false,
                Some(rest) => {
                    let obj = file.as_object_mut().expect("has a `when`, so it's an object");
                    match rest {
                        Some(rest) => obj.insert("when".into(), rest),
                        None => obj.remove("when"),
                    };
                    true
                }
            }
        });
    }
    let Some(root) = manifest.as_object_mut() else { return };
    if let Some(serde_json::Value::Array(overlays)) = root.get_mut("conditional") {
        overlays.retain_mut(|ov| {
            let Some(when) = ov.get("when") else { return true };
            match settle_when(when, facts, ids) {
                None => false,
                Some(rest) => {
                    let obj = ov.as_object_mut().expect("has a `when`, so it's an object");
                    obj.insert("when".into(), rest.unwrap_or_else(|| serde_json::json!({})));
                    files(obj.get_mut("files"), facts, ids);
                    true
                }
            }
        });
    }
    files(root.get_mut("files"), facts, ids);
}

/// One `when`, with its parts naming `ids` decided: `None` if one of them
/// fails, otherwise what's left to check (`Some(None)` for nothing).
fn settle_when(
    when: &serde_json::Value,
    facts: &Facts,
    ids: &std::collections::BTreeSet<String>,
) -> Option<Option<serde_json::Value>> {
    match when {
        serde_json::Value::Object(map) => {
            let mut rest = serde_json::Map::new();
            for (key, want) in map {
                if ids.contains(key) {
                    if !facts.matches(key, want).unwrap_or(false) {
                        return None;
                    }
                } else {
                    rest.insert(key.clone(), want.clone());
                }
            }
            Some((!rest.is_empty()).then_some(serde_json::Value::Object(rest)))
        }
        serde_json::Value::String(expr) => {
            let key = expr.split(['=', '!']).next().unwrap_or("").trim();
            if !ids.contains(key) {
                Some(Some(when.clone()))
            } else if eval_expr(expr, facts) {
                Some(None)
            } else {
                None
            }
        }
        other => Some(Some(other.clone())),
    }
}

/// Fold every matching conditional overlay into the manifest and drop every
/// `when`-gated file whose condition doesn't hold, leaving a plain manifest.
/// Idempotent-safe: downstream install steps already de-dup packages and
/// overwrite generated files, so a merged duplicate is harmless.
pub fn resolve(manifest: &mut Manifest, facts: &Facts) {
    // 1) Overlays whose `when` holds contribute their slice of manifest.
    let mut facts = facts.clone();
    for ov in std::mem::take(&mut manifest.conditional) {
        // The manifest's own, or one an overlay before this one chose.
        let has_desktop = manifest.desktop.as_deref().is_some_and(|d| !d.is_empty()).to_string();
        facts.map.entry("has_desktop".into()).and_modify(|v| v.clone_from(&has_desktop)).or_insert(has_desktop);
        if !ov.when.holds(&facts) {
            continue;
        }
        manifest.packages.extend(ov.packages);
        manifest.files.extend(ov.files);
        manifest.services.system.extend(ov.services.system);
        manifest.services.user.extend(ov.services.user);
        manifest.snippets.extend(ov.snippets);
        manifest.keybindings.extend(ov.keybindings);
        manifest.pre_install.extend(ov.pre_install);
        manifest.post_install.extend(ov.post_install);
        if let Some(f) = ov.flatpak {
            match &mut manifest.flatpak {
                Some(existing) => {
                    existing.remotes.extend(f.remotes);
                    existing.apps.extend(f.apps);
                }
                None => manifest.flatpak = Some(f),
            }
        }
        // A base choice wins; an overlay only fills an unset desktop/theme.
        if manifest.desktop.is_none() {
            manifest.desktop = ov.desktop;
        }
        if manifest.theme.is_none() {
            manifest.theme = ov.theme;
        }
        if let Some(disk) = ov.disk {
            manifest.disk.get_or_insert_default().fill(disk);
        }
    }

    // 2) Per-file `when` (including files just merged from overlays).
    manifest
        .files
        .retain(|f| f.when.as_ref().map(|c| c.holds(&facts)).unwrap_or(true));

    // 3) Settings left to the hardware, once the desktop and packages are known.
    crate::graphics::settle(manifest, facts.get("nvidia_driver"));
    crate::printing::settle(manifest);
    crate::wifi::settle(manifest);
}

// ---------------------------------------------------------------------------
// condition matching
// ---------------------------------------------------------------------------

/// Whether the condition value (a scalar, or an array = "any of") matches the
/// fact string. Case-insensitive; JSON scalars are stringified (`true`, `8`).
fn value_matches(want: &serde_json::Value, got: &str) -> bool {
    match want {
        serde_json::Value::Array(items) => items.iter().any(|it| value_matches(it, got)),
        other => scalar_to_string(other).eq_ignore_ascii_case(got),
    }
}

fn scalar_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Evaluate a legacy `id == value` / `id != value` expression against facts.
fn eval_expr(expr: &str, facts: &Facts) -> bool {
    let (id, want, negate) = if let Some((l, r)) = expr.split_once("==") {
        (l.trim(), r.trim(), false)
    } else if let Some((l, r)) = expr.split_once("!=") {
        (l.trim(), r.trim(), true)
    } else {
        return false;
    };
    let want = serde_json::Value::String(want.trim_matches(|c| c == '"' || c == '\'').to_string());
    // A fact that doesn't exist counts as empty, so `x != y` holds.
    let hit = facts.matches(id, &want).unwrap_or_else(|| value_matches(&want, ""));
    hit != negate
}

// ---------------------------------------------------------------------------
// hardware detection (read-only; safe in dry-run)
// ---------------------------------------------------------------------------

fn cmd_stdout(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).to_string())
}

/// GPU vendor: nvidia / amd / intel / virtio / vmware / qemu / vbox / unknown.
/// From the PCI bus, or else from the first DRM card with a known vendor.
fn detect_gpu() -> String {
    if let Some(v) = main_gpu(&display_vendor_ids()) {
        return v.into();
    }
    if let Ok(cards) = std::fs::read_dir("/sys/class/drm") {
        for card in cards.flatten() {
            let vid = card.path().join("device/vendor");
            if let Ok(id) = std::fs::read_to_string(&vid) {
                if let Some(v) = gpu_vendor_from_pci_id(id.trim()) {
                    return v.into();
                }
            }
        }
    }
    "unknown".into()
}

/// The one GPU a `when` goes by: the first whose vendor is known. QEMU's own
/// card counts only if there's no other, so a card handed to a virtual machine
/// is the one that's named. QXL is Red Hat's, like virtio.
fn main_gpu(ids: &[String]) -> Option<&'static str> {
    let known = |id: &String| match id.as_str() {
        "0x1b36" => Some("virtio"),
        "0x1013" => Some("qemu"), // Cirrus, which QEMU imitates
        id => gpu_vendor_from_pci_id(id),
    };
    ids.iter().filter(|id| *id != "0x1234").find_map(known).or_else(|| ids.iter().find_map(known))
}

/// The PCI vendor id of each display device (class `0x03xxxx`), in bus order.
/// The kernel remembers these. `lspci` asks each device again, and waking the
/// ones that sleep takes a quarter of a second on some laptops.
fn display_vendor_ids() -> Vec<String> {
    let Ok(devs) = std::fs::read_dir("/sys/bus/pci/devices") else { return Vec::new() };
    let mut devs: Vec<_> = devs.flatten().map(|d| d.path()).collect();
    devs.sort();
    let read = |dev: &Path, file: &str| std::fs::read_to_string(dev.join(file)).unwrap_or_default().trim().to_ascii_lowercase();
    devs.iter().filter(|d| read(d, "class").starts_with("0x03")).map(|d| read(d, "vendor")).collect()
}

/// Every GPU vendor on the PCI bus, in bus order, without repeats. Unlike
/// `detect_gpu`, which names one GPU for `when` conditions, this sees both
/// halves of a hybrid laptop (Intel + NVIDIA).
pub fn gpu_vendors() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for v in display_vendor_ids().iter().filter_map(|id| gpu_vendor_from_pci_id(id)) {
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out
}

fn gpu_vendor_from_pci_id(id: &str) -> Option<&'static str> {
    match id.to_ascii_lowercase().as_str() {
        "0x10de" => Some("nvidia"),
        "0x1002" | "0x1022" => Some("amd"),
        "0x8086" => Some("intel"),
        "0x15ad" => Some("vmware"),
        "0x1af4" => Some("virtio"),
        "0x80ee" => Some("vbox"),
        "0x1234" | "0x1b36" => Some("qemu"),
        _ => None,
    }
}

/// CPU vendor: intel / amd / unknown (from `/proc/cpuinfo`).
fn detect_cpu() -> String {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    for line in cpuinfo.lines() {
        if let Some(v) = line.strip_prefix("vendor_id") {
            let v = v.trim_start_matches([':', ' ', '\t']).trim();
            return match v {
                "GenuineIntel" => "intel".into(),
                "AuthenticAMD" => "amd".into(),
                other if !other.is_empty() => other.to_ascii_lowercase(),
                _ => "unknown".into(),
            };
        }
    }
    "unknown".into()
}

/// A sensible default display scale: the largest any connected screen needs
/// ([`scale_for`]). A manifest's `display.scale` overrides it. Exposed as the
/// `scale` fact so `{{scale}}` and `when` can use it.
fn detect_scale() -> String {
    let mut scale = 1.0f64;
    if let Ok(cards) = std::fs::read_dir("/sys/class/drm") {
        for c in cards.flatten() {
            let dir = c.path();
            // Only connected outputs (skip card0 itself and disconnected ones).
            let connected = std::fs::read_to_string(dir.join("status"))
                .map(|s| s.trim() == "connected")
                .unwrap_or(false);
            if !connected {
                continue;
            }
            if let Ok(modes) = std::fs::read_to_string(dir.join("modes")) {
                if let Some(w) = modes
                    .lines()
                    .next()
                    .and_then(|m| m.split_once('x'))
                    .and_then(|(w, _)| w.trim().parse::<u32>().ok())
                {
                    let edid = std::fs::read(dir.join("edid")).unwrap_or_default();
                    scale = scale.max(scale_for(w, width_cm(&edid)));
                }
            }
        }
    }
    scale.to_string()
}

/// How wide a screen says it is, in cm (byte 21 of its EDID). A projector says 0.
fn width_cm(edid: &[u8]) -> Option<u32> {
    edid.get(21).map(|cm| u32::from(*cm)).filter(|cm| *cm > 0)
}

/// The scale for a screen this many pixels wide: `2` for a 4K laptop, `1.5` for
/// a QHD one or a 4K monitor, and `1` where the pixels aren't small: QHD at 27
/// inches, an ultrawide, a TV. Without its size, go by the pixels alone.
fn scale_for(pixels: u32, cm: Option<u32>) -> f64 {
    let by_pixels = match pixels {
        3840.. => 2.0,
        2560.. => 1.5,
        _ => 1.0,
    };
    match cm.map(|cm| f64::from(pixels) * 2.54 / f64::from(cm)) {
        Some(per_inch) if per_inch < 130.0 => 1.0,
        Some(per_inch) if per_inch < 200.0 => f64::min(by_pixels, 1.5),
        _ => by_pixels,
    }
}

/// The auto-detected default display scale as a number (1.0 when unknown or
/// not HiDPI) — the fallback the installer applies when a manifest sets no
/// explicit `display.scale`.
pub fn default_scale() -> f64 {
    detect_scale().parse().unwrap_or(1.0)
}

/// Virtualization technology, or `none` on bare metal (`systemd-detect-virt`).
/// `systemd-detect-virt` prints `none` (exit 1) on bare metal, so stdout is
/// authoritative regardless of exit status.
fn detect_virt() -> String {
    // A manifest is resolved several times, and the machine stays what it is.
    static VIRT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let ask = || match cmd_stdout("systemd-detect-virt", &[]) {
        Some(s) if !s.trim().is_empty() => s.trim().to_ascii_lowercase(),
        _ => "none".into(),
    };
    VIRT.get_or_init(ask).clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Manifest;

    fn parse(json: &str) -> Manifest {
        Manifest::from_str(json).unwrap()
    }

    #[test]
    fn one_gpu_is_named_whichever_others_there_are() {
        let named = |ids: &[&str]| main_gpu(&ids.iter().map(|i| i.to_string()).collect::<Vec<_>>());
        assert_eq!(named(&["0x8086", "0x10de"]), Some("intel"), "the first on the bus");
        assert_eq!(named(&["0x1a03", "0x1002"]), Some("amd"), "a server's own screen has no name here");
        assert_eq!(named(&["0x1234"]), Some("qemu"));
        assert_eq!(named(&["0x1234", "0x10de"]), Some("nvidia"), "handed to a virtual machine");
        assert_eq!(named(&["0x1b36"]), Some("virtio"));
        assert_eq!(named(&["0x1013"]), Some("qemu"));
        assert_eq!((named(&["0x1a03"]), named(&[])), (None, None));
    }

    #[test]
    fn object_condition_is_an_and_over_keys() {
        let facts = Facts::from_pairs(&[("gpu", "nvidia"), ("is_vm", "false")]);
        let m = parse(r#"{"schema_version":"1.0.0","files":[
            {"path":"a","when":{"gpu":"nvidia","is_vm":false}},
            {"path":"b","when":{"gpu":"nvidia","is_vm":true}}]}"#);
        assert!(m.files[0].when.as_ref().unwrap().holds(&facts));
        assert!(!m.files[1].when.as_ref().unwrap().holds(&facts));
    }

    #[test]
    fn array_value_is_an_or() {
        let facts = Facts::from_pairs(&[("gpu", "amd")]);
        let m = parse(r#"{"schema_version":"1.0.0","files":[
            {"path":"a","when":{"gpu":["nvidia","amd"]}}]}"#);
        assert!(m.files[0].when.as_ref().unwrap().holds(&facts));
    }

    #[test]
    fn legacy_expr_form_still_works() {
        let facts = Facts::from_pairs(&[("gpu", "nvidia")]);
        let m = parse(r#"{"schema_version":"1.0.0","files":[
            {"path":"a","when":"gpu == nvidia"},
            {"path":"b","when":"gpu != nvidia"}]}"#);
        assert!(m.files[0].when.as_ref().unwrap().holds(&facts));
        assert!(!m.files[1].when.as_ref().unwrap().holds(&facts));
    }

    #[test]
    fn missing_fact_is_false_not_an_error() {
        let facts = Facts::default();
        let m = parse(r#"{"schema_version":"1.0.0","files":[{"path":"a","when":{"gpu":"nvidia"}}]}"#);
        assert!(!m.files[0].when.as_ref().unwrap().holds(&facts));
    }

    #[test]
    fn resolve_drops_unmatched_files_and_folds_matching_overlays() {
        let facts = Facts::from_pairs(&[("gpu", "nvidia")]);
        let mut m = parse(r#"{"schema_version":"1.0.0",
            "packages":["base"],
            "files":[
                {"path":"keep-always"},
                {"path":"nvidia-only","when":{"gpu":"nvidia"}},
                {"path":"amd-only","when":{"gpu":"amd"}}],
            "conditional":[
                {"when":{"gpu":"nvidia"},"packages":["nvidia-dkms"],
                 "files":[{"path":"from-overlay"}],
                 "post_install":["nvidia-xconfig"]},
                {"when":{"gpu":"amd"},"packages":["should-not-appear"]}]}"#);
        resolve(&mut m, &facts);
        let paths: Vec<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["keep-always", "nvidia-only", "from-overlay"]);
        assert!(m.packages.contains(&"nvidia-dkms".to_string()));
        assert!(!m.packages.contains(&"should-not-appear".to_string()));
        assert_eq!(m.post_install, vec!["nvidia-xconfig".to_string()]);
        assert!(m.conditional.is_empty());
    }

    #[test]
    fn a_condition_can_ask_for_a_desktop() {
        let of = |desktop: &str| {
            let mut m = parse(&format!(
                r#"{{"schema_version":"1.0.0",{desktop}
                "conditional":[{{"when":{{"has_desktop":true}},"packages":["app"]}},{{"when":{{"has_desktop":false}},"packages":["none"]}}]}}"#
            ));
            resolve(&mut m, &Facts::default());
            m.packages
        };
        assert_eq!(of(r#""desktop":"gnome","#), ["app"]);
        assert_eq!(of(""), ["none"]);
    }

    #[test]
    fn overlay_only_fills_an_unset_desktop() {
        let facts = Facts::from_pairs(&[("is_vm", "true")]);
        let mut base_set = parse(r#"{"schema_version":"1.0.0","desktop":"gnome",
            "conditional":[{"when":{"is_vm":true},"desktop":"niri"}]}"#);
        resolve(&mut base_set, &facts);
        assert_eq!(base_set.desktop.as_deref(), Some("gnome")); // base wins

        let mut base_unset = parse(r#"{"schema_version":"1.0.0",
            "conditional":[{"when":{"is_vm":true},"desktop":"niri"}]}"#);
        resolve(&mut base_unset, &facts);
        assert_eq!(base_unset.desktop.as_deref(), Some("niri")); // overlay fills it
    }

    #[test]
    fn scale_heuristic_matches_panel_class() {
        for (what, pixels, cm, scale) in [
            ("a 4K laptop", 3840, Some(34), 2.0),
            ("a QHD laptop", 2560, Some(31), 1.5),
            ("a full HD laptop", 1920, Some(31), 1.0),
            ("a 27-inch 4K monitor", 3840, Some(60), 1.5),
            ("a 27-inch QHD monitor", 2560, Some(60), 1.0),
            ("an ultrawide", 5120, Some(119), 1.0),
            ("a 4K TV", 3840, Some(121), 1.0),
            ("4K, size unknown", 3840, None, 2.0),
            ("nothing", 0, None, 1.0),
        ] {
            assert_eq!(scale_for(pixels, cm), scale, "{what}");
        }
        assert_eq!(1.0f64.to_string(), "1");
    }

    #[test]
    fn the_nvidia_driver_is_settled_after_the_overlays() {
        let facts = Facts::from_pairs(&[("nvidia_driver", "open"), ("big", "true")]);
        let mut m = parse(r#"{"schema_version":"1.0.0","system":{"nvidia":"auto"},
            "conditional":[{"when":{"big":true},"desktop":"sway"},
                {"when":{"nvidia_driver":"open"},"packages":["cuda"]}]}"#);
        resolve(&mut m, &facts);
        assert_eq!(m.system.nvidia.as_deref(), Some("open"));
        assert_eq!(m.packages, ["cuda"]);
    }

    #[test]
    fn detect_overrides_pin_a_fact() {
        let mut ov = BTreeMap::new();
        ov.insert("gpu".to_string(), "nvidia".to_string());
        ov.insert("cpu".to_string(), "auto".to_string());
        let facts = Facts::detect(&ov);
        assert_eq!(facts.get("gpu"), Some("nvidia")); // pinned
        assert!(facts.get("firmware").is_some()); // still auto-detected
    }

    #[test]
    fn a_multiselect_answer_matches_by_its_picked_items() {
        let mut facts = Facts::from_pairs(&[("apps", "firefox obs"), ("name", "firefox obs")]);
        facts.mark_lists(["apps".to_string()]);
        let when = |json: &str| serde_json::from_str::<Condition>(json).unwrap().holds(&facts);
        assert!(when(r#"{"apps":"obs"}"#));
        assert!(when(r#"{"apps":["discord","firefox"]}"#));
        assert!(!when(r#"{"apps":"discord"}"#));
        assert!(when(r#""apps == obs""#));
        assert!(when(r#""apps != discord""#));
        assert!(!when(r#""apps != obs""#));
        // A text answer is still compared whole.
        assert!(!when(r#"{"name":"obs"}"#));
    }

    #[test]
    fn answers_are_settled_in_the_record_and_hardware_is_left() {
        let mut facts = Facts::from_pairs(&[("gpu", "amd"), ("gaming", "true"), ("apps", "firefox obs"), ("theme", "dark")]);
        facts.mark_lists(["apps".to_string()]);
        let ids = ["gaming", "apps", "theme"].map(String::from).into_iter().collect();
        let mut m = serde_json::json!({
            "conditional": [
                { "when": { "gpu": "nvidia", "gaming": true }, "packages": ["a"] },
                { "when": { "gaming": false }, "packages": ["b"] },
                { "when": { "apps": "obs" }, "packages": ["c"],
                  "files": [ { "path": "x", "when": "theme == light" }, { "path": "y", "when": { "theme": "dark" } } ] },
                { "when": "gpu == amd", "packages": ["d"] }
            ],
            "files": [ { "path": "z", "when": "apps != obs" }, { "path": "w" } ]
        });
        settle(&mut m, &facts, &ids);
        assert_eq!(m, serde_json::json!({
            "conditional": [
                { "when": { "gpu": "nvidia" }, "packages": ["a"] },
                { "when": {}, "packages": ["c"], "files": [ { "path": "y" } ] },
                { "when": "gpu == amd", "packages": ["d"] }
            ],
            "files": [ { "path": "w" } ]
        }));
        // What's left still means the same on this machine: `{}` holds.
        let m: crate::manifest::Conditional =
            serde_json::from_value(m["conditional"][1].clone()).unwrap();
        assert!(m.when.holds(&Facts::default()));
    }
}
