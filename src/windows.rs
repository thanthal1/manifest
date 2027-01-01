//! Windows applications (`docs/strata-design.md` §14): the ones a manifest lists.
//!
//! Same mental model as strata and Android: declare an app, the engine installs
//! it and puts a launcher on the menu. There are three tiers ([`Tier`]): **Wine** for
//! most tools, **Proton** for games ([`crate::proton`]), and a **Windows VM** for what
//! neither can run ([`crate::winapps`]). An app's `tier` says which. Without one it's
//! picked by [`crate::wincompat`], from what the app is: never from how it went on this
//! computer, so a manifest does the same everywhere.
//!
//! Each app gets its **own prefix** (`~/.local/share/manifest-os/<tier>/<app>`) so
//! one app's winetricks/DLL overrides can't break another — the Bottles/Lutris
//! lesson, and the reason a single shared `~/.wine` ages badly. Files someone opens are
//! [`crate::winopen`]'s.

use crate::exec::{Ctx, GET};
use crate::manifest::{Windows, WindowsApp};
use crate::proton;
use crate::wincompat::{self, Tier, Verdict};
use crate::winopen::Place;
use anyhow::{bail, Result};

/// Where per-app prefixes live, in a folder for each tier.
const PREFIX_ROOT: &str = "$HOME/.local/share/manifest-os";
/// The generated launcher every menu entry runs.
const LAUNCHER: &str = "/usr/local/bin/windows-app";
const APPLICATIONS_DIR: &str = "/usr/share/applications";

/// The apps are the main user's, whoever runs this.
pub fn apply(w: &Windows, primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    if w.is_empty() {
        return Ok(());
    }
    // The oracle is a *hint*, not an authority: matching an app by name is
    // inherently fuzzy, so only mention it when there's something to say — and
    // still install. The exception is hard evidence found INSIDE the installer
    // (a bundled kernel anti-cheat/driver), which is reliable enough to skip on;
    // `force` overrides even that.
    let plan = plan_apps(w);
    for (app, a) in &plan {
        if a.verdict != Verdict::Works {
            println!("  · note — {}", a.summary(&app.name));
        }
    }
    let mut installable: Vec<(&WindowsApp, Tier)> = Vec::new();
    for (app, a) in &plan {
        match tier_of(app, a) {
            // A manifest that says how has the last word.
            Tier::Vm => println!(
                "  · '{}' is for the Windows VM, which isn't set up as part of this. Run `manifest windows-vm`, then open its installer there.",
                app.name
            ),
            _ if hard_blocked(a) && !app.force && app.tier.is_none() => println!(
                "  · skipping '{}' — the installer itself contains a blocker ({}). \
                 Set \"force\": true to try anyway.",
                app.name,
                a.reasons.join("; ")
            ),
            tier => installable.push((app, tier)),
        }
    }
    if installable.is_empty() {
        println!("  · no apps left to install");
        return Ok(());
    }

    if installable.iter().any(|(_, t)| *t == Tier::Wine) {
        ensure_wine(ctx)?;
    }
    if installable.iter().any(|(_, t)| *t == Tier::Proton) {
        proton::ensure(ctx)?;
    }
    write_launcher(ctx)?;

    for (app, tier) in installable {
        // Before Proton could be picked, it went into Wine. It stays where it is.
        let tier = if tier == Tier::Proton && app.tier.is_none() && in_wine(app, primary_user, ctx) { Tier::Wine } else { tier };
        if tier == Tier::Proton {
            install_with_proton(app, w, primary_user, ctx)?;
        } else {
            install_app(app, w, primary_user, ctx)?;
        }
    }
    Ok(())
}

/// Where an app goes: what its `tier` says, or what suits it. That's never the VM by
/// itself, since a name is only a hint. Pure — unit-tested.
fn tier_of(app: &WindowsApp, a: &wincompat::Assessment) -> Tier {
    if let Some(tier) = app.tier.as_deref().and_then(Tier::named) {
        return tier;
    }
    let advice = wincompat::recommend(a, &[], &|_| wincompat::Tally::default());
    advice.order.into_iter().find(|t| *t != Tier::Vm).unwrap_or(Tier::Wine)
}

/// Whether `app` has a Wine prefix already.
fn in_wine(app: &WindowsApp, user: Option<&str>, ctx: &Ctx) -> bool {
    let test = format!("[ -d \"{PREFIX_ROOT}/wine/{}\" ]", slug_of(&app.name));
    match user.filter(|u| !crate::exec::is_me(u)) {
        Some(user) => ctx.check("sudo", &["-n", "-H", "-u", user, "--", "sh", "-c", &test]),
        None => ctx.check("sh", &["-c", &test]),
    }
}

/// What menu entries run. Also written where file types are: with an umu or a Wine that's
/// there already, nothing is set up when an app is opened, and its entry needs this.
pub(crate) fn write_launcher(ctx: &Ctx) -> Result<()> {
    ctx.write_root(LAUNCHER, launcher_script())?;
    ctx.sudo("chmod", &["0755", LAUNCHER])
}

/// Only *installer-marker* evidence counts as a hard block: a name match is a
/// guess, but a bundled EasyAntiCheat/driver found inside the file is not.
fn hard_blocked(a: &wincompat::Assessment) -> bool {
    a.verdict == Verdict::Blocked && a.reasons.iter().any(|r| r.starts_with("installer bundles"))
}

/// Assess every declared app. Pure apart from optionally reading a local
/// installer's header for marker scanning.
fn plan_apps(w: &Windows) -> Vec<(&WindowsApp, wincompat::Assessment)> {
    w.apps
        .iter()
        .map(|app| {
            let base = wincompat::assess(&app.name, app.installer.as_deref());
            // A local installer can be scanned for blockers the name doesn't show.
            let refined = match app.installer.as_deref() {
                Some(p) if !p.starts_with("http") => wincompat::read_head(p, 4 << 20)
                    .map(|b| wincompat::assess_bytes(&base, &b))
                    .unwrap_or(base),
                _ => base,
            };
            (app, refined)
        })
        .collect()
}

/// `manifest windows-setup` — install Wine, or Proton's launcher, on demand (what
/// `windows-install` does the first time a Windows program needs one).
pub fn setup(proton: bool, ctx: &Ctx) -> Result<()> {
    if proton {
        proton::ensure(ctx)?;
    } else {
        ensure_wine(ctx)?;
    }
    write_launcher(ctx)?;
    println!("  · Windows app support is ready");
    Ok(())
}

/// Install Wine + the bits nearly every prefix needs.
fn ensure_wine(ctx: &Ctx) -> Result<()> {
    let there = ctx.check("sh", &["-c", "command -v wine"]);
    if there {
        println!("  · wine already installed");
    } else {
        println!("  · installing wine + winetricks");
        // On Arch, wine needs multilib enabled for 32-bit apps; repos.rs handles
        // multilib when the manifest asks for it — here we just install what's
        // available.
        crate::packages::ensure(&packages(ctx.base), ctx)?;
    }
    // Wine that's another stratum's has what it needs there.
    if ctx.base.apt() && (!there || crate::packages::has("wine", ctx)) {
        crate::apt::ensure_wine32(ctx)?;
    }
    Ok(())
}

/// What Wine takes on `base`, by the engine's names. Where the distro has no Mono
/// or Gecko for it, Wine offers to download its own.
pub(crate) fn packages(base: crate::base::Base) -> Vec<&'static str> {
    ["wine", "winetricks", "wine-mono", "wine-gecko"].into_iter().filter(|p| base.named(p).is_some()).collect()
}

/// `winetricks`, told where `wineserver` is: Debian and Ubuntu keep it off the
/// PATH, in a folder winetricks doesn't look in, and it gives up without it.
pub(crate) const WINETRICKS: &str = "WINESERVER=\"$(command -v wineserver || ls /usr/lib/*-linux-gnu/wine/wineserver 2>/dev/null | head -n 1)\" winetricks";

/// Goes before winetricks: from Wine 12 on, Wine leaves its desktop open on a screen,
/// and winetricks waits for that to end. Without one, as in an install, it's done.
const OFF_SCREEN: &str = "case \"$(wine --version)\" in wine-1[2-9]*) unset DISPLAY WAYLAND_DISPLAY ;; esac; ";

/// Create the app's prefix, run its installer, apply winetricks, and drop a
/// menu launcher.
fn install_app(app: &WindowsApp, w: &Windows, primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    if app.name.trim().is_empty() {
        bail!("a windows app has no `name`");
    }
    let slug = slug_of(&app.name);
    // Double-quoted in commands, never single — $HOME must expand. Safe because
    // `slug` is [a-z0-9-] only.
    let prefix = format!("{PREFIX_ROOT}/wine/{slug}");
    let pq = format!("\"{prefix}\"");
    println!("  · windows app '{}' → prefix {prefix}", app.name);

    // Prefix creation is idempotent: wineboot on an existing prefix just updates.
    // Not one made before Wine could run 32-bit programs, though: that stays without
    // them, and starts nothing at all once Wine can, until its stamp is gone.
    let ver = app.windows_version.as_deref().unwrap_or("win10");
    ctx.shell_as(
        primary_user,
        &format!(
            "{OFF_SCREEN}mkdir -p {p} && {{ [ -e {p}/drive_c/windows/syswow64/kernel32.dll ] || rm -f {p}/.update-timestamp; }} && \
             WINEPREFIX={p} WINEARCH=win64 wineboot -u >/dev/null 2>&1 && \
             WINEPREFIX={p} {WINETRICKS} -q {ver} >/dev/null 2>&1 || true",
            p = pq,
            ver = ver
        ),
    )?;

    let verbs = verbs(app, w);
    if !verbs.is_empty() {
        println!("    winetricks: {}", verbs.join(" "));
        ctx.shell_as(
            primary_user,
            &format!(
                "{OFF_SCREEN}WINEPREFIX={p} {WINETRICKS} -q {v} || echo '    · some winetricks verbs failed (continuing)' >&2",
                p = pq,
                v = verbs.iter().map(|v| shq(v)).collect::<Vec<_>>().join(" ")
            ),
        )?;
    }

    // Run the installer (downloading it first when it's a URL).
    if let Some(src) = &app.installer {
        let run = if src.starts_with("http") {
            format!(
                "tmp=$(mktemp --suffix=.exe) && {GET} --retry 3 -o \"$tmp\" {u} && \
                 WINEPREFIX={p} wine \"$tmp\"; rm -f \"$tmp\"",
                u = shq(src),
                p = pq
            )
        } else {
            format!("WINEPREFIX={p} wine {f}", p = pq, f = shq(src))
        };
        println!("    running the installer (it may open a setup window)");
        // It needs a screen, which there is none of while a disk is installed to.
        if let Err(e) = ctx.shell_as(primary_user, &run) {
            println!("  · warning: '{}' couldn't be installed ({e:#}). Once you're logged in, install this manifest again.", app.name);
        }
    }

    menu_entry(app, &Place { tier: Tier::Wine, slug, proton: None, game: None }, ctx)
}

/// winetricks verbs: the manifest's globals, the app's own, and anything the
/// oracle knows this app family needs.
fn verbs(app: &WindowsApp, w: &Windows) -> Vec<String> {
    let mut verbs: Vec<String> = w.winetricks.clone();
    verbs.extend(app.winetricks.clone());
    verbs.extend(wincompat::assess(&app.name, app.installer.as_deref()).suggest_winetricks);
    verbs.sort();
    verbs.dedup();
    verbs
}

/// The same for Proton, in one go: it's downloaded with the first thing that runs in it.
fn install_with_proton(app: &WindowsApp, w: &Windows, primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    if app.name.trim().is_empty() {
        bail!("a windows app has no `name`");
    }
    let place = Place { tier: Tier::Proton, slug: slug_of(&app.name), proton: app.proton_version.clone(), game: app.game_id.clone() };
    println!("  · windows app '{}' → Proton, prefix {PREFIX_ROOT}/proton/{}", app.name, place.slug);
    if let Some(line) = proton_step(app, &place, &verbs(app, w)) {
        println!("    running the installer (it may open a setup window)");
        if let Err(e) = ctx.shell_as(primary_user, &line) {
            println!("  · warning: '{}' couldn't be installed ({e:#}). Once you're logged in, install this manifest again.", app.name);
        }
    }
    menu_entry(app, &place, ctx)
}

/// `None` when there's nothing to install. Pure — unit-tested.
fn proton_step(app: &WindowsApp, place: &Place, verbs: &[String]) -> Option<String> {
    let src = app.installer.as_deref()?;
    let prefix = format!("\"{PREFIX_ROOT}/proton/{}\"", place.slug);
    let mut line = String::new();
    // Applying a manifest again doesn't install it again.
    if let Some(exe) = &app.exe {
        line += &format!("[ ! -e {prefix}/drive_c/{} ] || exit 0; ", shq(exe));
    }
    // There's none while a disk is installed to, and Proton is a big download to find out.
    line += "[ -n \"$DISPLAY$WAYLAND_DISPLAY\" ] || { echo 'there is no screen here' >&2; exit 1; }; ";
    line += &format!(
        "{}umu=$(command -v umu-run || echo {}); export WINEPREFIX={prefix} GAMEID={}; mkdir -p \"$WINEPREFIX\"; ",
        proton::choose_step(place.proton.as_deref()),
        proton::UMU_RUN,
        shq(place.game.as_deref().unwrap_or(proton::NO_GAME))
    );
    let tricks: Vec<String> = app.windows_version.iter().chain(verbs).map(|v| shq(v)).collect();
    if !tricks.is_empty() {
        line += &format!("\"$umu\" winetricks -q {} || echo '    · some winetricks verbs failed (continuing)' >&2; ", tricks.join(" "));
    }
    line += &if src.starts_with("http") {
        // In the home folder: Proton's container has a /tmp of its own.
        let kind = if src.to_lowercase().ends_with(".msi") { "msi" } else { "exe" };
        let run = if kind == "msi" { "\"$umu\" msiexec /i \"Z:$tmp\"" } else { "\"$umu\" \"$tmp\"" };
        format!("tmp=$(mktemp --suffix=.{kind} -p \"$WINEPREFIX\") && {GET} --retry 3 -o \"$tmp\" {} && {run}; rc=$?; rm -f \"$tmp\"; exit $rc", shq(src))
    } else if src.to_lowercase().ends_with(".msi") {
        format!("\"$umu\" msiexec /i {}", shq(&format!("Z:{src}")))
    } else {
        format!("\"$umu\" {}", shq(src))
    };
    Some(line)
}

/// A menu launcher, when we know what to launch.
fn menu_entry(app: &WindowsApp, place: &Place, ctx: &Ctx) -> Result<()> {
    if let Some(exe) = &app.exe {
        let dest = format!("{APPLICATIONS_DIR}/manifest-windows-{}.desktop", place.slug);
        println!("    menu entry → {dest}");
        ctx.write_root(&dest, &desktop_entry(&app.name, place, exe))?;
        ctx.shell(
            &format!("update-desktop-database {APPLICATIONS_DIR} 2>/dev/null || true"),
            true,
        )?;
    } else {
        println!("    note: no `exe` declared — no menu entry (add one to get a launcher)");
    }
    Ok(())
}

/// `windows-install <file.exe|.msi>` — for a file opened in a file manager. All of it is
/// in [`crate::winopen`].
pub fn install_script() -> &'static str {
    "#!/bin/sh\n\
     # ManifestOS — install/run a Windows program (generated; do not edit).\n\
     # usage: windows-install <file.exe|file.msi>\n\
     [ $# -ge 1 ] || { echo 'usage: windows-install <file.exe|file.msi>' >&2; exit 2; }\n\
     exec manifest __winopen \"$1\"\n"
}

/// `windows-app <slug> <exe-relative-to-C:>` — what every menu entry runs. Pure.
fn launcher_script() -> &'static str {
    "#!/bin/sh\n\
     # ManifestOS — launch a Windows app in its own prefix (generated).\n\
     # usage: windows-app [--tier proton [--proton-version V] [--game-id ID]] <prefix-slug> <exe path under C:/>\n\
     [ $# -ge 2 ] || { echo 'usage: windows-app <slug> <exe>' >&2; exit 2; }\n\
     exec manifest __winrun \"$@\"\n"
}

/// The menu entry for an installed app. Pure — unit-tested.
pub(crate) fn desktop_entry(name: &str, place: &Place, exe: &str) -> String {
    let mut how = String::new();
    if place.tier == Tier::Proton {
        how += " --tier proton";
        for (option, value) in [("--proton-version", &place.proton), ("--game-id", &place.game)] {
            if let Some(value) = value {
                how += &format!(" {option} {value}");
            }
        }
    }
    let name: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name={name}\n\
         Comment=Windows application ({})\n\
         Exec={LAUNCHER}{how} {} {}\n\
         TryExec={LAUNCHER}\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         X-ManifestOS-Windows={}\n",
        place.tier.label(),
        place.slug,
        exec_word(exe),
        // Wine's own icon is only there with Wine.
        if place.tier == Tier::Proton { "applications-games" } else { "wine" },
        place.tier.id()
    )
}

/// `s` as one word of a menu entry's `Exec`. Quoting there escapes these four, and then
/// each backslash is one of a string's too. Pure — unit-tested.
fn exec_word(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars().filter(|c| !c.is_control()) {
        match c {
            '"' | '`' | '$' => out += "\\\\",
            '\\' => out += "\\\\\\",
            '%' => out.push('%'),
            _ => {}
        }
        out.push(c);
    }
    out + "\""
}

/// A filesystem-safe prefix name from a display name. Pure — unit-tested.
pub(crate) fn slug_of(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let s = s.trim_matches('-').to_string();
    // Collapse runs of '-' so "Notepad++ 8.6" doesn't become "notepad---8-6".
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for c in s.chars() {
        if c == '-' {
            if !prev_dash {
                out.push(c);
            }
            prev_dash = true;
        } else {
            out.push(c);
            prev_dash = false;
        }
    }
    if out.is_empty() { "app".into() } else { out }
}

fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, installer: Option<&str>, exe: Option<&str>, force: bool) -> WindowsApp {
        WindowsApp {
            name: name.into(),
            installer: installer.map(String::from),
            tier: None,
            exe: exe.map(String::from),
            winetricks: Vec::new(),
            windows_version: None,
            proton_version: None,
            game_id: None,
            force,
        }
    }

    #[test]
    fn slug_is_filesystem_safe_and_collapsed() {
        assert_eq!(slug_of("Notepad++ 8.6"), "notepad-8-6");
        assert_eq!(slug_of("7-Zip"), "7-zip");
        assert_eq!(slug_of("  Foo Bar  "), "foo-bar");
    }

    fn place(tier: Tier) -> Place {
        Place { tier, slug: "notepad".into(), proton: None, game: None }
    }

    #[test]
    fn desktop_entry_points_at_the_launcher() {
        let d = desktop_entry("Notepad++", &place(Tier::Wine), "Program Files/Notepad++/notepad++.exe");
        assert!(d.contains("Exec=/usr/local/bin/windows-app notepad \"Program Files/Notepad++/notepad++.exe\"\n"), "{d}");
        assert!(d.contains("Name=Notepad++"), "{d}");
        assert!(d.contains("Terminal=false"), "{d}");
        let pinned = Place { proton: Some("GE-Proton11-1".into()), game: Some("umu-1".into()), ..place(Tier::Proton) };
        let d = desktop_entry("Fun\nExec=evil", &pinned, "Fun/100%.exe");
        assert!(d.contains("windows-app --tier proton --proton-version GE-Proton11-1 --game-id umu-1 notepad \"Fun/100%%.exe\"\n"), "{d}");
        assert!(!d.contains("\nExec=evil"), "{d}");
        assert_eq!(exec_word(r#"a$b\c"d"#), r#""a\\$b\\\\c\\"d""#);
    }

    #[test]
    fn an_apps_tier_is_what_the_manifest_says() {
        let of = |name: &str, tier: Option<&str>| {
            let app = WindowsApp { tier: tier.map(String::from), ..app(name, None, None, false) };
            tier_of(&app, &wincompat::assess(name, None))
        };
        assert_eq!((of("7-Zip", Some("proton")), of("7-Zip", Some("vm-rdp")), of("Epic Games", Some("wine"))), (Tier::Proton, Tier::Vm, Tier::Wine));
        assert_eq!((of("7-Zip", None), of("Epic Games", None), of("7-Zip", Some("auto"))), (Tier::Wine, Tier::Proton, Tier::Wine));
        // A name is a guess, so it doesn't send anything to a VM that may not be there.
        assert_eq!((of("SolidWorks", None), of("Photoshop", None)), (Tier::Wine, Tier::Wine));
    }

    #[test]
    fn proton_installs_once_and_only_with_a_screen() {
        let app = WindowsApp { game_id: Some("umu-1".into()), ..app("Fun", Some("https://x.org/fun.exe"), Some("Fun/it's.exe"), false) };
        let place = Place { tier: Tier::Proton, slug: "fun".into(), proton: None, game: app.game_id.clone() };
        let s = proton_step(&app, &place, &["vcrun2022".into()]).unwrap();
        let at = |what: &str| s.find(what).unwrap_or_else(|| panic!("{what}: {s}"));
        assert!(at("Fun/it'\\''s.exe' ] || exit 0") < at("no screen") && at("no screen") < at("winetricks -q 'vcrun2022'"), "{s}");
        assert!(at("winetricks") < at("curl") && s.contains("GAMEID='umu-1'") && s.contains("PROTONPATH=GE-Proton;"), "{s}");
        let ok = std::process::Command::new("sh").args(["-n", "-c", &s]).status();
        assert!(ok.is_ok_and(|s| s.success()), "{s}");
        assert_eq!(proton_step(&WindowsApp { installer: None, ..app.clone() }, &place, &[]), None);
        let msi = proton_step(&WindowsApp { installer: Some("/srv/a b.msi".into()), exe: None, ..app }, &place, &[]).unwrap();
        assert!(msi.ends_with("msiexec /i 'Z:/srv/a b.msi'"), "{msi}");
    }

    #[test]
    fn blocked_apps_are_planned_out_unless_forced() {
        let w = Windows {
            apps: vec![
                app("SolidWorks", None, None, false),
                app("Notepad++", None, Some("np/np.exe"), false),
            ],
            winetricks: vec![],
            vm: None,
        };
        let plan = plan_apps(&w);
        assert_eq!(plan.len(), 2);
        let blocked: Vec<_> = plan.iter().filter(|(_, a)| a.verdict == Verdict::Blocked).collect();
        assert_eq!(blocked.len(), 1, "only SolidWorks is blocked");
        assert_eq!(blocked[0].0.name, "SolidWorks");
        // force lets it through the gate.
        let w2 = Windows { apps: vec![app("SolidWorks", None, None, true)], winetricks: vec![], vm: None };
        let plan2 = plan_apps(&w2);
        assert!(plan2[0].0.force, "forced app is still assessed but installable");
    }

    #[test]
    fn only_installer_markers_hard_block() {
        // Name-only match (fuzzy) → not a hard block, we still install.
        let by_name = wincompat::assess("SolidWorks", None);
        assert_eq!(by_name.verdict, Verdict::Blocked);
        assert!(!hard_blocked(&by_name), "a name guess must not block: {by_name:?}");
        // Evidence inside the installer → hard block.
        let scanned = wincompat::assess_bytes(&wincompat::assess("Game", None), b"vgk.sys");
        assert!(hard_blocked(&scanned), "installer evidence blocks: {scanned:?}");
    }

    #[test]
    fn every_base_has_wine() {
        use crate::base::{Base, ALL};
        for base in ALL {
            assert!(packages(*base).starts_with(&["wine", "winetricks"]), "{base:?}");
            base.need(&packages(*base)).unwrap();
            for backend in crate::winapps::BACKENDS {
                base.need(&crate::winapps::packages(backend)).unwrap();
            }
        }
        // Debian has neither, and Wine asks to download them when it needs to.
        assert_eq!(packages(Base::Debian).len(), 2);
        assert_eq!(packages(Base::OpenSuse).len(), 4);
    }

    #[test]
    fn empty_block_is_a_no_op() {
        let w = Windows::default();
        assert!(w.is_empty());
    }
}
