//! Diffing two manifests — the engine behind `manifest diff` and the desktop
//! app's change previews.
//!
//! [`compute`] returns a structured list of [`Change`]s between a `new`
//! manifest and the `current` one; the CLI [`run`] prints them, and the GUI
//! renders them as coloured rows. Because a manifest is the system's declared
//! state, this is exactly "what `sync` would change": packages added, whether
//! the desktop / login manager / theme changes, and so on.

use crate::base::Base;
use crate::files;
use crate::gestures::required_packages;
use crate::manifest::{FileSpec, Manifest, Stratum, Theme, UserSpec, Wallpaper};
use crate::placement;
use crate::printing::Printing;
use serde::{Deserialize, Serialize};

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

pub const APPS: &str = "Apps";
pub const FILES: &str = "Files";
/// Categories that [`crate::leftovers`] knows how to take away.
pub const SERVICES: &str = "Services";
pub const USER_SERVICES: &str = "User services";
pub const ADMINISTRATORS: &str = "Administrators";
pub const GROUPS: &str = "Groups";
pub const SWAP: &str = "Compressed swap";
pub const RESTORE_POINTS: &str = "Restore points";
pub const PRINTING: &str = "Printing";
pub const BOOT_WAIT: &str = "Boot menu wait";
pub const KERNEL_OPTIONS: &str = "Kernel options";
pub const OTHER_SYSTEMS: &str = "Other systems in the boot menu";
pub const SECURE_BOOT: &str = "Secure Boot";
pub const ROLLING: &str = "Always the newest";
pub const SNAPSHOT: &str = "Packages as of";
pub(crate) const DISK: &str = "Disk";
pub const FOLLOWS: &str = "Follows";
pub const WIFI: &str = "Wi-Fi";
/// Stands in for a value that isn't set.
const NONE: &str = "(none)";

/// The structured difference of `new` against `current` (or `None` for a fresh
/// system, where everything reads as added). An empty result means the system
/// already matches `new`.
pub fn compute(new: &Manifest, current: Option<&Manifest>) -> Vec<Change> {
    let empty = Manifest::from_str(r#"{"schema_version":"1.0.0"}"#).expect("valid empty manifest");
    let old = current.unwrap_or(&empty);
    let mut out = Vec::new();

    let built_on = |m: &Manifest| match &m.base.suite {
        Some(suite) => format!("{} {suite}", m.base.distro.name()),
        None => m.base.distro.name().to_string(),
    };
    if current.is_some() || new.base.distro != Base::default() {
        let was = current.map(built_on);
        value_change(&mut out, "Built on", was.as_deref(), Some(&built_on(new)));
    }
    list_changes(&mut out, APPS, &old.packages, &new.packages);
    let repos = |m: &Manifest| {
        let arch = [("multilib", m.repos.multilib), ("cachyos", m.repos.cachyos)];
        let arch = arch.into_iter().filter(|(_, on)| *on).map(|(name, _)| name.to_string());
        arch.chain(m.repos.custom.iter().map(|r| r.name.clone())).collect::<Vec<_>>()
    };
    list_changes(&mut out, "Repositories", &repos(old), &repos(new));
    list_changes(&mut out, ROLLING, &old.repos.rolling, &new.repos.rolling);
    value_change(&mut out, SNAPSHOT, old.repos.snapshot.as_deref(), new.repos.snapshot.as_deref());
    value_change(&mut out, "Desktop", old.desktop.as_deref(), new.desktop.as_deref());
    value_change(&mut out, "System name", old.branding.as_ref().map(|b| b.name.as_str()), new.branding.as_ref().map(|b| b.name.as_str()));
    value_change(&mut out, "Login screen", old.display_manager.as_deref(), new.display_manager.as_deref());
    value_change(&mut out, "Kernel", old.system.kernel.as_deref(), new.system.kernel.as_deref());
    value_change(&mut out, "Computer name", old.system.hostname.as_deref(), new.system.hostname.as_deref());
    value_change(&mut out, "Language", old.system.locale.as_deref(), new.system.locale.as_deref());
    value_change(&mut out, "Time zone", old.system.timezone.as_deref(), new.system.timezone.as_deref());
    value_change(&mut out, "Keyboard layout", old.system.keyboard.as_deref(), new.system.keyboard.as_deref());
    value_change(&mut out, "Console keymap", old.system.keymap.as_deref(), new.system.keymap.as_deref());

    let networks = |m: &Manifest| m.network.wifi.iter().map(|w| w.ssid.clone()).collect::<Vec<_>>();
    list_changes(&mut out, WIFI, &networks(old), &networks(new));

    // Saying nothing of the disk takes nothing away.
    if let (Some(old), Some(new)) = (&old.disk, &new.disk) {
        out.extend(crate::disk::changes(old, new).iter().map(|c| changed(DISK, c)));
    }

    let zram = |m: &Manifest| m.system.zram.map(|on| if on { "on" } else { "off" });
    value_change(&mut out, SWAP, zram(old), zram(new));

    let points = |m: &Manifest| m.system.restore_points.filter(|n| *n > 0).map(|n| format!("the last {n}"));
    value_change(&mut out, RESTORE_POINTS, points(old).as_deref(), points(new).as_deref());

    value_change(&mut out, "NVIDIA driver", old.system.nvidia.as_deref(), new.system.nvidia.as_deref());

    let printing = |m: &Manifest| match m.system.printing {
        Some(Printing::Set(true)) => Some("on"),
        Some(Printing::Set(false)) => Some("off"),
        Some(Printing::Auto(_)) => Some("auto"),
        None => None,
    };
    value_change(&mut out, PRINTING, printing(old), printing(new));

    value_change(&mut out, "Hardware clock", old.system.hardware_clock.as_deref(), new.system.hardware_clock.as_deref());
    let listed = |m: &Manifest| m.boot.as_ref().and_then(|b| b.other_systems).map(|on| if on { "listed" } else { "not listed" });
    value_change(&mut out, OTHER_SYSTEMS, listed(old), listed(new));
    boot_changes(&mut out, old, new);

    let followed = |m: &Manifest| m.follow.as_ref().map(crate::follow::summary);
    value_change(&mut out, FOLLOWS, followed(old).as_deref(), followed(new).as_deref());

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
    let (files_old, files_new) = (files_of(old), files_of(new));
    let paths = |files: &[FileSpec]| files.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
    // One that can't be written now is still the manifest's.
    let all = |m: &Manifest, files: &[FileSpec]| {
        let aside = files::in_home_of(m.users.first().map(|u| u.name.as_str()), &m.unwritten);
        [paths(files), paths(&aside)].concat()
    };
    let (all_old, all_new) = (all(old, &files_old), all(new, &files_new));
    list_changes(&mut out, FILES, &all_old, &all_new);
    for f in &files_new {
        let was = files_old.iter().find(|o| o.path == f.path);
        let given = was.is_none() && all_old.contains(&f.path);
        if given || was.is_some_and(|o| (&o.content, &o.source, &o.mode, &o.owner) != (&f.content, &f.source, &f.mode, &f.owner)) {
            out.push(changed(FILES, &f.path));
        }
    }
    for (what, same) in [
        ("Config snippets", same(&old.snippets, &new.snippets)),
        ("Dotfiles", same(&old.dotfiles, &new.dotfiles)),
        ("Touchpad gestures", same(&old.gestures, &new.gestures)),
        ("Login screen look", same(&old.login, &new.login)),
        ("Windows apps", same(&old.windows, &new.windows)),
        ("Setup commands", same(&(&old.pre_install, &old.post_install), &(&new.pre_install, &new.post_install))),
    ] {
        if !same {
            out.push(changed(what, "settings changed"));
        }
    }

    list_changes(&mut out, SERVICES, &units(&old.services.system), &units(&new.services.system));
    list_changes(&mut out, USER_SERVICES, &units(&old.services.user), &units(&new.services.user));
    user_changes(&mut out, &old.users, &new.users);

    out
}

/// How much of the pipeline an apply has to go through.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Need {
    /// Only config is written again: seconds, and no network.
    Config,
    /// Users, services, the login screen or the boot loader too. Everything
    /// they use is installed, so still no network.
    System,
    /// Something has to be installed, so the system is updated as well.
    Everything,
}

/// What applying `new` over `old` needs. An apply never uninstalls, so an app or
/// a repository only `old` has is no work. What's only in `old` and can be taken
/// away ([`dropped`]) is, whatever this says.
///
/// Every field of a manifest is named here, so that one added later can't be
/// recorded as applied without anything having been done about it.
pub fn needs(new: &Manifest, old: &Manifest) -> Need {
    let Manifest {
        base,
        system,
        repos,
        packages,
        services,
        dotfiles,
        desktop,
        display_manager,
        gestures,
        boot,
        users,
        flatpak,
        android,
        windows,
        strata,
        login,
        branding,
        pre_install,
        post_install,
        // Every apply writes these again.
        files: _,
        snippets: _,
        defaults: _,
        wallpaper: _,
        keybindings: _,
        theme: _,
        display: _,
        bedrock: _,
        follow: _,
        network: _,
        // No apply changes a disk.
        disk: _,
        // These say what's in the others, and don't do anything themselves.
        schema_version: _,
        meta: _,
        variables: _,
        survey: _,
        settings: _,
        answers: _,
        unwritten: _,
        conditional_packages: _,
        conditional: _,
        detect: _,
        plugins: _,
        extensions: _,
    } = new;
    let more = |new: &[String], old: &[String]| new.iter().any(|x| !old.contains(x));
    let on = |new: Option<bool>, old: Option<bool>| new == Some(true) && old != new;
    let boot_was = old.boot.as_ref();
    let had = placement::names(old);

    let install = *base != old.base
        || more(packages, &old.packages)
        || more(
            &required_packages(gestures, desktop.as_deref()),
            &required_packages(&old.gestures, old.desktop.as_deref()),
        )
        || more(pre_install, &old.pre_install)
        || more(post_install, &old.post_install)
        || dotfiles.iter().any(|d| !old.dotfiles.iter().any(|o| same(o, d)))
        || strata.iter().any(|s| !old.strata.iter().any(|o| same(o, s)) && !(same(s, &Stratum::of(&s.name)) && had.contains(&s.name)))
        || (repos.multilib && !old.repos.multilib)
        || (repos.cachyos && !old.repos.cachyos)
        || (repos.cachy_optimized_packages && !old.repos.cachy_optimized_packages)
        || repos.custom != old.repos.custom
        || repos.snapshot != old.repos.snapshot
        || (repos.snapshot.is_some() && repos.rolling != old.repos.rolling)
        || (desktop.is_some() && (desktop, display_manager) != (&old.desktop, &old.display_manager))
        || system.kernel != old.system.kernel
        || (system.nvidia.is_some() && system.nvidia != old.system.nvidia)
        || on(system.zram, old.system.zram)
        || (system.restore_points > Some(0) && old.system.restore_points.unwrap_or(0) == 0)
        || (system.printing == Some(Printing::Set(true)) && system.printing != old.system.printing)
        || flatpak.as_ref().is_some_and(|f| {
            let was = old.flatpak.as_ref();
            more(&f.apps, was.map_or(&[], |o| &o.apps))
                || f.remotes.iter().any(|r| !was.is_some_and(|o| o.remotes.iter().any(|x| same(x, r))))
        })
        || (android.is_some() && !same(android, &old.android))
        || (windows.is_some() && !same(windows, &old.windows))
        || boot.as_ref().is_some_and(|b| {
            boot_was.map(|o| &o.loader) != Some(&b.loader)
                || on(b.secure_boot, boot_was.and_then(|o| o.secure_boot))
                || on(b.other_systems, boot_was.and_then(|o| o.other_systems))
        });
    if install {
        return Need::Everything;
    }

    let name = |b: &Option<crate::manifest::Branding>| b.as_ref().map(|b| b.name.clone());
    let set_up = more(&services.system, &old.services.system)
        || more(&services.user, &old.services.user)
        || users.iter().any(|u| !old.users.iter().any(|o| same_user(o, u)))
        || !same(login, &old.login)
        || system.printing != old.system.printing
        || system.restore_points != old.system.restore_points
        || (boot.is_some() && (!same(boot, &old.boot) || name(branding) != name(&old.branding)));
    if set_up { Need::System } else { Need::Config }
}

/// Something an earlier manifest set up and this one doesn't name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Dropped {
    /// A [`Change`]'s.
    pub category: String,
    /// Its name, or the value that was set.
    pub detail: String,
    /// It was never in a manifest that was applied: someone did it, and it was
    /// only saved. So it's theirs to undo.
    #[serde(default)]
    pub by_hand: bool,
}

/// What `old` has and `new` says nothing about.
pub fn dropped(new: &Manifest, old: &Manifest) -> Vec<Dropped> {
    compute(new, Some(old))
        .into_iter()
        .filter_map(|c| {
            let detail = match c.kind {
                ChangeKind::Removed => c.detail,
                ChangeKind::Changed => c.detail.strip_suffix(&format!(" → {NONE}"))?.to_string(),
                ChangeKind::Added => return None,
            };
            Some(Dropped { category: c.category, detail, by_hand: false })
        })
        .collect()
}

/// `was`, without what `manifest` names after all, or sets to something else.
pub fn still_dropped(was: Vec<Dropped>, manifest: &Manifest) -> Vec<Dropped> {
    let named = compute(manifest, None);
    let again = |d: &Dropped| {
        named.iter().any(|c| c.category == d.category && (c.kind == ChangeKind::Changed || c.detail == d.detail))
    };
    was.into_iter().filter(|d| !again(d)).collect()
}

/// Whether two parts of a manifest say the same.
fn same<T: std::fmt::Debug>(a: &T, b: &T) -> bool {
    format!("{a:?}") == format!("{b:?}")
}

/// [`same`], but for the password, which isn't recorded.
fn same_user(a: &UserSpec, b: &UserSpec) -> bool {
    let open = |u: &UserSpec| {
        let UserSpec { name, groups, shell, sudo, password: _, full_name, locked } = u;
        format!("{:?}", (name, groups, shell, sudo, full_name, locked))
    };
    open(a) == open(b)
}

/// The files a manifest writes, by where they really are.
fn files_of(m: &Manifest) -> Vec<FileSpec> {
    files::in_home_of(m.users.first().map(|u| u.name.as_str()), &m.files)
}

/// Units by one name each: `cups` and `cups.service` are the same.
fn units(names: &[String]) -> Vec<String> {
    names.iter().map(|n| n.trim_end_matches(".service").to_string()).collect()
}

fn boot_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    let (o, n) = (old.boot.as_ref(), new.boot.as_ref());
    value_change(out, "Boot loader", o.map(|b| b.loader.as_str()), n.map(|b| b.loader.as_str()));
    let wait = |b: Option<&crate::manifest::Boot>| b.and_then(|b| b.timeout).map(|t| format!("{t} s"));
    value_change(out, BOOT_WAIT, wait(o).as_deref(), wait(n).as_deref());
    let options = |b: Option<&crate::manifest::Boot>| b.map(|b| b.cmdline.join(" ")).filter(|c| !c.is_empty());
    value_change(out, KERNEL_OPTIONS, options(o).as_deref(), options(n).as_deref());
    let secure = |b: Option<&crate::manifest::Boot>| b.and_then(|b| b.secure_boot).map(yesno);
    value_change(out, SECURE_BOOT, secure(o), secure(n));
}

fn user_changes(out: &mut Vec<Change>, old: &[UserSpec], new: &[UserSpec]) {
    let names = |users: &[UserSpec]| users.iter().map(|u| u.name.clone()).collect::<Vec<_>>();
    let admins = |users: &[UserSpec]| users.iter().filter(|u| u.sudo).map(|u| u.name.clone()).collect::<Vec<_>>();
    let groups = |users: &[UserSpec]| -> Vec<String> {
        users.iter().flat_map(|u| u.groups.iter().map(move |g| format!("{}: {g}", u.name))).collect()
    };
    list_changes(out, "Users", &names(old), &names(new));
    list_changes(out, ADMINISTRATORS, &admins(old), &admins(new));
    list_changes(out, GROUPS, &groups(old), &groups(new));
    for u in new {
        let was = old.iter().find(|o| o.name == u.name);
        if was.is_some_and(|o| (&o.shell, &o.full_name, o.locked) != (&u.shell, &u.full_name, u.locked)) {
            out.push(changed("Users", &u.name));
        }
    }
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
        let how = if c.category == DISK { " (only with a new install)" } else { "" };
        println!("  {sign} {}: {}{how}", c.category, c.detail);
    }
    println!("\nRun `manifest sync <file>` to apply. Services and administrators (sudo) that are removed (-)");
    println!("are switched off. Anything else stays, and `manifest diff` lists it from then on.");
}

// ---------------------------------------------------------------------------

fn changed(category: &str, detail: &str) -> Change {
    Change { kind: ChangeKind::Changed, category: category.into(), detail: detail.into() }
}

/// A single-value field: emit a `Changed` when old and new differ (`(none)`
/// stands in for an unset value).
fn value_change(out: &mut Vec<Change>, category: &str, old: Option<&str>, new: Option<&str>) {
    let o = old.unwrap_or(NONE);
    let n = new.unwrap_or(NONE);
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

/// Strata added/removed (by name, those that only a package names too), plus an
/// exposed-binary count change for a stratum present in both. Package/suite/
/// snapshot edits don't get their own row here (they'd be noisy), but [`needs`]
/// sees them.
fn strata_changes(out: &mut Vec<Change>, old: &Manifest, new: &Manifest) {
    list_changes(out, "Strata", &placement::names(old), &placement::names(new));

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
        assert!(needs(&old, &m(now)) < Need::Everything);
        assert!(needs(&m(r#""packages":["emacs"]"#), &m(now)) == Need::Everything);
        assert!(needs(&m(r#""desktop":"sway""#), &m(now)) == Need::Everything);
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
        assert_eq!(needs(&new, &old), Need::Config);
    }

    #[test]
    fn package_or_desktop_edit_requires_full_apply() {
        let old = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri"}"#);
        // added a package
        let more_pkgs = parse(r#"{"schema_version":"1.0.0","packages":["git","firefox"],"desktop":"niri"}"#);
        assert_eq!(needs(&more_pkgs, &old), Need::Everything);
        // changed the desktop
        let other_de = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"gnome"}"#);
        assert_eq!(needs(&other_de, &old), Need::Everything);
        // added a service
        let svc = parse(r#"{"schema_version":"1.0.0","packages":["git"],"desktop":"niri","services":{"system":["sshd"]}}"#);
        assert_eq!(needs(&svc, &old), Need::System);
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

    #[test]
    fn every_change_is_shown_and_applied_as_far_as_it_has_to_be() {
        use Need::*;
        let m = |b: &str| parse(&format!(r#"{{"schema_version":"1.0.0"{}{b}}}"#, if b.is_empty() { "" } else { "," }));
        let grub = r#""boot":{"loader":"grub"}"#;
        let ada = r#""users":[{"name":"ada"}]"#;
        // An edit, what applying it needs, and what going back needs.
        let rows = [
            (grub, r#""boot":{"loader":"grub","cmdline":["quiet"]}"#, System, System),
            (grub, r#""boot":{"loader":"grub","timeout":9}"#, System, System),
            (grub, r#""boot":{"loader":"systemd-boot"}"#, Everything, Everything),
            (grub, r#""boot":{"loader":"grub","secure_boot":true}"#, Everything, System),
            (grub, r#""boot":{"loader":"grub","other_systems":true}"#, Everything, System),
            ("", r#""repos":{"multilib":true}"#, Everything, Config),
            ("", r#""repos":{"cachyos":true}"#, Everything, Config),
            ("", r#""repos":{"snapshot":"2026-12-22"}"#, Everything, Everything),
            (r#""repos":{"snapshot":"2026-12-22"}"#, r#""repos":{"snapshot":"2026-12-22","rolling":["vim"]}"#, Everything, Everything),
            ("", r#""repos":{"rolling":["vim"]}"#, Config, Config),
            ("", r#""windows":{"vm":{}}"#, Everything, Config),
            ("", r#""android":{"apps":["a.b"]}"#, Everything, Config),
            ("", r#""flatpak":{"apps":["a.b"]}"#, Everything, Config),
            ("", r#""flatpak":{"remotes":[{"name":"a","url":"https://b"}]}"#, Everything, Config),
            ("", r#""post_install":["true"]"#, Everything, Config),
            ("", r#""dotfiles":[{"source":"https://x.y/z.git"}]"#, Everything, Config),
            ("", r#""strata":[{"name":"debian","distro":"debian"}]"#, Everything, Config),
            ("", r#""system":{"zram":true}"#, Everything, Config),
            ("", r#""system":{"restore_points":5}"#, Everything, System),
            (r#""system":{"restore_points":5}"#, r#""system":{"restore_points":3}"#, System, System),
            (r#""desktop":"i3""#, r#""desktop":"i3","gestures":[{"direction":"left","command":"x"}]"#, Everything, Config),
            (r#""desktop":"hyprland""#, r#""desktop":"hyprland","gestures":[{"action":"workspace"}]"#, Config, Config),
            ("", r#""system":{"kernel":"linux-zen"}"#, Everything, Everything),
            ("", r#""system":{"printing":true}"#, Everything, System),
            ("", r#""system":{"hostname":"box"}"#, Config, Config),
            (ada, r#""users":[{"name":"ada","groups":["video"]}]"#, System, System),
            (ada, r#""users":[{"name":"ada","sudo":true}]"#, System, System),
            (ada, r#""users":[{"name":"ada","shell":"/bin/zsh"}]"#, System, System),
            (ada, r#""users":[{"name":"ada","locked":true}]"#, System, System),
            ("", ada, System, Config),
            ("", r#""services":{"user":["x"]}"#, System, Config),
            ("", r#""services":{"system":["x"]}"#, System, Config),
            ("", r#""login":{"theme":"x"}"#, System, System),
            ("", r#""files":[{"path":"/etc/x"}]"#, Config, Config),
            ("", r#""network":{"wifi":[{"ssid":"Home"}]}"#, Config, Config),
        ];
        for (old, new, there, back) in rows {
            let (o, n) = (m(old), m(new));
            assert_eq!((needs(&n, &o), needs(&o, &n)), (there, back), "{new}");
            assert_eq!(needs(&n, &n), Config, "{new}");
            assert!(!compute(&n, Some(&o)).is_empty(), "not shown: {new}");
        }
        // The recorded one has no passwords in it.
        let typed = m(r#""users":[{"name":"ada","password":"x"}]"#);
        assert_eq!(needs(&typed, &m(ada)), Config);
    }

    #[test]
    fn what_was_dropped_is_known_until_its_named_again() {
        let m = |b: &str| parse(&format!(r#"{{"schema_version":"1.0.0",{b}}}"#));
        let old = m(
            r#""packages":["vim","tree"],"services":{"system":["sshd.service","cups"]},"files":[{"path":"~/x"}],
               "system":{"hostname":"box","zram":true},"boot":{"loader":"grub","timeout":9},
               "users":[{"name":"ada","sudo":true},{"name":"eve","sudo":true,"groups":["video"]}]"#,
        );
        let new = m(
            r#""packages":["vim"],"services":{"system":["cups.service"]},"boot":{"loader":"grub"},"system":{"hostname":"tin"},
               "users":[{"name":"ada","sudo":true}]"#,
        );
        let left = dropped(&new, &old);
        let mut told: Vec<_> = left.iter().map(|d| format!("{}: {}", d.category, d.detail)).collect();
        told.sort();
        assert_eq!(
            told,
            [
                "Administrators: eve",
                "Apps: tree",
                "Boot menu wait: 9 s",
                "Compressed swap: on",
                "Files: /home/ada/x",
                "Groups: eve: video",
                "Services: sshd",
                "Users: eve"
            ]
        );
        assert_eq!(still_dropped(left.clone(), &new), left);
        assert!(still_dropped(left, &old).is_empty());
        // A value that's set to something else isn't left over either.
        let wait = vec![Dropped { category: BOOT_WAIT.into(), detail: "9 s".into(), by_hand: false }];
        assert!(still_dropped(wait, &m(r#""boot":{"loader":"grub","timeout":2}"#)).is_empty());
    }
}
