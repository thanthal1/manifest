//! What was changed on this system by hand since its manifest was last applied.
//!
//! The manifest is the one description of a system, so a package installed with
//! `apt`, a service switched on or a managed file edited in place is drift: it's
//! there, and the manifest doesn't know. [`fold`] writes it into the manifest,
//! which is what `manifest snapshot` records and what every apply saves first,
//! so nothing made by hand is lost without a way back.
//!
//! Telling "by hand" from "by the engine" takes a memory of what the system
//! looked like when the engine was done: a desktop brings hundreds of packages
//! the manifest never names. That's [`State`], kept beside the history. It
//! describes nothing anyone applies, and without it only the host's packages
//! can be told apart, the way `manifest export` does.
//!
//! Every distribution counts the same. What it can't see: the user's own files,
//! settings a desktop keeps itself, and Flatpak or Android apps.

use crate::diff::{self, Change, ChangeKind, Dropped};
use crate::exec::{self, Ctx};
use crate::install::Mode;
use crate::manifest::{FileSpec, Manifest};
use crate::answers::{relined, replaces_a_secret};
use crate::renew::{self, Own};
use crate::{brl, export, files, history, load, placement};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

/// In the history's own folder, which only root can open: it has the text of
/// managed files in it. Not one of the files the history tracks.
const STATE: &str = "/var/lib/manifest-os/history/applied.json";
/// A managed file bigger than this isn't a config file someone edited.
const LARGEST: usize = 1 << 20;
/// The parts of `system` that are also changed from a desktop's settings.
const SETTINGS: [(&str, &str); 7] = [
    ("hostname", "Computer name"),
    ("locale", "Language"),
    ("timezone", "Time zone"),
    ("keyboard", "Keyboard layout"),
    ("keymap", "Console keymap"),
    ("kernel", "Kernel"),
    ("nvidia", "NVIDIA driver"),
];

/// What systemd fills in on a first boot where nothing was chosen. Nobody chose
/// these either.
const FILLED_IN: [(&str, &str); 3] = [("locale", "C.UTF-8"), ("timezone", "UTC"), ("keymap", "us")];

/// The packages of one distribution on this system.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Packages {
    /// Everything installed.
    all: BTreeSet<String>,
    /// What someone asked for, not what came along with it.
    #[serde(skip)]
    pub(crate) asked: BTreeSet<String>,
}

/// What a system looks like, as far as changes made by hand go.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct State {
    /// By stratum; the host's are under [`placement::host`].
    #[serde(default)]
    packages: BTreeMap<String, Packages>,
    #[serde(default)]
    services: BTreeSet<String>,
    #[serde(default)]
    system: BTreeMap<String, String>,
    /// The managed files' text, by path.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// What earlier manifests set up, the current one doesn't name, and is
    /// still there. See [`crate::leftovers`].
    #[serde(default)]
    pub left: Vec<Dropped>,
    /// The newest manifest was never applied all the way. This is the entry of
    /// the history that was in force before it, if there was one.
    #[serde(default)]
    pub unfinished: Option<String>,
    /// The engine's own files, as it wrote them. See [`crate::renew`].
    #[serde(default)]
    pub own: Own,
}

impl State {
    /// Look at the system, or at what `manifest export` `seen` of it. `manifest`
    /// says which files are managed.
    fn now(manifest: &Manifest, seen: &Value) -> State {
        let words = |v: &Value| -> BTreeSet<String> {
            v.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect()
        };
        let all = crate::pkglock::capture().into_keys().collect();
        let mut packages =
            BTreeMap::from([(placement::host().to_string(), Packages { all, asked: words(&seen["packages"]) })]);
        if brl::running() {
            for (name, root) in brl::others() {
                if let Some(p) = in_stratum(&name, &root) {
                    packages.insert(name, p);
                }
            }
        }
        State {
            packages,
            services: words(&seen["services"]["system"]).into_iter().filter(|s| !ours(s)).collect(),
            system: SETTINGS
                .iter()
                .filter_map(|(key, _)| Some((key.to_string(), seen["system"][key].as_str()?.to_string())))
                .collect(),
            files: read(managed(manifest).into_iter().map(|(_, f)| f)),
            ..State::default()
        }
    }
}

/// Units the engine or Bedrock switches on and off itself.
pub(crate) fn ours(service: &str) -> bool {
    service.starts_with("manifest-") || service.starts_with("bedrock")
}

/// The files whose text is in the manifest, with their place in its list.
fn managed(manifest: &Manifest) -> Vec<(usize, FileSpec)> {
    let main = manifest.users.first().map(|u| u.name.as_str());
    files::in_home_of(main, &manifest.files)
        .into_iter()
        .enumerate()
        .filter(|(_, f)| f.source.is_none() && f.path.starts_with('/'))
        .collect()
}

/// The text of root's files, of those that are there.
pub(crate) fn read_paths<'p>(paths: impl Iterator<Item = &'p String>) -> BTreeMap<String, String> {
    read(paths.map(|p| files::root_spec(p, String::new())))
}

/// The managed files' text now, of those that are text. One in someone's home is
/// read as them: they could have made it a link to a file they can't open.
fn read(files: impl Iterator<Item = FileSpec>) -> BTreeMap<String, String> {
    let mut by_owner: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in files {
        let home = f.path.strip_prefix("/home/").and_then(|r| r.split('/').next());
        let owner = home.or_else(|| f.owner.as_deref().map(|o| o.split(':').next().unwrap_or(o))).unwrap_or("root");
        by_owner.entry(owner.to_string()).or_default().push(f.path);
    }
    let mut texts = BTreeMap::new();
    for (owner, mut paths) in by_owner {
        // Most can be read right here, and only root's own as root.
        if owner == "root" || (!exec::is_root() && exec::is_me(&owner)) {
            paths.retain(|p| match read_here(p) {
                Some(text) => {
                    texts.extend(text.map(|t| (p.clone(), t)));
                    false
                }
                None => true,
            });
        }
        if paths.is_empty() {
            continue;
        }
        let cat = |paths: &[String]| {
            Command::new("sudo").args(["-u", &owner, "--", "sh", "-c", CAT, "sh"]).args(paths).output().map(|o| o.stdout)
        };
        // All at once, as every sudo takes a while.
        let mut found = cat(&paths).ok().and_then(|out| split(&out, paths.len()));
        if found.is_none() {
            // One isn't text, and has a NUL of its own.
            found = paths.iter().map(|p| Some(split(&cat(std::slice::from_ref(p)).ok()?, 1).and_then(|mut t| t.remove(0)))).collect();
        }
        texts.extend(paths.into_iter().zip(found.into_iter().flatten()).filter_map(|(p, t)| Some((p, t?))));
    }
    texts
}

/// The text of the file at `path`, or `None` in it if there's none to read. `None`
/// if this user can't tell, but another may.
fn read_here(path: &str) -> Option<Option<String>> {
    let gone = |e: std::io::Error| (e.kind() == std::io::ErrorKind::NotFound).then_some(None);
    match std::fs::metadata(path) {
        Ok(file) if !file.is_file() => return Some(None),
        Ok(_) => {}
        Err(e) => return gone(e),
    }
    match std::fs::read(path) {
        Ok(text) => Some(as_text(text)),
        Err(e) => gone(e),
    }
}

/// What's in a file, if it's text that someone could have edited.
fn as_text(text: Vec<u8>) -> Option<String> {
    String::from_utf8(text).ok().filter(|t| t.len() <= LARGEST && !t.contains('\0'))
}

/// Prints each file behind a `+`, or `-` if there's none to read, and a NUL.
const CAT: &str = r#"for f; do if [ -f "$f" ] && [ -r "$f" ]; then printf +; cat -- "$f"; else printf -- -; fi; printf '\0'; done"#;

/// What [`CAT`] printed for `count` files; `None` if that's not how many it is.
fn split(out: &[u8], count: usize) -> Option<Vec<Option<String>>> {
    let parts: Vec<&[u8]> = out.strip_suffix(b"\0")?.split(|b| *b == 0).collect();
    (parts.len() == count).then(|| {
        parts
            .into_iter()
            .map(|p| p.strip_prefix(b"+").and_then(|t| as_text(t.to_vec())))
            .collect()
    })
}

// ---------------------------------------------------------------------------
// packages of the other distributions
// ---------------------------------------------------------------------------

/// A stratum's packages, or `None` where the engine can't tell what was asked
/// for from what came along.
fn in_stratum(name: &str, root: &Path) -> Option<Packages> {
    let text = |path: &str| std::fs::read_to_string(root.join(path)).ok();
    if let Some(status) = text("var/lib/dpkg/status") {
        return Some(dpkg(&status, &text("var/lib/apt/extended_states").unwrap_or_default()));
    }
    if let (Some(installed), Some(world)) =
        (text("lib/apk/db/installed").or_else(|| text("usr/lib/apk/db/installed")), text("etc/apk/world"))
    {
        return Some(apk(&installed, &world));
    }
    if root.join("usr/bin/dnf").exists() {
        let ask = |cmd: &str| -> Option<BTreeSet<String>> {
            let out = Command::new("sudo").args(["sh", "-c", &brl::inside(name, cmd)]).output().ok()?;
            let names: BTreeSet<String> = lines(&String::from_utf8_lossy(&out.stdout));
            (out.status.success() && !names.is_empty()).then_some(names)
        };
        return Some(Packages {
            all: ask("rpm -qa --qf '%{NAME}\\n'")?,
            asked: ask("dnf -q --cacheonly repoquery --installed --userinstalled --qf '%{name}\\n'")?,
        });
    }
    None
}

fn lines(text: &str) -> BTreeSet<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
}

/// Debian's lists: paragraphs of `Field: value`.
pub(crate) fn dpkg(status: &str, extended: &str) -> Packages {
    let field = |paragraph: &str, name: &str| {
        paragraph.lines().find_map(|l| Some(l.strip_prefix(name)?.strip_prefix(':')?.trim().to_string()))
    };
    let named = |text: &str, name: &str, value: &str| -> BTreeSet<String> {
        text.split("\n\n")
            .filter(|p| field(p, name).is_some_and(|v| v == value))
            .filter_map(|p| field(p, "Package"))
            .collect()
    };
    let all = named(status, "Status", "install ok installed");
    let along = named(extended, "Auto-Installed", "1");
    Packages { asked: all.difference(&along).cloned().collect(), all }
}

/// Alpine's: `P:name` for each package, and the "world" someone asked for,
/// where a name can have a version or a repository behind it.
fn apk(installed: &str, world: &str) -> Packages {
    Packages {
        all: installed.lines().filter_map(|l| l.strip_prefix("P:")).map(String::from).collect(),
        asked: world
            .split_whitespace()
            .filter(|w| !w.starts_with('!'))
            .map(|w| w.split(['=', '<', '>', '~', '@']).next().unwrap_or(w).to_string())
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// into the manifest
// ---------------------------------------------------------------------------

/// Write what changed between `then` and `now` into `root`, and say what it was.
fn merge(root: &mut Value, then: Option<&State>, now: &State) -> Vec<Change> {
    let Ok(manifest) = Manifest::from_str(&root.to_string()) else { return Vec::new() };
    let mut found = Vec::new();
    let mut note = |kind, category: &str, detail: String| {
        found.push(Change { kind, category: category.into(), detail });
    };
    let list = |root: &mut Value, block: Option<&str>, key: &str| -> Vec<Value> {
        let at = match block {
            Some(b) => &root[b][key],
            None => &root[key],
        };
        at.as_array().cloned().unwrap_or_default()
    };

    let strata = Value::Array(list(root, None, "strata"));
    let mut wanted = list(root, None, "packages");
    for (place, have) in &now.packages {
        let host = place == placement::host();
        let before = then.and_then(|t| t.packages.get(place));
        // Without a "before", a stratum's base system looks asked for.
        if !host && before.is_none() {
            continue;
        }
        let declared = declared(&manifest, place);
        let full = |name: &str| if host { name.to_string() } else { format!("{place}:{name}") };
        for name in &have.asked {
            if !declared.contains(name) && !before.is_some_and(|b| b.all.contains(name)) {
                wanted.push(json!(full(name)));
                note(ChangeKind::Added, "Apps", full(name));
            }
        }
        let Some(before) = before else { continue };
        for name in declared.iter().filter(|n| before.all.contains(*n) && !have.all.contains(*n)) {
            wanted.retain(|w| w.as_str().is_none_or(|w| !names(&strata, w, place, name)));
            for s in root.get_mut("strata").and_then(Value::as_array_mut).into_iter().flatten() {
                if s["name"].as_str() == Some(place.as_str()) {
                    if let Some(p) = s.get_mut("packages").and_then(Value::as_array_mut) {
                        p.retain(|p| p.as_str() != Some(name.as_str()));
                    }
                }
            }
            note(ChangeKind::Removed, "Apps", full(name));
        }
    }
    if wanted != list(root, None, "packages") {
        root["packages"] = Value::Array(wanted);
    }

    let Some(then) = then else { return found };

    let mut services = list(root, Some("services"), "system");
    let is = |v: &Value, name: &str| v.as_str().is_some_and(|v| v.trim_end_matches(".service") == name);
    for name in now.services.difference(&then.services) {
        if !services.iter().any(|v| is(v, name)) {
            services.push(json!(name));
            note(ChangeKind::Added, "Services", name.clone());
        }
    }
    for name in then.services.difference(&now.services) {
        if services.iter().any(|v| is(v, name)) {
            services.retain(|v| !is(v, name));
            note(ChangeKind::Removed, "Services", name.clone());
        }
    }
    if services != list(root, Some("services"), "system") {
        if !root["services"].is_object() {
            root["services"] = json!({});
        }
        root["services"]["system"] = Value::Array(services);
    }

    for (key, title) in SETTINGS {
        let Some(value) = now.system.get(key) else { continue };
        let was = then.system.get(key);
        if was.is_none() && FILLED_IN.contains(&(key, value)) {
            continue;
        }
        if was == Some(value) || root["system"][key].as_str() == Some(value) {
            continue;
        }
        if !root["system"].is_object() {
            root["system"] = json!({});
        }
        root["system"][key] = json!(value);
        note(ChangeKind::Changed, title, format!("{} → {value}", was.map_or("not set", String::as_str)));
    }

    for (i, f) in managed(&manifest) {
        let (Some(was), Some(is)) = (then.files.get(&f.path), now.files.get(&f.path)) else { continue };
        // Lines nobody edited stay what the manifest has, which for a secret isn't
        // what's in the file.
        let now = relined(root["files"][i]["content"].as_str().unwrap_or_default(), was, is);
        if was != is && root["files"][i]["content"].as_str() != Some(&now) {
            if !replaces_a_secret(root, root["files"][i]["content"].as_str().unwrap_or_default(), &now) {
                root["files"][i]["content"] = json!(now);
            }
            note(ChangeKind::Changed, diff::FILES, f.path);
        }
    }
    found
}

/// Files of the engine's own that were `changed` by hand: from then on it's the
/// manifest that says what's in them.
fn own_changed(root: &mut Value, manifest: &Manifest, changed: BTreeMap<String, String>) -> Vec<Change> {
    let named = |path: &str| manifest.files.iter().any(|f| f.path == path);
    let mut found = Vec::new();
    for (path, text) in changed.into_iter().filter(|(path, _)| !named(path)) {
        if !root["files"].is_array() {
            root["files"] = json!([]);
        }
        root["files"].as_array_mut().expect("just made").push(json!({ "path": path, "content": text }));
        found.push(Change { kind: ChangeKind::Changed, category: diff::FILES.into(), detail: path });
    }
    found
}

/// The packages the manifest puts in `place`.
fn declared(manifest: &Manifest, place: &str) -> BTreeSet<String> {
    if place == placement::host() {
        return placement::on_host(manifest).into_iter().collect();
    }
    let strata = placement::strata(manifest).unwrap_or_default();
    strata.into_iter().find(|s| s.name == place).map(|s| s.packages.into_iter().collect()).unwrap_or_default()
}

/// Whether `entry` of the manifest's packages is `name` in `place`, with the
/// `strata` it declares.
fn names(strata: &Value, entry: &str, place: &str, name: &str) -> bool {
    let bare = entry.split_once(':').map_or(entry, |(_, n)| n).trim();
    if bare != name {
        return false;
    }
    let Ok(only) = Manifest::from_str(&json!({"schema_version": "1.0.0", "packages": [entry], "strata": strata}).to_string())
    else {
        return false;
    };
    if place == placement::host() {
        return !placement::on_host(&only).is_empty();
    }
    placement::strata(&only).is_ok_and(|s| s.iter().any(|s| s.name == place && s.named.iter().any(|n| n == name)))
}

// ---------------------------------------------------------------------------
// this system
// ---------------------------------------------------------------------------

/// Write what was changed on this system by hand into `root`, its manifest, and
/// say what it was. `seen` is the system captured. Read-only.
pub fn fold(root: &mut Value, seen: &Value) -> Vec<Change> {
    let Ok(manifest) = Manifest::from_str(&root.to_string()) else { return Vec::new() };
    let then = remembered();
    // An apply that was cut off changed things nobody took note of.
    if then.as_ref().is_some_and(|t| t.unfinished.is_some() && t.packages.is_empty()) {
        return Vec::new();
    }
    let mut found = merge(root, then.as_ref(), &State::now(&manifest, seen));
    found.extend(own_changed(root, &manifest, renew::changed(&then.unwrap_or_default().own)));
    found
}

/// What was remembered last, if anything.
pub fn remembered() -> Option<State> {
    history::read_root(STATE).and_then(|t| serde_json::from_str(&t).ok())
}

/// Remember what the system looks like now that `applied` is all there is to it,
/// but for what's `left` of earlier manifests, and whether it's `unfinished`.
/// `own` is what the engine wrote before, and `mode` how it was applied just now.
pub fn remember(
    applied: &str,
    seen: Option<&Value>,
    mut left: Vec<Dropped>,
    unfinished: Option<String>,
    own: Own,
    mode: Option<Mode>,
    ctx: &Ctx,
) -> anyhow::Result<()> {
    let own = renew::settle(applied, &own, mode, ctx).unwrap_or_else(|e| {
        println!("  · note: a later update can't renew the engine's own files ({e:#})");
        own
    });
    // Changed by hand once, and the engine's again.
    left.retain(|d| d.category != diff::FILES || own.get(&d.detail).is_none_or(Option::is_none));
    let seen = seen.map_or_else(|| Cow::Owned(export::capture_value()), Cow::Borrowed);
    let state = State { left, unfinished, own, ..State::now(&Manifest::from_str(&load::filled(applied)?)?, &seen) };
    write(&state, ctx)
}

/// Write down what's remembered.
pub(crate) fn write(state: &State, ctx: &Ctx) -> anyhow::Result<()> {
    ctx.write_root(STATE, &(serde_json::to_string(state)? + "\n"))
}

/// Remember, for if it's cut off, that an apply began.
pub fn remember_begun(left: &[Dropped], before: &str, ctx: &Ctx) -> anyhow::Result<()> {
    let state = State { left: left.to_vec(), unfinished: Some(before.to_string()), ..State::default() };
    write(&state, ctx)
}

/// Remember the distributions that joined since, and nothing else: anything
/// changed by hand in the meantime has to stay visible.
pub fn remember_new_strata(applied: &str, ctx: &Ctx) -> anyhow::Result<()> {
    let Some(mut state) = remembered() else {
        return Ok(());
    };
    let before = state.packages.len();
    for (name, p) in State::now(&Manifest::from_str(&load::filled(applied)?)?, &export::capture_value()).packages {
        state.packages.entry(name).or_insert(p);
    }
    if state.packages.len() == before {
        return Ok(());
    }
    write(&state, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packages(all: &[&str], asked: &[&str]) -> Packages {
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Packages { all: set(all), asked: set(asked) }
    }

    fn state(hosts: Packages, debians: Packages) -> State {
        State { packages: [("arch".to_string(), hosts), ("debian".to_string(), debians)].into(), ..State::default() }
    }

    fn told(changes: &[Change]) -> Vec<String> {
        changes.iter().map(|c| format!("{:?} {} {}", c.kind, c.category, c.detail)).collect()
    }

    #[test]
    fn packages_added_and_removed_by_hand_in_any_distro() {
        let mut m = json!({"schema_version": "1.0.0", "packages": ["htop", "arch:vim", "debian:cowsay", "debian:sl", "never"]});
        let then = state(
            packages(&["htop", "vim", "mesa", "glibc"], &["htop", "vim", "mesa"]),
            packages(&["cowsay", "sl", "dpkg"], &["cowsay", "sl", "dpkg"]),
        );
        let now = state(
            packages(&["htop", "mesa", "glibc", "firefox", "nss"], &["htop", "mesa", "firefox"]),
            packages(&["sl", "dpkg", "gimp"], &["sl", "dpkg", "gimp"]),
        );
        let found = merge(&mut m, Some(&then), &now);
        assert_eq!(told(&found), ["Added Apps firefox", "Removed Apps vim", "Added Apps debian:gimp", "Removed Apps debian:cowsay"]);
        // `never` was never installed, a group say: that's not someone removing it.
        assert_eq!(m["packages"], json!(["htop", "debian:sl", "never", "firefox", "debian:gimp"]));
        assert!(merge(&mut m, Some(&then), &now).is_empty(), "it's in the manifest now");
    }

    #[test]
    fn a_stratum_nobody_looked_at_yet_says_nothing() {
        let mut m = json!({"schema_version": "1.0.0"});
        let now = state(packages(&["htop"], &["htop"]), packages(&["dpkg"], &["dpkg"]));
        assert_eq!(told(&merge(&mut m, None, &now)), ["Added Apps htop"]);
        assert_eq!(m, json!({"schema_version": "1.0.0", "packages": ["htop"]}));
    }

    #[test]
    fn services_settings_and_edited_files() {
        let mut m = json!({
            "schema_version": "1.0.0",
            "users": [{"name": "ada"}],
            "services": {"system": ["sshd.service", "cups"]},
            "system": {"timezone": "Europe/Dublin", "hostname": "box"},
            "files": [{"path": "/etc/fetched", "source": "https://x"}, {"path": "~/.config/bar", "content": "a", "mode": "600"}],
        });
        let of = |services: &[&str], zone: &str, bar: &str| State {
            services: services.iter().map(|s| s.to_string()).collect(),
            system: [("timezone".into(), zone.into()), ("hostname".into(), "BOX".into())].into(),
            files: [("/home/ada/.config/bar".to_string(), bar.to_string())].into(),
            ..State::default()
        };
        let (then, now) = (of(&["sshd", "cups", "x"], "Europe/Dublin", "a"), of(&["cups", "docker", "x"], "Asia/Tokyo", "b"));
        assert_eq!(
            told(&merge(&mut m, Some(&then), &now)),
            [
                "Added Services docker",
                "Removed Services sshd",
                "Changed Time zone Europe/Dublin → Asia/Tokyo",
                "Changed Files /home/ada/.config/bar"
            ]
        );
        assert_eq!(m["services"]["system"], json!(["cups", "docker"]));
        assert_eq!(m["system"], json!({"timezone": "Asia/Tokyo", "hostname": "box"}));
        assert_eq!(m["files"][1], json!({"path": "~/.config/bar", "content": "b", "mode": "600"}));
        assert!(merge(&mut m, Some(&now), &now).is_empty());
    }

    #[test]
    fn what_a_first_boot_fills_in_is_nobodys_change() {
        let of = |locale: &str| State { system: [("locale".into(), locale.into())].into(), ..State::default() };
        let mut m = json!({"schema_version": "1.0.0"});
        assert!(merge(&mut m, Some(&State::default()), &of("C.UTF-8")).is_empty());
        assert_eq!(told(&merge(&mut m, Some(&State::default()), &of("de_DE.UTF-8"))), ["Changed Language not set → de_DE.UTF-8"]);
        assert_eq!(told(&merge(&mut m, Some(&of("de_DE.UTF-8")), &of("C.UTF-8"))), ["Changed Language de_DE.UTF-8 → C.UTF-8"]);
    }

    #[test]
    fn debians_and_alpines_own_lists() {
        let status = "Package: a\nStatus: install ok installed\nVersion: 1\n\nPackage: lib\nStatus: install ok installed\n\nPackage: gone\nStatus: deinstall ok config-files\n";
        let extended = "Package: lib\nArchitecture: amd64\nAuto-Installed: 1\n\nPackage: a\nAuto-Installed: 0\n";
        assert_eq!(dpkg(status, extended), packages(&["a", "lib"], &["a"]));
        assert_eq!(
            apk("C:Q1\nP:figlet\nV:2\n\nP:musl\n", "figlet=2.2-r1\nmusl>1 edge@testing\n!busybox\n"),
            packages(&["figlet", "musl"], &["figlet", "musl", "edge"])
        );
    }

    #[test]
    fn a_file_is_read_here_as_a_shell_reads_it() {
        let dir = std::env::temp_dir().join(format!("manifest-here-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("folder")).unwrap();
        for (name, text) in [("text", &b"a\nb"[..]), ("empty", b""), ("binary", b"a\0b"), ("latin", b"\xe9")] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        std::os::unix::fs::symlink("text", dir.join("link")).unwrap();
        for name in ["text", "empty", "binary", "latin", "link", "folder", "none", "text/x"] {
            let path = dir.join(name).to_string_lossy().into_owned();
            let out = Command::new("sh").args(["-c", CAT, "sh", &path]).output().unwrap().stdout;
            let said = split(&out, 1).and_then(|mut t| t.remove(0));
            if let Some(here) = read_here(&path) {
                assert_eq!(here, said, "{name}");
            } else {
                assert_eq!(name, "text/x");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn managed_files_are_told_apart() {
        let out = |paths: &[&str]| Command::new("sh").args(["-c", CAT, "sh"]).args(paths).output().unwrap().stdout;
        let dir = std::env::temp_dir().join(format!("manifest-drift-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = |name: &str, text: &[u8]| {
            std::fs::write(dir.join(name), text).unwrap();
            dir.join(name).to_string_lossy().into_owned()
        };
        let (a, empty, binary) = (path("a b", b"x = 1\n\n"), path("-empty", b""), path("c", b"\0\xff"));
        let text = |t: &str| Some(t.to_string());
        assert_eq!(split(&out(&[&a, "/nonexistent", &empty, "/etc"]), 4).unwrap(), [text("x = 1\n\n"), None, text(""), None]);
        assert!(split(&out(&[&a, &binary]), 2).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_engines_file_changed_by_hand_becomes_the_manifests() {
        let mut root = json!({"schema_version": "1.0.0", "files": [{"path": "/etc/named", "content": "a"}]});
        let manifest = Manifest::from_str(&root.to_string()).unwrap();
        let changed = [("/etc/named", "b"), ("/usr/local/bin/manifest-scale", "mine")];
        let changed = changed.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect();
        let found = own_changed(&mut root, &manifest, changed);
        assert_eq!(found.iter().map(|c| c.detail.as_str()).collect::<Vec<_>>(), ["/usr/local/bin/manifest-scale"]);
        assert_eq!(root["files"][1], json!({"path": "/usr/local/bin/manifest-scale", "content": "mine"}));
        assert_eq!(root["files"][0]["content"], "a");
    }
}
