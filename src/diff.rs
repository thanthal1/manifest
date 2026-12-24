//! Diffing two manifests — the engine behind `manifest diff` and the desktop
//! app's change previews.
//!
//! [`compute`] returns a structured list of [`Change`]s between a `new`
//! manifest and the `current` one; the CLI [`run`] prints them, and the GUI
//! renders them as coloured rows. Because a manifest is the system's declared
//! state, this is exactly "what `sync` would change": packages added, whether
//! the desktop / login manager / theme changes, and so on.

use crate::manifest::{Manifest, Theme, Wallpaper};
use crate::printing::Printing;

/// Whether a change adds something, removes it, or alters a value.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

impl ChangeKind {
    pub fn sign(self) -> char {
        match self {
            ChangeKind::Added => '+',
            ChangeKind::Removed => '-',
            ChangeKind::Changed => '~',
        }
    }
}

/// One difference between two manifests, in plain language.
#[derive(Clone, Debug, serde::Serialize)]
pub struct Change {
    pub kind: ChangeKind,
    /// e.g. "Desktop", "Apps", "Theme".
    pub category: String,
    /// e.g. "niri → GNOME", "firefox", "Dark mode: off → on".
    pub detail: String,
}

/// The structured difference of `new` against `current` (or `None` for a fresh
/// system, where everything reads as added). An empty result means the system
/// already matches `new`.
pub fn compute(new: &Manifest, current: Option<&Manifest>) -> Vec<Change> {
    let empty = Manifest::from_str(r#"{"schema_version":"1.0.0"}"#).expect("valid empty manifest");
    let old = current.unwrap_or(&empty);
    let mut out = Vec::new();

    list_changes(&mut out, "Apps", &old.packages, &new.packages);
    let repos = |m: &Manifest| m.repos.custom.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
    list_changes(&mut out, "Repositories", &repos(old), &repos(new));
    value_change(&mut out, "Desktop", old.desktop.as_deref(), new.desktop.as_deref());
    value_change(&mut out, "System name", old.branding.as_ref().map(|b| b.name.as_str()), new.branding.as_ref().map(|b| b.name.as_str()));
    value_change(&mut out, "Login screen", old.display_manager.as_deref(), new.display_manager.as_deref());
    value_change(&mut out, "Kernel", old.system.kernel.as_deref(), new.system.kernel.as_deref());
    value_change(&mut out, "Computer name", old.system.hostname.as_deref(), new.system.hostname.as_deref());
    value_change(&mut out, "Language", old.system.locale.as_deref(), new.system.locale.as_deref());
    value_change(&mut out, "Time zone", old.system.timezone.as_deref(), new.system.timezone.as_deref());
    value_change(&mut out, "Keyboard layout", old.system.keyboard.as_deref(), new.system.keyboard.as_deref());
    value_change(&mut out, "Console keymap", old.system.keymap.as_deref(), new.system.keymap.as_deref());

    let zram = |m: &Manifest| m.system.zram.map(|on| if on { "on" } else { "off" });
    value_change(&mut out, "Compressed swap", zram(old), zram(new));

    value_change(&mut out, "NVIDIA driver", old.system.nvidia.as_deref(), new.system.nvidia.as_deref());

    let printing = |m: &Manifest| match m.system.printing {
        Some(Printing::Set(true)) => Some("on"),
        Some(Printing::Set(false)) => Some("off"),
        Some(Printing::Auto(_)) => Some("auto"),
        None => None,
    };
    value_change(&mut out, "Printing", printing(old), printing(new));

    value_change(&mut out, "Hardware clock", old.system.hardware_clock.as_deref(), new.system.hardware_clock.as_deref());
    let listed = |m: &Manifest| m.boot.as_ref().and_then(|b| b.other_systems).map(|on| if on { "listed" } else { "not listed" });
    value_change(&mut out, "Other systems in the boot menu", listed(old), listed(new));

    if old.bedrock != new.bedrock {
        out.push(changed("Bedrock Linux", "settings changed"));
    }

    let (wall_old, wall_new) = wall_pair(old, new);
    value_change(&mut out, "Wallpaper", wall_old.as_deref(), wall_new.as_deref());

    theme_changes(&mut out, old.theme.as_ref(), new.theme.as_ref());
    flatpak_changes(&mut out, old, new);
    defaults_changes(&mut out, old, new);
    strata_changes(&mut out, old, new);
    android_changes(&mut out, old, new);

    if old.keybindings.len() != new.keybindings.len() {
        out.push(changed(
            "Shortcuts",
            &format!("{} → {} custom shortcut(s)", old.keybindings.len(), new.keybindings.len()),
        ));
    }

    // By name only: what's in a file is nobody's business but root's.
    let files = |m: &Manifest| m.files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
    list_changes(&mut out, "Files", &files(old), &files(new));
    for f in &new.files {
        let was = old.files.iter().find(|o| o.path == f.path);
        if was.is_some_and(|o| (&o.content, &o.source, &o.mode, &o.owner) != (&f.content, &f.source, &f.mode, &f.owner)) {
            out.push(changed("Files", &f.path));
        }
    }
    for (what, same) in [
        ("Config snippets", format!("{:?}", old.snippets) == format!("{:?}", new.snippets)),
        ("Dotfiles", format!("{:?}", old.dotfiles) == format!("{:?}", new.dotfiles)),
        ("Touchpad gestures", format!("{:?}", old.gestures) == format!("{:?}", new.gestures)),
    ] {
        if !same {
            out.push(changed(what, "settings changed"));
        }
    }

    list_changes(&mut out, "Services", &old.services.system, &new.services.system);
    let old_users: Vec<String> = old.users.iter().map(|u| u.name.clone()).collect();
    let new_users: Vec<String> = new.users.iter().map(|u| u.name.clone()).collect();
    list_changes(&mut out, "Users", &old_users, &new_users);

    out
}

/// Whether going back from `current` to `old` needs the full pipeline. An apply
/// never uninstalls or switches off, so an app or a service only `current` has
/// is no work.
pub fn requires_full_return(old: &Manifest, mut current: Manifest) -> bool {
    let keep = |now: &mut Vec<String>, old: &[String]| now.retain(|x| old.contains(x));
    keep(&mut current.packages, &old.packages);
    keep(&mut current.services.system, &old.services.system);
    keep(&mut current.services.user, &old.services.user);
    requires_full_apply(old, Some(&current))
}

/// Whether applying `new` over `current` needs the **full** pipeline (package
/// installs, desktop/user/bootloader/service work) rather than just regenerating
/// config. A settings/variables-only edit touches none of these, so it can take
/// the fast [`crate::install::reconfigure`] path; anything here forces a sync.
pub fn requires_full_apply(new: &Manifest, current: Option<&Manifest>) -> bool {
    let empty = Manifest::from_str(r#"{"schema_version":"1.0.0"}"#).expect("valid empty manifest");
    let old = current.unwrap_or(&empty);

    let set = |v: &[String]| v.iter().cloned().collect::<std::collections::BTreeSet<_>>();
    let flatpak_apps =
        |m: &Manifest| m.flatpak.as_ref().map(|f| set(&f.apps)).unwrap_or_default();
    let users = |m: &Manifest| m.users.iter().map(|u| u.name.clone()).collect::<std::collections::BTreeSet<_>>();

    let other_systems = |m: &Manifest| m.boot.as_ref().and_then(|b| b.other_systems);

    set(&old.packages) != set(&new.packages)
        || old.repos.custom != new.repos.custom
        || old.desktop != new.desktop
        || old.display_manager != new.display_manager
        || old.system.kernel != new.system.kernel
        || old.system.zram != new.system.zram
        || old.system.nvidia != new.system.nvidia
        || old.system.printing != new.system.printing
        || old.boot.is_some() != new.boot.is_some()
        || other_systems(old) != other_systems(new)
        || set(&old.services.system) != set(&new.services.system)
        || set(&old.services.user) != set(&new.services.user)
        || flatpak_apps(old) != flatpak_apps(new)
        || users(old) != users(new)
        || strata_sig(old) != strata_sig(new)
        || android_sig(old) != android_sig(new)
}

/// A comparable signature of the Android block's install-affecting state — the
/// image type/channel pins and the declared apps. A change here means Waydroid
/// setup or an app install must re-run, so it forces a full apply.
fn android_sig(m: &Manifest) -> String {
    let Some(a) = &m.android else {
        return String::new();
    };
    let mut apps = a.apps.clone();
    apps.sort();
    format!(
        "{}|{}|{}|{}|{}",
        a.system.as_deref().unwrap_or(""),
        a.system_channel.as_deref().unwrap_or(""),
        a.vendor_channel.as_deref().unwrap_or(""),
        a.mode.as_deref().unwrap_or(""),
        apps.join(","),
    )
}

/// Human-readable Android changes for the preview.
fn android_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    let old_apps: Vec<String> = old.android.as_ref().map(|a| a.apps.clone()).unwrap_or_default();
    let new_apps: Vec<String> = new.android.as_ref().map(|a| a.apps.clone()).unwrap_or_default();
    // Turning Android on/off is the headline; app adds/removes list individually.
    match (old.android.is_some(), new.android.is_some()) {
        (false, true) => out.push(Change {
            kind: ChangeKind::Added,
            category: "Android".into(),
            detail: "Android app support (Waydroid)".into(),
        }),
        (true, false) => out.push(Change {
            kind: ChangeKind::Removed,
            category: "Android".into(),
            detail: "Android app support (Waydroid)".into(),
        }),
        _ => {}
    }
    list_changes(out, "Android apps", &old_apps, &new_apps);
    let old_img = old.android.as_ref().and_then(|a| a.system.clone());
    let new_img = new.android.as_ref().and_then(|a| a.system.clone());
    value_change(out, "Android image", old_img.as_deref(), new_img.as_deref());
}

/// A comparable signature of every stratum's install-affecting state — its name,
/// distro, suite, snapshot pin, in-stratum packages and exposed binaries. Any
/// change here means a bootstrap/install/shim step must re-run, so it forces a
/// full apply. Order-independent (sorted) so a reordered list isn't a change.
fn strata_sig(m: &Manifest) -> std::collections::BTreeSet<String> {
    m.strata
        .iter()
        .map(|s| {
            let mut pkgs = s.packages.clone();
            pkgs.sort();
            let mut exp = s.expose.clone();
            exp.sort();
            format!(
                "{}|{}|{}|{}|{}|{}",
                s.name,
                s.distro,
                s.suite.as_deref().unwrap_or(""),
                s.snapshot.as_deref().unwrap_or(""),
                pkgs.join(","),
                exp.join(","),
            )
        })
        .collect()
}

/// Print the diff (CLI `manifest diff`).
pub fn run(new: &Manifest, current: Option<&Manifest>) {
    match current {
        Some(_) => println!("Changes this manifest would apply (vs. the last-applied one):\n"),
        None => println!("No manifest on record yet — showing everything as new:\n"),
    }
    let changes = compute(new, current);
    if changes.is_empty() {
        println!("  (no differences — the system already matches this manifest)");
        return;
    }
    for c in &changes {
        let sign = match c.kind {
            ChangeKind::Added => "+",
            ChangeKind::Removed => "-",
            ChangeKind::Changed => "~",
        };
        println!("  {sign} {}: {}", c.category, c.detail);
    }
    println!("\nRun `manifest sync <file>` to apply. Apps are never uninstalled;");
    println!("removed (-) entries just stop being declared.");
}

// ---------------------------------------------------------------------------

fn changed(category: &str, detail: &str) -> Change {
    Change { kind: ChangeKind::Changed, category: category.into(), detail: detail.into() }
}

/// A single-value field: emit a `Changed` when old and new differ (`(none)`
/// stands in for an unset value).
fn value_change(out: &mut Vec<Change>, category: &str, old: Option<&str>, new: Option<&str>) {
    let o = old.unwrap_or("(none)");
    let n = new.unwrap_or("(none)");
    if o != n {
        out.push(changed(category, &format!("{o} → {n}")));
    }
}

/// Added/removed entries between two lists.
fn list_changes(out: &mut Vec<Change>, category: &str, old: &[String], new: &[String]) {
    for a in new.iter().filter(|p| !old.contains(p)) {
        out.push(Change { kind: ChangeKind::Added, category: category.into(), detail: a.clone() });
    }
    for r in old.iter().filter(|p| !new.contains(p)) {
        out.push(Change { kind: ChangeKind::Removed, category: category.into(), detail: r.clone() });
    }
}

fn theme_changes(out: &mut Vec<Change>, old: Option<&Theme>, new: Option<&Theme>) {
    let none = Theme {
        global: None,
        sources: Vec::new(),
        gtk: None,
        icons: None,
        cursor: None,
        cursor_size: None,
        font: None,
        monospace_font: None,
        dark: None,
    };
    let o = old.unwrap_or(&none);
    let n = new.unwrap_or(&none);
    value_change(out, "Global theme", o.global.as_deref(), n.global.as_deref());
    value_change(out, "App theme", o.gtk.as_deref(), n.gtk.as_deref());
    value_change(out, "Icons", o.icons.as_deref(), n.icons.as_deref());
    value_change(out, "Cursor", o.cursor.as_deref(), n.cursor.as_deref());
    let os = o.cursor_size.map(|s| s.to_string());
    let ns = n.cursor_size.map(|s| s.to_string());
    value_change(out, "Cursor size", os.as_deref(), ns.as_deref());
    value_change(out, "Font", o.font.as_deref(), n.font.as_deref());
    value_change(out, "Monospace font", o.monospace_font.as_deref(), n.monospace_font.as_deref());
    let od = o.dark.map(yesno);
    let nd = n.dark.map(yesno);
    value_change(out, "Dark mode", od, nd);
}

fn flatpak_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    let old_apps = old.flatpak.as_ref().map(|f| f.apps.clone()).unwrap_or_default();
    let new_apps = new.flatpak.as_ref().map(|f| f.apps.clone()).unwrap_or_default();
    list_changes(out, "Flatpak apps", &old_apps, &new_apps);

    let old_remotes: Vec<String> = old
        .flatpak
        .as_ref()
        .map(|f| f.remotes.iter().map(|r| r.name.clone()).collect())
        .unwrap_or_default();
    let new_remotes: Vec<String> = new
        .flatpak
        .as_ref()
        .map(|f| f.remotes.iter().map(|r| r.name.clone()).collect())
        .unwrap_or_default();
    list_changes(out, "Flatpak remotes", &old_remotes, &new_remotes);
}

/// Strata added/removed (by name), plus an exposed-binary count change for a
/// stratum present in both. Package/suite/snapshot edits don't get their own row
/// here (they'd be noisy), but they *do* force a full apply via [`strata_sig`].
fn strata_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    let old_names: Vec<String> = old.strata.iter().map(|s| s.name.clone()).collect();
    let new_names: Vec<String> = new.strata.iter().map(|s| s.name.clone()).collect();
    list_changes(out, "Strata", &old_names, &new_names);

    for ns in &new.strata {
        if let Some(os) = old.strata.iter().find(|s| s.name == ns.name) {
            if os.expose.len() != ns.expose.len() {
                out.push(changed(
                    "Strata",
                    &format!(
                        "{}: {} → {} exposed binary(ies)",
                        ns.name,
                        os.expose.len(),
                        ns.expose.len()
                    ),
                ));
            }
        }
    }
}

fn defaults_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    value_change(
        out,
        "Default browser",
        old.defaults.as_ref().and_then(|d| d.browser.as_deref()),
        new.defaults.as_ref().and_then(|d| d.browser.as_deref()),
    );
    let old_mime = old.defaults.as_ref().map(|d| d.mime.len()).unwrap_or(0);
    let new_mime = new.defaults.as_ref().map(|d| d.mime.len()).unwrap_or(0);
    if old_mime != new_mime {
        out.push(changed(
            "Default apps",
            &format!("{old_mime} -> {new_mime} MIME association(s)"),
        ));
    }
}

fn wall_pair(old: &Manifest, new: &Manifest) -> (Option<String>, Option<String>) {
    (old.wallpaper.as_ref().map(wallpaper_src), new.wallpaper.as_ref().map(wallpaper_src))
}

fn wallpaper_src(w: &Wallpaper) -> String {
    w.source().to_string()
}

fn yesno(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Manifest {
        Manifest::from_str(json).unwrap()
    }

    #[test]
    fn files_show_by_name_and_going_back_only_works_for_what_is_missing() {
        let m = |rest: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{rest}}}"#)).unwrap();
        let old = m(r#""packages":["vim"],"files":[{"path":"/etc/a","content":"secret"},{"path":"/etc/b"}]"#);
        let now = r#""packages":["vim","htop"],"services":{"system":["cups"]},"files":[{"path":"/etc/a","content":"x"},{"path":"/etc/c"}]"#;
        let told: Vec<_> = compute(&old, Some(&m(now)))
            .into_iter()
            .filter(|c| c.category == "Files")
            .map(|c| format!("{}{}", c.kind.sign(), c.detail))
            .collect();
        assert_eq!(told, ["+/etc/b", "-/etc/c", "~/etc/a"]);
        assert!(!requires_full_return(&old, m(now)));
        assert!(requires_full_return(&m(r#""packages":["emacs"]"#), m(now)));
        assert!(requires_full_return(&m(r#""desktop":"sway""#), m(now)));
    }

    #[test]
    fn packages_added_and_removed() {
        let old = parse(r#"{"schema_version":"1.0.0","packages":["vim","git"]}"#);
        let new = parse(r#"{"schema_version":"1.0.0","packages":["git","firefox"]}"#);
        let changes = compute(&new, Some(&old));
        assert!(changes.iter().any(|c| c.kind == ChangeKind::Added && c.detail == "firefox"));
        assert!(changes.iter().any(|c| c.kind == ChangeKind::Removed && c.detail == "vim"));
        assert!(!changes.iter().any(|c| c.detail == "git")); // unchanged
    }

    #[test]
    fn desktop_and_theme_changes() {
        let old = parse(r#"{"schema_version":"1.0.0","desktop":"niri","theme":{"dark":false}}"#);
        let new = parse(r#"{"schema_version":"1.0.0","desktop":"gnome","theme":{"dark":true}}"#);
        let changes = compute(&new, Some(&old));
        assert!(changes.iter().any(|c| c.category == "Desktop" && c.detail == "niri → gnome"));
        assert!(changes.iter().any(|c| c.category == "Dark mode" && c.detail == "off → on"));
    }

    #[test]
    fn identical_manifests_yield_no_changes() {
        let m = parse(r#"{"schema_version":"1.0.0","desktop":"niri","packages":["git"]}"#);
        assert!(compute(&m, Some(&m)).is_empty());
    }

    #[test]
    fn no_current_shows_everything_as_added() {
        let new = parse(r#"{"schema_version":"1.0.0","desktop":"gnome","packages":["firefox"]}"#);
        let changes = compute(&new, None);
        assert!(changes.iter().any(|c| c.category == "Desktop" && c.detail == "(none) → gnome"));
        assert!(changes.iter().any(|c| c.kind == ChangeKind::Added && c.detail == "firefox"));
    }

    #[test]
    fn run_smoke_both_paths() {
        let new = parse(r#"{"schema_version":"1.0.0","desktop":"gnome","packages":["firefox"]}"#);
        run(&new, None);
        let old = parse(r#"{"schema_version":"1.0.0","desktop":"niri"}"#);
        run(&new, Some(&old));
    }

    #[test]
    fn config_only_edit_does_not_require_full_apply() {
        // A variables/theme/wallpaper edit (what the Settings app produces) must
        // take the fast reconfigure path.
        let old = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri","theme":{"dark":false}}"#);
        let new = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri","theme":{"dark":true},"variables":{"scale":"1.5"}}"#);
        assert!(!requires_full_apply(&new, Some(&old)));
    }

    #[test]
    fn package_or_desktop_edit_requires_full_apply() {
        let old = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri"}"#);
        // added a package
        let more_pkgs = parse(r#"{"schema_version":"1.0.0","packages":["git","firefox"],"desktop":"niri"}"#);
        assert!(requires_full_apply(&more_pkgs, Some(&old)));
        // changed the desktop
        let other_de = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"gnome"}"#);
        assert!(requires_full_apply(&other_de, Some(&old)));
        // added a service
        let svc = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri","services":{"system":["sshd"]}}"#);
        assert!(requires_full_apply(&svc, Some(&old)));
    }

    #[test]
    fn flatpak_and_defaults_changes() {
        let old = parse(r#"{"schema_version":"1.0.0"}"#);
        let new = parse(
            r#"{
                "schema_version":"1.0.0",
                "flatpak":{
                    "remotes":[{"name":"flathub","url":"https://flathub.org/repo/flathub.flatpakrepo"}],
                    "apps":["com.visualstudio.code"]
                },
                "defaults":{
                    "browser":"firefox.desktop",
                    "mime":{"application/pdf":"org.gnome.Evince.desktop"}
                }
            }"#,
        );
        let changes = compute(&new, Some(&old));
        assert!(changes.iter().any(|c| c.category == "Flatpak apps" && c.detail == "com.visualstudio.code"));
        assert!(changes.iter().any(|c| c.category == "Flatpak remotes" && c.detail == "flathub"));
        assert!(changes.iter().any(|c| c.category == "Default browser" && c.detail.contains("firefox.desktop")));
        assert!(changes.iter().any(|c| c.category == "Default apps" && c.detail == "0 -> 1 MIME association(s)"));
    }
}
