//! `manifest export` — capture a running system into a manifest.json.
//!
//! The inverse of install: scan the live system and write out a manifest that
//! would reproduce it. Captures explicitly-installed packages (minus the base
//! system, the detected desktop's own package set, and the kernel — all of
//! which the manifest re-adds implicitly), the desktop + login manager, system
//! settings (hostname, locale, timezone, keymap, kernel), enabled repos, real
//! user accounts, and user-enabled services.
//!
//! With `--install-hook` it also drops a pacman hook so the exported manifest
//! is regenerated after every package install/remove/upgrade.
//!
//! A capture is a *view*: what the machine has, as far as it can be seen from
//! outside. It isn't the system's manifest, which is the one last applied
//! ([`crate::history`]) and also says what a capture can't see: files, themes,
//! keybindings, settings. Nothing in the engine reads the exported file back.
//!
//! Everything read here is world-readable (`/etc/*`, the pacman database), so
//! capture runs as a normal user; only `--install-hook` (writing under `/etc`)
//! needs root.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::Manifest;
use crate::{desktop, kernel};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::process::Command;

/// Where `--install-hook` keeps a capture of the system: a view, see above.
const SYSTEM_MANIFEST: &str = "/etc/manifest-os/system.json";
const HOOK_PATH: &str = "/etc/pacman.d/hooks/95-manifest-export.hook";
const PACKAGED_HOOK: &str = "/usr/share/libalpm/hooks/95-manifest-export.hook";

pub fn run(output: Option<&Path>, install_hook: bool, ctx: &Ctx) -> Result<()> {
    let manifest = capture();
    let json = serde_json::to_string_pretty(&manifest)? + "\n";

    if install_hook {
        install_the_hook(ctx)?;
        // The hook regenerates SYSTEM_MANIFEST; seed it now.
        ctx.write_root(SYSTEM_MANIFEST, &json)?;
        println!("✓ Exported to {SYSTEM_MANIFEST} and installed the hook that keeps it so.");
        println!("  It will refresh after every package install/remove/upgrade.");
        return Ok(());
    }

    match output {
        Some(path) => {
            // Create the parent dir if needed — the pacman hook writes to
            // /etc/manifest-os/system.json, which won't exist on a bare
            // `pacman -S manifest-os` (only the full install flow makes it), and
            // the hook shouldn't error on every `-Syu` until then.
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .with_context(|| format!("creating {}", parent.display()))?;
                }
            }
            std::fs::write(path, &json)
                .with_context(|| format!("writing manifest to {}", path.display()))?;
            println!("✓ Exported the current system to {}", path.display());
        }
        None => print!("{json}"),
    }
    Ok(())
}

/// The current system captured as pretty-printed manifest JSON. Read-only (no
/// root needed) — used by the desktop app to snapshot and diff.
pub fn capture_json() -> String {
    serde_json::to_string_pretty(&capture()).unwrap_or_default() + "\n"
}

/// The current system captured as a parsed [`Manifest`], for diffing against
/// another manifest.
pub fn capture_manifest() -> crate::manifest::Manifest {
    crate::manifest::Manifest::from_str(&capture_json())
        .expect("captured manifest is always schema-valid")
}

/// The current system captured as a mutable manifest [`Value`].
pub fn capture_value() -> Value {
    capture()
}

/// Insert or update a stratum in a manifest [`Value`]. If one with `name` already
/// exists, merge in the `expose` binaries (deduped) and leave the rest; otherwise
/// append a new stratum. Ensures `root["strata"]` is an array. Pure — unit-tested.
pub fn add_stratum(root: &mut Value, name: &str, distro: &str, suite: Option<&str>, expose: &[String]) {
    let arr = root
        .as_object_mut()
        .expect("manifest root is a JSON object")
        .entry("strata")
        .or_insert_with(|| Value::Array(vec![]))
        .as_array_mut()
        .expect("strata is a JSON array");

    if let Some(existing) = arr
        .iter_mut()
        .find(|s| s.get("name").and_then(Value::as_str) == Some(name))
    {
        let list = existing
            .as_object_mut()
            .expect("stratum is an object")
            .entry("expose")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("expose is an array");
        for b in expose {
            if !list.iter().any(|v| v.as_str() == Some(b.as_str())) {
                list.push(json!(b));
            }
        }
        return;
    }

    let mut s = Map::new();
    s.insert("name".into(), json!(name));
    s.insert("distro".into(), json!(distro));
    if let Some(su) = suite {
        s.insert("suite".into(), json!(su));
    }
    if !expose.is_empty() {
        s.insert("expose".into(), json!(expose));
    }
    arr.push(Value::Object(s));
}

/// Add to `root` the strata `other` has and it doesn't, by name. One that a
/// package of its names (`debian:htop`) is there already, unless `other` has
/// programs of it to expose, which only `strata` can say. Pure.
pub fn add_missing_strata(root: &mut Value, other: &Value) {
    let named = |v: &Value| v.get("name").and_then(Value::as_str).map(String::from);
    let have: Vec<Value> = root.get("strata").and_then(Value::as_array).cloned().unwrap_or_default();
    let brought = Manifest::from_str(&root.to_string()).map(|m| crate::placement::names(&m)).unwrap_or_default();
    let is_brought = |s: &Value| s.get("expose").is_none() && named(s).is_some_and(|name| brought.contains(&name));
    let missing: Vec<Value> = other
        .get("strata")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| !have.iter().any(|h| named(h) == named(s)) && !is_brought(s))
        .cloned()
        .collect();
    if let (false, Some(obj)) = (missing.is_empty(), root.as_object_mut()) {
        obj.insert("strata".into(), Value::Array([have, missing].concat()));
    }
}

/// Drop the stratum `name` from a manifest [`Value`], the reverse of
/// [`add_stratum`]. An emptied `strata` array goes too, as a fresh capture of a
/// host with no strata has none. Returns whether one was there. Pure — unit-tested.
pub fn remove_stratum(root: &mut Value, name: &str) -> bool {
    let Some(obj) = root.as_object_mut() else {
        return false;
    };
    // A package that names it would have the next sync build it again.
    let mut named = false;
    if let Some(packages) = obj.get_mut("packages").and_then(Value::as_array_mut) {
        let before = packages.len();
        packages.retain(|p| p.as_str().and_then(|p| p.split_once(':')).is_none_or(|(place, _)| place.trim() != name));
        named = packages.len() != before;
    }
    let Some(arr) = obj.get_mut("strata").and_then(Value::as_array_mut) else {
        return named;
    };
    let before = arr.len();
    arr.retain(|s| s.get("name").and_then(Value::as_str) != Some(name));
    let removed = arr.len() != before;
    if arr.is_empty() {
        obj.remove("strata");
    }
    removed || named
}

/// Build the manifest describing the current system.
fn capture() -> Value {
    // This runs after every package change, so what takes long runs beside the
    // rest, and pacman's own files are read where that does.
    let alpm = if Base::here() == Base::Arch { crate::alpm::installed() } else { None };
    // Those nothing here is or provides (`niri-git` is a niri).
    let read = alpm.as_ref().map(|all| {
        ["dkms"].into_iter().chain(desktop::signatures()).filter(|p| !crate::alpm::has(all, p)).map(String::from).collect::<Vec<_>>()
    });
    let missing = std::thread::spawn(move || {
        if let Some(read) = read {
            return read;
        }
        if Base::here() != Base::Arch {
            let has = crate::packages::versions();
            let there = |p: &str| Base::here().named(p).is_some_and(|names| names.iter().all(|n| has.contains_key(*n)));
            let asked = ["dkms"].into_iter().chain(desktop::signatures());
            return asked.filter(|p| !there(p)).map(String::from).collect();
        }
        let asked: Vec<&str> = ["-T", "dkms"].into_iter().chain(desktop::signatures()).collect();
        lines_of(&pacman(&asked))
    });
    let services = std::thread::spawn(enabled_services);

    let mut m = Map::new();
    m.insert("schema_version".into(), json!("1.0.0"));
    let base = Base::here();
    if base != Base::default() {
        m.insert("base".into(), base.written());
    }

    let mut meta = Map::new();
    meta.insert("name".into(), json!(hostname().unwrap_or_else(|| "Exported system".into())));
    meta.insert("description".into(), json!("Captured from a running system by `manifest export`."));
    m.insert("meta".into(), Value::Object(meta));

    // system block.
    let mut system = Map::new();
    if let Some(v) = hostname() {
        system.insert("hostname".into(), json!(v));
    }
    if let Some(v) = kv("/etc/locale.conf", "LANG") {
        system.insert("locale".into(), json!(v));
    }
    if let Some(v) = timezone() {
        system.insert("timezone".into(), json!(v));
    }
    if let Some(v) = kv("/etc/vconsole.conf", "KEYMAP") {
        system.insert("keymap".into(), json!(v));
    }
    if let Some(v) = xkb_layout() {
        system.insert("keyboard".into(), json!(v));
    }
    let installed = installed_explicit(alpm.as_deref());
    if let Some(k) = detect_kernel(&installed) {
        system.insert("kernel".into(), json!(k));
    }
    // The one driver there is on another base comes with every desktop.
    let nvidia = if base == Base::Arch { crate::graphics::capture(&installed) } else { None };
    if let Some((driver, _)) = &nvidia {
        system.insert("nvidia".into(), json!(driver));
    }
    let printing = crate::printing::capture(&installed);
    if printing.is_some() {
        system.insert("printing".into(), json!(true));
    }
    let zram = crate::system::has_zram();
    if zram {
        system.insert("zram".into(), json!(true));
    }
    let restore = crate::restore::kept();
    if let Some(n) = restore {
        system.insert("restore_points".into(), json!(n));
    }
    if !system.is_empty() {
        m.insert("system".into(), Value::Object(system));
    }

    let on = crate::disk::On::root();
    if let Some(disk) = crate::disk::captured(&on) {
        m.insert("disk".into(), json!(disk));
    }

    // repos.
    let mut repos = Map::new();
    if pacman_conf_has("[multilib]") {
        repos.insert("multilib".into(), json!(true));
    }
    if pacman_conf_has("[cachyos]") || crate::snapshot::cachyos() {
        repos.insert("cachyos".into(), json!(true));
    }
    if let Some(date) = crate::snapshot::current() {
        repos.insert("snapshot".into(), json!(date));
        let rolling = crate::snapshot::rolling();
        if !rolling.is_empty() {
            repos.insert("rolling".into(), json!(rolling));
        }
    }
    let custom = crate::repos::capture();
    if !custom.is_empty() {
        repos.insert("custom".into(), json!(custom));
    }
    if !repos.is_empty() {
        m.insert("repos".into(), Value::Object(repos));
    }

    // desktop + display manager.
    let missing = missing.join().unwrap_or_default();
    let is_installed = |p: &str| !installed.is_empty() && !missing.iter().any(|m| m == p);
    let desktop = desktop::detect_installed(is_installed);
    if let Some(d) = desktop {
        m.insert("desktop".into(), json!(d));
        if let Some(dm) = active_dm_key() {
            // Only record it when it isn't the recipe's own default (keeps the
            // manifest minimal; the default is implied by `desktop`).
            let default_dm = desktop::recipe(d).and_then(|r| r.default_dm);
            if Some(dm.as_str()) != default_dm {
                m.insert("display_manager".into(), json!(dm));
            }
        }
    }

    // foreign-distro strata (Bedrock-style) under /strata.
    let strata = capture_strata();
    if !strata.is_empty() {
        m.insert("strata".into(), json!(strata));
    }

    // packages: explicit installs minus base + desktop-implied + kernel, and minus
    // what the engine installs to do what the other blocks say.
    let mut skip = base_packages(base);
    // Which packages no repository has takes pacman longer than all of this. One
    // that somebody signed was in a repository, so it's asked only about others.
    let foreign = |p: &String| alpm.as_ref().is_none_or(|all| all.iter().any(|a| a.name == *p && a.unsigned));
    let builds = base == Base::Arch && installed.iter().any(|p| p == "base-devel");
    let may: Vec<String> = installed.iter().filter(|p| builds && foreign(p)).cloned().collect();
    if brings_build_tools(&may) && brings_build_tools(&lines_of(&pacman(&["-Qqem"]))) {
        skip.push("base-devel".into());
    }
    skip.extend(crate::boot::brought(&installed).into_iter().map(String::from));
    if zram {
        skip.push("zram-generator".into());
    }
    if restore.is_some() {
        skip.push("btrfs-progs".into());
    }
    skip.extend(for_the_disk(base, &on));
    let strata: Vec<crate::manifest::Stratum> = serde_json::from_value(json!(strata)).unwrap_or_default();
    skip.extend(crate::strata::host_tools(&strata).into_iter().map(String::from));
    skip.extend(nvidia.into_iter().flat_map(|(_, brought)| brought));
    let prints = printing.is_some();
    skip.extend(printing.into_iter().flatten());
    if let Some(d) = desktop {
        skip.extend(desktop::implied_packages(d));
    }
    // A kernel's headers are implied only where dkms is installed (the engine
    // adds them then); anywhere else they were asked for, so they're kept.
    let has_dkms = is_installed("dkms");
    for k in kernel::catalog() {
        skip.push(k.package.to_string());
        if has_dkms {
            skip.push(k.headers.to_string());
        }
    }
    // Those are the engine's names for them.
    let skip: Vec<String> = skip.iter().flat_map(|p| base.named(p).unwrap_or_default()).map(String::from).collect();
    let packages: Vec<String> = installed
        .iter()
        .filter(|p| !skip.contains(p))
        .cloned()
        .collect();
    if !packages.is_empty() {
        m.insert("packages".into(), json!(packages));
    }

    // user-enabled services (minus system/base + the display manager).
    let mut services = services.join().unwrap_or_default();
    if prints {
        services.retain(|s| s != "avahi-daemon" && s != "cups");
    }
    if !services.is_empty() {
        m.insert("services".into(), json!({ "system": services }));
    }

    // real user accounts.
    let users = real_users();
    if !users.is_empty() {
        m.insert("users".into(), json!(users));
    }

    // Android apps via Waydroid (docs/strata-design.md §13).
    if let Some(android) = capture_android() {
        m.insert("android".into(), android);
    }

    Value::Object(m)
}

// ---------------------------------------------------------------------------
/// Reconstruct the `android` block from a Waydroid install: the image type and
/// build stamps from `waydroid.cfg`, the multi-window mode, and the installed
/// third-party apps. Returns `None` when Waydroid isn't set up, so systems
/// without Android get no block. See [`crate::android`].
fn capture_android() -> Option<Value> {
    let cfg = std::fs::read_to_string("/var/lib/waydroid/waydroid.cfg").ok()?;
    let mut a = Map::new();
    if let Some(t) = parse_ini_value(&cfg, "vendor_type") {
        // MAINLINE/HALIUM → the -s type the user declared (VANILLA/GAPPS/FOSS)
        // isn't stored verbatim; record what we can identify.
        if t.eq_ignore_ascii_case("MAINLINE") || t.eq_ignore_ascii_case("HALIUM") {
            a.insert("vendor_type".into(), json!(t));
        }
    }
    // Image build stamps — what was actually installed, for the record.
    let mut stamps = Map::new();
    if let Some(v) = parse_ini_value(&cfg, "system_datetime") {
        stamps.insert("system".into(), json!(v));
    }
    if let Some(v) = parse_ini_value(&cfg, "vendor_datetime") {
        stamps.insert("vendor".into(), json!(v));
    }
    if !stamps.is_empty() {
        a.insert("image_stamps".into(), Value::Object(stamps));
    }
    if let Some(c) = parse_ini_value(&cfg, "system_ota") {
        a.insert("system_channel".into(), json!(c));
    }
    if let Some(c) = parse_ini_value(&cfg, "vendor_ota") {
        a.insert("vendor_channel".into(), json!(c));
    }
    let apps = installed_android_apps();
    if !apps.is_empty() {
        a.insert("apps".into(), json!(apps));
    }
    Some(Value::Object(a))
}

/// A bare `key = value` lookup in Waydroid's ini-style config.
fn parse_ini_value(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if let Some((k, v)) = line.split_once('=') {
            if k.trim() == key {
                let v = v.trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

/// Third-party Android packages, recovered from the launchers Waydroid writes
/// for them (`waydroid.<pkg>.desktop` in the user's applications dir). Reading
/// the container's package list would need it running; the launchers persist.
fn installed_android_apps() -> Vec<String> {
    let home = std::env::var("HOME").unwrap_or_default();
    let dir = format!("{home}/.local/share/applications");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| {
            n.strip_prefix("waydroid.")
                .and_then(|r| r.strip_suffix(".desktop"))
                .map(str::to_string)
        })
        .filter(|p| p != "com.android.settings")
        .collect();
    out.sort();
    out.dedup();
    out
}

// strata readers  (see src/strata.rs)
// ---------------------------------------------------------------------------

/// Reconstruct the `strata` block from what's installed under `/strata`, or on
/// Bedrock Linux from its strata other than the one we're in. Each
/// rootfs yields name (dir), distro + suite (its os-release) and mirror (its
/// sources.list); the exposed-binary list comes back from the generated shims.
///
/// Not captured: in-stratum `packages` (which of a rootfs's packages were
/// manifest-declared vs. pulled as base isn't cleanly recoverable) and any
/// `snapshot` pin unless the mirror URL still encodes it. A re-apply rebuilds the
/// rootfs from the same distro/suite/mirror; declared packages would need
/// re-listing.
fn capture_strata() -> Vec<Value> {
    let bedrock = crate::brl::running();
    let mut roots = if bedrock {
        crate::brl::others()
    } else {
        std::fs::read_dir("/strata")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
            .collect()
    };
    roots.retain(|(_, root)| root.join("etc/os-release").is_file());
    roots.sort();

    let mut out = Vec::new();
    for (name, base) in roots {
        let base = base.display();
        let os_release = std::fs::read_to_string(format!("{base}/etc/os-release")).unwrap_or_default();
        let mut s = Map::new();
        s.insert("name".into(), json!(name));
        if let Some(distro) = parse_os_release_id(&os_release) {
            // openSUSE's id names its edition too.
            let distro = if distro.starts_with("opensuse") { "opensuse".into() } else { distro };
            s.insert("distro".into(), json!(distro));
        }
        if let Some(suite) = parse_kv(&os_release, "VERSION_CODENAME") {
            s.insert("suite".into(), json!(suite));
        }
        let sources = std::fs::read_to_string(format!("{base}/etc/apt/sources.list")).unwrap_or_default();
        if let Some(mirror) = parse_first_deb_mirror(&sources) {
            s.insert("mirror".into(), json!(mirror));
        }
        let expose = if bedrock { crate::bedrock::pinned(&name) } else { exposed_binaries(&name) };
        if !expose.is_empty() {
            s.insert("expose".into(), json!(expose));
        }
        out.push(Value::Object(s));
    }
    out
}

/// The distro id from an os-release (`ID=debian` → `debian`).
fn parse_os_release_id(content: &str) -> Option<String> {
    parse_kv(content, "ID")
}

/// The first real package mirror in a Debian/Ubuntu `sources.list`
/// (`deb https://deb.debian.org/debian bookworm main` → the URL). Skips
/// comments and one-line `deb-src`.
fn parse_first_deb_mirror(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || !line.starts_with("deb ") {
            continue;
        }
        if let Some(url) = line.split_whitespace().find(|w| w.contains("://")) {
            return Some(url.to_string());
        }
    }
    None
}

/// The binaries a stratum exposes, recovered from its generated shims: every
/// `/strata/.bin/*` shim that hands off to this stratum's enter-helper, mapped
/// back to the bare binary name it runs. Deduplicated (a bare shim and its
/// `<stratum>-<bin>` alias both point here).
fn exposed_binaries(stratum: &str) -> Vec<String> {
    const BIN: &str = "/strata/.bin";
    let Ok(entries) = std::fs::read_dir(BIN) else {
        return Vec::new();
    };
    let mut bins: Vec<String> = Vec::new();
    for e in entries.flatten() {
        let content = std::fs::read_to_string(e.path()).unwrap_or_default();
        if let Some(bin) = parse_shim_binary(&content, stratum) {
            if !bins.contains(&bin) {
                bins.push(bin);
            }
        }
    }
    bins.sort();
    bins
}

/// Extract the bare binary name a shim runs *for a given stratum* (see
/// [`crate::strata::shim_target`]). Returns None if the shim targets a different
/// stratum.
fn parse_shim_binary(content: &str, stratum: &str) -> Option<String> {
    crate::strata::shim_target(content)
        .filter(|(s, _)| s == stratum)
        .map(|(_, bin)| bin)
}

// ---------------------------------------------------------------------------
// system readers
// ---------------------------------------------------------------------------

fn hostname() -> Option<String> {
    read_trim("/etc/hostname").filter(|s| !s.is_empty())
}

/// Value of `KEY=value` in a simple shell-style config file (quotes stripped).
fn kv(path: &str, key: &str) -> Option<String> {
    let content = std::fs::read_to_string(path).ok()?;
    parse_kv(&content, key)
}

fn parse_kv(content: &str, key: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix(key).and_then(|r| r.trim_start().strip_prefix('=')) {
            let v = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

/// The IANA timezone from the `/etc/localtime` symlink (everything after
/// `zoneinfo/`), e.g. `America/New_York`.
fn timezone() -> Option<String> {
    // On Bedrock Linux it's a link to a link.
    let mut link = Path::new("/etc/localtime").to_path_buf();
    for _ in 0..4 {
        link = std::fs::read_link(&link).ok()?;
        if let Some((_, tz)) = link.to_string_lossy().split_once("zoneinfo/") {
            return Some(tz.to_string());
        }
    }
    None
}

fn read_trim(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

/// The active login manager as a manifest `display_manager` key, mapped from
/// the enabled unit (`gdm.service` → `gdm`, `ly@tty2.service` → `ly`).
fn active_dm_key() -> Option<String> {
    let unit = desktop::active_dm_unit()?;
    let base = unit.strip_suffix(".service").unwrap_or(&unit);
    base.split('@').next().filter(|s| !s.is_empty()).map(String::from)
}

// ---------------------------------------------------------------------------
// pacman readers
// ---------------------------------------------------------------------------

/// Explicitly-installed packages (`pacman -Qqe`), sorted. Excludes `*-debug`
/// packages: they're build byproducts (e.g. `paru-debug` from building paru
/// from source) that exist only locally — no repo or the AUR carries them, so
/// declaring one makes a later `paru -S` fail with "could not find all required
/// packages". Never something a manifest should carry.
fn installed_explicit(alpm: Option<&[crate::alpm::Package]>) -> Vec<String> {
    match Base::here() {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::asked_for(),
        Base::Fedora => return crate::dnf::asked_for(),
        Base::OpenSuse => return crate::zypp::asked_for(),
    }
    let mut v = match alpm {
        Some(all) => all.iter().filter(|p| p.asked).map(|p| p.name.clone()).collect(),
        None => lines_of(&pacman(&["-Qqe"])),
    };
    v.retain(|p| !p.ends_with("-debug"));
    v.sort();
    v
}

/// The package this program is in.
pub(crate) const ENGINE: &str = "manifest";

/// Packages the installer/base system provides implicitly: what pacstrap is asked
/// for, and paru. The user didn't "choose" these, so they're excluded from the
/// exported list. What `base` brings is there as its dependencies, so it isn't
/// listed as asked for to begin with. `base-devel` comes only with packages from
/// the AUR ([`brings_build_tools`]).
fn base_packages(base: Base) -> Vec<String> {
    match base {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::brought(),
        Base::Fedora => return crate::dnf::brought(),
        Base::OpenSuse => return crate::zypp::brought(),
    }
    ["base", "linux-firmware", "mkinitcpio", "sudo", "git", "curl", "paru", ENGINE].map(String::from).to_vec()
}

/// Whether an install of what's here gets `base-devel` without being asked: it
/// does when something is built from the AUR ([`crate::pacman::bootstrap_paru`]).
/// `foreign` is what was asked for that no repository has. paru alone isn't
/// exported, so it brings nothing.
fn brings_build_tools(foreign: &[String]) -> bool {
    foreign.iter().any(|p| !p.ends_with("-debug") && p != "paru" && p != ENGINE)
}

/// What an installer put there because of how this disk is laid out. Another
/// computer's is laid out its own way, so no manifest has them.
fn for_the_disk(base: Base, on: &crate::disk::On) -> Vec<String> {
    let said = format!("{}\n{}", on.root.fstype, on.below.as_deref().unwrap_or_default());
    tools_for(&said).into_iter().flat_map(|p| base.named(p).unwrap_or_default().into_iter().map(String::from).collect::<Vec<_>>()).collect()
}

/// The tools for a filesystem and what it's on, each on a line.
fn tools_for(disk: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for word in disk.lines().map(str::trim) {
        match word {
            "btrfs" => out.push("btrfs-progs"),
            "xfs" => out.push("xfsprogs"),
            "lvm" => out.push("lvm2"),
            "crypt" => out.extend(["cryptsetup", "cryptsetup-initramfs"]),
            _ => {}
        }
    }
    out
}

pub(crate) fn pacman_conf_has(section: &str) -> bool {
    std::fs::read_to_string("/etc/pacman.conf")
        .map(|c| c.lines().any(|l| l.trim_start().starts_with(section)))
        .unwrap_or(false)
}

/// The non-default kernel that's installed, if any (so a stock-`linux` system
/// exports no `kernel` field — it's the default). Prefers a non-`linux`
/// kernel when several are present.
fn detect_kernel(installed: &[String]) -> Option<String> {
    // Only stock `linux` installed → it's the default, omit the field.
    kernel::catalog()
        .iter()
        .filter(|k| k.key != kernel::DEFAULT_KEY)
        .find(|k| installed.iter().any(|p| p == k.package))
        .map(|k| k.key.to_string())
}

fn pacman(args: &[&str]) -> String {
    Command::new("pacman")
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

fn lines_of(s: &str) -> Vec<String> {
    s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

// ---------------------------------------------------------------------------
// services + users
// ---------------------------------------------------------------------------

/// The services `systemctl list-unit-files` calls enabled, of those `wanted`. That
/// reads each unit there is, and an enabled one is linked to from `/etc`: so look
/// at those. Most of them say so themselves, and `systemctl`, which takes 7 ms for
/// each, is only asked about the rest.
fn enabled_units(wanted: impl Fn(&str) -> bool) -> Vec<String> {
    // This system's own files. In a chroot, where an installer runs this,
    // systemctl otherwise asks the systemd outside, and tells of its services.
    let ask = |args: &[&str]| {
        let out = Command::new("systemctl").arg("--root=/").args(args).output();
        out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default()
    };
    let linked = linked_services(Path::new("/etc/systemd/system")).into_iter().filter(|u| wanted(u));
    let (mut on, linked): (Vec<String>, Vec<String>) = linked.partition(|u| surely_enabled(Path::new("/"), u));
    if linked.is_empty() {
        return on;
    }
    let states = ask(&[&["is-enabled"], linked.iter().map(String::as_str).collect::<Vec<_>>().as_slice()].concat());
    if states.lines().count() == linked.len() {
        on.extend(linked.into_iter().zip(states.lines()).filter(|(_, state)| *state == "enabled").map(|(u, _)| u));
        on.sort();
        return on;
    }
    let all = ask(&["list-unit-files", "--state=enabled", "--type=service", "--no-legend", "--plain"]);
    all.lines().filter_map(|l| l.split_whitespace().next()).filter(|u| wanted(u)).map(String::from).collect()
}

/// Where systemd looks for a unit, the first place first, and whether one that's
/// found there is as the package or the administrator left it.
const UNITS: [(&str, bool); 12] = [
    ("etc/systemd/system.control", false),
    ("run/systemd/system.control", false),
    ("run/systemd/transient", false),
    ("run/systemd/generator.early", false),
    ("etc/systemd/system", true),
    ("etc/systemd/system.attached", false),
    ("run/systemd/system", false),
    ("run/systemd/system.attached", false),
    ("run/systemd/generator", false),
    ("usr/local/lib/systemd/system", true),
    ("usr/lib/systemd/system", true),
    ("run/systemd/generator.late", false),
];

/// Whether `unit` is enabled beyond doubt: it's a file, not masked by a link to
/// nothing or by an empty one, and something in `/etc` pulls it in by its own name.
/// If not, it may be all the same, by an alias say.
pub(crate) fn surely_enabled(root: &Path, unit: &str) -> bool {
    let first = UNITS.iter().find_map(|(dir, plain)| {
        let path = root.join(dir).join(unit);
        Some((path.symlink_metadata().ok()?, path, *plain))
    });
    let Some((mut file, path, true)) = first else { return false };
    if file.is_symlink() {
        // To one of the same name that's kept elsewhere, as Bedrock Linux's are.
        let to = std::fs::read_link(&path).ok().filter(|to| to.is_absolute() && to.file_name().is_some_and(|name| name == unit));
        let Some(kept) = to.and_then(|to| root.join(to.strip_prefix("/").ok()?).symlink_metadata().ok()) else { return false };
        file = kept;
    }
    if !file.is_file() || file.len() == 0 {
        return false;
    }
    let folders = std::fs::read_dir(root.join("etc/systemd/system")).into_iter().flatten().flatten().map(|e| e.path());
    folders.filter(|p| pulls_in(p)).any(|p| {
        std::fs::read_link(p.join(unit)).is_ok_and(|to| to.file_name().is_some_and(|name| name == unit))
    })
}

/// Whether what's in this folder is started along with something.
fn pulls_in(dir: &Path) -> bool {
    dir.extension().is_some_and(|e| ["wants", "requires", "upholds"].iter().any(|k| e == *k))
}

/// The services that links in `dir` lead to: the ones a target or another unit
/// pulls in, and those with another name here.
fn linked_services(dir: &Path) -> Vec<String> {
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let mut links = entries(dir);
    links.extend(links.iter().filter(|p| pulls_in(p)).flat_map(|d| entries(d)).collect::<Vec<_>>());
    let services = links.iter().filter_map(|l| std::fs::read_link(l).ok()?.file_name()?.to_str().map(String::from));
    services.filter(|n| n.ends_with(".service")).collect::<std::collections::BTreeSet<_>>().into_iter().collect()
}

/// It has a file for each link they made, in folders like systemd's own.
fn switched_on_by_packages(list: &Path) -> std::collections::BTreeSet<String> {
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
    let links = entries(list).into_iter().filter(|p| p.is_dir()).flat_map(|d| entries(&d));
    links.filter_map(|l| l.file_name()?.to_str().map(String::from)).collect()
}

/// Those the engine writes and switches on itself, for what a manifest says
/// elsewhere.
const ITS_OWN: &[&str] = &[
    "manifest-branding.service",
    "manifest-follow.service",
    "manifest-restore-point.service",
    "manifest-sign-kernels.service",
    "manifest-strata.service",
    "manifest-wifi-recover.service",
];

/// The units Fedora or openSUSE switches on when their package is installed.
fn preset(dir: &Path) -> std::collections::BTreeSet<String> {
    let files = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|f| std::fs::read_to_string(f.path()).ok());
    let units = |text: String| text.lines().filter_map(|l| Some(l.strip_prefix("enable ")?.split_whitespace().next()?.to_string())).collect::<Vec<_>>();
    files.flat_map(units).filter(|u| !u.contains('*')).collect()
}

/// Enabled system services worth recording — everything `systemctl` reports as
/// enabled, minus base/system units and the display manager (those come from
/// the base install or the `desktop` recipe, not a user choice).
fn enabled_services() -> Vec<String> {
    let dm = desktop::active_dm_unit();
    // Debian's packages switch their own on, and keep a list of that.
    let mut by_packages = switched_on_by_packages(Path::new("/var/lib/systemd/deb-systemd-helper-enabled"));
    if matches!(Base::here(), Base::Fedora | Base::OpenSuse) {
        by_packages.extend(preset(Path::new("/usr/lib/systemd/system-preset")));
    }
    // Before anything is asked about them.
    let wanted = |u: &str| {
        !by_packages.contains(u)
            && !ITS_OWN.contains(&u)
            && !u.starts_with("systemd-")
            && !u.starts_with("getty@")
            && !u.starts_with("user@")
            && !u.starts_with("dbus")
            && !u.starts_with("polkit")
            && !u.starts_with("NetworkManager")
            && !u.starts_with("wpa_supplicant")
            && !u.starts_with("ModemManager")
            && !u.starts_with("reflector")
            && Some(u) != dm.as_deref()
    };
    enabled_units(wanted)
        .iter()
        .map(|u| u.trim_end_matches(".service").to_string())
        .collect()
}

/// Real (human) accounts: UID 1000–59999 from `/etc/passwd`, with their
/// supplementary groups. Passwords are never captured.
fn real_users() -> Vec<Value> {
    let passwd = match std::fs::read_to_string("/etc/passwd") {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };
    let mut users = Vec::new();
    for line in passwd.lines() {
        let f: Vec<&str> = line.split(':').collect();
        if f.len() < 7 {
            continue;
        }
        let (name, uid, shell) = (f[0], f[2].parse::<u32>().unwrap_or(0), f[6]);
        if !(1000..60000).contains(&uid) {
            continue;
        }
        let groups = user_groups(name);
        let mut u = Map::new();
        u.insert("name".into(), json!(name));
        if !groups.is_empty() {
            u.insert("groups".into(), json!(groups));
        }
        if groups.iter().any(|g| g == "wheel") {
            u.insert("sudo".into(), json!(true));
        }
        if !shell.is_empty() && shell != "/bin/bash" {
            u.insert("shell".into(), json!(shell));
        }
        users.push(Value::Object(u));
    }
    users
}

/// Supplementary groups for `user`, as `id -nG` lists them, excluding the user's own
/// primary group (conventionally same as the username).
fn user_groups(user: &str) -> Vec<String> {
    let out = crate::users::groups_of(user).unwrap_or_default();
    // Manifests say `wheel`, whatever the base calls it.
    let named = |g: &str| if g == Base::here().administrators() { "wheel".to_string() } else { g.to_string() };
    out.iter().filter(|g| *g != user).map(|g| named(g)).collect()
}

// ---------------------------------------------------------------------------
// pacman hook (auto-update)
// ---------------------------------------------------------------------------

/// Turn on automatic package tracking: install the pacman hook and seed the
/// system manifest. Called at the end of an install so a fresh system keeps
/// `/etc/manifest-os/system.json` current from first boot. Idempotent.
pub fn enable_tracking(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run {
        println!("  · would keep {SYSTEM_MANIFEST} in sync with packages, from a hook");
        return Ok(());
    }
    install_the_hook(ctx)?;
    let json = serde_json::to_string_pretty(&capture())? + "\n";
    ctx.write_root(SYSTEM_MANIFEST, &json)?;
    println!("  · package tracking on — {SYSTEM_MANIFEST} refreshes whenever packages change");
    // Also start version-history tracking (a second hook), so a bad `-Syu` is
    // revertible. Best-effort — its own failure shouldn't fail the install.
    if let Err(e) = crate::pkglock::enable_hook(ctx) {
        println!("  · note: couldn't enable package-version tracking ({e:#})");
    }
    Ok(())
}

/// Drop the hook written here once the engine's package has it. See
/// [`crate::pkglock::repair_hook`]. Never fails an upgrade.
pub fn repair_hook(ctx: &Ctx) {
    if Path::new(PACKAGED_HOOK).exists() && Path::new(HOOK_PATH).exists() {
        let _ = ctx.sudo("rm", &["-f", HOOK_PATH]);
    }
}

fn install_the_hook(ctx: &Ctx) -> Result<()> {
    match ctx.base {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::track(ctx),
        Base::Fedora => return crate::dnf::track(ctx),
        Base::OpenSuse => return crate::zypp::track(ctx),
    }
    // The engine's package has this hook. One written here would go before it,
    // and name a program that may move.
    if Path::new(PACKAGED_HOOK).exists() {
        repair_hook(ctx);
        return Ok(());
    }
    // Point the hook at *this* binary, wherever it lives, so it works even if
    // `manifest` isn't on the standard path.
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "manifest".to_string());
    let hook = format!(
        "# Managed by Manifest OS — keep {SYSTEM_MANIFEST} in sync with installed packages.\n\
         [Trigger]\n\
         Operation = Install\n\
         Operation = Remove\n\
         Operation = Upgrade\n\
         Type = Package\n\
         Target = *\n\n\
         [Action]\n\
         Description = Updating the Manifest OS system manifest...\n\
         When = PostTransaction\n\
         Exec = {exe} export --output {SYSTEM_MANIFEST}\n"
    );
    ctx.write_root(HOOK_PATH, &hook)
}

/// The desktop keyboard layout systemd-localed keeps, from the X11 keyboard
/// config (`Option "XkbLayout" "gb"`).
pub(crate) fn xkb_layout() -> Option<String> {
    if Base::here().apt() {
        return kv("/etc/default/keyboard", "XKBLAYOUT").filter(|l| l != "us");
    }
    let text = std::fs::read_to_string("/etc/X11/xorg.conf.d/00-keyboard.conf").ok()?;
    text.lines().find_map(|l| {
        let rest = l.trim().strip_prefix("Option")?.trim().strip_prefix("\"XkbLayout\"")?;
        Some(rest.trim().trim_matches('"').to_string()).filter(|v| !v.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// systemctl is the judge, of a system in a folder. What it calls enabled and
    /// this isn't sure of is asked about, so only the other way round is wrong.
    #[test]
    fn a_unit_that_surely_is_enabled_is() {
        let root = std::env::temp_dir().join(format!("manifest-surely-{}", std::process::id()));
        let unit = "[Service]\nExecStart=/bin/true\n[Install]\nWantedBy=multi-user.target\n";
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let link = |path: &str, to: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(to, path).unwrap();
        };
        let (lib, etc) = ("usr/lib/systemd/system", "etc/systemd/system");
        for name in ["on", "off", "masked", "empty", "own", "other", "dbus", "needed", "odd"] {
            write(&format!("{lib}/{name}.service"), unit);
        }
        write(&format!("{lib}/plain.service"), "[Service]\nExecStart=/bin/true\n");
        for name in ["on", "masked", "empty", "own", "gone", "plain", "odd"] {
            link(&format!("{etc}/multi-user.target.wants/{name}.service"), &format!("/{lib}/{name}.service"));
        }
        link(&format!("{etc}/x.target.requires/needed.service"), &format!("/{lib}/needed.service"));
        link(&format!("{etc}/x.target.wants/alias.service"), &format!("/{lib}/other.service"));
        link(&format!("{etc}/dbus-org.x.service"), &format!("/{lib}/dbus.service"));
        link(&format!("{etc}/masked.service"), "/dev/null");
        write(&format!("{etc}/empty.service"), "");
        write(&format!("{etc}/own.service"), unit);
        link(&format!("{etc}/odd.service"), "/opt/odd.service");
        write("opt/linked.service", unit);
        link(&format!("{etc}/linked.service"), "/opt/linked.service");
        link(&format!("{etc}/multi-user.target.wants/linked.service"), "/opt/linked.service");

        let sure = |name: &str| surely_enabled(&root, &format!("{name}.service"));
        assert_eq!(["on", "own", "needed", "plain", "linked"].map(sure), [true; 5]);
        assert_eq!(["off", "masked", "empty", "gone", "other", "alias", "dbus", "odd", "none"].map(sure), [false; 9]);
        for name in ["on", "own", "needed", "plain", "linked"] {
            let out = Command::new("systemctl").arg(format!("--root={}", root.display())).args(["is-enabled", &format!("{name}.service")]).output();
            if let Ok(out) = out {
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "enabled", "{name}");
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn services_are_found_by_what_links_to_them() {
        let dir = std::env::temp_dir().join(format!("manifest-units-{}", std::process::id()));
        for d in ["multi-user.target.wants", "a.service.requires", "b.service.d"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let link = |to: &str, name: &str| std::os::unix::fs::symlink(to, dir.join(name)).unwrap();
        link("/usr/lib/systemd/system/getty@.service", "multi-user.target.wants/getty@tty1.service");
        link("/usr/lib/systemd/system/sshd.service", "multi-user.target.wants/sshd.service");
        link("/usr/lib/systemd/system/sshd.service", "a.service.requires/sshd.service");
        link("/usr/lib/systemd/system/greetd.service", "display-manager.service");
        link("/usr/lib/systemd/system/fstrim.timer", "multi-user.target.wants/fstrim.timer");
        link("/dev/null", "masked.service");
        link("/x/not-pulled-in.service", "b.service.d/x.service");
        std::fs::write(dir.join("own.service"), "").unwrap();
        assert_eq!(linked_services(&dir), ["getty@.service", "greetd.service", "sshd.service"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parses_kv_config_values() {
        assert_eq!(parse_kv("LANG=en_US.UTF-8\n", "LANG").as_deref(), Some("en_US.UTF-8"));
        assert_eq!(parse_kv("KEYMAP=\"us\"\n", "KEYMAP").as_deref(), Some("us"));
        assert_eq!(parse_kv("# LANG=commented\nLANG=de_DE.UTF-8", "LANG").as_deref(), Some("de_DE.UTF-8"));
        assert_eq!(parse_kv("OTHER=x\n", "LANG"), None);
        assert_eq!(parse_kv("KEYMAP=\n", "KEYMAP"), None);
    }

    #[test]
    fn captured_manifest_is_valid_and_minimal() {
        // capture() reads the live system (empty/omitted fields on a non-Arch
        // dev box), but must always yield a schema-valid manifest object.
        let v = capture();
        assert_eq!(v["schema_version"], json!("1.0.0"));
        assert!(v.get("meta").is_some());
        let s = serde_json::to_string(&v).unwrap();
        assert!(crate::manifest::Manifest::from_str(&s).is_ok());
    }

    #[test]
    fn what_the_disk_needs_isnt_the_manifests() {
        assert_eq!(tools_for("btrfs\nlvm\ncrypt\npart\ndisk\n"), ["btrfs-progs", "lvm2", "cryptsetup", "cryptsetup-initramfs"]);
        assert!(tools_for("ext4\npart\ndisk\n").is_empty());
    }

    #[test]
    fn what_the_base_system_brings_isnt_exported() {
        let base = base_packages(Base::Arch);
        for p in ["base", "sudo", "git", "paru", "linux-firmware"] {
            assert!(base.iter().any(|b| b == p), "missing {p}");
        }
    }

    #[test]
    fn build_tools_are_exported_unless_the_aur_brings_them() {
        assert!(!base_packages(Base::Arch).iter().any(|p| p == "base-devel"));
        let brings = |foreign: &[&str]| brings_build_tools(&foreign.iter().map(|p| p.to_string()).collect::<Vec<_>>());
        assert!(!brings(&[]));
        assert!(!brings(&["paru", "paru-debug", ENGINE]));
        assert!(brings(&["paru", "noctalia-shell"]));
    }

    #[test]
    fn strata_os_release_and_mirror_parse() {
        let os = "PRETTY_NAME=\"Debian GNU/Linux 12 (bookworm)\"\nID=debian\nVERSION_CODENAME=bookworm\n";
        assert_eq!(parse_os_release_id(os).as_deref(), Some("debian"));
        assert_eq!(parse_kv(os, "VERSION_CODENAME").as_deref(), Some("bookworm"));

        let sources = "# comment\ndeb-src https://x/y bookworm main\ndeb https://deb.debian.org/debian bookworm main\n";
        assert_eq!(
            parse_first_deb_mirror(sources).as_deref(),
            Some("https://deb.debian.org/debian")
        );
        assert_eq!(parse_first_deb_mirror("# only comments\n"), None);
    }

    #[test]
    fn missing_strata_join_a_manifest_and_the_rest_of_it_stays() {
        let mut declared = json!({"files": [{"path": "~/x"}], "strata": [{"name": "debian", "distro": "debian", "suite": "trixie"}]});
        let captured = json!({"strata": [{"name": "debian", "distro": "debian"}, {"name": "fedora", "distro": "fedora"}]});
        add_missing_strata(&mut declared, &captured);
        assert_eq!(declared["strata"], json!([{"name": "debian", "distro": "debian", "suite": "trixie"}, {"name": "fedora", "distro": "fedora"}]));
        assert_eq!(declared["files"][0]["path"], "~/x");
        // A package brings fedora, but can't say what to expose of alpine.
        let mut packages = json!({"schema_version": "1.0.0", "packages": ["fedora:sl", "alpine:figlet"]});
        let captured = json!({"strata": [{"name": "fedora", "distro": "fedora"}, {"name": "alpine", "distro": "alpine", "expose": ["apk"]}]});
        add_missing_strata(&mut packages, &captured);
        assert_eq!(packages["strata"], json!([{"name": "alpine", "distro": "alpine", "expose": ["apk"]}]));
        let mut none = json!({"files": []});
        add_missing_strata(&mut none, &json!({}));
        assert_eq!(none, json!({"files": []}));
    }

    #[test]
    fn add_stratum_appends_then_merges_expose() {
        let mut root = json!({ "schema_version": "1.0.0", "meta": { "name": "t" } });
        add_stratum(&mut root, "debian", "debian", Some("bookworm"), &["apt".into()]);
        let arr = root["strata"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["distro"], "debian");
        assert_eq!(arr[0]["suite"], "bookworm");
        assert_eq!(arr[0]["expose"], json!(["apt"]));

        // Same name → merge expose, dedup apt, keep one entry.
        add_stratum(&mut root, "debian", "debian", None, &["apt".into(), "dpkg".into()]);
        let arr = root["strata"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["expose"], json!(["apt", "dpkg"]));

        // Different name → new entry.
        add_stratum(&mut root, "fedora", "fedora", None, &["dnf".into()]);
        assert_eq!(root["strata"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn strata_shim_binary_parse_is_stratum_scoped() {
        let shim = "#!/bin/sh\n# generated\nexec sudo /strata/.libexec/enter-debian 'apt' \"$@\"\n";
        assert_eq!(parse_shim_binary(shim, "debian").as_deref(), Some("apt"));
        // A shim for a different stratum must not match.
        assert_eq!(parse_shim_binary(shim, "ubuntu"), None);
        // The user-mode shim quotes `tr ' ' ,` before the binary; the binary is
        // still the last quoted word, not the space.
        let user = "exec sudo /strata/.libexec/enter-ubuntu user \"$(id -u)\" \"$(id -G | tr ' ' ,)\" 'htop' \"$@\"\n";
        assert_eq!(parse_shim_binary(user, "ubuntu").as_deref(), Some("htop"));
    }

    #[test]
    fn remove_stratum_drops_it_and_an_emptied_block() {
        let mut root = json!({ "meta": { "name": "t" } });
        add_stratum(&mut root, "debian", "debian", None, &["apt".into()]);
        add_stratum(&mut root, "fedora", "fedora", None, &[]);
        assert!(remove_stratum(&mut root, "debian"));
        let arr = root["strata"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"], "fedora");
        // Not there: nothing changes.
        assert!(!remove_stratum(&mut root, "debian"));
        // The last one takes the block with it.
        assert!(remove_stratum(&mut root, "fedora"));
        assert!(root.get("strata").is_none());
        assert!(!remove_stratum(&mut root, "fedora"));
    }
}

