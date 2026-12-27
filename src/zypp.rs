//! Packages on an openSUSE base: zypper's repositories, installing, updating,
//! going back. What [`crate::apt`] is to Debian; [`crate::packages`] picks
//! between them. What only rpm is asked is the same as Fedora's ([`crate::dnf`]).
//!
//! It's Tumbleweed, which only rolls. The engine writes its repository file
//! whole, from `base`, and `repos.custom` to one of its own. So a repository
//! that's gone from the manifest is gone from the system.

use crate::base::{Base, Spec};
use crate::dnf::{custom_repos, key_file, names_commands, read_custom, versions, KEYS};
use crate::exec::{quote, Ctx, GET};
use crate::manifest::{CustomRepo, Manifest};
use crate::strata::retried;
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// What the only edition there is so far is called.
pub const EDITION: &str = "tumbleweed";
const SERVER: &str = "https://download.opensuse.org";
/// A copy of the whole of each of the last few weeks' editions.
const HISTORY: &str = "https://download.opensuse.org/history";

const REPOS: &str = "/etc/zypp/repos.d/opensuse.repo";
const CUSTOM: &str = "/etc/zypp/repos.d/manifest.repo";
/// The packages `manifest pin-versions` locked, a line for each.
const PIN: &str = "/etc/zypp/manifest-pin";
/// The packages that came along with others.
const CAME_ALONG: &str = "/var/lib/zypp/AutoInstalled";

/// `z` is zypper for a script: it asks nothing. From 100 on its codes aren't
/// failures, but news: that a restart would be good, or that a package's own
/// script failed, which it said. Except that a repository was left out.
const Z: &str = "z() { LC_ALL=C.UTF-8 ZYPP_LOCK_TIMEOUT=600 zypper --non-interactive \"$@\"; s=$?; \
    case $s in 0|100|101|102|103|107) ;; *) return $s ;; esac; }; ";

/// While a new system is installed, one step for all packages instead of one for
/// each. zypper has it, but not yet as what it does by itself, so a system that's in
/// use is left with that.
const AT_ONCE: &str = "export ZYPP_SINGLE_RPMTRANS=1; ";

/// What a new system starts with, before anything a manifest asks for: enough to
/// start, to be online and for the engine to run in. By openSUSE's names.
pub const BASE_PACKAGES: &[&str] = &[
    "openSUSE-release", "openSUSE-build-key", "zypper", "systemd", "udev", "dracut", "dbus-broker", "polkit", "sudo",
    "system-group-wheel", "ca-certificates-mozilla", "curl", "git-core", "glibc-locale", "kbd", "kbd-legacy", "timezone",
    "kmod", "iproute2", "iputils", "less", "nano", "man", "bash-completion", "pciutils", "usbutils", "xz", "zstd",
    "util-linux", "util-linux-systemd", "procps", "shadow", "hostname", "which", "findutils", "tar", "gawk", "diffutils",
    "gzip", "dosfstools", "e2fsprogs", "fuse3",
];

// ---------------------------------------------------------------------------
// Where packages come from
// ---------------------------------------------------------------------------

fn server(spec: &Spec) -> &str {
    spec.mirror.as_deref().unwrap_or(SERVER).trim_end_matches('/')
}

/// The parts of Tumbleweed. The last has the few fixes that can't wait for the
/// next edition.
const PARTS: &[(&str, &str)] = &[("oss", "tumbleweed/repo/oss"), ("non-oss", "tumbleweed/repo/non-oss"), ("update", "update/tumbleweed")];

fn repos(spec: &Spec, key: &str) -> String {
    let mut out = String::from("# Written by manifest (base). Changes here are lost: edit the manifest.\n");
    for (id, path) in PARTS {
        out.push_str(&format!(
            "\n[{id}]\nname=openSUSE Tumbleweed {id}\nbaseurl={}/{path}/\nenabled=1\nautorefresh=1\ngpgcheck=1\ngpgkey=file://{key}\n",
            server(spec)
        ));
    }
    out
}

/// Where the engine puts openSUSE's key, which comes in a package whose files have
/// other names with each new one.
const ITS_KEY: &str = "/etc/pki/rpm-gpg/RPM-GPG-KEY-openSUSE-Tumbleweed";

/// Write where packages come from.
pub fn enable_repos(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    println!("  · openSUSE Tumbleweed");
    ctx.write_root(REPOS, &repos(&manifest.base, ITS_KEY))?;
    let ours: Vec<&CustomRepo> = manifest.repos.custom.iter().filter(|r| r.base == Base::OpenSuse).collect();
    ctx.sudo("rm", &["-rf", KEYS, CUSTOM])?;
    if ours.is_empty() {
        return Ok(());
    }
    ctx.sudo("mkdir", &["-p", KEYS])?;
    for r in &ours {
        println!("  · repository {}: {}", r.name, r.server);
        let key = key_file(&r.name);
        ctx.write_root(&key, &r.key)?;
        // zypper would ask whether it's to be trusted.
        ctx.sudo("rpm", &["--import", &key])?;
    }
    ctx.write_root(CUSTOM, &custom_repos(&ours))
}

/// The repositories this system has from a manifest.
pub fn custom() -> Vec<CustomRepo> {
    let file = std::fs::read_to_string(CUSTOM).unwrap_or_default();
    read_custom(&file, Base::OpenSuse, |name| std::fs::read_to_string(key_file(name)).unwrap_or_default())
}

/// [`names_commands`] for everything an install could use, for [`crate::lookup`].
pub fn list_commands(manifest: &Manifest) -> Vec<String> {
    let mut places: Vec<String> =
        PARTS.iter().map(|(_, path)| quote(&format!("{}/{path}", server(&manifest.base)))).collect();
    let ours = manifest.repos.custom.iter().filter(|r| r.base == Base::OpenSuse);
    places.extend(ours.map(|r| quote(r.server.trim_end_matches('/'))));
    names_commands(&places)
}

// ---------------------------------------------------------------------------
// Installing and updating
// ---------------------------------------------------------------------------

/// Everything as the newest edition has it, which is how Tumbleweed is updated.
pub fn update(ctx: &Ctx) -> Result<()> {
    ctx.shell_packages(&retried(&format!("{Z}z refresh && z dist-upgrade --auto-agree-with-licenses")))
}

/// Install these, by openSUSE's names, and have them down as asked for: zypper
/// leaves one that's there already as it was.
pub fn install(packages: &[String], ctx: &Ctx) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    let wanted = packages.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    // Tumbleweed's lists change every day, and then name packages that the ones here don't.
    let how = if ctx.before_bedrock { AT_ONCE } else { "" };
    ctx.shell_packages(&retried(&format!("{how}{Z}z install --auto-agree-with-licenses {wanted} || {{ z refresh --force; false; }}")))?;
    ctx.shell(
        &format!(
            "[ -e {CAME_ALONG} ] || exit 0\nn=$(mktemp)\nprintf '%s\\n' {wanted} | grep -vxFf - {CAME_ALONG} > \"$n\"\n\
             cmp -s \"$n\" {CAME_ALONG} || cat \"$n\" > {CAME_ALONG}\nrm -f \"$n\""
        ),
        true,
    )
}

/// Install those that are missing, without asking for root if none are.
pub fn ensure(packages: &[String], ctx: &Ctx) -> Result<()> {
    let missing: Vec<String> = packages.iter().filter(|p| ctx.dry_run || !crate::dnf::has(p)).cloned().collect();
    if missing.is_empty() {
        println!("  · already installed: {}", packages.join(", "));
        return Ok(());
    }
    install(&missing, ctx)
}

// ---------------------------------------------------------------------------
// What's installed
// ---------------------------------------------------------------------------

/// The packages somebody asked for, rather than came along.
pub fn asked_for() -> Vec<String> {
    let along = std::fs::read_to_string(CAME_ALONG).unwrap_or_default();
    let along: BTreeSet<&str> = along.lines().collect();
    versions().into_keys().filter(|name| !along.contains(name.as_str())).collect()
}

/// What the engine put there for a base system: not anyone's choice.
pub fn brought() -> Vec<String> {
    let firmware = Base::OpenSuse.need(&["linux", "linux-firmware", "linux-headers", "intel-ucode", "amd-ucode", "systemd-boot", "grub"]);
    let mut out: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    out.extend(firmware.unwrap_or_default());
    // zypper itself counts the C library as asked for, as soon as it changes anything.
    out.extend(["glibc", "grub2-x86_64-efi", "grub2-i386-pc", "btrfsprogs", "efibootmgr", crate::export::ENGINE].map(String::from));
    out
}

// ---------------------------------------------------------------------------
// What zypper runs
// ---------------------------------------------------------------------------

/// Where libzypp looks for programs to tell what it's about to do and has done.
const PLUGIN: &str = "/usr/lib/zypp/plugins/commit/95-manifest";

/// Such a program: the engine, as long as it's there.
pub(crate) fn plugin(job: &str, exe: &str) -> String {
    format!("[ -x {exe} ] && exec {exe} __zypp-plugin {job}\n# Without it, only say that each message came.\nexec sed -zu 's/.*/ACK\\n\\n/'\n")
}

/// Have the packages and their versions noted whenever they change.
pub fn track(ctx: &Ctx) -> Result<()> {
    if Path::new(PLUGIN).exists() {
        return Ok(());
    }
    let text = format!("#!/bin/sh\n# Managed by manifest: notes the packages when they've changed.\n{}", plugin("noted", &crate::pkglock::hook_exe()));
    ctx.write_root(PLUGIN, &text)?;
    ctx.sudo("chmod", &["755", PLUGIN])
}

/// Talk to libzypp, which started this as one of its programs. A message is a
/// word, lines that say what's in it, and that, up to a zero byte. Each wants an
/// answer the same way.
pub fn talk(job: &str) -> Result<()> {
    let (mut from, mut to) = (std::io::stdin().lock(), std::io::stdout().lock());
    let mut message = Vec::new();
    let mut byte = [0];
    while from.read(&mut byte)? == 1 {
        if byte[0] != 0 {
            message.push(byte[0]);
            continue;
        }
        let text = String::from_utf8_lossy(&message).into_owned();
        message.clear();
        let text = text.trim_start();
        let word = text.lines().next().unwrap_or_default();
        let runs: &[&[&str]] = match (job, word) {
            ("restore-point", "COMMITBEGIN") if replaces(text, &versions()) => &[&["restore-points", "before-packages"]],
            ("noted", "COMMITEND") => &[&["export", "--output", "/etc/manifest-os/system.json"], &["snapshot-packages"]],
            _ => &[],
        };
        // Never a reason for zypper to stop. What they print isn't an answer.
        for args in runs {
            let _ = Command::new(std::env::current_exe()?).args(*args).stdin(Stdio::null()).stdout(Stdio::null()).status();
        }
        if job == "noted" && word == "COMMITEND" {
            crate::esp::copy_now();
        }
        to.write_all(b"ACK\n\n\0")?;
        to.flush()?;
        if word == "_DISCONNECT" {
            break;
        }
    }
    Ok(())
}

/// Whether what libzypp is about to do changes something that's there, rather
/// than only adds to it. A kernel goes beside the old one, but it's the one that
/// starts.
fn replaces(message: &str, has: &BTreeMap<String, String>) -> bool {
    let Some(body) = message.find("\n\n").and_then(|at| serde_json::from_str::<Value>(&message[at..]).ok()) else {
        return true; // Better one too many.
    };
    let steps = body["TransactionStepList"].as_array().cloned().unwrap_or_default();
    steps.iter().any(|step| match step["type"].as_str() {
        None | Some("?") => false,
        Some("-") => true,
        Some(_) => step["solvable"]["n"].as_str().is_some_and(|name| has.contains_key(name) || name.starts_with("kernel-default")),
    })
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

pub fn pinned() -> bool {
    Path::new(PIN).exists()
}

/// Keep every package at the version it has, with zypper's own locks. New ones
/// can still be installed.
pub fn set_pin(on: bool, ctx: &Ctx) -> Result<()> {
    if on {
        let names: Vec<String> = versions().into_keys().map(|n| n.trim_end_matches(".i586").to_string()).collect();
        ctx.write_root(PIN, &(names.join("\n") + "\n"))?;
    } else if !pinned() {
        return Ok(());
    }
    let what = if on { "addlock" } else { "removelock" };
    ctx.shell(&format!("{Z}z --quiet {what} $(cat {PIN}) >/dev/null"), true)?;
    if on { Ok(()) } else { ctx.sudo("rm", &["-f", PIN]) }
}

/// Where the files of those of `packages`, with a version each, still are.
/// Tumbleweed itself only has the newest, so it's the last weeks' editions.
pub fn available(packages: &[(String, String)], ctx: &Ctx) -> Result<BTreeMap<String, String>> {
    let list = ctx.output(false, "sh", &["-c", &format!("{GET} --retry 3 {HISTORY}/ | grep -oE '\\b20[0-9]{{6}}\\b' | sort -ru")])?;
    let mut out = BTreeMap::new();
    for day in list.lines() {
        if out.len() == packages.len() {
            break;
        }
        println!("  · looking in the edition of {day}");
        for (_, path) in &PARTS[..2] {
            let place = format!("{HISTORY}/{day}/{path}");
            let files = ctx.output(
                false,
                "sh",
                &["-c", &format!(
                    "f=$({GET} --retry 3 {place}/repodata/repomd.xml | grep -o 'repodata/[^\"]*primary.xml.zst' | head -n1)\n\
                     [ -n \"$f\" ] || exit 0\n{GET} --retry 3 \"{place}/$f\" | zstd -dc | grep -o '<location href=\"[^\"]*' | cut -d'\"' -f2"
                )],
            )?;
            for (name, file) in found(packages, &files) {
                out.entry(name).or_insert_with(|| format!("{place}/{file}"));
            }
        }
    }
    Ok(out)
}

/// Those of `packages` that are among these files.
fn found(packages: &[(String, String)], files: &str) -> Vec<(String, String)> {
    let files: BTreeMap<&str, &str> = files.lines().map(|f| (f.rsplit('/').next().unwrap_or(f), f)).collect();
    let of = |(name, version): &(String, String)| {
        // The epoch isn't in a file's name.
        let version = version.split_once(':').map_or(version.as_str(), |(_, v)| v);
        let names = match name.strip_suffix(".i586") {
            Some(bare) => vec![format!("{bare}-{version}.i586.rpm")],
            None => vec![format!("{name}-{version}.x86_64.rpm"), format!("{name}-{version}.noarch.rpm")],
        };
        names.iter().find_map(|n| files.get(n.as_str())).map(|file| (name.clone(), file.to_string()))
    };
    packages.iter().filter_map(of).collect()
}

/// Put these files' versions in place of what's installed.
pub fn go_back(files: &[String], ctx: &Ctx) -> Result<()> {
    let pinned = pinned();
    if pinned {
        set_pin(false, ctx)?;
    }
    let wanted = files.iter().map(|f| quote(f)).collect::<Vec<_>>().join(" ");
    let done = ctx.shell(&retried(&format!("{Z}z install --oldpackage --auto-agree-with-licenses {wanted}")), true);
    let mut kernel = files.iter().filter_map(|f| f.rsplit('/').next()?.strip_prefix("kernel-default-")?.strip_suffix(".x86_64.rpm"));
    if let (Ok(()), Some(kept)) = (&done, kernel.find(|v| v.starts_with(|c: char| c.is_ascii_digit()))) {
        // The newest one starts, and it's beside the one asked for rather than
        // replaced by it.
        ctx.shell(
            &format!(
                "{Z}for v in $(rpm -q --qf '%{{VERSION}}-%{{RELEASE}}\\n' kernel-default | {{ cat; echo {kept}; }} | sort -uV | sed '0,/^{}$/d'); do\n\
                 z remove \"kernel-default=$v\" || exit 1\ndone",
                kept.replace('.', "\\."),
                kept = quote(kept)
            ),
            true,
        )?;
    }
    if pinned {
        set_pin(true, ctx)?;
    }
    done
}

// ---------------------------------------------------------------------------
// A new system
// ---------------------------------------------------------------------------

/// openSUSE's key, on another distro.
const KEYRING: &str = "/usr/share/distribution-gpg-keys/opensuse/RPM-GPG-KEY-openSUSE-Tumbleweed";
/// While this is there, openSUSE's packages build no startup image: it's how its
/// own image builder says that the system isn't whole yet.
pub const HELD: &str = "/.buildenv";

/// What openSUSE's rpm knows and another distro's doesn't: some of its packages'
/// scripts fail without, and its own rpm has its notes in another place and form.
const MACROS: &str = "%_firmwaredir /usr/lib/firmware\n%_dbpath /usr/lib/sysimage/rpm\n%_db_backend ndb\n";

/// Build an openSUSE for `manifest` in `root`, which is empty and mounted where it
/// will be: a kernel, what it starts with, `more` packages (by the engine's
/// names) and nothing the manifest is about yet. For an installer. Runs on any
/// distro that has dnf5, which reads the same repositories, and openSUSE's key
/// (`distribution-gpg-keys`).
///
/// `cache` is a folder with packages downloaded earlier, which dnf adds to.
pub fn build(manifest: &Manifest, root: &str, more: &[&str], cache: Option<&str>, ctx: &Ctx) -> Result<()> {
    let spec = &manifest.base;
    if !ctx.dry_run && !Path::new(KEYRING).exists() {
        bail!("{KEYRING} isn't there, so openSUSE's packages can't be checked");
    }
    let mut wanted: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    wanted.extend(Base::OpenSuse.need(&["linux", "linux-firmware"])?);
    wanted.extend(Base::OpenSuse.need(more)?);
    let list = wanted.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    ctx.write_root(&format!("{root}{HELD}"), "")?;
    ctx.write_root(&format!("{root}/etc/dracut.conf.d/manifest.conf"), crate::dnf::DRACUT)?;
    // None of its packages brings one, and without it arch-chroot gives it no network.
    ctx.write_root(&format!("{root}/etc/resolv.conf"), "")?;
    let from = "/run/manifest-opensuse";
    ctx.write_root(&format!("{from}/opensuse.repo"), &repos(spec, KEYRING))?;
    ctx.write_root(&format!("{from}/.rpmmacros"), MACROS)?;
    let its_own = format!("{root}/var/cache/manifest-build");
    let inside = format!(
        "mkdir -p {cache}\nHOME={from} LC_ALL=C.UTF-8 dnf5 -y --installroot=\"$R\" --use-host-config --releasever=1 --setopt=reposdir={from} \
         --setopt=cachedir={cache} --setopt=keepcache=True --setopt=install_weak_deps=False install {list}",
        cache = quote(cache.unwrap_or(&its_own)),
    );
    ctx.shell_unsynced(&retried(&crate::strata::with_folders(root, &inside))).context("installing openSUSE's base system")?;
    // dnf's own notes go, and zypper gets its kind: what came along.
    let along = format!(
        "mkdir -p \"$R/var/lib/zypp\"\nprintf '%s\\n' {list} > \"$R/run/asked\"\n\
         chroot \"$R\" rpm -qa --qf '%{{NAME}}\\n' | sort -u | grep -vxFf \"$R/run/asked\" | grep -vx gpg-pubkey > \"$R{CAME_ALONG}\""
    );
    ctx.shell(&crate::strata::with_folders(root, &along), true)?;
    ctx.sudo("rm", &["-rf", from, &its_own, &format!("{root}/usr/lib/sysimage/libdnf5")])?;
    ctx.sudo("install", &["-Dm644", KEYRING, &format!("{root}{ITS_KEY}")])?;
    ctx.write_root(&format!("{root}{REPOS}"), &repos(spec, ITS_KEY))?;
    ctx.shell(&crate::strata::with_folders(root, &format!("chroot \"$R\" rpm --import {ITS_KEY}")), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_opensuses_packages_come_from() {
        let spec = |mirror: Option<&str>| Spec { distro: Base::OpenSuse, suite: None, mirror: mirror.map(String::from) };
        let plain = repos(&spec(None), ITS_KEY);
        assert!(plain.contains("baseurl=https://download.opensuse.org/tumbleweed/repo/oss/\n"), "{plain}");
        assert_eq!((plain.matches("gpgcheck=1").count(), plain.matches("[").count()), (3, 3));
        assert!(repos(&spec(Some("http://near/suse/")), ITS_KEY).contains("baseurl=http://near/suse/update/tumbleweed/\n"));
    }

    #[test]
    fn only_a_change_to_what_is_there_wants_a_restore_point() {
        let has = BTreeMap::from([("curl".to_string(), "8".to_string())]);
        let begin = |steps: &str| format!("COMMITBEGIN\ncontent-length:5\n\n{{\"TransactionStepList\":[{steps}]}}");
        let step = |kind: &str, name: &str| format!(r#"{{"type":"{kind}","stage":"?","solvable":{{"n":"{name}"}}}}"#);
        assert!(!replaces(&begin(&step("+", "tree")), &has));
        assert!(replaces(&begin(&step("+", "curl")), &has));
        assert!(replaces(&begin(&step("-", "tree")), &has));
        assert!(replaces(&begin(&step("M", "kernel-default")), &has));
        assert!(!replaces(&begin(r#"{"solvable":{"n":"curl"}}"#), &has));
        assert!(replaces("COMMITBEGIN\n\nnot json", &has));
    }

    #[test]
    fn a_version_is_found_by_its_files_name() {
        let packages: Vec<(String, String)> =
            [("curl", "8.21.0-1.1"), ("NetworkManager", "1:1.58-2.1"), ("tz", "1-1"), ("libz1.i586", "1.3-1")].map(|(a, b)| (a.into(), b.into())).into();
        let files = "x86_64/curl-8.21.0-1.1.x86_64.rpm\nx86_64/curl-devel-8.21.0-1.1.x86_64.rpm\nx86_64/NetworkManager-1.58-2.1.x86_64.rpm\nnoarch/tz-1-1.noarch.rpm\ni586/libz1-1.3-1.i586.rpm\n";
        assert_eq!(found(&packages, files).len(), 4);
        assert!(found(&packages, "x86_64/curl-8.21.0-1.2.x86_64.rpm").is_empty());
    }
}
