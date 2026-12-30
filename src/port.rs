//! Moving a manifest to another base: from what's written for Arch to what says
//! the same on Debian, Ubuntu, Fedora or openSUSE.
//!
//! A manifest that doesn't say what it's built on is written with Arch's names,
//! and can be built on any base it doesn't need Arch for. [`to`] rewrites it: its
//! packages get the names the new base has for them, those that base doesn't have
//! come from Arch as a stratum (`arch:starship`), and what only Arch can do goes.
//! What comes out is a manifest like any other, true for the system it's on, and
//! nothing downstream needs to know that it was ever another.
//!
//! One that does say `base` is made for that one, and stays there. What it puts
//! under `conditional` for a base by its name is left as it is too: whoever wrote
//! that knew its packages.

use crate::base::{self, Base, Spec};
use crate::manifest::Manifest;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashSet;

/// How a manifest does on one base, for a front-end that lets someone choose.
#[derive(Debug, Clone, Serialize)]
pub struct Fit {
    /// The manifest's word for it: `debian`.
    pub base: Base,
    /// With its release: `Debian 13`.
    pub name: String,
    /// What it's like, in a sentence.
    pub about: &'static str,
    /// Why it can't be built on this one, as a sentence. `None` if it can.
    pub problem: Option<String>,
    /// What's different from the manifest as it's written, as sentences.
    pub changes: Vec<String>,
}

/// How the manifest `raw` does on every base there is. The one it's written for
/// has no changes.
pub fn fits(raw: &str) -> Vec<Fit> {
    let own: Option<Spec> = serde_json::from_str::<Value>(raw).ok().and_then(|v| serde_json::from_value(v.get("base")?.clone()).ok());
    base::ALL
        .iter()
        .map(|&base| {
            let tried = try_on(raw, base);
            Fit {
                base,
                name: own.clone().filter(|own| own.distro == base).unwrap_or(Spec { distro: base, ..Spec::default() }).title(),
                about: base.about(),
                changes: tried.as_ref().map(Clone::clone).unwrap_or_default(),
                problem: tried.err().map(|e| format!("{e:#}")),
            }
        })
        .collect()
}

/// A manifest from somewhere else, for this system: on the base it has, if the
/// manifest leaves that open. Downloads the base's package lists then, unless it's
/// Arch.
pub fn for_here(root: &mut Map<String, Value>) -> Result<Vec<String>> {
    let here = Base::here();
    if here == Base::Arch || root.get("base").is_some_and(|b| !b.is_null()) {
        return Ok(Vec::new());
    }
    looked_up(root, &Spec { distro: here, ..Spec::default() })
}

/// [`to`], with the base's package lists downloaded.
pub fn looked_up(root: &mut Map<String, Value>, wanted: &Spec) -> Result<Vec<String>> {
    let stays = root.get("base").is_some_and(|b| !b.is_null()) || wanted.distro == Base::Arch;
    if stays {
        return to(root, wanted, None);
    }
    let day = root.get("repos").and_then(|r| r.get("snapshot")).and_then(Value::as_str);
    // Fedora and openSUSE have no archive to look in, and `to` takes it out.
    let day = day.filter(|_| wanted.distro.apt());
    let has = crate::lookup::list(wanted, day)?;
    to(root, wanted, Some(&has))
}

fn try_on(raw: &str, base: Base) -> Result<Vec<String>> {
    let mut doc: Value = serde_json::from_str(raw)?;
    let root = doc.as_object_mut().context("the manifest is not a JSON object")?;
    let changes = to(root, &Spec { distro: base, ..Spec::default() }, None)?;
    let m = Manifest::from_str(&crate::plugins::expand(&doc.to_string())?)?;
    base::check(&m)?;
    // One that a question decides can't be known yet.
    if m.desktop.as_ref().is_none_or(|d| !d.contains("{{")) {
        crate::desktop::resolve(&m)?;
    }
    Ok(changes)
}

/// Rewrite a manifest for the base `wanted`. `has` are the packages that base has,
/// if they're known ([`crate::lookup::list`]): any other then comes from Arch, and not
/// only those the engine knows about. Returns what changed, as sentences.
pub fn to(root: &mut Map<String, Value>, wanted: &Spec, has: Option<&HashSet<String>>) -> Result<Vec<String>> {
    let written: Option<Spec> =
        root.get("base").filter(|b| !b.is_null()).map(|b| serde_json::from_value(b.clone())).transpose()?;
    let base = wanted.distro;
    if let Some(own) = &written {
        if own.distro != base {
            bail!("it's made for {}", own.distro.name());
        }
        if wanted.suite.is_some() || wanted.mirror.is_some() {
            root.insert("base".into(), wanted.value());
        }
        return Ok(Vec::new());
    }
    root.insert("base".into(), wanted.value());
    if base == Base::Arch {
        return Ok(Vec::new());
    }
    if let Some(why) = root.get("android").filter(|a| !a.is_null()).and_then(|_| crate::android::problem(wanted)) {
        bail!("it has Android apps: {why}");
    }
    if hooks(root).any(|h| ARCH_COMMANDS.iter().any(|c| h.split(|c: char| !(c.is_alphanumeric() || "-_".contains(c))).any(|w| w == *c))) {
        bail!("it runs commands that only Arch has");
    }

    let mut changes = Vec::new();
    without_arch(root, base, &mut changes);
    let mut moved = Moved { base, has, from_arch: Vec::new(), dropped: Vec::new() };
    moved.packages(root);
    units(root, base);
    launchers(root, base);
    if !moved.from_arch.is_empty() {
        changes.push(format!("{} doesn't have {}, so Arch's are used: a small Arch is installed beside it, which takes about 1 GB", base.name(), in_words(&moved.from_arch)));
    }
    if !moved.dropped.is_empty() {
        changes.push(format!("without {}, which only Arch can use", in_words(&moved.dropped)));
    }
    Ok(changes)
}

/// Programs that are only on a system built on Arch, in a manifest's hooks.
const ARCH_COMMANDS: &[&str] = &["pacman", "pacman-key", "paru", "yay", "makepkg", "mkinitcpio"];

fn hooks(root: &Map<String, Value>) -> impl Iterator<Item = &str> {
    let all = std::iter::once(root).chain(overlays(root).filter_map(Value::as_object).filter(|o| !names_a_base(o)));
    all.flat_map(|o| ["pre_install", "post_install"].into_iter().filter_map(|k| o.get(k)?.as_array()).flatten().filter_map(Value::as_str))
}

fn overlays(root: &Map<String, Value>) -> impl Iterator<Item = &Value> {
    root.get("conditional").and_then(Value::as_array).into_iter().flatten()
}

/// Whether this part of `conditional` is for a base, or several, by name.
fn names_a_base(overlay: &Map<String, Value>) -> bool {
    match overlay.get("when") {
        Some(Value::Object(when)) => when.contains_key("base"),
        Some(Value::String(when)) => when.split_whitespace().next() == Some("base"),
        _ => false,
    }
}

/// Take out what [`base::check`] refuses that a system does as well without.
fn without_arch(root: &mut Map<String, Value>, base: Base, changes: &mut Vec<String>) {
    if let Some(system) = root.get_mut("system").and_then(Value::as_object_mut) {
        let other = system.get("kernel").and_then(Value::as_str).is_some_and(|k| k != crate::kernel::DEFAULT_KEY);
        if let Some(kernel) = system.remove("kernel").filter(|_| other) {
            changes.push(format!("{}'s own kernel, not `{}`", base.name(), kernel.as_str().unwrap_or_default()));
        }
    }
    if let Some(repos) = root.get_mut("repos").and_then(Value::as_object_mut) {
        let asked = |v: Option<Value>| v == Some(true.into());
        if asked(repos.remove("multilib")) {
            changes.push("without Arch's 32-bit packages".into());
        }
        let (cachy, optimized) = (repos.remove("cachyos"), repos.remove("cachy_optimized_packages"));
        if asked(cachy) || asked(optimized) {
            changes.push("without CachyOS's packages".into());
        }
        repos.remove("rolling");
        if matches!(base, Base::Fedora | Base::OpenSuse) && repos.remove("snapshot").is_some_and(|s| !s.is_null()) {
            changes.push(format!("the newest packages, not those of one day: {} can't go back to a day", base.name()));
        }
        if repos.is_empty() {
            root.remove("repos");
        }
    }
    if let Some(boot) = root.get_mut("boot").and_then(Value::as_object_mut) {
        if boot.get("esp").and_then(Value::as_str).is_some_and(|e| e.trim_end_matches('/') == "/boot") {
            boot.remove("esp");
        }
        if boot.get("secure_boot") == Some(&true.into()) && boot.get("loader") == Some(&"grub".into()) {
            boot.insert("loader".into(), "systemd-boot".into());
            changes.push(format!("starts with systemd-boot, not GRUB, which Secure Boot needs on {}", base.name()));
        }
    }
}

struct Moved<'a> {
    base: Base,
    has: Option<&'a HashSet<String>>,
    from_arch: Vec<String>,
    dropped: Vec<String>,
}

impl Moved<'_> {
    /// Every list of packages in a manifest that's the host's.
    fn packages(&mut self, root: &mut Map<String, Value>) {
        self.list(root.get_mut("packages"));
        for part in root.get_mut("conditional_packages").and_then(Value::as_array_mut).into_iter().flatten() {
            self.list(part.get_mut("packages"));
        }
        for part in root.get_mut("conditional").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
            if !names_a_base(part) {
                self.list(part.get_mut("packages"));
            }
        }
    }

    fn list(&mut self, list: Option<&mut Value>) {
        let Some(Value::Array(list)) = list else { return };
        let mut out: Vec<Value> = Vec::new();
        for entry in std::mem::take(list) {
            let names = match entry.as_str() {
                Some(name) => self.names(name.trim()).into_iter().map(Value::from).collect(),
                None => vec![entry],
            };
            for name in names {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
        *list = out;
    }

    /// What one of Arch's packages is here.
    fn names(&mut self, name: &str) -> Vec<String> {
        // Another distro's, or one that an answer names.
        if name.contains(':') || name.contains("{{") || name.is_empty() {
            return vec![name.into()];
        }
        if only_for_arch(name) {
            note(&mut self.dropped, name);
            return Vec::new();
        }
        let here = self.base.named(name);
        let there = |names: &Vec<&str>| self.has.is_none_or(|has| names.iter().all(|n| has.contains(*n)));
        match here.filter(there) {
            Some(names) => names.into_iter().map(String::from).collect(),
            None => {
                note(&mut self.from_arch, name);
                vec![format!("{}:{name}", Base::Arch.key())]
            }
        }
    }
}

fn note(list: &mut Vec<String>, name: &str) {
    if !list.iter().any(|n| n == name) {
        list.push(name.into());
    }
}

/// Packages that are part of a system built on Arch: another base has its own in
/// their place, or none, and in a stratum they'd do nothing.
fn only_for_arch(name: &str) -> bool {
    let kernels = name.starts_with("linux-") && !matches!(name, "linux-headers" | "linux-firmware");
    kernels
        || name.starts_with("nvidia")
        || name.starts_with("lib32-")
        || name.ends_with("-dkms")
        || ["pacman", "paru", "yay", "mkinitcpio", "reflector", "cachyos"].iter().any(|p| name == *p || name.starts_with(&format!("{p}-")))
}

/// The packages a plugin brings into a manifest for `base`: written with Arch's
/// names, like all that the engine asks for.
pub(crate) fn plugins_packages(fragment: &mut Map<String, Value>, base: Base) {
    if base != Base::Arch {
        Moved { base, has: None, from_arch: Vec::new(), dropped: Vec::new() }.packages(fragment);
    }
}

/// Services whose name isn't the same everywhere: Arch's, and Debian's.
const UNITS: &[(&str, &str)] = &[("sshd", "ssh"), ("cronie", "cron")];

fn units(root: &mut Map<String, Value>, base: Base) {
    let named = |unit: &str| {
        let (name, rest) = unit.strip_suffix(".service").map_or((unit, ""), |n| (n, ".service"));
        let (_, debians) = UNITS.iter().find(|(arch, _)| *arch == name)?;
        match base {
            Base::Debian | Base::Ubuntu => Some(format!("{debians}{rest}")),
            Base::Fedora if name == "cronie" => Some(format!("crond{rest}")),
            Base::OpenSuse if name == "cronie" => Some(format!("cron{rest}")),
            _ => None,
        }
    };
    let rename = |services: Option<&mut Value>| {
        for unit in services.and_then(|s| s.get_mut("system")?.as_array_mut()).into_iter().flatten() {
            if let Some(new) = unit.as_str().and_then(named) {
                *unit = new.into();
            }
        }
    };
    rename(root.get_mut("services"));
    for part in root.get_mut("conditional").and_then(Value::as_array_mut).into_iter().flatten().filter_map(Value::as_object_mut) {
        if !names_a_base(part) {
            rename(part.get_mut("services"));
        }
    }
}

/// Default apps, where a base's package calls its menu entry something else.
fn launchers(root: &mut Map<String, Value>, base: Base) {
    if base != Base::Debian {
        return;
    }
    for app in root.get_mut("defaults").and_then(Value::as_object_mut).into_iter().flat_map(|d| d.values_mut()) {
        if app == "firefox.desktop" {
            *app = "firefox-esr.desktop".into();
        }
    }
}

fn in_words(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|n| format!("`{n}`")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => quoted.concat(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn moved(raw: Value, base: &str, has: Option<&[&str]>) -> Result<(Value, Vec<String>)> {
        let mut doc = raw;
        let has = has.map(|h| h.iter().map(|n| n.to_string()).collect::<HashSet<_>>());
        let spec: Spec = serde_json::from_value(base.into()).unwrap();
        let changes = to(doc.as_object_mut().unwrap(), &spec, has.as_ref())?;
        Ok((doc, changes))
    }

    #[test]
    fn a_setup_gets_the_names_of_its_new_base() {
        let raw = json!({
            "schema_version": "1.0.0",
            "system": { "kernel": "cachy", "hostname": "x" },
            "repos": { "multilib": true },
            "boot": { "loader": "grub", "secure_boot": true, "esp": "/boot" },
            "packages": ["git", "firefox", "ttf-jetbrains-mono-nerd", "debian:cowsay", "{{editor}}", "linux-zen", "nvidia-utils"],
            "services": { "system": ["sshd.service", "bluetooth"] },
            "defaults": { "browser": "firefox.desktop", "video": "mpv.desktop" },
            "conditional": [
                { "when": { "gui": true }, "packages": ["noto-fonts-emoji", "ttf-jetbrains-mono-nerd"] },
                { "when": { "base": "arch" }, "packages": ["noto-fonts-emoji"], "post_install": ["pacman -Q"] }
            ],
            "conditional_packages": [{ "if": "gpu == amd", "packages": ["bluez-utils"] }]
        });
        let (m, changes) = moved(raw.clone(), "debian", None).unwrap();
        assert_eq!(m["base"], "debian");
        assert_eq!(m["packages"], json!(["git", "firefox-esr", "arch:ttf-jetbrains-mono-nerd", "debian:cowsay", "{{editor}}"]));
        assert_eq!(m["conditional"][0]["packages"], json!(["fonts-noto-color-emoji", "arch:ttf-jetbrains-mono-nerd"]));
        assert_eq!(m["conditional"][1], raw["conditional"][1]);
        assert_eq!(m["conditional_packages"][0]["packages"], json!(["bluez"]));
        assert_eq!(m["services"]["system"], json!(["ssh.service", "bluetooth"]));
        assert_eq!(m["defaults"], json!({ "browser": "firefox-esr.desktop", "video": "mpv.desktop" }));
        assert_eq!((m["system"].clone(), m.get("repos")), (json!({ "hostname": "x" }), None));
        assert_eq!(m["boot"], json!({ "loader": "systemd-boot", "secure_boot": true }));
        let said = changes.join("\n");
        for part in ["Debian's own kernel, not `cachy`", "32-bit", "systemd-boot", "doesn't have `ttf-jetbrains-mono-nerd`, so", "without `linux-zen` and `nvidia-utils`"] {
            assert!(said.contains(part), "{part}: {said}");
        }
        base::check(&Manifest::from_str(&m.to_string()).unwrap()).unwrap();

        // On Arch nothing but the base's name changes.
        let (same, changes) = moved(raw.clone(), "arch", None).unwrap();
        assert!(changes.is_empty());
        assert_eq!((same["base"].clone(), &same["packages"]), ("arch".into(), &raw["packages"]));
    }

    #[test]
    fn what_a_base_is_known_not_to_have_comes_from_arch() {
        let raw = json!({ "schema_version": "1.0.0", "packages": ["git", "firefox", "some-tool"] });
        let (m, _) = moved(raw.clone(), "debian", Some(&["git", "firefox-esr"])).unwrap();
        assert_eq!(m["packages"], json!(["git", "firefox-esr", "arch:some-tool"]));
        // Nobody looked: it's asked for as it is, and the lookup will tell.
        let (m, _) = moved(raw, "debian", None).unwrap();
        assert_eq!(m["packages"][2], "some-tool");
    }

    #[test]
    fn a_setup_made_for_one_base_stays_there() {
        let raw = json!({ "schema_version": "1.0.0", "base": "arch", "packages": ["firefox"] });
        assert!(moved(raw.clone(), "debian", None).unwrap_err().to_string().contains("made for Arch"));
        assert_eq!(moved(raw.clone(), "arch", None).unwrap().0, raw);
        let sid = json!({ "schema_version": "1.0.0", "base": { "distro": "debian", "suite": "sid" }, "packages": ["firefox"] });
        assert_eq!(moved(sid.clone(), "debian", None).unwrap().0, sid);
        let runs = json!({ "schema_version": "1.0.0", "post_install": ["sudo pacman -S x"] });
        assert!(moved(runs, "fedora", None).unwrap_err().to_string().contains("commands"));
        // A word in a path isn't a command.
        let fine = json!({ "schema_version": "1.0.0", "post_install": ["echo pacmans"] });
        assert!(moved(fine, "fedora", None).is_ok());
    }

    #[test]
    fn android_and_windows_apps_come_along_where_they_run() {
        let raw = json!({
            "schema_version": "1.0.0",
            "packages": ["wine", "docker"],
            "android": { "apps": ["org.fdroid.fdroid"] },
            "windows": { "apps": [{ "name": "7-Zip" }], "vm": {} }
        });
        for base in ["debian", "ubuntu", "fedora"] {
            let (m, changes) = moved(raw.clone(), base, None).unwrap();
            assert_eq!((&m["android"], &m["windows"]), (&raw["android"], &raw["windows"]), "{base}");
            assert!(changes.is_empty(), "{base}: {changes:?}");
            base::check(&Manifest::from_str(&m.to_string()).unwrap()).unwrap();
        }
        let e = moved(raw.clone(), "opensuse", None).unwrap_err().to_string();
        assert!(e.contains("binder") && e.contains("Fedora"), "{e}");
        let on_opensuse = fits(&raw.to_string()).into_iter().find(|f| f.base == Base::OpenSuse).unwrap();
        assert!(on_opensuse.problem.unwrap().contains("binder"));
        // One that says it has none is as good as one that doesn't say.
        let mut without = raw;
        without["android"] = Value::Null;
        assert!(moved(without, "opensuse", None).is_ok());
    }

    #[test]
    fn a_front_end_learns_where_a_setup_fits() {
        let raw = r#"{"schema_version":"1.0.0","desktop":"niri","system":{"kernel":"cachy"}}"#;
        let fits = fits(raw);
        let on = |b: Base| fits.iter().find(|f| f.base == b).unwrap();
        assert_eq!(fits.len(), base::ALL.len());
        assert!(on(Base::Arch).problem.is_none() && on(Base::Arch).changes.is_empty());
        assert!(on(Base::Fedora).problem.is_none() && on(Base::Fedora).changes.len() == 1);
        assert!(on(Base::Debian).problem.as_ref().unwrap().contains("Niri"));
    }

    /// Each setup that comes with the engine, on each base: what fits has only
    /// packages its base has, or Arch. Needs the lists `the_base_has_them_all` does,
    /// one per base: `NAMES_IN=folder`, with `debian.txt` and so on.
    #[test]
    #[ignore = "needs the distros' package lists"]
    fn the_examples_fit() {
        let lists = std::path::PathBuf::from(std::env::var("NAMES_IN").unwrap());
        let list = |b: Base| crate::lookup::names_provided(&std::fs::read_to_string(lists.join(format!("{}.txt", b.key()))).unwrap());
        let arch = list(Base::Arch);
        for base in base::ALL.iter().copied().filter(|b| *b != Base::Arch) {
            let has = list(base);
            for file in std::fs::read_dir("examples").unwrap().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|e| e == "json")) {
                let raw = std::fs::read_to_string(&file).unwrap();
                match try_on(&raw, base) {
                    Err(e) => println!("{} on {}: {e:#}", file.display(), base.name()),
                    Ok(changes) => {
                        println!("{} on {}: {changes:#?}", file.display(), base.name());
                        let mut doc: Value = serde_json::from_str(&raw).unwrap();
                        to(doc.as_object_mut().unwrap(), &Spec { distro: base, ..Spec::default() }, None).unwrap();
                        let from_arch = doc["packages"].as_array().unwrap().iter().filter_map(|p| p.as_str()?.strip_prefix("arch:"));
                        for p in from_arch {
                            assert!(arch.contains(p), "{}: {p} of Arch", file.display());
                        }
                        let m = crate::load::load(&doc.to_string(), &Map::new(), false).unwrap().manifest;
                        for p in crate::install::packages(&m).unwrap().0 {
                            assert!(has.contains(&p), "{}: {p} on {}", file.display(), base.name());
                        }
                    }
                }
            }
        }
    }
}
