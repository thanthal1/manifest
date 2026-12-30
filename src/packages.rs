//! The base's package manager, whichever it is.
//!
//! Two kinds of names go in here. What the *engine* needs has one name, Arch's,
//! and the base's own is looked up ([`Base::named`]): [`ensure`], [`has`]. What a
//! *manifest* lists is as the base calls it, and stays that: [`install`].

use crate::base::Base;
use crate::exec::Ctx;
use crate::kernel::Kernel;
use crate::manifest::Manifest;
use crate::snapshot::Moved;
use crate::{apt, dnf, pacman, placement, zypp};
use anyhow::Result;
use std::collections::BTreeMap;

/// Install what the engine needs for a job, if it's missing.
pub fn ensure(packages: &[&str], ctx: &Ctx) -> Result<()> {
    match ctx.base {
        Base::Arch => pacman::ensure(packages, ctx),
        Base::Debian | Base::Ubuntu => apt::ensure(&ctx.base.need(packages)?, ctx),
        Base::Fedora => dnf::ensure(&ctx.base.need(packages)?, ctx),
        Base::OpenSuse => zypp::ensure(&ctx.base.need(packages)?, ctx),
    }
}

/// The command that installs these, for a script that runs later, as root.
pub fn command(packages: &[&str], base: Base) -> String {
    let how = match base {
        Base::Arch => "pacman -S --needed --noconfirm",
        Base::Debian | Base::Ubuntu => "apt-get -y install",
        Base::Fedora => "dnf -y install",
        Base::OpenSuse => "zypper --non-interactive install",
    };
    let names = packages.iter().filter_map(|p| base.named(p)).flatten();
    names.fold(how.to_string(), |line, name| line + " " + name)
}

/// Whether what the engine calls `package` is installed.
pub fn has(package: &str, ctx: &Ctx) -> bool {
    match ctx.base {
        Base::Arch => pacman::missing(&[package], ctx).is_empty(),
        base => !ctx.dry_run && base.named(package).is_some_and(|names| names.iter().all(|n| is_installed(n))),
    }
}

/// Whether a package is installed, by the base's own name for it.
pub fn is_installed(package: &str) -> bool {
    match Base::here() {
        Base::Arch => pacman::missing(&[package], &Ctx::new(false)).is_empty(),
        Base::Debian | Base::Ubuntu => apt::has(package),
        Base::Fedora | Base::OpenSuse => dnf::has(package),
    }
}

/// Everything to install: the kernel, then the `desktop`'s packages, then the
/// manifest's own list, then what the engine itself needs. De-duplicated, first
/// occurrence wins. The kernel's headers join only when something here builds
/// modules with DKMS (see kernel.rs).
///
/// git is the engine's own need: the applied-manifest history and the package
/// snapshots are git repositories, so without it there is no rollback.
pub fn wanted(manifest: &Manifest, kernel: &Kernel, desktop: &[String]) -> Result<Vec<String>> {
    let base = manifest.base.distro;
    let mut needed = vec!["git".to_string()];
    if manifest.system.zram == Some(true) {
        needed.push("zram-generator".to_string());
    }
    if manifest.system.restore_points > Some(0) {
        needed.push("btrfs-progs".to_string());
    }
    needed.extend(crate::gestures::required_packages(&manifest.gestures, manifest.desktop.as_deref()));
    needed.extend(crate::printing::packages(manifest).into_iter().map(String::from));
    let needed = base.need(&needed.iter().map(String::as_str).collect::<Vec<_>>())?;

    let mut pkgs = base.need(&[kernel.package])?;
    for p in desktop.iter().chain(&placement::on_host(manifest)).chain(&needed) {
        if !pkgs.contains(p) {
            pkgs.push(p.clone());
        }
    }
    if crate::kernel::builds_modules(&pkgs) {
        for headers in base.need(&[kernel.headers])? {
            if !pkgs.contains(&headers) {
                pkgs.insert(1, headers);
            }
        }
    }
    Ok(pkgs)
}

/// What an installer leaves out of a new Arch's base for the engine to install:
/// CachyOS has firmware of its own, and Arch's would only be there to be replaced.
/// That's a few hundred megabytes.
pub fn not_in_base(manifest: &Manifest) -> Result<&'static [&'static str]> {
    let kernel = crate::kernel::resolve_bootable(manifest.system.kernel.as_deref())?;
    let theirs = manifest.base.distro == Base::Arch && pacman::extra_repos(manifest, kernel).contains(&"cachyos");
    Ok(if theirs { &["linux-firmware"] } else { &[] })
}

/// Install those of `packages` that are missing, by the base's own names.
pub fn install(packages: &[String], ctx: &Ctx) -> Result<()> {
    match ctx.base {
        Base::Arch => pacman::install(packages, ctx),
        Base::Debian | Base::Ubuntu => apt::install(packages, ctx),
        Base::Fedora => dnf::install(packages, ctx),
        Base::OpenSuse => zypp::install(packages, ctx),
    }
}

/// Have the package manager read the repositories `manifest` asks for. Says
/// where that moved the packages, if `repos.snapshot` changed.
pub fn enable_repos(manifest: &Manifest, kernel: &Kernel, ctx: &Ctx) -> Result<Moved> {
    match ctx.base {
        Base::Arch => pacman::enable_repos(manifest, kernel, ctx),
        Base::Debian | Base::Ubuntu => apt::enable_repos(manifest, ctx),
        Base::Fedora => dnf::enable_repos(manifest, ctx).map(|()| Moved::Not),
        Base::OpenSuse => zypp::enable_repos(manifest, ctx).map(|()| Moved::Not),
    }
}

/// Bring everything to the version those have.
pub fn sync_system(manifest: &Manifest, pinned: bool, moved: Moved, ctx: &Ctx) -> Result<()> {
    match ctx.base {
        Base::Arch => pacman::sync_system(pinned, moved, ctx),
        Base::Debian | Base::Ubuntu => apt::sync_system(pinned, ctx),
        Base::Fedora => dnf::sync_system(manifest, ctx),
        Base::OpenSuse => zypp::update(ctx),
    }
}

/// Refuse, before anything is changed, what this can't install for whoever runs it.
pub fn check_as_root(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    match ctx.base {
        Base::Arch => pacman::check_aur_as_root(manifest, ctx),
        Base::Debian | Base::Ubuntu | Base::Fedora | Base::OpenSuse => Ok(()),
    }
}

/// The version of every installed package.
pub fn versions() -> BTreeMap<String, String> {
    match Base::here() {
        Base::Arch => pacman::versions(),
        Base::Debian | Base::Ubuntu => apt::versions(),
        Base::Fedora | Base::OpenSuse => dnf::versions(),
    }
}

/// Build a system for `manifest` in `root`, on any base but Arch, whose is the
/// installer's to build. `more` are packages by the engine's names, and `cache` is
/// a folder with packages downloaded earlier.
pub fn build(manifest: &Manifest, root: &str, more: &[&str], cache: Option<&str>, ctx: &Ctx) -> Result<()> {
    match manifest.base.distro {
        Base::Arch => anyhow::bail!("the engine doesn't build Arch's base system"),
        Base::Debian | Base::Ubuntu => apt::build(manifest, root, more, cache, ctx),
        Base::Fedora => dnf::build(manifest, root, more, cache, ctx),
        Base::OpenSuse => zypp::build(manifest, root, more, cache, ctx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted_by(json: &str, desktop: &[&str]) -> Vec<String> {
        let kernel = crate::kernel::resolve_bootable(None).unwrap();
        let desktop: Vec<String> = desktop.iter().map(|d| d.to_string()).collect();
        wanted(&Manifest::from_str(json).unwrap(), kernel, &desktop).unwrap()
    }

    #[test]
    fn git_is_always_installed_for_rollback() {
        assert_eq!(wanted_by(r#"{"schema_version":"1.0.0","packages":["htop"]}"#, &["niri"]), ["linux", "niri", "htop", "git"]);
        assert_eq!(wanted_by(r#"{"schema_version":"1.0.0","packages":["git","niri"]}"#, &["niri"]), ["linux", "niri", "git"]);
    }

    #[test]
    fn a_script_installs_with_the_bases_own_command() {
        assert_eq!(command(&["git", "unzip"], Base::Arch), "pacman -S --needed --noconfirm git unzip");
        assert_eq!(command(&["python", "lzip"], Base::Debian), "apt-get -y install python3 lzip");
        assert_eq!(command(&["unzip"], Base::Fedora), "dnf -y install unzip");
        assert_eq!(command(&["git"], Base::OpenSuse), "zypper --non-interactive install git-core");
    }

    #[test]
    fn firmware_is_installed_once() {
        let left = |json: &str| not_in_base(&Manifest::from_str(json).unwrap()).unwrap();
        assert_eq!(left(r#"{"schema_version":"1.0.0","repos":{"cachyos":true}}"#), ["linux-firmware"]);
        assert!(left(r#"{"schema_version":"1.0.0"}"#).is_empty());
        assert!(left(r#"{"schema_version":"1.0.0","base":"debian"}"#).is_empty());
    }

    #[test]
    fn the_engines_names_are_translated_and_the_manifests_are_not() {
        let json = r#"{"schema_version":"1.0.0","base":"debian","packages":["linux","debian:htop","foo-dkms"],"system":{"zram":true}}"#;
        assert_eq!(
            wanted_by(json, &[]),
            ["linux-image-amd64", "linux-headers-amd64", "linux", "htop", "foo-dkms", "git", "systemd-zram-generator"]
        );
    }
}
