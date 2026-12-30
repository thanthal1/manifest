//! Packages on a Debian or Ubuntu base: apt's sources, installing, updating, going back.
//! What [`crate::pacman`] and its neighbours are to Arch; [`crate::packages`]
//! picks between them.
//!
//! The engine writes `/etc/apt/sources.list` whole, from `base` and
//! `repos.snapshot`, and `repos.custom` to a file of its own. So a repository
//! that's gone from the manifest is gone from the system.

use crate::base::{Base, Spec};
use crate::exec::{quote, Ctx, GET};
use crate::manifest::{CustomRepo, Manifest};
use crate::snapshot::{self, Moved};
use crate::strata::retried;
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

/// Where a distro's packages come from.
pub struct Archive {
    /// The release a new system gets when the manifest doesn't say: the newest
    /// that's kept working for years.
    pub suite: &'static str,
    mirror: &'static str,
    /// Security fixes come from the distro itself, whatever the mirror.
    security: &'static str,
    /// Both of these as they were on any day, with the time after them.
    days: &'static str,
    security_days: &'static str,
    /// All of it: most laptops need firmware that isn't free to work at all.
    components: &'static str,
    /// The keys it's signed with, for debootstrap to check what it gets.
    keyring: &'static str,
}

const DEBIAN: Archive = Archive {
    suite: "trixie",
    mirror: "https://deb.debian.org/debian",
    security: "https://deb.debian.org/debian-security",
    days: "https://snapshot.debian.org/archive/debian",
    security_days: "https://snapshot.debian.org/archive/debian-security",
    components: "main contrib non-free non-free-firmware",
    keyring: "/usr/share/keyrings/debian-archive-keyring.gpg",
};

const UBUNTU: Archive = Archive {
    suite: "resolute",
    mirror: "https://archive.ubuntu.com/ubuntu",
    security: "https://security.ubuntu.com/ubuntu",
    days: "https://snapshot.ubuntu.com/ubuntu",
    security_days: "https://snapshot.ubuntu.com/ubuntu",
    components: "main restricted universe multiverse",
    keyring: "/usr/share/keyrings/ubuntu-archive-keyring.gpg",
};

pub fn archive(base: Base) -> &'static Archive {
    if base == Base::Ubuntu { &UBUNTU } else { &DEBIAN }
}

const SOURCES: &str = "/etc/apt/sources.list";
const CUSTOM: &str = "/etc/apt/sources.list.d/manifest-repos.sources";
const WAYDROID: &str = "/etc/apt/sources.list.d/manifest-waydroid.sources";
/// 7CE0 331F 71E0 A238 BB10  02D7 0E40 6D18 1DCE E19C, from https://repo.waydro.id/waydroid.gpg.
const WAYDROIDS_KEY: &str = include_str!("../data/waydroid/key.asc");
/// Lets apt go back to the versions of an earlier day.
const PREFER_DAY: &str = "/etc/apt/preferences.d/manifest-snapshot";
/// Holds every package at its version (`manifest pin-versions`).
const PIN: &str = "/etc/apt/preferences.d/manifest-pin";
const DAY: &str = "# snapshot ";

/// apt for a script: it asks nothing, and a config file someone changed stays as
/// it is. It waits for another apt that's at work. Ubuntu gives some updates to a
/// few computers first, by chance: the same manifest is the same system.
const APT: &str = "LC_ALL=C.UTF-8 DEBIAN_FRONTEND=noninteractive UCF_FORCE_CONFFOLD=1 \
     env $([ ! -e /etc/dpkg/dpkg.cfg.d/manifest-installing ] || echo NM_ONLINE_TIMEOUT=1) apt-get -y -o Dpkg::Options::=--force-confdef \
     -o Dpkg::Options::=--force-confold -o DPkg::Lock::Timeout=600 -o Acquire::Retries=3 -o APT::Get::Always-Include-Phased-Updates=true";

/// Keeps dpkg from waiting for the disk after every file while a new system is
/// installed, which takes longer than all the rest of it. It goes when the
/// initramfs is built ([`crate::initramfs::release`]).
///
/// Ubuntu's NetworkManager also waits half a minute for itself to be online when
/// it's installed. In a new system it isn't running, so [`APT`] has it not wait.
pub(crate) const INSTALLING: &str = "/etc/dpkg/dpkg.cfg.d/manifest-installing";

/// What a new system starts with, before anything a manifest asks for: enough to
/// start, to be online and for the engine to run in, beside its kernel. By apt's names.
pub const BASE_PACKAGES: &[&str] = &[
    "initramfs-tools", "zstd", "systemd-sysv", "systemd-timesyncd",
    "libpam-systemd", "dbus", "polkitd", "sudo", "ca-certificates", "curl", "git", "locales", "console-setup", "kbd",
    "tzdata", "udev", "kmod", "iproute2", "iputils-ping", "less", "nano", "man-db", "bash-completion", "pciutils",
    "usbutils", "xz-utils", "util-linux-extra", "dosfstools", "e2fsprogs", "fuse3",
];

// ---------------------------------------------------------------------------
// Where packages come from
// ---------------------------------------------------------------------------

/// Whether the release only rolls, and so has no fixes of its own.
fn rolls(suite: &str) -> bool {
    matches!(suite, "sid" | "unstable" | "experimental")
}

/// The archive as it was when `day` began. A day that isn't over yet can be asked
/// for, and stays the same.
fn stamp(day: &str) -> String {
    format!("{}T000000Z", day.replace('-', ""))
}

fn mirror(spec: &Spec, day: Option<&str>) -> String {
    match day {
        Some(day) => format!("{}/{}", archive(spec.distro).days, stamp(day)),
        None => spec.mirror.as_deref().unwrap_or(archive(spec.distro).mirror).trim_end_matches('/').to_string(),
    }
}

/// `/etc/apt/sources.list` for `spec`, as of `day` if there's one.
pub fn sources(spec: &Spec, suite: &str, day: Option<&str>) -> String {
    let mut out = String::from("# Written by manifest (base, repos.snapshot). Changes here are lost: edit the manifest.\n");
    let Archive { components, security, security_days, .. } = archive(spec.distro);
    // The lists of a day say they're no longer valid some days later.
    let (options, security) = match day {
        Some(day) => {
            out.push_str(&format!("{DAY}{day}\n"));
            ("[check-valid-until=no] ", format!("{security_days}/{}", stamp(day)))
        }
        None => ("", security.to_string()),
    };
    let main = mirror(spec, day);
    out.push_str(&format!("deb {options}{main} {suite} {components}\n"));
    if !rolls(suite) {
        out.push_str(&format!("deb {options}{main} {suite}-updates {components}\n"));
        out.push_str(&format!("deb {options}{security} {suite}-security {components}\n"));
    }
    out
}

/// Where Waydroid is for the releases that don't have it themselves: Debian 13 has
/// it among its backports, and Ubuntu from 27.04 on.
fn waydroid(spec: &Spec, suite: &str, day: Option<&str>) -> Option<String> {
    let head = "# Written by manifest (android). Changes here are lost.\nTypes: deb\n";
    match (spec.distro, suite) {
        (Base::Debian, "trixie") => {
            let old = if day.is_some() { "Check-Valid-Until: no\n" } else { "" };
            Some(format!("{head}URIs: {}\nSuites: {suite}-backports\nComponents: main\n{old}", mirror(spec, day)))
        }
        (Base::Ubuntu, "jammy" | "noble" | "questing" | "resolute") => {
            Some(format!("{head}URIs: https://repo.waydro.id/\nSuites: {suite}\nComponents: main\nSigned-By:\n{}", key_lines(WAYDROIDS_KEY)))
        }
        _ => None,
    }
}

/// Have apt know where Waydroid is, for `manifest android` on a system whose
/// manifest doesn't have the block. [`enable_repos`] does it for one that has.
pub fn add_waydroid(ctx: &Ctx) -> Result<()> {
    let spec = Spec { distro: ctx.base, ..Spec::default() };
    match waydroid(&spec, &suite(&spec), day().as_deref()) {
        Some(from) if ctx.dry_run || !Path::new(WAYDROID).exists() => ctx.write_root(WAYDROID, &from),
        _ => Ok(()),
    }
}

/// Wine for 32-bit programs, which most installers are. Where the 64-bit one can't
/// run them itself, as on Debian 13, that's a package of the i386 architecture.
pub fn ensure_wine32(ctx: &Ctx) -> Result<()> {
    if ctx.check("sh", &["-c", RUNS_32_BIT]) {
        return Ok(());
    }
    println!("  · and the 32-bit half of it, which most installers need");
    // Not down as asked for: that's how a manifest would get a name it can't have.
    ctx.shell_packages(&retried(&format!(
        "{RUNS_32_BIT} || {{ dpkg --add-architecture i386 && {APT} update && {APT} install wine32:i386 && apt-mark auto wine32:i386; }}"
    )))
}

/// Not just the folder, which Debian has with one library in it.
const RUNS_32_BIT: &str = "{ ls /usr/lib/x86_64-linux-gnu/wine/i386-windows/ntdll.dll || dpkg-query -s wine32:i386; } >/dev/null 2>&1";

/// The release in a sources.list: that of its first line.
fn suite_in(sources: &str) -> Option<&str> {
    let line = sources.lines().find_map(|l| l.trim().strip_prefix("deb "))?.trim_start();
    let line = if line.starts_with('[') { line.split_once(']')?.1 } else { line };
    line.split_whitespace().nth(1)
}

/// The release to have: the manifest's, or the one the system has, or for a new
/// one the engine's.
pub(crate) fn suite(spec: &Spec) -> String {
    let has = || {
        if Base::here() != spec.distro {
            return None;
        }
        let sources = std::fs::read_to_string(SOURCES).unwrap_or_default();
        if let Some(suite) = suite_in(&sources) {
            return Some(suite.to_string());
        }
        // Not /etc/os-release, which can have another system's name.
        let release = std::fs::read_to_string("/usr/lib/os-release").ok()?;
        release.lines().find_map(|l| l.strip_prefix("VERSION_CODENAME=")).map(|s| s.trim_matches('"').to_string())
    };
    spec.suite.clone().or_else(has).unwrap_or_else(|| archive(spec.distro).suite.into())
}

/// The day the packages are of, if this system is on one.
pub fn day() -> Option<String> {
    day_in(&std::fs::read_to_string(SOURCES).ok()?)
}

fn day_in(sources: &str) -> Option<String> {
    sources.lines().find_map(|l| l.strip_prefix(DAY)).map(|d| d.trim().to_string())
}

/// Write where packages come from. Says which way that moved them.
pub fn enable_repos(manifest: &Manifest, ctx: &Ctx) -> Result<Moved> {
    let date = manifest.repos.snapshot.as_deref();
    let moved = snapshot::moved(day().filter(|_| ctx.base == Base::here()).as_deref(), date);
    let suite = suite(&manifest.base);
    let name = manifest.base.distro.name();
    println!("  · {name} {suite}{}", date.map(|d| format!(", as of {d}")).unwrap_or_default());
    ctx.write_root(SOURCES, &sources(&manifest.base, &suite, date))?;
    // Their images have the same in another form.
    ctx.sudo("rm", &["-f", "/etc/apt/sources.list.d/debian.sources", "/etc/apt/sources.list.d/ubuntu.sources"])?;
    if date.is_some() {
        let prefer = format!("# Written by manifest (repos.snapshot): versions newer than the day's go back.\nPackage: *\nPin: release o={name}\nPin-Priority: 1001\n");
        ctx.write_root(PREFER_DAY, &prefer)?;
    } else {
        ctx.sudo("rm", &["-f", PREFER_DAY])?;
    }
    // Kept for someone who set Android up without a manifest saying so.
    let android = manifest.android.is_some() || (ctx.base == Base::here() && has("waydroid"));
    match waydroid(&manifest.base, &suite, date).filter(|_| android) {
        Some(from) => ctx.write_root(WAYDROID, &from)?,
        None => ctx.sudo("rm", &["-f", WAYDROID])?,
    }
    let custom = custom_sources(&manifest.repos.custom, manifest.base.distro);
    if custom.is_empty() {
        ctx.sudo("rm", &["-f", CUSTOM])?;
    } else {
        for r in manifest.repos.custom.iter().filter(|r| r.base == manifest.base.distro) {
            println!("  · repository {}: {}", r.name, r.server);
        }
        ctx.write_root(CUSTOM, &custom)?;
    }
    Ok(moved)
}

/// `repos.custom` in the form that has each key beside the repository it's for,
/// and trusted for that one alone.
fn custom_sources(repos: &[CustomRepo], base: Base) -> String {
    let mut out = String::new();
    for r in repos.iter().filter(|r| r.base == base) {
        if out.is_empty() {
            out.push_str("# Written by manifest (repos.custom). Changes here are lost: edit the manifest.\n");
        }
        let suite = r.suite.as_deref().unwrap_or(FLAT);
        out.push_str(&format!("\nX-Repolib-Name: {}\nTypes: deb\nURIs: {}\nSuites: {suite}\n", r.name, r.server));
        if !suite.ends_with('/') {
            let components = if r.components.is_empty() { "main".to_string() } else { r.components.join(" ") };
            out.push_str(&format!("Components: {components}\n"));
        }
        out.push_str("Signed-By:\n");
        out.push_str(&key_lines(&r.key));
    }
    out
}

/// A key inside a source's paragraph, which an empty line would end.
fn key_lines(key: &str) -> String {
    key.trim().lines().map(|l| format!(" {}\n", if l.trim().is_empty() { "." } else { l.trim_end() })).collect()
}

/// The `suite` of a repository that's one folder with everything in it.
pub const FLAT: &str = "./";

/// The repositories this system has from a manifest.
pub fn custom() -> Vec<CustomRepo> {
    std::fs::read_to_string(CUSTOM).map(|f| read_custom(&f, Base::here())).unwrap_or_default()
}

fn read_custom(file: &str, base: Base) -> Vec<CustomRepo> {
    let mut out = Vec::new();
    for paragraph in file.split("\n\n") {
        let field = |name: &str| paragraph.lines().find_map(|l| Some(l.strip_prefix(name)?.strip_prefix(':')?.trim().to_string()));
        let (Some(name), Some(server)) = (field("X-Repolib-Name"), field("URIs")) else { continue };
        let key: Vec<&str> = paragraph.lines().skip_while(|l| !l.starts_with("Signed-By:")).skip(1).map(str::trim).collect();
        let key = key.into_iter().map(|l| if l == "." { "" } else { l }).collect::<Vec<_>>().join("\n") + "\n";
        let components = field("Components").map(|c| c.split_whitespace().map(String::from).collect()).unwrap_or_default();
        out.push(CustomRepo { base, name, server, key, suite: field("Suites").filter(|s| s != FLAT), components });
    }
    out
}

/// Whether the distro's archive has `date`.
pub fn exists(date: &str, spec: &Spec) -> Result<()> {
    // Ubuntu's answers for any day, with the newest there is.
    if snapshot::age(date).is_some_and(|days| days < 0) {
        bail!("repos.snapshot: {date} hasn't been yet");
    }
    let list = format!("{}/dists/{}/InRelease", mirror(spec, Some(date)), suite(spec));
    snapshot::ask(&list, &format!("{}'s", spec.distro.name()), date)
}

/// Prints the `Package:` and `Provides:` lines of everything an install could
/// use, for [`crate::lookup`].
pub fn list_commands(manifest: &Manifest) -> Vec<String> {
    let (spec, day) = (&manifest.base, manifest.repos.snapshot.as_deref());
    let (main, suite) = (mirror(spec, day), suite(spec));
    let get = format!("{GET} --retry 3");
    let names = "grep -E '^(Package|Provides): '";
    let mut lines: Vec<String> = archive(spec.distro)
        .components
        .split(' ')
        .map(|c| format!("{get} {} | xz -dc | {names}", quote(&format!("{main}/dists/{suite}/{c}/binary-amd64/Packages.xz"))))
        .collect();
    for r in manifest.repos.custom.iter().filter(|r| r.base == spec.distro) {
        let server = r.server.trim_end_matches('/');
        let components = if r.components.is_empty() { vec!["main".to_string()] } else { r.components.clone() };
        let places = match r.suite.as_deref() {
            None => vec![format!("{server}/Packages")],
            Some(flat) if flat.ends_with('/') => vec![format!("{server}/{flat}Packages")],
            Some(suite) => components.iter().map(|c| format!("{server}/dists/{suite}/{c}/binary-amd64/Packages")).collect(),
        };
        lines.extend(places.iter().map(|p| {
            // Either form may be the only one there.
            format!("{{ {get} {} || {get} {} | gzip -dc; }} | {names}", quote(p), quote(&format!("{p}.gz")))
        }));
    }
    lines
}

// ---------------------------------------------------------------------------
// Installing and updating
// ---------------------------------------------------------------------------

/// Everything at its newest, or at its version of the day.
pub fn sync_system(pinned: bool, ctx: &Ctx) -> Result<()> {
    let back = if pinned { " --allow-downgrades" } else { "" };
    ctx.shell_packages(&retried(&format!("{APT} update && {APT}{back} full-upgrade")))
}

/// Install these, by apt's names. What's there already is only taken note of
/// as asked for, so that nothing clears it away.
pub fn install(packages: &[String], ctx: &Ctx) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    let list = packages.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    ctx.shell_packages(&retried(&format!("{APT} install {list}")))
}

/// Install those that are missing, without asking for root if none are.
pub fn ensure(packages: &[String], ctx: &Ctx) -> Result<()> {
    let missing: Vec<String> = packages.iter().filter(|p| ctx.dry_run || !has(p)).cloned().collect();
    if missing.is_empty() {
        println!("  · already installed: {}", packages.join(", "));
        return Ok(());
    }
    // The lists can be older than what's left of the mirror, or not there yet.
    let list = missing.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    ctx.shell_packages(&retried(&format!("{APT} install {list} || {{ {APT} update && {APT} install {list}; }}")))
}

/// Whether this package is installed.
pub fn has(package: &str) -> bool {
    let out = Command::new("dpkg-query").args(["-W", "-f=${db:Status-Status}\n", "--", package]).output();
    out.is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l == "installed"))
}

/// `manifest update`, the part of the base. Old kernels go once nothing would
/// start them: apt keeps each, and the next to last too.
pub fn update(ctx: &Ctx) -> Result<()> {
    let day = day();
    if let Some(day) = &day {
        println!("{}", snapshot::about(day));
    }
    sync_system(day.is_some(), ctx)?;
    ctx.shell(
        &format!(
            "old=$({APT} -s autoremove | sed -n 's/^Remv \\(linux-\\(image\\|headers\\|modules\\|main-modules\\|tools\\|kbuild\\)-[^ ]*\\).*/\\1/p')\n\
             [ -z \"$old\" ] || {APT} purge $old"
        ),
        true,
    )
}

/// Another kernel than the one that's running starts next time.
pub fn kernel_replaced() -> bool {
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let kernels = std::fs::read_dir("/usr/lib/modules").into_iter().flatten().flatten();
    let kernels = kernels.filter_map(|f| f.file_name().into_string().ok()).filter(|v| Path::new("/boot").join(format!("vmlinuz-{v}")).exists());
    let newest = kernels.max_by_key(|v| crate::esp::numbers(v));
    // As the script in crate::esp picks one.
    let package = Base::here().need(&["linux"]).unwrap_or_default();
    let depends = Command::new("dpkg-query").args(["-W", "-f=${Depends}"]).args(package).output();
    let depends = depends.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let wanted = depends.strip_prefix("linux-image-").and_then(|d| d.split([' ', ',']).next()).map(String::from);
    wanted.or(newest).is_some_and(|n| n != running.trim())
}

// ---------------------------------------------------------------------------
// What's installed
// ---------------------------------------------------------------------------

/// Every package's version. One of another architecture has that in its name.
pub fn versions() -> BTreeMap<String, String> {
    let format = "-f=${db:Status-Status} ${Package} ${Architecture} ${Version}\n";
    let out = Command::new("dpkg-query").args(["-W", format]).output().map(|o| o.stdout).unwrap_or_default();
    versions_in(&String::from_utf8_lossy(&out))
}

fn versions_in(list: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in list.lines() {
        let mut words = line.split_whitespace();
        if let (Some("installed"), Some(name), Some(arch), Some(version)) = (words.next(), words.next(), words.next(), words.next()) {
            let name = if matches!(arch, "amd64" | "all") { name.to_string() } else { format!("{name}:{arch}") };
            out.insert(name, version.to_string());
        }
    }
    out
}

/// The packages somebody asked for, rather than came along.
pub fn asked_for() -> Vec<String> {
    let text = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let packages = crate::drift::dpkg(&text("/var/lib/dpkg/status"), &text("/var/lib/apt/extended_states"));
    packages.asked.into_iter().collect()
}

/// What the engine put there for a base system: not anyone's choice.
pub fn brought() -> Vec<String> {
    let firmware = Base::here().need(&["linux", "linux-firmware", "linux-headers", "intel-ucode", "amd-ucode", "systemd-boot", "grub"]);
    let mut out: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    out.extend(firmware.unwrap_or_default());
    out.extend(["grub-efi-amd64-bin", "grub-pc-bin", "btrfs-progs", crate::export::ENGINE].map(String::from));
    out
}

/// What apt runs when it's done. The engine's package has it; a program that isn't
/// from there writes it.
const TRACK: &str = "/etc/apt/apt.conf.d/95manifest-tracking";

/// Have the packages and their versions noted whenever they change.
pub fn track(ctx: &Ctx) -> Result<()> {
    if Path::new(TRACK).exists() {
        return Ok(());
    }
    let hook = include_str!("../data/apt/95manifest-tracking").replace("/usr/bin/manifest", &crate::pkglock::hook_exe());
    ctx.write_root(TRACK, &hook)
}

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

pub fn pinned() -> bool {
    Path::new(PIN).exists()
}

/// Keep every package at the version it has. New ones can still be installed.
pub fn set_pin(on: bool, ctx: &Ctx) -> Result<()> {
    if on {
        ctx.write_root(PIN, "# Written by `manifest pin-versions`.\nPackage: *\nPin: release a=now\nPin-Priority: 1002\n")
    } else {
        ctx.sudo("rm", &["-f", PIN])
    }
}

/// Files for these versions, by package: from apt's cache, or else from the
/// distro's archive of every version there was, into the cache. Without those
/// that neither has.
pub fn available(targets: &[(String, String)], ctx: &Ctx) -> BTreeMap<String, String> {
    const CACHE: &str = "/var/cache/apt/archives";
    let entries = std::fs::read_dir(CACHE).into_iter().flatten().flatten();
    let cached: Vec<String> = entries.filter_map(|f| f.file_name().into_string().ok()).filter(|f| f.ends_with(".deb")).collect();
    let mut found = BTreeMap::new();
    let mut missing = Vec::new();
    for (name, version) in targets {
        // An epoch's colon is written out in a file's name.
        let start = format!("{}_{}_", bare(name), version.replace(':', "%3a"));
        match cached.iter().filter(|f| f.starts_with(&start)).max() {
            Some(file) => _ = found.insert(name.clone(), format!("{CACHE}/{file}")),
            None => missing.push(Old { name, version, to: format!("{CACHE}/{start}manifest.deb") }),
        }
    }
    if ctx.base == Base::Ubuntu {
        from_launchpad(missing, &mut found, ctx);
    } else {
        from_snapshot(&missing, &mut found, ctx);
    }
    found
}

/// A version to download, and where it goes.
struct Old<'a> {
    name: &'a str,
    version: &'a str,
    to: String,
}

/// A package's name without its architecture.
fn bare(name: &str) -> &str {
    name.split(':').next().unwrap_or(name)
}

fn architecture(name: &str) -> &str {
    name.split(':').nth(1).unwrap_or("amd64")
}

fn from_launchpad(mut missing: Vec<Old>, found: &mut BTreeMap<String, String>, ctx: &Ctx) {
    const LAUNCHPAD: &str = "https://launchpad.net/ubuntu/+archive/primary/+files";
    // Each file, then what's to be in it. Prints those that have it.
    const RIGHT: &str = "while [ $# -gt 1 ]; do \
        [ \"$(dpkg-deb -f \"$1\" Package Version | cut -d' ' -f2 | paste -sd' ')\" = \"$2\" ] && echo \"$1\"; shift 2; done; true";
    for any in [false, true] {
        let from = |old: &Old| {
            // The epoch isn't in a file's name there.
            let version = old.version.split_once(':').map_or(old.version, |(_, v)| v);
            let arch = if any { "all" } else { architecture(old.name) };
            format!("{LAUNCHPAD}/{}_{version}_{arch}.deb", bare(old.name))
        };
        let files: Vec<(String, String)> = missing.iter().map(|old| (from(old), old.to.clone())).collect();
        crate::pkglock::download(&files, ctx);
        let mut args = vec!["-c".to_string(), RIGHT.into(), "sh".into()];
        args.extend(missing.iter().flat_map(|old| [old.to.clone(), format!("{} {}", bare(old.name), old.version)]));
        let right = ctx.output(true, "sh", &args.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default();
        missing.retain(|old| {
            let is_it = right.lines().any(|file| file == old.to);
            if is_it {
                found.insert(old.name.into(), old.to.clone());
            }
            !is_it
        });
    }
}

fn from_snapshot(missing: &[Old], found: &mut BTreeMap<String, String>, ctx: &Ctx) {
    const ARCHIVE: &str = "https://snapshot.debian.org";
    let hash = |old: &Old| {
        let version = old.version.replace('+', "%2B").replace('~', "%7E");
        let url = format!("{ARCHIVE}/mr/binary/{}/{version}/binfiles", bare(old.name));
        let out = Command::new("curl").args(["-fsSL", "--connect-timeout", "20", "--max-time", "60", "--retry", "2", &url]).output().ok()?;
        hash_in(&out.stdout, architecture(old.name)).filter(|_| out.status.success())
    };
    // The archive is asked about a few at once: it turns away who asks for more.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let ask = || {
        let mut mine = Vec::new();
        while let Some(old) = missing.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
            mine.extend(hash(old).map(|hash| (old, hash)));
        }
        mine
    };
    let known: Vec<(&Old, String)> = std::thread::scope(|scope| {
        let asking: Vec<_> = (0..4).map(|_| scope.spawn(ask)).collect();
        asking.into_iter().flat_map(|a| a.join().expect("asking doesn't panic")).collect()
    });
    let files: Vec<(String, String)> = known.iter().map(|(old, hash)| (format!("{ARCHIVE}/file/{hash}"), old.to.clone())).collect();
    crate::pkglock::download(&files, ctx);
    // What the archive calls a file is its SHA-1. Prints those that have it.
    const RIGHT: &str = "while [ $# -gt 1 ]; do echo \"$2  $1\" | sha1sum -c --status && echo \"$1\"; shift 2; done; true";
    let mut args = vec!["-c", RIGHT, "sh"];
    args.extend(known.iter().flat_map(|(old, hash)| [old.to.as_str(), hash]));
    let right = ctx.output(true, "sh", &args).unwrap_or_default();
    let ours = known.iter().filter(|(old, _)| right.lines().any(|file| file == old.to));
    found.extend(ours.map(|(old, _)| (old.name.to_string(), old.to.clone())));
}

/// The file for `arch` in the archive's answer.
fn hash_in(answer: &[u8], arch: &str) -> Option<String> {
    let answer: serde_json::Value = serde_json::from_slice(answer).ok()?;
    let files = answer["result"].as_array()?;
    let of = |wanted: &str| files.iter().find(|f| f["architecture"] == wanted)?["hash"].as_str().map(String::from);
    of(arch).or_else(|| of("all")).filter(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Put these files' versions in place of what's installed.
pub fn install_files(files: &[String], ctx: &Ctx) -> Result<()> {
    let list = files.iter().map(|f| quote(f)).collect::<Vec<_>>().join(" ");
    ctx.shell(&format!("{APT} --allow-downgrades install {list}"), true)
}

// ---------------------------------------------------------------------------
// A new system
// ---------------------------------------------------------------------------

/// Ubuntu's NetworkManager leaves cables alone, unless Ubuntu's own installer said
/// that it's what the system uses. This takes the place of the file that has that.
const CABLES: &str = "/etc/NetworkManager/conf.d/10-globally-managed-devices.conf";
const CABLES_TOO: &str = "# Written by manifest: NetworkManager sees to every connection.\n";

/// Ubuntu's kernels each recommend a boot loader, which would set itself up beside
/// the one of the manifest's `boot`. That one is made of other packages.
const NO_LOADER: &str = "/etc/apt/preferences.d/manifest-boot-loader";
const LOADERS: &str = "# Written by manifest: the boot loader is the one of the manifest's `boot`.\n\
    Package: grub-pc grub-efi-amd64 grub-efi-ia32 grub lilo\nPin: release *\nPin-Priority: -1\n";

/// Build a Debian or Ubuntu for `manifest` in `root`, which is empty and mounted where it
/// will be: a kernel, what it starts with, `more` packages (by the engine's
/// names) and nothing the manifest is about yet. For an installer. Runs on any
/// distro that has debootstrap and the other's keys.
///
/// `cache` is a folder with packages downloaded earlier, which can be read-only.
pub fn build(manifest: &Manifest, root: &str, more: &[&str], cache: Option<&str>, ctx: &Ctx) -> Result<()> {
    let (spec, day) = (&manifest.base, manifest.repos.snapshot.as_deref());
    let (base, Archive { suite, components, keyring, .. }) = (spec.distro, archive(spec.distro));
    if !ctx.dry_run && !Path::new(keyring).exists() {
        bail!("{keyring} isn't there, so {}'s packages can't be checked", base.name());
    }
    let suite = spec.suite.clone().unwrap_or_else(|| suite.to_string());
    let mut wanted: Vec<String> = BASE_PACKAGES.iter().map(|p| p.to_string()).collect();
    wanted.extend(base.need(&["linux", "linux-firmware"])?);
    wanted.extend(base.need(more)?);
    ctx.write_root(&format!("{root}{INSTALLING}"), "# Until the system is installed: a new one is begun again after a power cut.\nforce-unsafe-io\n")?;
    let archives = format!("{root}/var/cache/apt/archives");
    ctx.sudo("mkdir", &["-p", &archives])?;
    if let Some(cache) = cache {
        // Links, if it can: apt checks each against its lists before it uses it.
        ctx.shell(&format!("cp -n {}/*.deb {}/ 2>/dev/null || true", quote(cache), quote(&archives)), true)?;
    }
    ctx.shell_unsynced(
        &retried(&format!(
            "debootstrap --variant=minbase --arch=amd64 --components={} --include=ca-certificates --keyring={keyring} {} {} {}",
            components.replace(' ', ","),
            quote(&suite),
            quote(root),
            quote(&mirror(spec, day)),
        )),
    )?;
    ctx.write_root(&format!("{root}{SOURCES}"), &sources(spec, &suite, day))?;
    if base == Base::Ubuntu {
        ctx.write_root(&format!("{root}{NO_LOADER}"), LOADERS)?;
        ctx.write_root(&format!("{root}{CABLES}"), CABLES_TOO)?;
    }
    // Everything so far came along, and what's named here was asked for.
    let list = wanted.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
    // Without an initramfs, which the engine builds once, when everything that goes
    // in it is there ([`crate::initramfs`]): this is what the kernel's hook asks.
    let inside = format!(
        "export PATH={} INITRD=No; {APT} update && {APT} full-upgrade && apt-mark auto $(dpkg-query -W -f='${{Package}} ') >/dev/null && {APT} install {list}",
        crate::strata::PATH
    );
    crate::strata::in_new_root(root, &inside, ctx).with_context(|| format!("installing {}'s base system", base.name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(suite: Option<&str>, mirror: Option<&str>) -> Spec {
        Spec { distro: Base::Debian, suite: suite.map(String::from), mirror: mirror.map(String::from) }
    }

    #[test]
    fn apt_knows_a_new_system_by_the_file_thats_there() {
        assert!(APT.contains(&format!("[ ! -e {INSTALLING} ]")));
    }

    #[test]
    fn where_ubuntus_packages_come_from() {
        let ubuntu = Spec { distro: Base::Ubuntu, suite: None, mirror: None };
        let plain = sources(&ubuntu, "resolute", None);
        assert!(plain.contains("deb https://archive.ubuntu.com/ubuntu resolute main restricted universe multiverse\n"), "{plain}");
        assert!(plain.contains("deb https://security.ubuntu.com/ubuntu resolute-security main"), "{plain}");
        let then = sources(&ubuntu, "resolute", Some("2026-12-01"));
        assert_eq!(then.matches("https://snapshot.ubuntu.com/ubuntu/20261201T000000Z resolute").count(), 3, "{then}");
    }

    #[test]
    fn where_debians_packages_come_from() {
        let plain = sources(&spec(None, None), "trixie", None);
        let lines: Vec<&str> = plain.lines().skip(1).collect();
        assert_eq!(lines[0], "deb https://deb.debian.org/debian trixie main contrib non-free non-free-firmware");
        assert!(lines[1].contains(" trixie-updates ") && lines[2].contains("debian-security trixie-security "), "{plain}");
        assert_eq!((suite_in(&plain), day_in(&plain)), (Some("trixie"), None));

        // A mirror needn't have the security fixes.
        let near = sources(&spec(None, Some("http://near/debian/")), "trixie", None);
        assert!(near.contains("deb http://near/debian trixie main") && near.contains("deb.debian.org/debian-security"), "{near}");

        let then = sources(&spec(None, Some("http://near/debian")), "trixie", Some("2026-12-20"));
        assert!(then.contains("deb [check-valid-until=no] https://snapshot.debian.org/archive/debian/20261220T000000Z trixie "), "{then}");
        assert!(!then.contains("near"), "{then}");
        assert_eq!((suite_in(&then), day_in(&then).as_deref()), (Some("trixie"), Some("2026-12-20")));
        // Nothing but the release itself.
        assert_eq!(sources(&spec(None, None), "sid", None).lines().count(), 2);
    }

    #[test]
    fn waydroid_comes_from_the_distro_where_it_has_it() {
        let of = |distro, suite: &str, day| waydroid(&Spec { distro, ..Spec::default() }, suite, day);
        let debian = of(Base::Debian, "trixie", None).unwrap();
        assert!(debian.contains("URIs: https://deb.debian.org/debian\nSuites: trixie-backports\nComponents: main\n"), "{debian}");
        assert!(!debian.contains("Signed-By"), "Debian's own keys: {debian}");
        let then = of(Base::Debian, "trixie", Some("2026-12-01")).unwrap();
        assert!(then.contains("/debian/20261201T000000Z\n") && then.contains("Check-Valid-Until: no"), "{then}");
        assert_eq!((of(Base::Debian, "sid", None), of(Base::Ubuntu, "stonking", None)), (None, None));
        let ubuntu = of(Base::Ubuntu, "resolute", None).unwrap();
        assert!(ubuntu.contains("URIs: https://repo.waydro.id/\nSuites: resolute\n"), "{ubuntu}");
        // Trusted for that one repository, and all one paragraph.
        assert!(ubuntu.contains("Signed-By:\n -----BEGIN PGP PUBLIC KEY BLOCK-----\n .\n"), "{ubuntu}");
        assert!(ubuntu.ends_with(" -----END PGP PUBLIC KEY BLOCK-----\n") && !ubuntu.contains("\n\n"), "{ubuntu}");
    }

    #[test]
    fn a_repository_has_its_key_beside_it() {
        let repo = |name: &str, suite: Option<&str>, base: Base| CustomRepo {
            base,
            name: name.into(),
            server: format!("https://example.org/{name}"),
            key: "-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nabc\n-----END PGP PUBLIC KEY BLOCK-----\n".into(),
            suite: suite.map(String::from),
            components: Vec::new(),
        };
        let repos = [repo("flat", None, Base::Debian), repo("full", Some("stable"), Base::Debian), repo("pacmans", None, Base::Arch)];
        let file = custom_sources(&repos, Base::Debian);
        assert!(file.contains("Suites: ./\nSigned-By:\n -----BEGIN") && file.contains("Suites: stable\nComponents: main\n"), "{file}");
        assert!(!file.contains("pacmans"));
        let back = read_custom(&file, Base::Debian);
        assert_eq!(back[0], repos[0]);
        assert_eq!((back.len(), back[1].suite.as_deref(), &back[1].key), (2, Some("stable"), &repos[1].key));
        assert_eq!(custom_sources(&repos[2..], Base::Debian), "");
    }

    #[test]
    fn versions_are_read_from_dpkg() {
        let list = "installed bash amd64 5.2-1\ninstalled libc6 i386 2.41-1\nconfig-files old all 1\ninstalled tzdata all 2026a-1\n";
        let got = versions_in(list);
        assert_eq!(got.keys().collect::<Vec<_>>(), ["bash", "libc6:i386", "tzdata"]);
        let answer = br#"{"result":[{"architecture":"arm64","hash":"x"},{"architecture":"amd64","hash":"0123456789012345678901234567890123456789"}]}"#;
        assert_eq!(hash_in(answer, "amd64").as_deref(), Some("0123456789012345678901234567890123456789"));
        assert_eq!(hash_in(answer, "arm64"), None);
        assert_eq!(hash_in(b"<html>", "amd64"), None);
    }
}
