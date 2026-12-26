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

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::System;
use anyhow::{bail, Result};

pub fn apply(system: &System, ctx: &Ctx) -> Result<()> {
    // Before the time zone, which sets the hardware clock too.
    if let Some(keeps) = &system.hardware_clock {
        set_hardware_clock(keeps, ctx)?;
    }
    if let Some(tz) = &system.timezone {
        set_timezone(tz, ctx)?;
    } else if system.hardware_clock.is_some() {
        sync_hardware_clock(ctx);
    }
    if let Some(locale) = &system.locale {
        set_locale(locale, ctx)?;
    }
    if let Some(layout) = &system.keyboard {
        set_keyboard(layout, ctx)?;
    }
    // An explicit console keymap wins over the one the layout suggests.
    match (&system.keymap, &system.keyboard) {
        // Its console takes the same layout as its desktops, and only one.
        (_, Some(layout)) if ctx.base.apt() => set_console_layout(layout, ctx)?,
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
const ZSWAP_CONF: &str = "/etc/tmpfiles.d/manifest-zram.conf";
const ZRAM_MARK: &str = "# Managed by manifest (system.zram)";

/// Compressed swap in memory, through zram-generator (which
/// `pacman::wanted_packages` installs). Used before any swap on disk, since
/// it's far faster. Takes effect at the next boot. Turning it off removes only
/// configs written here.
///
/// Some kernels (Arch's among them) also turn on zswap, which compresses pages
/// on their way to swap. In front of zram that does the work twice and holds
/// memory for nothing: with memory full, access takes 28% less time without it
/// (whittle's tests/vm/swap.sh). So it's turned off at each boot, by systemd
/// rather than on the kernel's command line, which depends on the boot loader.
pub(crate) fn set_zram(on: bool, ctx: &Ctx) -> Result<()> {
    println!("  · compressed swap (zram): {}", if on { "on" } else { "off" });
    if !on {
        return ctx.shell(
            &format!("for f in {ZRAM_CONF} {ZSWAP_CONF}; do if grep -qsxF '{ZRAM_MARK}' $f; then rm -f $f; fi; done"),
            true,
        );
    }
    ctx.write_root(ZSWAP_CONF, &zswap_off())?;
    ctx.write_root(
        ZRAM_CONF,
        &format!("{ZRAM_MARK}\n[zram0]\nzram-size = min(ram, 8192)\ncompression-algorithm = zstd\nswap-priority = 100\n"),
    )
}

/// `w` writes only to a file that exists, so a kernel without zswap is fine, and
/// the `-` keeps a failure from counting against the boot.
fn zswap_off() -> String {
    format!("{ZRAM_MARK}\n# zram compresses already, so zswap in front of it would do it twice.\nw- /sys/module/zswap/parameters/enabled - - - - N\n")
}

/// Whether [`set_zram`] turned it on here.
pub fn has_zram() -> bool {
    std::fs::read_to_string(ZRAM_CONF).is_ok_and(|c| c.lines().any(|l| l == ZRAM_MARK))
}

/// What's wrong with these settings, as far as can be told without changing
/// anything. The time zone is looked up on this machine, if it has a list.
pub fn check(system: &System) -> Result<()> {
    if let Some(layout) = &system.keyboard {
        check_keyboard(layout)?;
    }
    if let Some(keeps) = &system.hardware_clock {
        check_hardware_clock(keeps)?;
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
    sync_hardware_clock(ctx);
    Ok(())
}

/// Best-effort. It fails where there is no hardware clock (some containers and
/// chroots), which must not abort the install.
fn sync_hardware_clock(ctx: &Ctx) {
    // hwclock waits for a second to begin, half of one on average.
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    if !ctx.dry_run && clock_is_right(&read("/sys/class/rtc/rtc0/since_epoch"), &read("/etc/adjtime"), now) {
        println!("  · the hardware clock is right already");
        return;
    }
    if let Err(e) = ctx.sudo("hwclock", &["--systohc"]) {
        println!("  ! hwclock skipped (no hardware clock?): {e}");
    }
}

/// Whether the hardware clock, which the kernel shows as if it were UTC, says
/// what it should. One that keeps local time is set again each time.
fn clock_is_right(since_epoch: &str, adjtime: &str, now: u64) -> bool {
    let local = adjtime.lines().nth(2).is_some_and(|l| l.trim() != "UTC");
    !local && since_epoch.trim().parse::<u64>().is_ok_and(|clock| clock.abs_diff(now) <= 1)
}

/// Say in `/etc/adjtime`, which hwclock and systemd both read, what the
/// hardware clock keeps. The file's other lines are hwclock's own: how far the
/// clock drifts, which starts over with a clock that was just reset.
fn set_hardware_clock(keeps: &str, ctx: &Ctx) -> Result<()> {
    check_hardware_clock(keeps)?;
    println!("  · hardware clock: {}", if keeps == "local" { "local time, as Windows keeps it" } else { "UTC" });
    ctx.write_root("/etc/adjtime", &format!("0.0 0 0.0\n0\n{}\n", keeps.to_uppercase()))
}

fn check_hardware_clock(keeps: &str) -> Result<()> {
    if !matches!(keeps, "utc" | "local") {
        bail!("`system.hardware_clock` is `{keeps}`: it's \"utc\" or \"local\"");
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
    if matches!(ctx.base, Base::Fedora | Base::OpenSuse) {
        // Its locales are made already, on Fedora with a package for each language.
        let language = locale.split(['_', '.', '@']).next().unwrap_or(locale);
        if ctx.base == Base::Fedora && !matches!(language, "C" | "POSIX") {
            crate::dnf::ensure(&[format!("glibc-langpack-{language}")], ctx)?;
        }
        return ctx.write_root("/etc/locale.conf", &format!("LANG={locale}\n"));
    }
    // Uncomment the matching line in /etc/locale.gen (e.g. `#en_US.UTF-8 UTF-8`).
    // No-op on re-run once the line is already uncommented.
    ctx.sudo(
        "sed",
        &["-i", &format!("/^# *{locale} /s/^# *//"), "/etc/locale.gen"],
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

/// The XKB layout that goes with a console keymap: `uk` → `gb`.
fn layout_for(keymap: &str, map: &str) -> Option<String> {
    let rows = map.lines().filter(|l| !l.trim_start().starts_with('#')).map(|l| l.split_whitespace().collect::<Vec<_>>());
    rows.into_iter().find(|cols| cols.len() >= 4 && cols[0] == keymap).map(|cols| cols[1].to_string())
}

/// Debian's console makes its keymap from an XKB layout itself, at each start.
/// An encrypted disk's question has a copy of it, which Ubuntu takes from the
/// keymap that's saved here.
fn set_console_layout(layout: &str, ctx: &Ctx) -> Result<()> {
    const CONF: &str = "/etc/default/keyboard";
    let conf = format!(
        "# Written by manifest (system.keyboard).\nXKBMODEL=\"pc105\"\nXKBLAYOUT=\"{layout}\"\nXKBVARIANT=\"\"\nXKBOPTIONS=\"\"\nBACKSPACE=\"guess\"\n"
    );
    let changed = !std::fs::read_to_string(CONF).is_ok_and(|old| old == conf);
    ctx.write_root(CONF, &conf)?;
    if changed {
        ctx.shell(
            "rm -f /etc/console-setup/cached_*\n\
             ! command -v setupcon >/dev/null || setupcon --save-only </dev/null || exit 1\n\
             grep -qs '^[^#]' /etc/crypttab || exit 0\n\
             echo '  · rebuilding the initramfs: it asks for the disk passphrase with this layout'\n\
             update-initramfs -u",
            true,
        )?;
    }
    Ok(())
}

/// Set the console (TTY) keymap.
fn set_keymap(keymap: &str, ctx: &Ctx) -> Result<()> {
    println!("  · keymap: {keymap}");
    if ctx.base.apt() {
        return match layout_for(keymap, &read_kbd_model_map()) {
            Some(layout) => set_console_layout(&layout, ctx),
            None => {
                println!("  · no keyboard layout matches the `{keymap}` keymap: the console keeps its own");
                Ok(())
            }
        };
    }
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
    // While an install holds it, it's built later, with this keymap.
    let held = crate::initramfs::held();
    ctx.shell(
        &format!("{held} && exit 0\n\
         if [ -d /etc/dracut.conf.d ]; then\n\
         grep -qs '^[^#]' /etc/crypttab || exit 0\n\
         echo '  · rebuilding the initramfs: it asks for the disk passphrase with this keymap'\n\
         {dracut}\nexit 0\nfi\n\
         command -v mkinitcpio >/dev/null || exit 0\n\
         grep -qsE '^[^#]*encrypt' /etc/mkinitcpio.conf /etc/mkinitcpio.conf.d/*.conf || exit 0\n\
         echo '  · rebuilding the initramfs: it asks for the disk passphrase with this keymap'\n\
         mkinitcpio -P", dracut = crate::initramfs::with_dracut(ctx.base)),
        true,
    )
}

/// Write /etc/hostname and the names for this computer in /etc/hosts, whose
/// other lines are kept.
fn set_hostname(hostname: &str, ctx: &Ctx) -> Result<()> {
    println!("  · hostname: {hostname}");
    ctx.write_root("/etc/hostname", &format!("{hostname}\n"))?;
    let hosts = std::fs::read_to_string("/etc/hosts").unwrap_or_default();
    ctx.write_root("/etc/hosts", &hosts_naming(hostname, &hosts))
}

fn hosts_naming(hostname: &str, hosts: &str) -> String {
    let ours = |line: &&str| {
        let mut words = line.split('#').next().unwrap_or_default().split_whitespace();
        match words.next() {
            Some("127.0.1.1") => true,
            Some("127.0.0.1" | "::1") => words.all(|w| w.starts_with("localhost") || w.starts_with("ip6-")),
            _ => false,
        }
    };
    let rest: Vec<&str> = hosts.lines().filter(|l| !ours(l)).collect();
    let rest = rest.join("\n");
    let names = format!("127.0.0.1\tlocalhost\n::1\t\tlocalhost\n127.0.1.1\t{hostname}.localdomain {hostname}\n");
    if rest.trim().is_empty() {
        names
    } else {
        format!("{names}\n{}\n", rest.trim())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_right_hardware_clock_is_left_alone() {
        assert!(clock_is_right("1798239470\n", "", 1798239471));
        assert!(clock_is_right("1798239470\n", "0.0 0 0.0\n0\nUTC\n", 1798239470));
        assert!(!clock_is_right("1798239470\n", "0.0 0 0.0\n0\nLOCAL\n", 1798239470));
        assert!(!clock_is_right("1798243070\n", "", 1798239470));
        assert!(!clock_is_right("", "", 1798239470));
    }

    #[test]
    fn systemd_accepts_the_line_that_turns_zswap_off() {
        let root = std::env::temp_dir().join(format!("manifest-zswap-{}", std::process::id()));
        let run = || {
            let conf = root.join("zram.conf");
            std::fs::write(&conf, zswap_off()).unwrap();
            std::process::Command::new("systemd-tmpfiles")
                .arg("--create")
                .arg(format!("--root={}", root.display()))
                .arg(&conf)
                .output()
        };
        let enabled = root.join("sys/module/zswap/parameters/enabled");
        std::fs::create_dir_all(&root).unwrap();
        // Not every machine that builds this has systemd.
        if let Ok(without) = run() {
            assert!(without.status.success(), "{without:?}");
            assert!(!enabled.exists());
            std::fs::create_dir_all(enabled.parent().unwrap()).unwrap();
            std::fs::write(&enabled, "Y\n").unwrap();
            let with = run().unwrap();
            assert!(with.status.success(), "{with:?}");
            assert!(std::fs::read_to_string(&enabled).unwrap().starts_with('N'));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn naming_the_computer_keeps_the_other_hosts() {
        let old = "# Static table\n127.0.0.1 localhost\n::1 localhost ip6-localhost\n127.0.1.1 old.localdomain old\n\n\
                   192.168.1.5 nas\n127.0.0.1 ads.example\n";
        let new = hosts_naming("box", old);
        assert_eq!(
            new,
            "127.0.0.1\tlocalhost\n::1\t\tlocalhost\n127.0.1.1\tbox.localdomain box\n\n# Static table\n\n192.168.1.5 nas\n127.0.0.1 ads.example\n"
        );
        assert_eq!(hosts_naming("box", &new), new);
        assert_eq!(hosts_naming("box", "").lines().count(), 3);
    }

    #[test]
    fn a_layout_finds_its_console_keymap() {
        let map = "# comment\nus\t\tus\tpc105\t\t-\tterminate:ctrl_alt_bksp\nuk\t\tgb\tpc105\t\t-\tx\nde-latin1-nodeadkeys\tde\tpc105\tnodeadkeys\tx\nde\t\tde\tpc105\t\t-\tx\n";
        assert_eq!(console_keymap_for("gb", map).as_deref(), Some("uk"));
        assert_eq!(console_keymap_for("de", map).as_deref(), Some("de"));
        assert_eq!(console_keymap_for("xx", map), None);
    }
}
