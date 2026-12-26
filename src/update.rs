//! `manifest update` — one command to update **everything** on the system, across
//! every package source ManifestOS manages: the Arch host (official repos + AUR),
//! each foreign-distro **stratum** via its own package manager, Bedrock Linux
//! itself, Flatpak apps, and the Waydroid Android image. A thin orchestrator,
//! like the rest of the engine: it just drives each ecosystem's standard update
//! tool.

use crate::base::Base;
use crate::brl;
use crate::exec::Ctx;
use crate::pacman::{with_builds, with_retries, TRIES};
use crate::strata;
use anyhow::{bail, Result};
use std::path::Path;

const STRATA_ROOT: &str = "/strata";
const LIBEXEC_DIR: &str = "/strata/.libexec";
const BEDROCK_RELEASE: &str = "/bedrock/etc/bedrock-release";

/// Update every source, each on its own: a mirror that's down for one distro
/// doesn't keep the security fixes of the others away. The error at the end
/// names those that failed.
pub fn run(ctx: &Ctx) -> Result<()> {
    crate::restore::before("updating", ctx);
    let mut failed = Vec::new();
    let mut part = |name: &str, result: Result<()>| {
        if result.is_err() {
            println!("  · {name} couldn't be updated; what it said is above");
            failed.push(name.to_string());
        }
    };
    part(ctx.base.name(), update_host(ctx));
    for (name, distro) in installed() {
        part(&name, update_stratum(&name, &distro, ctx));
    }
    let bedrock = std::fs::read_to_string(BEDROCK_RELEASE).ok();
    if brl::running() {
        println!("\n== Bedrock Linux ==");
        // It checks the update's signature itself.
        part("Bedrock Linux", ctx.sudo(brl::BRL, &["update"]));
    }
    part("Flatpak", update_flatpak(ctx));
    part("Android", update_android(ctx));

    if let Some(setup) = crate::follow::with_update(ctx) {
        part("your setup", setup);
    }

    if kernel_replaced() || std::fs::read_to_string(BEDROCK_RELEASE).ok() != bedrock {
        println!("\n→ Restart the computer to finish the update.");
    }
    if !failed.is_empty() {
        bail!("not everything could be updated: {}. The rest is; run `manifest update` again later for these.", failed.join(", "));
    }
    println!("\n✓ update complete");
    Ok(())
}

/// Whether the kernel that's running was updated or removed: its modules are
/// gone then, so anything not loaded yet (a USB stick, a VPN) fails until the
/// next start.
pub(crate) fn kernel_replaced() -> bool {
    match Base::here() {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::kernel_replaced(),
        Base::Fedora | Base::OpenSuse => return crate::dnf::kernel_replaced(),
    }
    std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .is_ok_and(|r| Path::new("/usr/lib/modules").is_dir() && !Path::new("/usr/lib/modules").join(r.trim()).exists())
}

/// The base. On Arch, `paru -Syu` when paru is present (covers official repos **and**
/// the AUR in one pass), else plain `pacman -Syu`.
fn update_host(ctx: &Ctx) -> Result<()> {
    println!("== {} ==", ctx.base.name());
    match ctx.base {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::update(ctx),
        Base::Fedora => return crate::dnf::update(ctx),
        Base::OpenSuse => return crate::zypp::update(ctx),
    }
    if let Some(date) = crate::snapshot::current() {
        // Nor the AUR, whose newest is made for Arch's newest.
        println!("{}", crate::snapshot::about(&date));
        let rolling = crate::snapshot::rolling();
        // The newest of those that roll are fetched by what set them up.
        if let Some(m) = crate::history::current().filter(|m| m.repos.snapshot.as_ref() == Some(&date)) {
            crate::snapshot::apply(&m, ctx)?;
        }
        println!("Packages that aren't of that day:");
        ctx.shell(&with_retries("pacman -Syu --noconfirm --disable-download-timeout", TRIES), true)?;
        let foreign = ctx.output(false, "pacman", &["-Qqm"]).unwrap_or_default();
        let aur: Vec<&str> = foreign.lines().filter(|p| rolling.iter().any(|r| r == p)).collect();
        if aur.is_empty() || !ctx.check("sh", &["-c", "command -v paru"]) {
            return Ok(());
        }
        let aur = format!("paru -S --needed --noconfirm --disable-download-timeout {}", aur.join(" "));
        return ctx.shell(&with_builds(&aur), false);
    }
    // Arch's packagers' keys first. On a system that wasn't updated for months,
    // new packages are signed by people it doesn't know yet, and all are refused.
    ctx.shell(&with_retries("pacman -Sy --needed --noconfirm --disable-download-timeout archlinux-keyring", TRIES), true)?;
    if ctx.check("sh", &["-c", "command -v paru"]) {
        // paru runs as the user and escalates for the pacman half itself.
        ctx.shell(&with_builds("paru -Syu --noconfirm --disable-download-timeout"), false)
    } else {
        ctx.shell(&with_retries("pacman -Syu --noconfirm --disable-download-timeout", TRIES), true)
    }
}

/// Every stratum besides the host, with its distro. Read from the rootfs's
/// `os-release`, so this needs no manifest and works for anything bootstrapped
/// by hand too.
fn installed() -> Vec<(String, String)> {
    if brl::running() {
        brl::others().into_iter().map(|(name, root)| (name, read_distro_id(&root).unwrap_or_default())).collect()
    } else {
        installed_strata()
    }
}

/// A stratum, with **its own** package manager.
fn update_stratum(name: &str, distro: &str, ctx: &Ctx) -> Result<()> {
    let Some(cmd) = upgrade_cmd(distro) else {
        println!("\n== {name} ({distro}): no known updater, skipping ==");
        return Ok(());
    };
    println!("\n== {name} ({distro}) ==");
    if brl::running() {
        return ctx.shell(&strata::retried(&brl::inside(name, cmd)), true);
    }
    // The root-mode enter-helper needs root to unshare+chroot; `root: true`
    // prefixes sudo. The stratum's own pkg manager then runs inside it.
    strata::refresh_enter_helper(name, ctx)?;
    let helper = format!("{LIBEXEC_DIR}/enter-{name}");
    ctx.shell(&strata::retried(&format!("{helper} root sh -c {}", shq(cmd))), true)
}

/// System Flatpak apps, if flatpak is installed.
fn update_flatpak(ctx: &Ctx) -> Result<()> {
    if !ctx.check("flatpak", &["--version"]) {
        return Ok(());
    }
    println!("\n== Flatpak apps ==");
    ctx.sudo("flatpak", &["update", "--system", "-y", "--noninteractive"])
}

/// The Waydroid Android image, if Waydroid is set up. `waydroid upgrade` only
/// pulls a new image when there is one; best-effort so a failure (e.g. no session
/// available) never fails the whole update.
fn update_android(ctx: &Ctx) -> Result<()> {
    if !ctx.check("sh", &["-c", "command -v waydroid && test -f /var/lib/waydroid/waydroid.cfg"]) {
        return Ok(());
    }
    println!("\n== Android (Waydroid image) ==");
    ctx.shell("waydroid upgrade 2>/dev/null || true", true)
}

/// Discover installed strata: subdirectories of `/strata` (skipping the `.bin` /
/// `.libexec` control dirs) that have a matching enter-helper, paired with the
/// distro `ID` from their `os-release`.
fn installed_strata() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(STRATA_ROOT) else {
        return out;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue; // .bin / .libexec
        }
        let root = e.path();
        if !root.is_dir() {
            continue;
        }
        if !Path::new(&format!("{LIBEXEC_DIR}/enter-{name}")).exists() {
            continue; // not a real, exposed stratum
        }
        let distro = read_distro_id(&root).unwrap_or_default();
        out.push((name, distro));
    }
    out.sort();
    out
}

/// Read `ID=` from a rootfs's `etc/os-release`.
fn read_distro_id(root: &Path) -> Option<String> {
    let os = std::fs::read_to_string(root.join("etc/os-release")).ok()?;
    os.lines().find_map(|l| {
        l.strip_prefix("ID=")
            .map(|v| v.trim().trim_matches('"').to_ascii_lowercase())
    })
}

/// The in-stratum "update + upgrade" command for a distro. Pure — unit-tested.
fn upgrade_cmd(distro: &str) -> Option<&'static str> {
    match distro {
        "debian" | "ubuntu" | "devuan" => {
            Some("apt-get update && DEBIAN_FRONTEND=noninteractive apt-get -y upgrade")
        }
        "fedora" | "centos" => Some("dnf -y upgrade"),
        "arch" => Some("pacman -Syu --noconfirm"),
        "void" => Some("xbps-install -Syu xbps && xbps-install -Syu"),
        d if d.starts_with("opensuse") => Some("zypper --non-interactive dist-upgrade"),
        "alpine" => Some("apk update && apk upgrade"),
        _ => None,
    }
}

/// Minimal single-quote shell escaping.
fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_cmd_covers_the_four_distros() {
        assert!(upgrade_cmd("debian").unwrap().contains("apt-get"));
        assert!(upgrade_cmd("ubuntu").unwrap().contains("apt-get"));
        assert_eq!(upgrade_cmd("fedora"), Some("dnf -y upgrade"));
        assert!(upgrade_cmd("alpine").unwrap().contains("apk upgrade"));
        assert_eq!(upgrade_cmd("gentoo"), None);
    }

    #[test]
    fn shq_wraps_and_escapes() {
        assert_eq!(shq("apk update && apk upgrade"), "'apk update && apk upgrade'");
        assert_eq!(shq("a'b"), "'a'\\''b'");
    }

    #[test]
    fn read_distro_id_parses_os_release() {
        let dir = std::env::temp_dir().join(format!("mos-upd-test-{}", std::process::id()));
        let etc = dir.join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::write(etc.join("os-release"), "NAME=\"Debian\"\nID=debian\nVERSION_ID=\"12\"\n").unwrap();
        assert_eq!(read_distro_id(&dir).as_deref(), Some("debian"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
