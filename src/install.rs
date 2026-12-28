//! The install pipeline — the heart of Manifest OS.
//!
//! Implements the Phase 1 flow against an already-running system:
//!   3. add required repos       6. install packages (paru)
//!   4. bootstrap paru           7. install + link dotfiles
//!   5. run pre_install hooks     8. enable services
//!                               9. run post_install hooks
//!
//! (Steps 1–2, reading schema_version and fetching the parser, are the CLI
//! bootstrap; 10 is the final report.) Network, disk and partitioning are NOT
//! here — those belong to the ISO's TUI layer, never the manifest.

use crate::advice;
use crate::android;
use crate::windows as winapps;
use crate::base::{self, Base};
use crate::bedrock;
use crate::boot;
use crate::branding;
use crate::brl;
use crate::graphics;
use crate::hardware;
use crate::defaults;
use crate::desktop;
use crate::diff;
use crate::dotfiles;
use crate::exec::Ctx;
use crate::export;
use crate::files;
use crate::flatpak;
use crate::gestures;
use crate::keybindings;
use crate::kernel;
use crate::manifest::Manifest;
use crate::packages;
use crate::pacman;
use crate::placement;
use crate::printing;
use crate::restore;
use crate::scaling;
use crate::snippets;
use crate::strata;
use crate::system;
use crate::theming;
use crate::users;
use crate::wallpaper;
use anyhow::Result;

/// How much of a manifest is applied.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Everything, on a system that has no manifest yet.
    Install,
    /// Everything again, after an edit. Every step can be repeated: packages
    /// install with `--needed`, repositories and paru are looked for first, and
    /// config files are written over. The login manager is changed over too
    /// ([`desktop::switch_default`]), where an install would leave the old
    /// desktop's on beside it.
    Sync,
    /// Everything but what installs something: no repositories, `-Syu`, packages
    /// or hooks. For an edit that only changes users, services or the boot
    /// loader, which has to work without a network ([`diff::Need::System`]).
    System,
    /// Only the config the manifest declares: settings, wallpaper, theme, scale,
    /// keybindings, files, snippets, default apps ([`diff::Need::Config`]).
    Config,
}

impl Mode {
    /// What going from one recorded manifest to another takes.
    pub fn for_need(need: diff::Need) -> Mode {
        match need {
            diff::Need::Config => Mode::Config,
            diff::Need::System => Mode::System,
            diff::Need::Everything => Mode::Sync,
        }
    }
}

/// Everything about a manifest that can be found wrong without changing the
/// system: an unknown desktop, kernel or distro, or a value its config file
/// can't hold. Every apply starts with this, and an installer calls it before
/// it erases a disk.
pub fn check(manifest: &Manifest) -> Result<()> {
    base::check(manifest)?;
    kernel::resolve(manifest.system.kernel.as_deref())?;
    // Which also finds out what the base doesn't have.
    packages(manifest)?;
    system::check(&manifest.system)?;
    restore::check(manifest)?;
    crate::disk::check(manifest.disk.as_ref())?;
    graphics::check(manifest.system.nvidia.as_deref())?;
    pacman::check_repos(&manifest.repos)?;
    users::check(&manifest.users)?;
    crate::wifi::check(&manifest.network)?;
    strata::check(&placement::strata(manifest)?)?;
    bedrock::check(&manifest.bedrock)?;
    crate::follow::check(manifest.follow.as_ref())?;
    if let Some(b) = &manifest.branding {
        branding::check(b)?;
    }
    Ok(())
}

/// What an install asks the base's package manager (and the AUR) for, by its own
/// names and dependencies not included, and the repositories it adds to Arch's. For something that wants to fetch or
/// check them ahead of time.
pub fn packages(manifest: &Manifest) -> Result<(Vec<String>, Vec<&'static str>)> {
    let kernel = kernel::resolve(manifest.system.kernel.as_deref())?;
    let desktop = desktop::resolve(manifest)?;
    let base = manifest.base.distro;
    let mut wanted = packages::wanted(manifest, kernel, &desktop_packages(desktop.as_ref()))?;
    let tools = base.need(&strata::host_tools(&placement::strata(manifest)?))?;
    let driver = graphics::packages(manifest, kernel);
    let driver = base.need(&driver.iter().map(String::as_str).collect::<Vec<_>>())?;
    for p in tools.into_iter().chain(driver) {
        if !wanted.contains(&p) {
            wanted.push(p);
        }
    }
    let repos = if base == Base::Arch { pacman::extra_repos(manifest, kernel) } else { Vec::new() };
    Ok((wanted, repos))
}

/// The desktop recipe's own packages, plus any AUR ones it declares (e.g.
/// Wayfire's wf-shell): `install_packages` routes each to pacman or paru by
/// repo membership, so the AUR ones land correctly.
fn desktop_packages(desktop: Option<&desktop::Resolved>) -> Vec<String> {
    desktop
        .map(|d| d.packages.iter().cloned().chain(d.aur.iter().map(|s| s.to_string())).collect())
        .unwrap_or_default()
}

/// [`check`], and what only this system can tell. Nothing has changed when this
/// refuses.
pub fn check_here(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    check(manifest)?;
    base::check_here(manifest, ctx.dry_run)?;
    crate::snapshot::check_here(manifest, ctx)?;
    strata::check_here(&placement::strata(manifest)?, ctx)?;
    crate::secureboot::check_here(manifest.boot.as_ref(), ctx)
}

/// Apply a manifest that passed [`check_here`]. `dropped` is what earlier ones
/// set up and this one doesn't name. Returns what of that is still there.
/// [`crate::history::apply`] is how to do this and have it recorded.
pub(crate) fn apply(manifest: &Manifest, mode: Mode, dropped: &[diff::Dropped], ctx: &Ctx) -> Result<Vec<diff::Dropped>> {
    let other;
    let ctx = if manifest.base.distro == ctx.base {
        ctx
    } else {
        // Only a dry run gets here (`base::check_here`).
        other = ctx.as_on(manifest.base.distro);
        &other
    };
    let strata = placement::strata(manifest)?;
    let m = &manifest.meta;
    let full = matches!(mode, Mode::Install | Mode::Sync);
    let set_up = mode != Mode::Config;
    let verb = match mode {
        Mode::Install => "Installing",
        Mode::Sync => "Syncing",
        Mode::System | Mode::Config => "Updating",
    };
    println!(
        "\n→ {verb} \"{}\"{}\n",
        if m.name.is_empty() { "(unnamed manifest)" } else { &m.name },
        if ctx.dry_run { "  [dry-run: nothing will be executed]" } else { "" }
    );

    if mode == Mode::Install {
        for w in advice::warnings_here(manifest) {
            println!("  · warning: {w}\n");
        }
    }
    if let Some(note) = crate::disk::mismatch(manifest.disk.as_ref()) {
        println!("  · note: {note}\n");
    }

    // The manifest's primary account — user-level config files (theme,
    // keybindings) are written into *its* home, since the install itself runs
    // as a throwaway bootstrap user.
    let primary_user = manifest.users.first().map(|u| u.name.as_str());

    // Resolve kernel + desktop up front so bad names fail before we touch the
    // system. The kernel defaults to stock Arch `linux` when unset.
    // `resolve_bootable`, not `resolve`: a manifest asking for a CPU-optimized
    // kernel this machine can't run must not produce an unbootable system.
    let kernel = kernel::resolve_bootable(manifest.system.kernel.as_deref())?;
    let desktop = desktop::resolve(manifest)?;

    // The locale is set further down, so what's declared goes first.
    let locale = manifest.system.locale.clone().or_else(system::current_locale);
    let mut early = None;
    if full {
        step("Enabling repositories");
        let moved = packages::enable_repos(manifest, kernel, ctx)?;

        step("Updating system");
        packages::sync_system(manifest, manifest.repos.snapshot.is_some(), moved, ctx)?;

        // paru is no longer bootstrapped up front — `install_packages` builds it
        // lazily, and only if the manifest actually needs an AUR package (that
        // build is 20-30 min, so an all-official install skips it entirely).

        run_hooks("pre_install", &manifest.pre_install, ctx)?;
        early = brl::begin(&strata, locale.as_deref(), ctx)?;

        if manifest.system.nvidia.is_some() {
            step("Setting up the graphics driver");
            graphics::apply(manifest, kernel, ctx)?;
        }

        step("Installing packages");
        println!("  · kernel: {} ({})", kernel.display, kernel.package);
        if kernel.key != crate::kernel::DEFAULT_KEY {
            println!("  · note: non-default kernel — ensure the bootloader has an entry for it");
        }
        let desktop_pkgs = desktop_packages(desktop.as_ref());
        if let Some(d) = &desktop {
            println!("  · desktop: {} (+{} packages)", d.display_name, d.packages.len());
        }
        let mut wanted = packages::wanted(manifest, kernel, &desktop_pkgs)?;
        // What later steps need goes with the rest: one step is quicker than three.
        let mut later = manifest.boot.as_ref().map(|b| boot::packages_here(b, ctx)).unwrap_or_default();
        if ctx.before_bedrock {
            later.extend(packages::not_in_base(manifest)?);
        }
        let later: Vec<String> = ctx.base.need(&later)?.into_iter().filter(|p| !wanted.contains(p)).collect();
        wanted.extend(later);
        println!("  {} package(s) total", wanted.len());
        packages::install(&wanted, ctx)?;
    }

    // Now that the groups and shells they name are there, and before anything
    // that's set up for one of them.
    if set_up && !manifest.users.is_empty() {
        step("Creating users");
        users::apply(&manifest.users, ctx)?;
    }

    if full {
        if let Some(fp) = &manifest.flatpak {
            step("Installing Flatpak apps");
            flatpak::apply(fp, ctx)?;
        }

        // Foreign-distro strata: bootstrap each rootfs, install its own packages,
        // and shim the exposed binaries onto the host PATH. After packages (its
        // host tools are ordinary packages) and before post_install (a hook can
        // then lean on a shimmed binary). See docs/strata-design.md.
        if !strata.is_empty() {
            step("Setting up strata");
            if let Some(early) = early.take() {
                early.finish();
            }
            strata::apply(&strata, locale.as_deref(), ctx)?;
        }

        // Windows apps (wine tier). After strata/Android so all the foreign-
        // software steps sit together. Blocked apps are reported, not installed.
        if let Some(w) = &manifest.windows {
            if !w.is_empty() {
                step("Setting up Windows apps (Wine)");
                winapps::apply(w, primary_user, ctx)?;
            }
        }

        // Android apps via Waydroid — a container, not a chroot; set up when the
        // block is present (session-dependent steps defer to a first-login hook).
        // After strata so both foreign-runtime steps sit together.
        if let Some(a) = &manifest.android {
            step("Setting up Android (Waydroid)");
            android::apply(a, ctx)?;
        }

        // Ship the command-not-found helper on every system (even with no strata
        // declared) so the first time someone types an uninstalled `apt`/`dnf`
        // it offers to add that distro's stratum. Cheap, idempotent file write.
        strata::write_cnf_handler(ctx)?;
    }

    if !manifest.system.is_empty() {
        step("Configuring system");
        system::apply(&manifest.system, ctx)?;
    }

    // Before the file steps, so a manifest's own `files` (a fastfetch config,
    // say) have the last word.
    if let Some(b) = &manifest.branding {
        step("Naming the system");
        branding::apply(b, ctx)?;
    }
    let bedrock = bedrock::wanted(manifest, ctx);
    if !bedrock.is_empty() {
        step("Setting up Bedrock Linux");
        bedrock::apply(&bedrock, ctx)?;
    }

    if crate::wifi::wanted(manifest) {
        step("Setting up Wi-Fi");
        crate::wifi::apply(manifest, ctx)?;
    }

    if set_up {
        if let Some(printing) = manifest.system.printing {
            step("Setting up printing");
            printing::apply(printing, ctx)?;
        }
    }
    if full {
        // Fixes for hardware that's actually in this machine (no-op elsewhere).
        // Detected from the live /sys, which is the target's own hardware in
        // the ISO installer's chroot too.
        hardware::apply(ctx)?;

        // Every package step is done: if any of them brought in dkms, the
        // kernel's headers come now, so its modules build. On a day, CachyOS's
        // are only there once they're asked for, which this makes them.
        if manifest.repos.snapshot.is_some() && kernel.needs_cachyos_repo && kernel::lacks_headers(kernel, ctx) {
            crate::snapshot::apply(manifest, ctx)?;
            ctx.sudo("pacman", &["-Sy"])?;
        }
        kernel::ensure_headers(kernel, ctx)?;
    }

    if ctx.before_bedrock {
        // The packages didn't wait for it. Boot loaders read the disk itself.
        ctx.write_out("/")?;
    }
    if set_up {
        if let Some(boot_cfg) = &manifest.boot {
            step("Configuring bootloader");
            boot::forget(dropped, ctx)?;
            boot::apply(boot_cfg, kernel, manifest.branding.as_ref().map(|b| b.name.as_str()), ctx)?;
        }
        // A manifest without a boot loader still gets its initramfs.
        crate::initramfs::release(ctx)?;
        if let Some(keep) = manifest.system.restore_points {
            step("Setting up restore points");
            restore::set_up(keep, manifest.boot.as_ref().map_or(ctx.base.esp(), |b| &b.esp), ctx)?;
        }
    }

    let mut switched_desktop = false;
    if set_up {
        if let Some(d) = &desktop {
            step("Configuring desktop");
            // On a sync, retarget the login manager first if the desktop changed,
            // so the freshly-enabled DM below becomes the boot default.
            if mode != Mode::Install {
                switched_desktop = desktop::switch_default(d, ctx);
            }
            desktop::apply(d, ctx)?;
            if !d.aur.is_empty() {
                println!("  · note: AUR packages pulled — {}", d.aur.join(", "));
            }
        }
    }

    if let Some(w) = &manifest.wallpaper {
        step("Setting the wallpaper");
        // Best-effort: a wallpaper is cosmetic — a dead URL or offline mirror
        // must not fail an otherwise-complete install at this late stage.
        if let Err(e) = wallpaper::apply(w, manifest.desktop.as_deref(), ctx) {
            println!("  · warning: couldn't set the wallpaper ({e:#}) — continuing without it");
        }
    }

    if let Some(th) = &manifest.theme {
        step("Applying the theme");
        theming::apply(th, manifest.desktop.as_deref(), primary_user, ctx)?;
    }

    // Display scale: an explicit `display.scale`, else the panel's auto-detected
    // default (so a HiDPI machine isn't left with a tiny UI). 1.0 is a no-op.
    // A manifest can hand scaling to the desktop with `display.native_scaling`
    // (see the field docs) — e.g. Plasma, whose own per-output auto-scale would
    // otherwise stack on ours and push the panel off-screen.
    let native_scaling = manifest.display.as_ref().is_some_and(|d| d.native_scaling);
    let scale = manifest
        .display
        .as_ref()
        .and_then(|d| d.scale)
        .unwrap_or_else(crate::conditions::default_scale);
    if native_scaling {
        println!("  · display.native_scaling — leaving HiDPI scaling to the desktop");
        scaling::off(ctx)?;
    } else {
        if scale > 1.0 {
            step("Setting display scale");
        }
        scaling::apply(scale, ctx)?;
    }

    if !manifest.keybindings.is_empty() {
        step("Setting up keybindings");
        keybindings::apply(&manifest.keybindings, manifest.desktop.as_deref(), primary_user, ctx)?;
    }

    if full && !manifest.dotfiles.is_empty() {
        step("Installing dotfiles");
        dotfiles::install(&manifest.dotfiles, primary_user, ctx)?;
    }

    // After dotfiles, so an explicit `files` entry can override a dotfile.
    if !manifest.files.is_empty() {
        step("Writing files");
        files::apply(&files::in_home_of(primary_user, &manifest.files), ctx)?;
    }

    if !manifest.gestures.is_empty() {
        step("Setting up touchpad gestures");
        gestures::apply(&manifest.gestures, manifest.desktop.as_deref(), primary_user, ctx)?;
    }

    // Last of the file layers: snippets edit *inside* whatever dotfiles/files
    // (or a generated keybindings config) put on disk.
    if !manifest.snippets.is_empty() {
        step("Inserting config snippets");
        snippets::apply(&manifest.snippets, primary_user, ctx)?;
    }

    if let Some(defaults_cfg) = &manifest.defaults {
        step("Setting default applications");
        defaults::apply(defaults_cfg, primary_user, ctx)?;
    }

    if set_up {
        enable_services(manifest, primary_user, ctx)?;
    }
    if full {
        run_hooks("post_install", &manifest.post_install, ctx)?;
    }
    crate::follow::set_up(manifest.follow.as_ref(), ctx)?;
    if set_up {
        if let Some(d) = &desktop {
            desktop::check_greeter(d, ctx)?;
        }
    }
    // Once whoever and whatever takes their place is there.
    let left = crate::leftovers::take_away(manifest, dropped, ctx);

    if full {
        // Keep the system's declared state in sync with future package changes.
        // Last, so nothing in this run self-triggers the hook. Best-effort — a
        // failure here shouldn't fail an otherwise-complete install.
        step("Enabling package tracking");
        if let Err(e) = export::enable_tracking(ctx) {
            println!("  · note: couldn't enable package tracking ({e:#})");
        }
    }

    ctx.reload_units();
    let done = match mode {
        Mode::Sync => "Synced",
        Mode::System | Mode::Config => "Updated",
        Mode::Install => "Done",
    };
    println!("\n✓ {done}.{}", if ctx.dry_run { " (dry-run — no changes made)" } else { "" });
    if switched_desktop && !ctx.dry_run {
        println!("  · log out (or reboot) to enter your new desktop.");
    }
    Ok(left)
}

/// Step 8 — enable systemd units, system and user scope.
///
/// A user's services are switched on for whoever runs this if they're the main
/// user, and otherwise for everyone (`--global`): a disk install runs as an
/// account that's deleted afterwards, and the main user has no session yet.
///
/// Best-effort: a service whose package wasn't installed only warns — it must
/// not abort an otherwise-complete install at the very last step.
fn enable_services(manifest: &Manifest, primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    let svc = &manifest.services;
    let mut system: Vec<&str> = svc.system.iter().map(String::as_str).collect();
    if printing::wanted(manifest) {
        system.extend(printing::UNITS);
    }
    if system.is_empty() && svc.user.is_empty() {
        return Ok(());
    }
    step("Enabling services");

    for unit in system {
        if ctx.sudo("systemctl", &["enable", unit]).is_err() {
            println!("  · warning: couldn't enable {unit} — is its package in `packages`? Skipping.");
        }
    }
    for unit in &svc.user {
        let done = match primary_user.filter(|u| !crate::exec::is_me(u)) {
            Some(_) => ctx.sudo("systemctl", &["--global", "enable", unit]),
            None => ctx.run("systemctl", &["--user", "enable", unit]),
        };
        if done.is_err() {
            println!("  · warning: couldn't enable user unit {unit} — is its package in `packages`? Skipping.");
        }
    }
    Ok(())
}

/// Steps 5 & 9 — run author-provided shell hooks in order, at user level.
fn run_hooks(phase: &str, hooks: &[String], ctx: &Ctx) -> Result<()> {
    if hooks.is_empty() {
        return Ok(());
    }
    step(&format!("Running {phase} hooks"));
    for line in hooks {
        ctx.shell(line, false)?;
    }
    Ok(())
}

fn step(title: &str) {
    println!("\n[{title}]");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_that_cant_be_applied_is_refused_before_anything_changes() {
        let bad = [
            (r#""desktop":"swya""#, "unknown desktop"),
            (r#""system":{"keyboard":"us; rm"}"#, "keyboard layout"),
            (r#""users":[{"name":"root","locked":true}]"#, "nobody could administer"),
            (r#""network":{"wifi":[{"ssid":"a","password":"short"}]}"#, "8 to 63"),
            (r#""strata":[{"name":"x","distro":"plan9"}]"#, "unknown distro"),
            (r##""bedrock":{"init":{"timeout":"1 # 2"}}"##, "bedrock.conf can't hold"),
            (r#""branding":{"name":"X","id":"Not An Id"}"#, "os-release ID"),
        ];
        for (block, why) in bad {
            let m = Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{block}}}"#)).unwrap();
            let e = check(&m).unwrap_err().to_string();
            assert!(e.contains(why), "{block}: {e}");
        }
        check(&Manifest::from_str(r#"{"schema_version":"1.0.0"}"#).unwrap()).unwrap();
    }
}
