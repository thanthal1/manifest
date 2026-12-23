//! Base system configuration: hostname, timezone, locale, the keyboard layout
//! and the console keymap.
//!
//! These are applied with **file operations**, not `hostnamectl` /
//! `timedatectl` / `localectl`. The systemd tools need a running system bus and
//! fail inside `arch-chroot` (and in a container) — but the ISO installer runs
//! exactly there, in a chroot over the freshly pacstrapped root. Writing the
//! files directly works in both a live system and a chroot, which keeps this
//! logic reusable by the future ISO layer unchanged.
//!
//! Every step is idempotent: re-running overwrites the same files / re-checks
//! the same `locale.gen` line.

use crate::exec::Ctx;
use crate::manifest::System;
use anyhow::{bail, Result};

pub fn apply(system: &System, ctx: &Ctx) -> Result<()> {
    if let Some(tz) = &system.timezone {
        set_timezone(tz, ctx)?;
    }
    if let Some(locale) = &system.locale {
        set_locale(locale, ctx)?;
    }
    if let Some(layout) = &system.keyboard {
        set_keyboard(layout, ctx)?;
    }
    // An explicit console keymap wins over the one the layout suggests.
    match (&system.keymap, &system.keyboard) {
        (Some(keymap), _) => set_keymap(keymap, ctx)?,
        (None, Some(layout)) => match console_keymap_for(layout, &read_kbd_model_map()) {
            Some(keymap) => set_keymap(&keymap, ctx)?,
            None => println!("  · no console keymap matches the `{layout}` layout: the console keeps its own"),
        },
        (None, None) => {}
    }
    if let Some(hostname) = &system.hostname {
        set_hostname(hostname, ctx)?;
    }
    if let Some(on) = system.zram {
        set_zram(on, ctx)?;
    }
    Ok(())
}

const ZRAM_CONF: &str = "/etc/systemd/zram-generator.conf";
const ZRAM_MARK: &str = "# Managed by manifest (system.zram)";

/// Compressed swap in memory, through zram-generator (which
/// `pacman::wanted_packages` installs). Used before any swap on disk, since
/// it's far faster. Takes effect at the next boot. Turning it off removes only
/// a config written here.
fn set_zram(on: bool, ctx: &Ctx) -> Result<()> {
    println!("  · compressed swap (zram): {}", if on { "on" } else { "off" });
    if !on {
        return ctx.shell(&format!("if grep -qsxF '{ZRAM_MARK}' {ZRAM_CONF}; then rm -f {ZRAM_CONF}; fi"), true);
    }
    ctx.write_root(
        ZRAM_CONF,
        &format!("{ZRAM_MARK}\n[zram0]\nzram-size = min(ram, 8192)\ncompression-algorithm = zstd\nswap-priority = 100\n"),
    )
}

/// What's wrong with these settings, as far as can be told without changing
/// anything. The time zone is looked up on this machine, if it has a list.
pub fn check(system: &System) -> Result<()> {
    if let Some(layout) = &system.keyboard {
        check_keyboard(layout)?;
    }
    if let Some(tz) = &system.timezone {
        let zones = std::path::Path::new("/usr/share/zoneinfo");
        if zones.is_dir() && !zones.join(tz).is_file() {
            bail!("unknown timezone `{tz}`");
        }
    }
    Ok(())
}

fn check_keyboard(layout: &str) -> Result<()> {
    if layout.is_empty() || !layout.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ',')) {
        bail!("`{layout}` isn't a keyboard layout name (like `us`, `gb` or `de`)");
    }
    Ok(())
}

/// Symlink /etc/localtime to the zoneinfo entry, then sync the hardware clock.
fn set_timezone(tz: &str, ctx: &Ctx) -> Result<()> {
    println!("  · timezone: {tz}");
    let target = format!("/usr/share/zoneinfo/{tz}");
    // Validate on a real run (skipped in dry-run, where checks return false).
    if !ctx.dry_run && !ctx.check("test", &["-e", &target]) {
        bail!("unknown timezone `{tz}` — no such file {target}");
    }
    // Bedrock has a link of its own there, to the zone in its settings
    // ([`crate::bedrock::wanted`]), and puts it back.
    if !crate::brl::running() {
        ctx.sudo("ln", &["-sf", &target, "/etc/localtime"])?;
    }
    // RTC sync — best-effort. Fails where there is no hardware clock (some
    // containers/chroots); that must not abort the install.
    if let Err(e) = ctx.sudo("hwclock", &["--systohc"]) {
        println!("  ! hwclock skipped (no hardware clock?): {e}");
    }
    Ok(())
}

/// The locale the system has now.
pub fn current_locale() -> Option<String> {
    let conf = std::fs::read_to_string("/etc/locale.conf").ok()?;
    conf.lines().find_map(|l| Some(l.strip_prefix("LANG=")?.trim().trim_matches('"').to_string()))
}

/// Enable the locale in /etc/locale.gen, generate it, and set it as LANG.
fn set_locale(locale: &str, ctx: &Ctx) -> Result<()> {
    println!("  · locale: {locale}");
    // Uncomment the matching line in /etc/locale.gen (e.g. `#en_US.UTF-8 UTF-8`).
    // No-op on re-run once the line is already uncommented.
    ctx.sudo(
        "sed",
        &["-i", &format!("/^#{locale} /s/^#//"), "/etc/locale.gen"],
    )?;
    ctx.sudo("locale-gen", &[])?;
    ctx.write_root("/etc/locale.conf", &format!("LANG={locale}\n"))?;
    Ok(())
}

/// Set the desktop's keyboard layout, the way desktops read it:
///
/// * `/etc/X11/xorg.conf.d/00-keyboard.conf`, which systemd-localed reads and
///   reports, and from which GNOME, Plasma and Xorg sessions take a new user's
///   layout;
/// * `XKB_DEFAULT_LAYOUT`, which wlroots compositors (sway and others) read
///   when their own config names no layout: in `/etc/environment.d` for
///   sessions systemd starts, and `/etc/profile.d` for ones started from a
///   login shell.
///
/// A compositor whose config sets its own layout (Hyprland's `kb_layout`,
/// niri's `xkb`) keeps that.
fn set_keyboard(layout: &str, ctx: &Ctx) -> Result<()> {
    check_keyboard(layout)?;
    println!("  · keyboard layout: {layout}");
    ctx.write_root(
        "/etc/X11/xorg.conf.d/00-keyboard.conf",
        &format!(
            "# Written by manifest from system.keyboard.\nSection \"InputClass\"\n    Identifier \"system-keyboard\"\n    MatchIsKeyboard \"on\"\n    Option \"XkbLayout\" \"{layout}\"\nEndSection\n"
        ),
    )?;
    ctx.write_root("/etc/environment.d/20-manifest-keyboard.conf", &format!("XKB_DEFAULT_LAYOUT={layout}\n"))?;
    ctx.write_root("/etc/profile.d/manifest-keyboard.sh", &format!("export XKB_DEFAULT_LAYOUT={layout}\n"))
}

fn read_kbd_model_map() -> String {
    std::fs::read_to_string("/usr/share/systemd/kbd-model-map").unwrap_or_default()
}

/// The console keymap systemd's `kbd-model-map` pairs with an XKB layout:
/// `gb` → `uk`, `de` → `de`. Prefers the line with no variant.
fn console_keymap_for(layout: &str, map: &str) -> Option<String> {
    let rows: Vec<Vec<&str>> = map
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|cols| cols.len() >= 4 && cols[1] == layout)
        .collect();
    rows.iter().find(|c| c[3] == "-").or(rows.first()).map(|c| c[0].to_string())
}

/// Set the console (TTY) keymap.
fn set_keymap(keymap: &str, ctx: &Ctx) -> Result<()> {
    println!("  · keymap: {keymap}");
    let conf = format!("KEYMAP={keymap}\n");
    let changed = !std::fs::read_to_string("/etc/vconsole.conf").is_ok_and(|old| old == conf);
    ctx.write_root("/etc/vconsole.conf", &conf)?;
    if changed {
        rebuild_initramfs_for_keymap(ctx)?;
    }
    Ok(())
}

/// An encrypted disk's passphrase is typed in the initramfs, which carries its
/// own copy of the keymap from when it was built. Left alone it would ask with
/// the old layout, and refuse the right passphrase. Other systems type nothing
/// there, so they skip the rebuild.
fn rebuild_initramfs_for_keymap(ctx: &Ctx) -> Result<()> {
    ctx.shell(
        "command -v mkinitcpio >/dev/null || exit 0\n\
         grep -qsE '^[^#]*encrypt' /etc/mkinitcpio.conf /etc/mkinitcpio.conf.d/*.conf || exit 0\n\
         echo '  · rebuilding the initramfs: it asks for the disk passphrase with this keymap'\n\
         mkinitcpio -P",
        true,
    )
}

/// Write /etc/hostname and the canonical /etc/hosts loopback block.
fn set_hostname(hostname: &str, ctx: &Ctx) -> Result<()> {
    println!("  · hostname: {hostname}");
    ctx.write_root("/etc/hostname", &format!("{hostname}\n"))?;
    let hosts = format!(
        "127.0.0.1\tlocalhost\n\
         ::1\t\tlocalhost\n\
         127.0.1.1\t{hostname}.localdomain {hostname}\n"
    );
    ctx.write_root("/etc/hosts", &hosts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_layout_finds_its_console_keymap() {
        let map = "# comment\nus\t\tus\tpc105\t\t-\tterminate:ctrl_alt_bksp\nuk\t\tgb\tpc105\t\t-\tx\nde-latin1-nodeadkeys\tde\tpc105\tnodeadkeys\tx\nde\t\tde\tpc105\t\t-\tx\n";
        assert_eq!(console_keymap_for("gb", map).as_deref(), Some("uk"));
        assert_eq!(console_keymap_for("de", map).as_deref(), Some("de"));
        assert_eq!(console_keymap_for("xx", map), None);
    }
}
