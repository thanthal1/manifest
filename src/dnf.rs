//! Packages on a Fedora base: dnf's repositories, installing, updating, going
//! back. What [`crate::apt`] is to Debian; [`crate::packages`] picks between them.
//!
//! The engine writes Fedora's two repository files whole, from `base`, and
//! `repos.custom` to one of its own. So a repository that's gone from the
//! manifest is gone from the system.

use crate::base::{Base, Spec};
use crate::exec::{quote, Ctx, GET};
use crate::manifest::{CustomRepo, Manifest};
use crate::strata::retried;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// The release a new system gets when the manifest doesn't say.
pub const RELEASE: &str = "45";
/// Fedora's own server, for what has to come from one place. Packages come from
/// a mirror near by, which its metalink picks.
const SERVER: &str = "https://dl.fedoraproject.org/pub/fedora/linux";

/// Since 45, Fedora has its own in /usr/share/dnf5/repos.d. dnf reads this folder
/// first, and of two repositories with one name only the first counts: this one.
const REPOS: &str = "/etc/yum.repos.d/fedora.repo";
/// The other file Fedora has, up to 44 in this folder and read before the first
/// one: what it's for is in that one too.
const UPDATES: &str = "/etc/yum.repos.d/fedora-updates.repo";
const CUSTOM: &str = "/etc/yum.repos.d/manifest.repo";
/// The keys of `repos.custom`, a file for each.
pub(crate) const KEYS: &str = "/etc/pki/rpm-gpg/manifest";
/// Holds every package at its version (`manifest pin-versions`).
const PIN: &str = "/etc/dnf/versionlock.toml";
const PIN_MARK: &str = "# Written by `manifest pin-versions`.";
/// Every update there was, where the usual repository has only the newest.
const ARCHIVE: &str = "updates-archive";

/// dnf for a script: it asks nothing.
const DNF: &str = "LC_ALL=C.UTF-8 dnf5 -y";

/// What a new system starts with, before anything a manifest asks for: enough to
/// start, to be online and for the engine to run in. By Fedora's names.
pub const BASE_PACKAGES: &[&str] = &[
    "fedora-release", "fedora-repos", "kernel", "dracut", "systemd", "systemd-udev", "systemd-pam", "systemd-resolved",
    "dbus-broker", "polkit", "sudo", "passwd", "ca-certificates", "curl", "git-core", "dnf5", "libdnf5-plugin-actions",
    "glibc-langpack-en", "kbd", "kbd-legacy", "tzdata", "kmod", "iproute", "iputils", "less", "nano", "man-db", "bash-completion",
    "pciutils", "usbutils", "xz", "zstd", "util-linux", "procps-ng", "shadow-utils", "hostname", "which", "findutils", "tar",
    "gawk", "diffutils", "gzip",
    "dosfstools", "e2fsprogs", "fuse3",
];

// ---------------------------------------------------------------------------
// Where packages come from
// ---------------------------------------------------------------------------

/// Fedora's repositories in `release`. Its archive is there but switched off: only
/// going back needs it.
fn repos(spec: &Spec, release: &str, keys: &str) -> String {
    let near = |name: &str, path: &str| match &spec.mirror {
        Some(m) => format!("baseurl={}/{path}", m.trim_end_matches('/')),
        None => format!("metalink=https://mirrors.fedoraproject.org/metalink?repo={name}&arch=x86_64"),
    };
    let places = [
        ("fedora", format!("Fedora {release}"), 1, near(&format!("fedora-{release}"), &format!("releases/{release}/Everything/x86_64/os/"))),
        ("updates", format!("Fedora {release} updates"), 1, near(&format!("updates-released-f{release}"), &format!("updates/{release}/Everything/x86_64/"))),
        (
            ARCHIVE,
            format!("Every update of Fedora {release}"),
            0,
            format!("baseurl=https://fedoraproject-updates-archive.fedoraproject.org/fedora/{release}/x86_64/"),
        ),
    ];
    let mut out = String::from("# Written by manifest (base). Changes here are lost: edit the manifest.\n");
    for (id, name, enabled, from) in places {
        out.push_str(&format!(
            "\n[{id}]\nname={name}\n{from}\nenabled={enabled}\ngpgcheck=1\nskip_if_unavailable=False\n\
             gpgkey=file://{keys}/{}\n",
            key_of(release)
        ));
    }
    out
}

/// Where Fedora itself has its keys: since 45, and before. An updated 44 has both.
const ITS_KEYS: [&str; 2] = ["/usr/share/pki/rpm-gpg", "/etc/pki/rpm-gpg"];

/// The file with the key that `release` is signed with.
fn key_of(release: &str) -> String {
    format!("RPM-GPG-KEY-fedora-{release}-primary")
}

/// Which of [`ITS_KEYS`] has the key of `release` on the system in `root`. That's
/// up to the release it is now, not the one it's moving to: each has the keys of
/// the next ones too.
fn its_keys(root: &Path, release: &str) -> &'static str {
    let has = |dir: &&str| root.join(dir.trim_start_matches('/')).join(key_of(release)).exists();
    ITS_KEYS.into_iter().find(has).unwrap_or(ITS_KEYS[0])
}

/// Write Fedora's own two files for the system in `root`, `/` or a new one's.
fn write_repos(spec: &Spec, release: &str, root: &str, ctx: &Ctx) -> Result<()> {
    let at = |path: &str| format!("{}{path}", root.trim_end_matches('/'));
    ctx.write_root(&at(REPOS), &repos(spec, release, its_keys(Path::new(root), release)))?;
    ctx.write_root(&at(UPDATES), "# Written by manifest: this one is in fedora.repo.\n")
}

/// The release this system is.
fn here() -> Option<String> {
    if Base::here() != Base::Fedora {
        return None;
    }
    // Not /etc/os-release, which can have another system's name.
    let release = std::fs::read_to_string("/usr/lib/os-release").ok()?;
    release.lines().find_map(|l| l.strip_prefix("VERSION_ID=")).map(|v| v.trim_matches('"').to_string())
}

/// The release to have: the manifest's, or this system's, or for a new one the engine's.
pub(crate) fn release(spec: &Spec) -> String {
    spec.suite.clone().or_else(here).unwrap_or_else(|| RELEASE.into())
}

/// Write where packages come from.
pub fn enable_repos(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let release = release(&manifest.base);
    println!("  · Fedora {release}");
    write_repos(&manifest.base, &release, "/", ctx)?;
    let ours: Vec<&CustomRepo> = manifest.repos.custom.iter().filter(|r| r.base == Base::Fedora).collect();
    ctx.sudo("rm", &["-rf", KEYS, CUSTOM])?;
    if ours.is_empty() {
        return Ok(());
    }
    ctx.sudo("mkdir", &["-p", KEYS])?;
    for r in &ours {
        println!("  · repository {}: {}", r.name, r.server);
        ctx.write_root(&key_file(&r.name), &r.key)?;
    }
    ctx.write_root(CUSTOM, &custom_repos(&ours))
}

pub(crate) fn key_file(name: &str) -> String {
    format!("{KEYS}/{name}.asc")
}

pub(crate) fn custom_repos(repos: &[&CustomRepo]) -> String {
    let mut out = String::from("# Written by manifest (repos.custom). Changes here are lost: edit the manifest.\n");
    for r in repos {
        out.push_str(&format!(
            "\n[{name}]\nname={name}\nbaseurl={}\nenabled=1\ngpgcheck=1\ngpgkey=file://{}\n",
            r.server,
            key_file(&r.name),
            name = r.name
        ));
    }
    out
}

/// The repositories this system has from a manifest.
pub fn custom() -> Vec<CustomRepo> {
    let file = std::fs::read_to_string(CUSTOM).unwrap_or_default();
    read_custom(&file, Base::Fedora, |name| std::fs::read_to_string(key_file(name)).unwrap_or_default())
}

pub(crate) fn read_custom(file: &str, base: Base, key: impl Fn(&str) -> String) -> Vec<CustomRepo> {
    let mut out: Vec<CustomRepo> = Vec::new();
    for line in file.lines() {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            let (name, key) = (name.to_string(), key(name));
            out.push(CustomRepo { base, name, server: String::new(), key, suite: None, components: Vec::new() });
        } else if let (Some(server), Some(repo)) = (line.strip_prefix("baseurl="), out.last_mut()) {
            repo.server = server.into();
        }
    }
    out
}

/// Prints the name of everything in the repositories at `places`, and what those
/// provide, in the words of their own lists: a command for each.
pub fn names_commands(places: &[String]) -> Vec<String> {
    let get = format!("{GET} --retry 3");
    let lines = places.iter().map(|place| {
        format!(
            "u={place}\n\
             f=$({get} \"$u/repodata/repomd.xml\" | grep -o 'repodata/[^\"]*primary.xml.[a-z]*' | head -n1)\n\
             {get} \"$u/$f\" | case $f in *.zst) zstd -dc ;; *.xz) xz -dc ;; *) gzip -dc ;; esac |\n\
             grep -oE '<name>[^<]*|<rpm:entry name=\"[^\"]*\"'"
        )
    });
    lines.collect()
}

/// [`names_commands`] for everything an install could use, for [`crate::lookup`].
pub fn list_commands(manifest: &Manifest) -> Vec<String> {
    let (spec, release) = (&manifest.base, release(&manifest.base));
    let server = spec.mirror.as_deref().unwrap_or(SERVER).trim_end_matches('/');
    let mut places: Vec<String> = [format!("releases/{release}/Everything/x86_64/os"), format!("updates/{release}/Everything/x86_64")]
        .iter()
        .map(|p| quote(&format!("{server}/{p}")))
        .collect();
    let variables = |s: &str| s.trim_end_matches('/').replace("$releasever", &release).replace("$basearch", "x86_64");
    places.extend(manifest.repos.custom.iter().filter(|r| r.base == Base::Fedora).map(|r| quote(&variables(&r.server))));
    names_commands(&places)
}

// ---------------------------------------------------------------------------
// Installing and updating
// ---------------------------------------------------------------------------

/// Everything at its newest, or on to the release the manifest names now.
pub fn sync_system(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let wanted = release(&manifest.base);
    let moves = !ctx.dry_run && here().is_some_and(|h| h != wanted);
    if moves {
        println!("  · to Fedora {wanted}");
        ctx.shell(&retried(&format!("{DNF} --refresh --releasever={} distro-sync --allowerasing", quote(&wanted))), true)?;
        // 45 no longer has these files in /etc, so coming from 44 rpm puts them
        // away as `.rpmsave`. The keys can be in another place now too.
        return write_repos(&manifest.base, &wanted, "/", ctx);
    }
    ctx.shell_packages(&retried(&format!("{DNF} --refresh upgrade")))
}

/// Install these, by Fedora's names. What's there already is only taken note of
/// as asked for, so that nothing clears it away.
pub fn install(packages: &[String], ctx: &Ctx) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    ctx.shell_packages(&retried(&format!("{DNF} install {}", list(packages))))
}

/// Install those that are missing, without asking for root if none are.
pub fn ensure(packages: &[String], ctx: &Ctx) -> Result<()> {
    let missing: Vec<String> = packages.iter().filter(|p| ctx.dry_run || !has(p)).cloned().collect();
    if missing.is_empty() {
        println!("  · already installed: {}", packages.join(", "));
        return Ok(());
    }
    install(&missing, ctx)
}

fn list(packages: &[String]) -> String {
    packages.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ")
}

/// Whether this package is installed, or another that provides it.
pub fn has(package: &str) -> bool {
    Command::new("rpm").args(["-q", "--quiet", "--whatprovides", "--", package]).status().is_ok_and(|s| s.success())
}

/// `manifest update`, the part of the base. dnf keeps the last few kernels, and
/// takes older ones away itself.
pub fn update(ctx: &Ctx) -> Result<()> {
    ctx.shell_packages(&retried(&format!("{DNF} --refresh upgrade")))
}

/// Another kernel than the one that's running starts next time.
pub fn kernel_replaced() -> bool {
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let kernels = std::fs::read_dir("/usr/lib/modules").into_iter().flatten().flatten();
    let kernels = kernels.filter(|d| d.path().join("vmlinuz").exists()).filter_map(|d| d.file_name().into_string().ok());
    kernels.max_by_key(|v| crate::esp::numbers(v)).is_some_and(|n| n != running.trim())
}

// ---------------------------------------------------------------------------
// What's installed
// ---------------------------------------------------------------------------

/// Every package's version, the highest where there are several: Fedora keeps
/// older kernels. One of another architecture has that in its name.
pub fn versions() -> BTreeMap<String, String> {
    let format = "%{NAME} %{ARCH} %{EPOCHNUM}:%{VERSION}-%{RELEASE}\n";
    let out = Command::new("rpm").args(["-qa", "--qf", format]).output().map(|o| o.stdout).unwrap_or_default();
    versions_in(&String::from_utf8_lossy(&out))
}

fn versions_in(list: &str) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    for line in list.lines() {
        let mut words = line.split_whitespace();
        let (Some(name), Some(arch), Some(version)) = (words.next(), words.next(), words.next()) else { continue };
        // Not a package, but a key rpm knows.
        if name == "gpg-pubkey" {
            continue;
        }
        let name = if matches!(arch, "x86_64" | "noarch") { name.to_string() } else { format!("{name}.{arch}") };
        let version = version.strip_prefix("0:").unwrap_or(version).to_string();
        let newer = out.get(&name).is_none_or(|had| crate::esp::numbers(&version) > crate::esp::numbers(had));
        if newer {
            out.insert(name, version);
        }
    }
    out
}

/// The packages somebody asked for, rather than came along: dnf's own record.
pub fn asked_for() -> Vec<String> {
    let record = std::fs::read_to_string("/usr/lib/sysimage/libdnf5/packages.toml").unwrap_or_default();
    asked_in(&record)
}

fn asked_in(record: &str) -> Vec<String> {
    let line = |l: &str| {
        let (name, rest) = l.strip_prefix('"')?.split_once("\" = {")?;
        rest.contains("reason = \"User\"").then(|| name.rsplit_once('.').map_or(name, |(n, _)| n).to_string())
    };
    let mut out: Vec<String> = record.lines().filter_map(line).collect();
    out.sort();
    out.dedup();
    out
}

/// What the engine put there for a base system: not anyone's choice.
pub fn brought() -> Vec<String> {
    let firmware = Base::Fedora.need(&["linux", "linux-firmware", "linux-headers", "intel-ucode", "amd-ucode", "systemd-boot", "grub"]);
    let mut out: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    out.extend(firmware.unwrap_or_default());
    // With `system.locale`.
    out.extend(asked_for().into_iter().filter(|p| p.starts_with("glibc-langpack-")));
    out.extend(["grub2-efi-x64-modules", "grub2-pc-modules", "btrfs-progs", "git", crate::export::ENGINE].map(String::from));
    out
}

/// What dnf runs when it's done. The engine's package has it; a program that isn't
/// from there writes it.
const TRACK: &str = "/etc/dnf/libdnf5-plugins/actions.d/95-manifest-tracking.actions";

/// Have the packages and their versions noted whenever they change.
pub fn track(ctx: &Ctx) -> Result<()> {
    if Path::new(TRACK).exists() {
        return Ok(());
    }
    let hook = include_str!("../data/dnf/95-manifest-tracking.actions").replace("/usr/bin/manifest", &crate::pkglock::hook_exe());
    ctx.write_root(TRACK, &hook)
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

pub fn pinned() -> bool {
    std::fs::read_to_string(PIN).is_ok_and(|f| f.starts_with(PIN_MARK))
}

/// Keep every package at the version it has. New ones can still be installed.
pub fn set_pin(on: bool, ctx: &Ctx) -> Result<()> {
    if on { ctx.write_root(PIN, &pin(&versions())) } else { ctx.sudo("rm", &["-f", PIN]) }
}

fn pin(versions: &BTreeMap<String, String>) -> String {
    let mut out = format!("{PIN_MARK}\nversion = \"1.0\"\n");
    for (name, version) in versions {
        // Epochs count here even where there's none.
        let version = if version.contains(':') { version.clone() } else { format!("0:{version}") };
        out.push_str(&format!(
            "\n[[packages]]\nname = \"{}\"\n[[packages.conditions]]\nkey = \"evr\"\ncomparator = \"=\"\nvalue = \"{version}\"\n",
            bare(name)
        ));
    }
    out
}

/// Without the architecture [`versions`] can have put there.
fn bare(name: &str) -> &str {
    name.strip_suffix(".i686").unwrap_or(name)
}

/// The full names of those of `packages`, with a version each, that Fedora still
/// has, for [`go_back`].
pub fn available(packages: &[(String, String)], ctx: &Ctx) -> Result<BTreeMap<String, String>> {
    let full = |name: &str, version: &str| format!("{}-{version}", bare(name));
    let asked: Vec<String> = packages.iter().map(|(n, v)| full(n, v)).collect();
    let there = ctx.output(
        true,
        "sh",
        &["-c", &format!("LC_ALL=C.UTF-8 dnf5 -q --enable-repo={ARCHIVE} repoquery --qf '%{{name}} %{{evr}} %{{arch}}\\n' {}", list(&asked))],
    )?;
    let mut out = BTreeMap::new();
    for line in there.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [name, version, arch] = words[..] else { continue };
        let ours = if matches!(arch, "x86_64" | "noarch") { name.to_string() } else { format!("{name}.{arch}") };
        if packages.iter().any(|(n, v)| *n == ours && v == version) {
            out.insert(ours, format!("{name}-{version}.{arch}"));
        }
    }
    Ok(out)
}

/// Put these versions, by [`available`]'s names, in place of what's installed.
pub fn go_back(packages: &[String], ctx: &Ctx) -> Result<()> {
    let pinned = pinned();
    if pinned {
        ctx.sudo("rm", &["-f", PIN])?;
    }
    let kernels: Vec<&String> = packages.iter().filter(|p| p.starts_with("kernel-core-")).collect();
    let done = ctx.shell(&retried(&format!("{DNF} --enable-repo={ARCHIVE} install --allow-downgrade {}", list(packages))), true);
    if let (Ok(()), [kernel]) = (&done, &kernels[..]) {
        // The newest one starts, and it's beside the one asked for rather than
        // replaced by it.
        let kept = kernel.trim_start_matches("kernel-core-");
        ctx.shell(
            &format!(
                "newer=$(rpm -q --qf '%{{VERSION}}-%{{RELEASE}}.%{{ARCH}}\\n' kernel-core | {{ cat; echo {kept}; }} | sort -uV | sed '0,/^{}$/d')\n\
                 for v in $newer; do\n\
                 {DNF} --setopt=protect_running_kernel=False remove $(rpm -qa 'kernel*' | grep -F -- \"-$v\") || exit 1\ndone",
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

/// Where the keys of every release are, on a distro that isn't Fedora.
const KEYRING: &str = "/usr/share/distribution-gpg-keys/fedora";
/// Keeps dracut from running for each kernel while the base is installed.
pub const HELD: &str = "/etc/kernel/install.d/50-dracut.install";
/// And depmod, which takes seconds each time: the kernel's packages have run it
/// themselves by then.
pub const HELD_TOO: &str = "/etc/kernel/install.d/50-depmod.install";

/// What this system's startup image is made of. Made for this computer, but not
/// as tight as Fedora's own: that leaves out what isn't in use at the moment, and
/// a disk that moves to another computer has to start there.
pub(crate) const DRACUT: &str = "# Written by manifest.\nhostonly=\"yes\"\nhostonly_mode=\"sloppy\"\nhostonly_cmdline=\"no\"\nfilesystems+=\" btrfs ext4 xfs vfat \"\n";

/// Build a Fedora for `manifest` in `root`, which is empty and mounted where it
/// will be: a kernel, what it starts with, `more` packages (by the engine's
/// names) and nothing the manifest is about yet. For an installer. Runs on any
/// distro that has dnf5 and Fedora's keys (`distribution-gpg-keys`).
///
/// `cache` is a folder with packages downloaded earlier, which dnf adds to.
pub fn build(manifest: &Manifest, root: &str, more: &[&str], cache: Option<&str>, ctx: &Ctx) -> Result<()> {
    let spec = &manifest.base;
    let release = spec.suite.clone().unwrap_or_else(|| RELEASE.into());
    let key = format!("{KEYRING}/{}", key_of(&release));
    if !ctx.dry_run && !Path::new(&key).exists() {
        bail!("{key} isn't there, so the packages of Fedora {release} can't be checked");
    }
    let mut wanted: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    wanted.extend(Base::Fedora.need(&["linux-firmware"])?);
    wanted.extend(Base::Fedora.need(more)?);
    // The kernels stay where Fedora's packages put them, without a boot loader's
    // files beside them. The engine's own boot loader setup copies what's needed.
    ctx.write_root(&format!("{root}/etc/kernel/install.conf"), "# Written by manifest.\nlayout=other\n")?;
    ctx.write_root(&format!("{root}/etc/dracut.conf.d/manifest.conf"), DRACUT)?;
    ctx.sudo("mkdir", &["-p", &format!("{root}/etc/kernel/install.d")])?;
    for held in [HELD, HELD_TOO] {
        ctx.sudo("ln", &["-sfn", "/dev/null", &format!("{root}{held}")])?;
    }
    let from = "/run/manifest-fedora";
    ctx.write_root(&format!("{from}/fedora.repo"), &repos(spec, &release, KEYRING))?;
    let cache = cache.map(String::from).unwrap_or_else(|| format!("{root}/var/cache/libdnf5"));
    let inside = format!(
        "mkdir -p {cache}\n{DNF} --installroot=\"$R\" --use-host-config --releasever={release} --setopt=reposdir={from} --setopt=cachedir={cache} \
         --setopt=keepcache=True --setopt=install_weak_deps=False install {}",
        list(&wanted),
        cache = quote(&cache),
        release = quote(&release),
    );
    ctx.shell_unsynced(&retried(&crate::strata::with_folders(root, &inside)))
        .context("installing Fedora's base system")?;
    ctx.sudo("rm", &["-rf", from])?;
    write_repos(spec, &release, root, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(suite: Option<&str>, mirror: Option<&str>) -> Spec {
        Spec { distro: Base::Fedora, suite: suite.map(String::from), mirror: mirror.map(String::from) }
    }

    #[test]
    fn where_fedoras_packages_come_from() {
        let plain = repos(&spec(None, None), "45", ITS_KEYS[0]);
        assert_eq!(plain.matches("gpgcheck=1").count(), 3);
        assert!(!plain.contains("gpgcheck=0"));
        assert!(plain.contains("metalink?repo=fedora-45&arch=x86_64") && plain.contains("metalink?repo=updates-released-f45&"), "{plain}");
        assert!(plain.contains("[updates-archive]\nname=Every update of Fedora 45\nbaseurl=https://"), "{plain}");
        assert!(plain.contains("gpgkey=file:///usr/share/pki/rpm-gpg/RPM-GPG-KEY-fedora-45-primary"), "{plain}");
        let near = repos(&spec(None, Some("http://near/fedora/")), "45", ITS_KEYS[0]);
        assert!(near.contains("baseurl=http://near/fedora/updates/45/Everything/x86_64/\n") && !near.contains("metalink"), "{near}");
    }

    #[test]
    fn a_key_is_looked_for_where_this_release_has_it() {
        let dir = std::env::temp_dir().join(format!("manifest-keys-{}", std::process::id()));
        let keys = |name: &str, there: &[(&str, &str)], wanted: &str| {
            let root = dir.join(name);
            for (folder, release) in there {
                let folder = root.join(folder);
                std::fs::create_dir_all(&folder).unwrap();
                std::fs::write(folder.join(key_of(release)), "").unwrap();
            }
            its_keys(&root, wanted)
        };
        let (old, new) = ("etc/pki/rpm-gpg", "usr/share/pki/rpm-gpg");
        // fedora-gpg-keys 44-1, 44-2 and 45-1, and each moving on.
        assert_eq!(keys("44-1", &[(old, "44"), (old, "45")], "44"), "/etc/pki/rpm-gpg");
        assert_eq!(keys("44-1", &[], "45"), "/etc/pki/rpm-gpg");
        assert_eq!(keys("44-2", &[(old, "44"), (new, "44"), (old, "45"), (new, "45")], "45"), "/usr/share/pki/rpm-gpg");
        assert_eq!(keys("45-1", &[(new, "45"), (new, "46")], "45"), "/usr/share/pki/rpm-gpg");
        assert_eq!(keys("45-1", &[], "46"), "/usr/share/pki/rpm-gpg");
        // A dry run has no system there yet.
        assert_eq!(keys("none", &[], "45"), "/usr/share/pki/rpm-gpg");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_repository_is_read_back_as_it_was() {
        let repo = CustomRepo {
            base: Base::Fedora,
            name: "mine".into(),
            server: "https://example.org/$releasever".into(),
            key: "KEY\n".into(),
            suite: None,
            components: Vec::new(),
        };
        let file = custom_repos(&[&repo]);
        assert!(file.contains("gpgcheck=1\ngpgkey=file:///etc/pki/rpm-gpg/manifest/mine.asc"), "{file}");
        assert_eq!(read_custom(&file, Base::Fedora, |_| "KEY\n".into()), [repo]);
    }

    #[test]
    fn what_is_installed_is_read_from_rpm_and_dnf() {
        let list = "bash x86_64 0:5.3-1.fc45\nglibc i686 0:2.42-1.fc45\ngpg-pubkey (none) 0:1-2\nvim noarch 2:9-1.fc45\n\
                    kernel-core x86_64 0:7.3.9-300.fc45\nkernel-core x86_64 0:7.3.11-300.fc45\n";
        let got = versions_in(list);
        assert_eq!(got.keys().collect::<Vec<_>>(), ["bash", "glibc.i686", "kernel-core", "vim"]);
        assert_eq!((got["kernel-core"].as_str(), got["vim"].as_str()), ("7.3.11-300.fc45", "2:9-1.fc45"));
        let pin = pin(&got);
        assert!(pin.contains("name = \"glibc\"") && pin.contains("value = \"0:5.3-1.fc45\"") && pin.contains("value = \"2:9-1.fc45\""), "{pin}");

        let record = "version = \"1.0\"\n\n[packages]\n\"alternatives.x86_64\" = {reason = \"Dependency\"}\n\"python3.14.x86_64\" = {reason = \"User\"}\n\"vim.noarch\" = {from_repo = \"x\", reason = \"User\"}\n";
        assert_eq!(asked_in(record), ["python3.14", "vim"]);
    }
}
