//! Foreign-distro **strata** — Bedrock-style multi-distro binary access.
//!
//! A stratum is a full foreign-distro rootfs living under `/strata/<name>`.
//! It is **never booted**: Arch's systemd stays PID 1, and we `chroot` into a
//! stratum only to install and run its packages. Each exposed binary gets a
//! generated **shim** on the host PATH that enters the stratum (in a private
//! mount namespace, so binds auto-unmount when the process exits) and execs the
//! real binary. That chroot is the correctness boundary: a foreign binary
//! resolves *its own* stratum's `ld.so` and libs, so glibc-version skew between
//! host and stratum can't break it. See `docs/strata-design.md` for the full
//! rationale (and why shims come before crossfs).
//!
//! Phase 1 scope: glibc distros only (Debian/Ubuntu via `debootstrap`), binary
//! access only (no `/etc` merge, no foreign services, no crossfs, no Alpine).
//!
//! Everything user-facing here is idempotent, and every side effect goes through
//! [`Ctx`] so `--dry-run` prints the whole plan without touching anything. The
//! logic that decides *what* to run (shim text, mount set, mirror URL, bootstrap
//! command) is factored into pure functions, unit-tested on any host.

use crate::brl;
use crate::exec::{Ctx, GET};
use crate::manifest::Stratum;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

/// Where strata rootfs trees live — one per stratum, `/strata/<name>`. (The
/// concept and this layout are inspired by Bedrock Linux, but there's no Bedrock
/// code here; the path is our own, not `/bedrock`.)
const STRATA_ROOT: &str = "/strata";
/// Generated per-stratum "enter" helpers. A dot-dir so it isn't mistaken for a
/// stratum (and export's os-release scan skips it).
const LIBEXEC_DIR: &str = "/strata/.libexec";
/// Generated shims, added to PATH. A dot-dir for the same reason as libexec.
const BIN_DIR: &str = "/strata/.bin";
/// profile.d drop-in that puts [`BIN_DIR`] on every login shell's PATH.
const PROFILE_D: &str = "/etc/profile.d/00-manifest-strata.sh";
/// Scoped sudoers drop-in for passwordless user-app launch (see [`write_sudoers`]).
const SUDOERS: &str = "/etc/sudoers.d/manifest-strata";
/// Where `.desktop` menu launchers for exposed GUI apps are written.
const APPLICATIONS_DIR: &str = "/usr/share/applications";
/// Command that installs a foreign package **file** (.deb/.rpm) into its stratum.
const STRATA_INSTALL: &str = "/usr/local/bin/strata-install";
/// The .deb/.rpm "open with" file-manager handler.
const DEB_RPM_HANDLER: &str = "/usr/share/applications/manifest-strata-install.desktop";

/// Bind-shares set up when a stratum lists none explicitly. `x11`/`wayland` ride
/// on `/tmp` and `/run` (already shared), so they need no extra bind here — they
/// stay in the list for intent/documentation and forward-compat.
pub const DEFAULT_SHARES: &[&str] = &["home", "resolv", "tmp", "x11", "wayland"];

/// Mount points always bound into every stratum (handled like `arch-chroot`
/// does), regardless of the `share` list.
const ALWAYS_BOUND: &[&str] = &["proc", "sys", "dev", "run"];

/// Which bootstrap backend a `distro` string selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Backend {
    /// Debian/Ubuntu family — `debootstrap`, glibc, `apt`.
    Debootstrap,
    /// Fedora family — `dnf --installroot`, glibc, `dnf`/`rpm`.
    Dnf,
    /// Alpine — static `apk`, musl. Parsed but not implemented (Phase 3+).
    Apk,
    /// Arch: its own bootstrap archive, then `pacman` in there.
    Pacman,
}

/// The Fedora release for a stratum that doesn't pin one with `suite`, if the
/// newest can't be found out ([`newest_fedora`]).
const FEDORA_DEFAULT_RELEASE: &str = crate::dnf::RELEASE;

/// Fedora's newest release that there's a key for: each one is only looked after
/// for about a year, so a number written down here is soon an old one.
fn newest_fedora(ctx: &Ctx) -> Option<String> {
    let listed = ctx.output(false, "curl", &["-fsSL", "--retry", "3", "--connect-timeout", "15", "--max-time", "60", FEDORA_RELEASES]).ok()?;
    fedora_releases(&listed).into_iter().rev().map(|n| n.to_string()).find(|n| ctx.check("test", &["-f", &fedora_key_path(n)]))
}

const FEDORA_RELEASES: &str = "https://dl.fedoraproject.org/pub/fedora/linux/releases/";

fn fedora_releases(page: &str) -> Vec<u32> {
    let mut out: Vec<u32> =
        page.split("href=\"").skip(1).filter_map(|l| l.split_once("/\"")?.0.parse().ok()).collect();
    out.sort();
    out
}

/// Map a manifest `distro` string to a backend. Unknown distros are an error the
/// caller surfaces; known-but-unimplemented ones map to a backend so the caller
/// can give a precise "not yet" message rather than "unknown distro".
fn backend_for(distro: &str) -> Option<Backend> {
    match distro.trim().to_ascii_lowercase().as_str() {
        "debian" | "ubuntu" => Some(Backend::Debootstrap),
        "fedora" => Some(Backend::Dnf),
        "alpine" => Some(Backend::Apk),
        "arch" => Some(Backend::Pacman),
        _ => None,
    }
}

fn backend_or_err(s: &Stratum) -> Result<Backend> {
    match backend_for(&s.distro) {
        Some(b) => Ok(b),
        None => bail!(
            "stratum '{}': unknown distro '{}' (expected debian/ubuntu/fedora/alpine/arch)",
            s.name,
            s.distro
        ),
    }
}

/// The Arch package + installed keyring path that lets debootstrap *verify* a
/// distro's package signatures. Both are in Arch's official repos. Returns
/// `(package, keyring_path)`.
///
/// This exists because debootstrap does NOT fail when its keyring is absent — it
/// prints `W: Cannot check Release signature; keyring file not available` and
/// bootstraps the rootfs **unverified**. That's a silent supply-chain hole, so
/// we install the keyring and pass `--keyring` explicitly (see [`ensure_keyring`]
/// / [`bootstrap_cmd`]).
fn keyring_for(distro: &str) -> Option<(&'static str, &'static str)> {
    match distro.trim().to_ascii_lowercase().as_str() {
        "debian" => Some((
            "debian-archive-keyring",
            "/usr/share/keyrings/debian-archive-keyring.gpg",
        )),
        "ubuntu" => Some((
            "ubuntu-keyring",
            "/usr/share/keyrings/ubuntu-archive-keyring.gpg",
        )),
        _ => None,
    }
}

/// Apply every stratum in order. The engine step (`install.rs::apply`).
/// `locale` is the system's: new strata on Bedrock Linux get it too.
pub fn apply(strata: &[Stratum], locale: Option<&str>, ctx: &Ctx) -> Result<()> {
    if strata.is_empty() {
        return Ok(());
    }
    if brl::here(ctx) {
        return brl::apply(strata, locale, ctx);
    }
    check_here(strata, ctx)?;
    // Host-side tools the feature needs, as the union over the backends actually
    // used: debootstrap for debian/ubuntu, dnf + distribution-gpg-keys for fedora.
    // Installed once, idempotently, like flatpak.rs / gestures.rs auto-add deps.
    ensure_host_tools(strata, ctx)?;

    // Resolve bare-name shim ownership once, across all strata: two strata that
    // expose the same binary name would otherwise collide at /strata/.bin/<name>
    // (last applied silently wins). First in manifest order gets the bare name;
    // every exposed binary also gets an unambiguous <stratum>-<bin> alias.
    let mut built: Vec<Stratum> = strata.iter().filter(|s| !s.is_empty()).cloned().collect();
    for s in &mut built {
        let root = stratum_root(&s.name);
        println!("  · stratum '{}' ({}) → {root}", s.name, s.distro);
        build(s, &root, None, ctx)?;
        // What the manifest's own package list put here would be out of reach
        // without a shim. The host's program of that name stays first, though:
        // only `expose` goes ahead of it.
        for bin in programs(s, &root, ctx) {
            if !s.expose.contains(&bin) && (from_a_shim(&bin) || !ctx.check("sh", &["-c", "command -v \"$0\"", &bin])) {
                s.expose.push(bin);
            }
        }
    }
    let bare_winners: std::collections::HashSet<(String, String)> =
        bare_shim_winners(&built).into_iter().collect();
    for s in &built {
        write_enter_helper(s, ctx)?;
        write_shims(s, &bare_winners, ctx)?;
        write_desktop_entries(s, ctx)?;
    }

    // One profile.d drop-in puts all shims on PATH for every login shell.
    write_profile_d(ctx)?;
    // Passwordless launch for foreign user apps (so they run from the app menu,
    // not just a terminal). Safe/scoped — see write_sudoers.
    write_sudoers(ctx)?;
    Ok(())
}

/// Whether there's a way to set every stratum up, if only on Bedrock Linux.
pub fn check(strata: &[Stratum]) -> Result<()> {
    for s in strata.iter().filter(|s| !s.is_empty()) {
        validate_stratum_name(&s.name)?;
        if !brl::can_fetch(&id(&s.distro)) {
            backend_or_err(s)?;
        }
        if !s.packages.is_empty() && install_cmd(&s.distro, &s.packages).is_none() {
            bail!("stratum '{}': don't know how to install packages on {}", s.name, s.distro);
        }
    }
    Ok(())
}

/// Whether there's a way to get this distro, if only on Bedrock Linux.
pub fn known(distro: &str) -> bool {
    backend_for(distro).is_some() || brl::can_fetch(&id(distro))
}

/// Whether this system can: only Bedrock Linux can take in some distros.
pub fn check_here(strata: &[Stratum], ctx: &Ctx) -> Result<()> {
    match strata.iter().find(|s| !s.is_empty() && !can_build(s)) {
        Some(s) if !brl::here(ctx) => {
            bail!("stratum '{}': {} needs a Bedrock Linux system, and this isn't one", s.name, s.distro)
        }
        _ => Ok(()),
    }
}

/// Whether building it only takes [`host_tools`], and no other package on the way.
pub(crate) fn builds_alone(s: &Stratum) -> bool {
    matches!(backend_for(&s.distro), Some(Backend::Pacman | Backend::Apk))
}

/// Whether the engine can build this distro itself, checking its signatures.
pub fn can_build(s: &Stratum) -> bool {
    backend_for(&s.distro).is_some()
}

fn id(distro: &str) -> String {
    distro.trim().to_ascii_lowercase()
}

/// Whether the program is only on the host's PATH because of a shim of ours.
fn from_a_shim(bin: &str) -> bool {
    std::path::Path::new(&shim_path(bin)).exists()
}

/// The programs that came with the packages [`Stratum::named`] lists.
fn programs(s: &Stratum, root: &str, ctx: &Ctx) -> Vec<String> {
    let Some(backend) = backend_for(&s.distro).filter(|_| !s.named.is_empty()) else { return Vec::new() };
    let query = match backend {
        Backend::Debootstrap => "dpkg -L",
        Backend::Dnf => "rpm -ql",
        Backend::Apk => "apk info -qL",
        Backend::Pacman => "pacman -Qlq",
    };
    let names = s.named.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
    let files = ctx.output(true, "chroot", &[root, "/bin/sh", "-c", &format!("PATH={PATH}; {query} {names} 2>/dev/null; true")]);
    programs_in(&files.unwrap_or_default())
}

/// The names of the programs in a package's list of files.
fn programs_in(files: &str) -> Vec<String> {
    let mut out: Vec<String> = files
        .lines()
        .filter_map(|l| l.trim().trim_start_matches('/').rsplit_once('/'))
        .filter(|(dir, _)| matches!(*dir, "bin" | "sbin" | "usr/bin" | "usr/sbin" | "usr/games" | "usr/local/bin"))
        .map(|(_, name)| name.to_string())
        .filter(|n| !n.is_empty())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The stratum's root filesystem in `root`, its packages included, and with
/// `locale` if the distro needs telling.
pub fn build(s: &Stratum, root: &str, locale: Option<&str>, ctx: &Ctx) -> Result<()> {
    let backend = backend_or_err(s)?;
    let mut s = s.clone();
    if backend == Backend::Dnf && s.suite.is_none() {
        s.suite = newest_fedora(ctx);
    }
    let s = &s;

    // Verification is enforced per backend before any bytes land: debootstrap
    // gets an explicit --keyring; dnf verifies against distribution-gpg-keys.
    // Never bootstrap a root-privileged foreign rootfs unverified.
    let keyring = match backend {
        Backend::Debootstrap => {
            if s.snapshot.is_none() {
                println!(
                    "  · warning: stratum '{}' has no `snapshot` pin — it will bootstrap \
                     \"latest at install time\" and is NOT reproducible (docs §6)",
                    s.name
                );
            }
            Some(ensure_keyring(s, ctx)?)
        }
        Backend::Dnf => {
            ensure_fedora_key(s, ctx)?;
            if s.snapshot.is_some() {
                println!(
                    "  · note: `snapshot` pins aren't supported for fedora — ignoring \
                     (fedora has no debian-style snapshot archive)"
                );
            }
            None
        }
        Backend::Apk => {
            // Alpine's signing keys aren't packaged on Arch; the bootstrap
            // downloads them (+ `apk.static`) over HTTPS from the official CDN and
            // verifies against them (never `--allow-untrusted`). See apk_bootstrap_cmd.
            None
        }
        // The archive is checked with a key that's in here (pacman_bootstrap_cmd).
        Backend::Pacman => None,
    };

    bootstrap(s, backend, root, keyring.as_deref(), ctx)?;
    if let Some(cmd) = locale.and_then(|l| locale_cmd(backend, l)) {
        println!("  · giving it the system's language");
        in_new_root(root, &cmd, ctx)?;
    }
    if !s.packages.is_empty() {
        println!("  · installing {} package(s) inside the stratum", s.packages.len());
        let install = match backend {
            Backend::Pacman => {
                in_a_chroot(&format!("-S --needed {}", s.packages.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ")))
            }
            _ => in_stratum_install_cmd(backend, &s.packages),
        };
        in_new_root(root, &install, ctx)?;
    }
    if !ctx.before_bedrock {
        ctx.write_out(root)?;
    }
    Ok(())
}

/// What makes `locale` work in a new stratum. A minimal Debian or Fedora has
/// none but C, and its programs complain about any other. None if it needs
/// nothing, or it's a locale these don't cover.
fn locale_cmd(backend: Backend, locale: &str) -> Option<String> {
    let (name, charset) = locale.split_once('.')?;
    let known = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !known || matches!(name, "C" | "POSIX") || !matches!(charset, "UTF-8" | "utf8") {
        return None;
    }
    match backend {
        Backend::Debootstrap => Some(format!(
            "{} && echo '{name}.UTF-8 UTF-8' >> /etc/locale.gen && locale-gen",
            in_stratum_install_cmd(backend, &["locales".into()])
        )),
        Backend::Dnf => {
            let lang = name.split('_').next()?;
            Some(in_stratum_install_cmd(backend, &[format!("glibc-langpack-{lang}")]))
        }
        Backend::Pacman => Some(format!("echo '{name}.UTF-8 UTF-8' >> /etc/locale.gen && locale-gen")),
        Backend::Apk => None, // musl: always UTF-8
    }
}

/// Ensure the distro's archive keyring is installed so debootstrap actually
/// verifies package signatures, and return its path. debootstrap only *warns*
/// and proceeds unverified when the keyring is absent, so we install it from
/// Arch's official repos and hard-fail if it's still missing — refusing to
/// bootstrap a root-privileged foreign rootfs from unverified packages.
fn ensure_keyring(s: &Stratum, ctx: &Ctx) -> Result<String> {
    let (pkg, path) = keyring_for(&s.distro).ok_or_else(|| {
        anyhow::anyhow!(
            "stratum '{}': no known archive keyring for distro '{}' — cannot verify \
             signatures, refusing to bootstrap",
            s.name,
            s.distro
        )
    })?;
    if !ctx.check("test", &["-f", path]) {
        println!("  · installing {pkg} so the bootstrap can verify package signatures");
        crate::packages::ensure(&[pkg], ctx)?;
    }
    if !ctx.dry_run && !ctx.check("test", &["-f", path]) {
        bail!(
            "stratum '{}': archive keyring {path} still missing after installing {pkg} — \
             refusing to bootstrap unverified (a supply-chain risk)",
            s.name
        );
    }
    Ok(path.to_string())
}

/// The packages setting these strata up takes, by Arch's names: each used
/// backend's own.
pub fn host_tools(strata: &[Stratum]) -> Vec<&'static str> {
    let backends = used_backends(strata);
    if backends.is_empty() {
        return Vec::new();
    }
    let mut pkgs = Vec::new();
    if backends.contains(&Backend::Debootstrap) {
        pkgs.push("debootstrap");
        // dpkg gives debootstrap a reliable host arch: `dpkg --print-architecture`
        // → `amd64`. Without it, debootstrap falls back to `pacman-conf
        // Architecture`, which on CachyOS/hwcaps installs is multi-line
        // (x86_64 x86_64_v2 x86_64_v3) and dies with "Unknown architecture".
        pkgs.push("dpkg");
    }
    if backends.contains(&Backend::Dnf) {
        // dnf5 is Arch's current dnf (the older `dnf` package is dnf4 and
        // *conflicts* with dnf5); distribution-gpg-keys carries the Fedora keys.
        pkgs.push("dnf5");
        pkgs.push("distribution-gpg-keys");
    }
    if backends.contains(&Backend::Apk) {
        // Alpine bootstrap downloads apk.static + keys itself; it just needs curl.
        pkgs.push("curl");
    }
    if backends.contains(&Backend::Pacman) {
        pkgs.extend(["curl", "tar", "zstd", "gnupg"].iter().filter(|p| !pkgs.contains(p)).copied().collect::<Vec<_>>());
    }
    for s in strata.iter().filter(|s| !s.is_empty()) {
        if let Some((pkg, _)) = keyring_for(&s.distro).filter(|(pkg, _)| !pkgs.contains(pkg)) {
            pkgs.push(pkg);
        }
    }
    pkgs
}

/// Install [`host_tools`].
pub fn ensure_host_tools(strata: &[Stratum], ctx: &Ctx) -> Result<()> {
    let pkgs = host_tools(strata);
    if pkgs.is_empty() {
        return Ok(());
    }
    println!("  · ensuring strata host tools: {}", pkgs.join(", "));
    crate::packages::ensure(&pkgs, ctx)
}

/// The set of backends actually referenced by the (non-empty) strata.
fn used_backends(strata: &[Stratum]) -> std::collections::HashSet<Backend> {
    strata
        .iter()
        .filter(|s| !s.is_empty())
        .filter_map(|s| backend_for(&s.distro))
        .collect()
}

/// Verify the pinned Fedora release's signing key is present (from
/// `distribution-gpg-keys`, installed by [`ensure_host_tools`]) before letting
/// dnf bootstrap. A missing key almost always means an unknown/typo release — we
/// refuse rather than let the bootstrap fall back to unverified.
fn ensure_fedora_key(s: &Stratum, ctx: &Ctx) -> Result<()> {
    let rel = s.suite.clone().unwrap_or_else(|| FEDORA_DEFAULT_RELEASE.to_string());
    let key = fedora_key_path(&rel);
    if !ctx.dry_run && !ctx.check("test", &["-f", &key]) {
        bail!(
            "stratum '{}': Fedora signing key not found at {key} — unknown release '{rel}'? \
             (distribution-gpg-keys ships current ones) — refusing to bootstrap unverified",
            s.name
        );
    }
    Ok(())
}

/// Bootstrap the rootfs if it isn't already there. Idempotent: an existing
/// os-release (or alpine-release) means "already bootstrapped, skip".
fn bootstrap(s: &Stratum, backend: Backend, root: &str, keyring: Option<&str>, ctx: &Ctx) -> Result<()> {
    if ctx.check("test", &["-f", &format!("{root}/etc/os-release")]) {
        println!("  · rootfs already bootstrapped — skipping");
        return Ok(());
    }
    println!("  · bootstrapping rootfs (this pulls a base system — minutes)");
    let cmd = bootstrap_cmd(s, backend, root, keyring)?;
    ctx.shell_unsynced(&retried(&cmd))?;
    if backend == Backend::Pacman {
        in_new_root(root, &arch_first_steps(&s.packages), ctx)?;
    }
    if let Some(lines) = update_sources(s) {
        ctx.shell(&format!("printf %s {} >> {}", shell_quote(&lines), shell_quote(&format!("{root}/etc/apt/sources.list"))), true)?;
        // The base system is as old as the release: bring it up to date.
        in_new_root(
            root,
            "export DEBIAN_FRONTEND=noninteractive; apt-get update && apt-get -y upgrade",
            ctx,
        )?;
    }
    Ok(())
}

/// A command line that downloads, tried again when it fails: a poor connection
/// drops one of a few hundred packages easily, and these pick up where they
/// were. Each try is a shell of its own, so `set -e` in it works.
pub fn retried(cmd: &str) -> String {
    format!(
        "export PATH={PATH}; n=1; until sh -c {}; do [ $n -lt {TRIES} ] || exit 1; \
         echo \"  · that failed (a poor connection?): trying again, $n/{}\"; n=$((n+1)); sleep 10; done",
        shell_quote(cmd),
        TRIES - 1
    )
}

const TRIES: u32 = 4;

/// Where programs are on any distro. Arch keeps its own in fewer places, and an
/// installer's PATH may list only those: Alpine's `apk` is in /sbin.
pub const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Run `script` as root with the kernel's folders in `root` (`$R` there), for what
/// packages run when they're installed. In namespaces of its own: nothing stays
/// mounted or running. It's what `arch-chroot` does, whose package brings pacman
/// along on Fedora. The shell stays process 1, outside `root`: Debian's packages
/// go by that to know they're in a chroot.
pub(crate) fn with_folders(root: &str, script: &str) -> String {
    let inside = format!(
        "R={}; mkdir -p \"$R/proc\" \"$R/sys\" \"$R/dev\" \"$R/run\"\n\
         mount -t proc proc \"$R/proc\"; mount -t sysfs -o ro sysfs \"$R/sys\"; mount --rbind /dev \"$R/dev\"\n\
         mount -t tmpfs -o mode=755 tmpfs \"$R/run\"\n{script}\nexit 0",
        shell_quote(root)
    );
    format!("unshare --mount --propagation private --pid --fork --kill-child sh -ec {}", shell_quote(&inside))
}

/// Run a command line inside a new root filesystem.
pub(crate) fn in_new_root(root: &str, inner: &str, ctx: &Ctx) -> Result<()> {
    // Plant a real resolv.conf first: Fedora ships /etc/resolv.conf
    // as a *dangling* symlink (→ systemd-resolved's stub), so the package manager
    // inside can't resolve mirrors. rm the symlink, then copy the host's.
    let cmd = format!(
        "rm -f {root}/etc/resolv.conf; cp -L /etc/resolv.conf {root}/etc/resolv.conf 2>/dev/null || true; \
         {inside}",
        inside = with_folders(root, &format!("chroot \"$R\" /bin/sh -c {}", shell_quote(inner))),
    );
    ctx.shell_unsynced(&retried(&cmd))
}

/// Write the per-stratum "enter" helper into libexec and mark it executable.
fn write_enter_helper(s: &Stratum, ctx: &Ctx) -> Result<()> {
    let path = enter_helper_path(&s.name);
    ctx.write_root(&path, &enter_helper_script(s))?;
    ctx.sudo("chmod", &["0755", &path])
}

/// Bring the enter helper of a stratum made by an older engine up to date, with
/// the shares it has. Older ones let a package manager write into the host's
/// `/usr/share`.
pub fn refresh_enter_helper(name: &str, ctx: &Ctx) -> Result<()> {
    let Ok(old) = std::fs::read_to_string(enter_helper_path(name)) else {
        return Ok(());
    };
    let s = Stratum { name: name.to_string(), share: shares_in(&old), ..Stratum::of("") };
    if enter_helper_script(&s) == old {
        return Ok(());
    }
    write_enter_helper(&s, ctx)
}

/// [`refresh_enter_helper`] for every stratum there is.
pub fn refresh_enter_helpers(ctx: &Ctx) {
    for e in std::fs::read_dir(LIBEXEC_DIR).into_iter().flatten().flatten() {
        if let Some(name) = e.file_name().to_string_lossy().strip_prefix("enter-") {
            if let Err(e) = refresh_enter_helper(name, ctx) {
                println!("  · warning: couldn't update how '{name}' is entered ({e:#})");
            }
        }
    }
}

/// The shares an enter helper sets up. Pure.
fn shares_in(helper: &str) -> Vec<String> {
    let bound = helper.lines().find_map(|l| l.trim().strip_prefix("for m in ")).unwrap_or_default();
    let mut shares: Vec<String> =
        bound.trim_end_matches("; do").split(' ').filter(|m| matches!(*m, "home" | "tmp")).map(String::from).collect();
    if helper.contains("cp -L /etc/resolv.conf") {
        shares.push("resolv".into());
    }
    // An empty list would mean the default shares; this one is always there.
    shares.push("wayland".into());
    shares
}

/// Write shims for a stratum's exposed binaries. Each binary always gets an
/// unambiguous `<stratum>-<bin>` shim; the bare `<bin>` name goes to whichever
/// stratum won it in manifest order (`bare_winners`), and a collision on a later
/// stratum warns instead of silently overwriting.
fn write_shims(
    s: &Stratum,
    bare_winners: &std::collections::HashSet<(String, String)>,
    ctx: &Ctx,
) -> Result<()> {
    if s.expose.is_empty() {
        println!("  · no `expose` list — stratum installed but nothing on host PATH");
        return Ok(());
    }
    for bin in &s.expose {
        let script = shim_script(&s.name, bin);

        // Always: a stratum-prefixed alias, reachable even when the bare name is
        // claimed by another stratum.
        let alias = shim_path(&prefixed_name(&s.name, bin));
        println!("  · expose {} → {alias}", prefixed_name(&s.name, bin));
        ctx.write_root(&alias, &script)?;
        ctx.sudo("chmod", &["0755", &alias])?;

        // The bare name: only the winning stratum writes it; others warn.
        if bare_winners.contains(&(s.name.clone(), bin.clone())) {
            let bare = shim_path(bin);
            ctx.write_root(&bare, &script)?;
            ctx.sudo("chmod", &["0755", &bare])?;
            println!("    also on PATH as `{bin}`");
        } else {
            println!(
                "  · note: `{bin}` is already exposed by an earlier stratum — this one \
                 is reachable as `{}` (bare `{bin}` unchanged)",
                prefixed_name(&s.name, bin)
            );
        }
    }
    Ok(())
}

/// Mirror each exposed **GUI** app's `.desktop` onto the host so it shows up in
/// the application menu / launcher (fuzzel, rofi, …), launching through the shim.
/// Only binaries that actually ship a `.desktop` get an entry — CLI tools (htop,
/// git, apt) don't, so the menu isn't cluttered. A `.desktop` matches an exposed
/// binary either by **filename** (`chromium` → `chromium.desktop`) or by its
/// **`Exec` program** (`org.mozilla.firefox.desktop` whose `Exec` runs `firefox`)
/// — so reverse-DNS- and wrapper-named entries still surface in the launcher.
fn write_desktop_entries(s: &Stratum, ctx: &Ctx) -> Result<()> {
    let root = stratum_root(&s.name);
    let appdir = format!("{root}/usr/share/applications");
    // Read the stratum's .desktop files once (filename, content).
    let desktops: Vec<(String, String)> = std::fs::read_dir(&appdir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("desktop"))
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Some((name, std::fs::read_to_string(e.path()).ok()?))
        })
        .collect();

    let mut written: std::collections::HashSet<String> = Default::default();
    for bin in &s.expose {
        if runs_as_root(bin) {
            continue; // package managers aren't GUI apps
        }
        for (name, content) in &desktops {
            let matches = name == &format!("{bin}.desktop")
                || desktop_exec_bin(content).as_deref() == Some(bin.as_str());
            if !matches || written.contains(name) {
                continue; // no match, or already mirrored under another bin
            }
            let entry = rewrite_icons(&rewrite_desktop(content, &shim_path(bin)), Path::new(&root), Path::new("/"));
            let dest = format!("{APPLICATIONS_DIR}/strata-{}-{name}", s.name);
            println!("  · menu entry for {bin} → {dest}");
            ctx.write_root(&dest, &entry)?;
            written.insert(name.clone());
        }
    }
    Ok(())
}

/// The program a `.desktop` launches: the basename of the first token of its
/// first `Exec=` line (field codes like `%U` and any path stripped). Lets us
/// match a `.desktop` to an exposed binary when the filename isn't `<bin>.desktop`.
fn desktop_exec_bin(content: &str) -> Option<String> {
    let rest = content.lines().find_map(|l| l.strip_prefix("Exec="))?;
    let first = rest.split_whitespace().next()?;
    Some(first.rsplit(['/', '\\']).next().unwrap_or(first).to_string())
}

/// Rewrite a stratum's `.desktop` so it launches through our shim instead of the
/// (host-invisible) foreign binary: point every `Exec=`/`TryExec=` at the shim
/// (keeping the field codes like `%U`), disable D-Bus activation (which can't
/// work through the shim), and tag it generated. Pure — unit-tested.
fn rewrite_desktop(content: &str, shim: &str) -> String {
    let mut out = String::from("# Generated by ManifestOS strata — launches via the shim; do not edit.\n");
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Exec=") {
            let args = rest.split_once(char::is_whitespace).map_or("", |(_, a)| a);
            if args.is_empty() {
                out.push_str(&format!("Exec={shim}\n"));
            } else {
                out.push_str(&format!("Exec={shim} {args}\n"));
            }
        } else if line.starts_with("TryExec=") {
            out.push_str(&format!("TryExec={shim}\n"));
        } else if line.starts_with("DBusActivatable=") {
            out.push_str("DBusActivatable=false\n");
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Point a menu entry's icons into the stratum, where the host's menu wouldn't
/// look for them. A name the host has an icon for stays, so that the icon theme
/// can draw it.
fn rewrite_icons(entry: &str, stratum: &Path, host: &Path) -> String {
    entry
        .lines()
        .map(|line| {
            let icon = line.strip_prefix("Icon=").map(str::trim).filter(|name| find_icon(host, name).is_none());
            match icon.and_then(|name| find_icon(stratum, name)) {
                Some(path) => format!("Icon={}\n", path.display()),
                None => format!("{line}\n"),
            }
        })
        .collect()
}

/// The best file for an icon in a system at `root`: a drawing, else the largest
/// picture. One given by its path is looked for there.
fn find_icon(root: &Path, name: &str) -> Option<PathBuf> {
    if let Some(path) = name.strip_prefix('/') {
        return Some(root.join(path)).filter(|p| p.is_file());
    }
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let share = root.join("usr/share");
    let sizes = std::fs::read_dir(share.join("icons/hicolor")).into_iter().flatten().flatten();
    let mut found: Vec<(u32, PathBuf)> = sizes
        .filter_map(|e| {
            let size = e.file_name().to_string_lossy().into_owned();
            let rank = if size == "scalable" { u32::MAX } else { size.split('x').next()?.parse().ok()? };
            Some((rank, e.path().join("apps")))
        })
        .flat_map(|(rank, dir)| ["svg", "png"].map(|ext| (rank, dir.join(format!("{name}.{ext}")))))
        .filter(|(_, path)| path.is_file())
        .collect();
    found.sort();
    found.pop().map(|(_, path)| path).or_else(|| {
        ["", ".svg", ".png", ".xpm"].iter().map(|ext| share.join(format!("pixmaps/{name}{ext}"))).find(|p| p.is_file())
    })
}

/// Put the shim dir on PATH for every login shell.
fn write_profile_d(ctx: &Ctx) -> Result<()> {
    ctx.write_root(PROFILE_D, &profile_d_script())
}

/// A scoped sudoers drop-in so foreign **user** apps launch without a password
/// prompt every time (the difference between "chromium works if I type it in a
/// terminal and enter my password" and "it's in my app menu, one click").
///
/// Safe because it's narrow on two axes: only the **user**-mode enter helper is
/// passwordless (package managers run root-mode and still prompt), and the helper
/// itself refuses unless the requested uid equals `$SUDO_UID` — so a caller can
/// only ever run foreign apps **as themselves**, never as root. Validated with
/// `visudo -c` before it goes live, since a malformed sudoers file breaks sudo.
fn write_sudoers(ctx: &Ctx) -> Result<()> {
    let body = format!(
        "# ManifestOS strata — passwordless launch of foreign USER apps (generated).\n\
         # Only user-mode is passwordless, and the enter helper enforces\n\
         # uid == $SUDO_UID, so this lets a user run foreign apps as *themselves*\n\
         # only — never as root. Package managers (root mode) still prompt.\n\
         ALL ALL=(root) NOPASSWD: {LIBEXEC_DIR}/enter-* user *\n",
    );
    // Stage under a dot-name (sudo ignores dotfiles in sudoers.d), validate, then
    // move into place — a syntax error must never reach an active sudoers file.
    let staged = format!("{SUDOERS}.staged");
    ctx.write_root(&staged, &body)?;
    ctx.sudo("chmod", &["0440", &staged])?;
    if ctx.dry_run || ctx.sudo_check("visudo", &["-cf", &staged]) {
        ctx.sudo("mv", &["-f", &staged, SUDOERS])
    } else {
        let _ = ctx.sudo("rm", &["-f", &staged]);
        bail!("generated strata sudoers file failed `visudo -c` validation — not installing");
    }
}

/// The handler function lives here; interactive shells source it from this path.
const CNF_LIB: &str = "/etc/manifest-os/strata-cnf.sh";
/// Marker so the source line is added at most once per rc file.
const CNF_MARKER: &str = "manifest-os-strata-cnf";

/// Install the "command not found → offer a stratum" shell handler. Written on
/// every install (not just when strata are declared) so a fresh system can offer
/// to add Debian/Fedora the first time someone types `apt`/`dnf`.
///
/// It must load in **interactive** shells, so a single `/etc/profile.d` drop-in
/// is not enough: zsh never sources `/etc/profile.d`, and it only covers login
/// shells anyway. We keep the handler in one lib and source it from the files
/// interactive shells actually read — `/etc/bash.bashrc` (bash), `/etc/zsh/zshrc`
/// (zsh) — plus a profile.d shim for login bash. Idempotent.
pub fn write_cnf_handler(ctx: &Ctx) -> Result<()> {
    ctx.write_root(CNF_LIB, cnf_handler_script())?;
    let src = format!("[ -r {CNF_LIB} ] && . {CNF_LIB}  # {CNF_MARKER}");
    // profile.d shim (login bash): a plain file that just sources the lib.
    ctx.write_root("/etc/profile.d/09-manifest-strata-cnf.sh", &format!("{src}\n"))?;
    // Interactive bash + zsh: append the source line once, guarded by the marker.
    // Both /etc/zsh/zshrc (vanilla zsh) and /etc/zsh/zshrc.local (sourced by
    // grml-zsh-config, which owns /etc/zsh/zshrc on our images) so it loads
    // whichever zsh setup the system ended up with.
    // Fedora's shells read /etc/profile.d every time, so there it's done.
    let rcs: &[&str] = match ctx.base {
        crate::base::Base::Fedora => &[],
        // Its own /usr/etc/bash.bashrc reads this one.
        crate::base::Base::OpenSuse => &["/etc/bash.bashrc.local"],
        _ => &["/etc/bash.bashrc", "/etc/zsh/zshrc", "/etc/zsh/zshrc.local"],
    };
    for rc in rcs {
        let dir = rc.rsplit_once('/').map(|(d, _)| d).unwrap_or("/etc");
        ctx.shell(
            &format!(
                "mkdir -p {dir}; touch {rc}; grep -q {marker} {rc} 2>/dev/null || printf '%s\\n' {src} >> {rc}",
                dir = shell_quote(dir),
                rc = shell_quote(rc),
                marker = shell_quote(CNF_MARKER),
                src = shell_quote(&src),
            ),
            true,
        )?;
    }

    // "Open a .deb/.rpm to install it" — a `strata-install` command + a
    // file-manager handler, so double-clicking (or `xdg-open`ing) a foreign
    // package file installs it into the matching stratum, offering to add one if
    // none is set up. Written on every install like the CNF handler above; mirrors
    // the Android `.apkm` handler in `crate::android`.
    // Thin stub → the current binary's `strata-install` logic, so `pacman -Syu`
    // keeps it current with no regeneration. Same mechanism as the Android stubs.
    ctx.write_root(STRATA_INSTALL, &crate::android::thin_stub("strata-install"))?;
    ctx.sudo("chmod", &["0755", STRATA_INSTALL])?;
    // The shared GUI wrapper the handler Execs (also written by the android step;
    // written here too so .deb/.rpm open-to-install works with no android block).
    ctx.write_root(
        "/usr/local/bin/manifest-install-gui",
        &crate::android::thin_stub("manifest-install-gui"),
    )?;
    ctx.sudo("chmod", &["0755", "/usr/local/bin/manifest-install-gui"])?;
    // …and the password dialog it points SUDO_ASKPASS at, for the same reason:
    // a file-manager launch has no terminal to type a password into.
    crate::android::write_askpass(ctx)?;
    ctx.write_root(DEB_RPM_HANDLER, deb_rpm_handler_desktop())?;
    ctx.shell(
        &format!("update-desktop-database {APPLICATIONS_DIR} 2>/dev/null || true"),
        true,
    )?;
    // Register the Android file types + handler too, even when Waydroid isn't
    // installed: opening an .apk/.apkm then OFFERS to set Android up (the same
    // "add if used" flow as command-not-found), instead of there being no
    // handler at all. Also writes the shared GUI wrapper + MIME defaults.
    crate::android::refresh_file_handlers(ctx)?;
    Ok(())
}

/// `strata-install <file.deb|.rpm> …` — install a foreign package file into the
/// stratum whose distro matches (Debian/Ubuntu for `.deb`, Fedora/RHEL-family for
/// `.rpm`), offering to bootstrap one if none exists. The file is copied into
/// `/tmp` (bound into every stratum) so it's reachable from inside the chroot.
pub fn strata_install_script() -> &'static str {
    r####"#!/bin/sh
# ManifestOS — install a foreign package file into its stratum (generated; do not edit).
# Usage: strata-install <file.deb | file.rpm> …
set -e
[ $# -ge 1 ] || { echo 'usage: strata-install <file.deb | file.rpm> …' >&2; exit 2; }

bedrock() { [ -d /bedrock/run/enabled_strata ]; }

find_stratum() {  # $1 = distro IDs, e.g. 'debian|ubuntu'
  # "/" for this very system.
  case "|$1|" in *"|debian|"*) [ ! -e /var/lib/dpkg/info/base-files.list ] || { echo /; return 0; } ;; esac
  case "|$1|" in *"|fedora|"*) [ ! -e /etc/yum.repos.d/fedora.repo ] || [ -d /etc/pacman.d ] || { echo /; return 0; } ;; esac
  if bedrock; then
    for name in $(/bedrock/bin/brl list); do
      id=$(sed -n 's/^ID=//p' "/bedrock/strata/$name/etc/os-release" 2>/dev/null | tr -d '"' | head -n1)
      case "|$1|" in *"|$id|"*) echo "$name"; return 0 ;; esac
    done
    return 1
  fi
  for h in /strata/.libexec/enter-*; do
    [ -e "$h" ] || continue
    name=${h#/strata/.libexec/enter-}
    id=$(sed -n 's/^ID=//p' "/strata/$name/etc/os-release" 2>/dev/null | tr -d '"' | head -n1)
    case "|$1|" in *"|$id|"*) echo "$name"; return 0 ;; esac
  done
  return 1
}

inside() {  # as root in stratum $1
  s=$1; shift
  if [ "$s" = / ]; then sudo "$@"; return; fi
  if bedrock; then sudo /bedrock/bin/strat -r "$s" "$@"; else sudo /strata/.libexec/enter-"$s" root "$@"; fi
}

# Copy the package where the stratum can see it (/tmp is bound in), then install.
staged() { d=$(mktemp -d /tmp/strata-install.XXXXXX); cp "$1" "$d/"; echo "$d/$(basename "$1")"; }

install_deb() {
  s=$(find_stratum 'debian|ubuntu') || {
    printf '\nNo Debian/Ubuntu system is set up (needed for .deb). Add one now? [y/N] ' >&2
    read -r r; case $r in [yY]|[yY][eE][sS]) sudo manifest strata add debian --expose apt dpkg && s=debian ;; *) echo 'Cancelled.' >&2; return 1 ;; esac
  }
  p=$(staged "$1")
  inside "$s" sh -c "apt-get update; apt-get install -y '$p' || { dpkg -i '$p'; apt-get install -f -y; }"
  rm -rf "$(dirname "$p")"
}

install_rpm() {
  s=$(find_stratum 'fedora|rhel|centos|rocky|almalinux') || {
    printf '\nNo Fedora system is set up (needed for .rpm). Add one now? [y/N] ' >&2
    read -r r; case $r in [yY]|[yY][eE][sS]) sudo manifest strata add fedora --expose dnf rpm && s=fedora ;; *) echo 'Cancelled.' >&2; return 1 ;; esac
  }
  p=$(staged "$1")
  inside "$s" dnf install -y "$p"
  rm -rf "$(dirname "$p")"
}

for f in "$@"; do
  case "$f" in
    *.deb) install_deb "$f" ;;
    *.rpm) install_rpm "$f" ;;
    *.apk|*.apkm|*.apks|*.xapk)   # Android app — hand off to android-install.
      if command -v android-install >/dev/null 2>&1; then android-install "$f";
      else echo "strata-install: '$f' is an Android app — set up Android first: manifest android" >&2; exit 1; fi ;;
    *) echo "strata-install: don't know how to install '$f' (expected .deb/.rpm/.apk*)" >&2; exit 1 ;;
  esac
done
"####
}

/// The file-manager "open with" handler for `.deb`/`.rpm` (standard MIME types,
/// already in shared-mime-info) pointing at `strata-install`. Pure — tested.
fn deb_rpm_handler_desktop() -> &'static str {
    // Uses the shared GUI wrapper (opens a terminal when there is one, else
    // notifies) — `Terminal=true` silently fails in file managers with no
    // terminal configured. See `crate::android::gui_install_script`.
    "[Desktop Entry]\n\
     Type=Application\n\
     Name=Install to its Linux system (strata)\n\
     Comment=Install a .deb or .rpm into the matching foreign-distro stratum\n\
     Exec=/usr/local/bin/manifest-install-gui %f\n\
     TryExec=/usr/local/bin/manifest-install-gui\n\
     Icon=package-x-generic\n\
     Terminal=false\n\
     Categories=System;\n\
     MimeType=application/vnd.debian.binary-package;application/x-deb;application/x-rpm;application/x-redhat-package-manager;\n\
     NoDisplay=false\n"
}

// ---------------------------------------------------------------------------
// Removal: the reverse of `apply_one`
// ---------------------------------------------------------------------------

/// Remove the stratum `name` from this host: everything [`apply_one`] (and the
/// auto-expose shims it spawns) wrote for it. `remaining` is the strata that
/// stay, in manifest order; it decides who inherits a bare shim name this
/// stratum held, and whether the shared files go too.
///
/// Order matters for safety. Entry points go first (shims, menu entries, the
/// enter helper), so nothing can start a process in the stratum while it is
/// being deleted. Then every mount under the rootfs is unmounted, and the
/// rootfs is deleted only once none is left: a bind of `/home` still mounted
/// under `/strata/<name>/home` would otherwise be deleted with it. `rm` also
/// gets `--one-file-system` as a second guard.
///
/// What the stratum shares with the others stays while any other remains: the
/// sudoers drop-in is one wildcard rule over every `enter-*` helper (see
/// [`write_sudoers`]), and the profile.d PATH entry covers all of `.bin`. When
/// the last stratum goes, they go too, the way `apply` only writes them when
/// there is a stratum.
pub fn remove(name: &str, remaining: &[Stratum], ctx: &Ctx) -> Result<()> {
    validate_stratum_name(name)?;
    if brl::running() {
        return brl::remove(name, ctx);
    }
    let root = stratum_root(name);
    let helper = enter_helper_path(name);
    let rootfs = std::path::Path::new(&root).is_dir();
    let has_helper = std::path::Path::new(&helper).exists();

    // Shims: every `.bin` entry that hands off to this stratum's helper. Read by
    // content, not name, since `<name>-<bin>` can't tell `debian` from `debian-sid`.
    let shims: Vec<(String, String)> = read_dir_files(BIN_DIR)
        .into_iter()
        .filter_map(|(file, content)| match shim_target(&content) {
            Some((stratum, bin)) if stratum == name => Some((file, bin)),
            _ => None,
        })
        .collect();

    let menu_files: Vec<(String, String)> = read_dir_files(APPLICATIONS_DIR);
    let others: Vec<String> = remaining.iter().map(|s| s.name.clone()).collect();
    let menu = owned_menu_entries(&menu_files, name, &others);

    if !rootfs && !has_helper && shims.is_empty() && menu.is_empty() {
        bail!("no stratum named '{name}' on this system (nothing under {root})");
    }

    // Refuse while something runs inside: deleting a rootfs under a live
    // process breaks it in odd ways, and its private mounts hold the tree.
    let busy = procs_rooted_in(&root);
    if !busy.is_empty() {
        let pids = busy.iter().map(u32::to_string).collect::<Vec<_>>().join(", ");
        if ctx.dry_run {
            println!("  · note: processes still run inside '{name}' (pid {pids}); a real run refuses");
        } else {
            bail!(
                "stratum '{name}' is in use: process(es) {pids} run inside {root}. \
                 Close them and try again."
            );
        }
    }

    println!("  · removing stratum '{name}' → {root}");

    let mut freed_bare = Vec::new();
    for (file, bin) in &shims {
        if file == bin {
            freed_bare.push(bin.clone());
        }
        ctx.sudo("rm", &["-f", &shim_path(file)])?;
    }
    for entry in &menu {
        ctx.sudo("rm", &["-f", &format!("{APPLICATIONS_DIR}/{entry}")])?;
    }
    if has_helper {
        ctx.sudo("rm", &["-f", &helper])?;
    }

    if rootfs {
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        for m in mounts_under(&mountinfo, &root) {
            ctx.sudo("umount", &[&m])?;
        }
        if !ctx.dry_run {
            let left = mounts_under(
                &std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(),
                &root,
            );
            if !left.is_empty() {
                bail!(
                    "stratum '{name}': still mounted after unmounting ({}). \
                     Not deleting {root}.",
                    left.join(", ")
                );
            }
        }
        ctx.sudo("rm", &["-rf", "--one-file-system", "--", &root])?;
    }

    // A bare name this stratum held goes to the next stratum that exposes it,
    // by the same first-in-order rule `apply` uses (see [`bare_shim_winners`]).
    for (stratum, bin) in bare_reassignments(&freed_bare, remaining) {
        let bare = shim_path(&bin);
        println!("  · `{bin}` now runs from stratum '{stratum}'");
        ctx.write_root(&bare, &shim_script(&stratum, &bin))?;
        ctx.sudo("chmod", &["0755", &bare])?;
    }

    if remaining.iter().all(Stratum::is_empty) {
        println!("  · no strata left: removing the shared PATH entry and sudoers rule");
        ctx.sudo("rm", &["-f", PROFILE_D, SUDOERS])?;
        ctx.shell(
            &format!("rmdir --ignore-fail-on-non-empty {BIN_DIR} {LIBEXEC_DIR} 2>/dev/null || true"),
            true,
        )?;
    }
    Ok(())
}

/// Every regular file in `dir` as `(file name, content)`. Missing dir or an
/// unreadable file is skipped: the callers only look for what we generated.
fn read_dir_files(dir: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            Some((name, std::fs::read_to_string(e.path()).ok()?))
        })
        .collect();
    out.sort();
    out
}

/// PIDs whose root directory is `root` or inside it: processes a shim or the
/// enter helper chrooted into the stratum. Other users' processes need root
/// to read; run as a user, only your own are seen.
fn procs_rooted_in(root: &str) -> Vec<u32> {
    let mut pids: Vec<u32> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            let r = std::fs::read_link(e.path().join("root")).ok()?;
            path_is_within(&r.to_string_lossy(), root).then_some(pid)
        })
        .collect();
    pids.sort();
    pids
}

// ---------------------------------------------------------------------------
// Pure logic (unit-tested; no side effects)
// ---------------------------------------------------------------------------

/// A stratum name is a bare word: it names `/strata/<name>`, so a `/`, a
/// leading `.` (the `.bin`/`.libexec` dirs, `..`) or whitespace would point the
/// removal somewhere else.
fn validate_stratum_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && !name.starts_with('-')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !ok {
        bail!("'{name}' is not a stratum name (a bare word such as `debian` or `ubuntu-noble`)");
    }
    Ok(())
}

/// The `(stratum, bin)` a generated shim runs, read from the line that calls the
/// enter helper: `… /strata/.libexec/enter-<stratum> <mode> … '<bin>' "$@"`.
/// The binary is the last single-quoted word before `"$@"`, which holds for
/// root shims, user shims (whose earlier `tr ' ' ,` has quotes of its own) and
/// the older one-mode shape. None for anything that isn't a strata shim.
pub fn shim_target(content: &str) -> Option<(String, String)> {
    let needle = format!("{LIBEXEC_DIR}/enter-");
    let line = content.lines().find(|l| l.contains(&needle) && l.contains("\"$@\""))?;
    let after = line.split_once(&needle)?.1;
    let stratum = after.split_whitespace().next()?;
    let head = after.rsplit_once("' \"$@\"")?.0;
    let bin = head.rsplit_once('\'')?.1;
    (!stratum.is_empty() && !bin.is_empty()).then(|| (stratum.to_string(), bin.to_string()))
}

/// The menu entries [`write_desktop_entries`] wrote for stratum `name`:
/// `strata-<name>-<file>.desktop` carrying our generated header. A file that
/// belongs to another stratum whose name extends this one (`strata-debian-sid-…`
/// when removing `debian`) is left alone.
fn owned_menu_entries(files: &[(String, String)], name: &str, others: &[String]) -> Vec<String> {
    let prefix = format!("strata-{name}-");
    let extends = format!("{name}-");
    let longer: Vec<String> = others
        .iter()
        .filter(|o| o.starts_with(&extends))
        .map(|o| format!("strata-{o}-"))
        .collect();
    files
        .iter()
        .filter(|(f, c)| {
            f.starts_with(&prefix)
                && f.ends_with(".desktop")
                && c.starts_with("# Generated by ManifestOS strata")
                && !longer.iter().any(|l| f.starts_with(l.as_str()))
        })
        .map(|(f, _)| f.clone())
        .collect()
}

/// Mount points at or under `root`, from `/proc/self/mountinfo`, deepest first
/// so each can be unmounted before its parent.
fn mounts_under(mountinfo: &str, root: &str) -> Vec<String> {
    let mut out: Vec<String> = mountinfo
        .lines()
        .filter_map(|l| l.split(' ').nth(4))
        .map(unescape_mountinfo)
        .filter(|m| path_is_within(m, root))
        .collect();
    // No dedup: two mounts stacked on one point take one umount each.
    out.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then(b.cmp(a)));
    out
}

/// mountinfo writes space, tab, newline and backslash in paths as octal escapes.
pub(crate) fn unescape_mountinfo(s: &str) -> String {
    s.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// Whether `path` is `root` or below it (by path component, so `/strata/deb`
/// is not inside `/strata/de`).
fn path_is_within(path: &str, root: &str) -> bool {
    let root = root.trim_end_matches('/');
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

/// For each bare binary name a removed stratum held, the first remaining
/// stratum (in order) that exposes it, which now gets the bare name.
fn bare_reassignments(freed: &[String], remaining: &[Stratum]) -> Vec<(String, String)> {
    freed
        .iter()
        .filter_map(|bin| {
            remaining
                .iter()
                .filter(|s| !s.is_empty())
                .find(|s| s.expose.contains(bin))
                .map(|s| (s.name.clone(), bin.clone()))
        })
        .collect()
}

fn stratum_root(name: &str) -> String {
    format!("{STRATA_ROOT}/{name}")
}

fn enter_helper_path(name: &str) -> String {
    format!("{LIBEXEC_DIR}/enter-{name}")
}

fn shim_path(bin: &str) -> String {
    format!("{BIN_DIR}/{bin}")
}

/// The unambiguous per-stratum alias name for an exposed binary, e.g.
/// `debian-apt`. Always generated so every exposed binary is reachable even when
/// two strata expose the same bare name.
fn prefixed_name(stratum: &str, bin: &str) -> String {
    format!("{stratum}-{bin}")
}

/// Decide which stratum owns each bare binary name across all strata: the first
/// stratum in manifest order to expose a name wins it; later strata reach their
/// version only via the prefixed alias. Returns the winning `(stratum, bin)`
/// pairs. Pure — unit-tested.
fn bare_shim_winners(strata: &[Stratum]) -> Vec<(String, String)> {
    let mut claimed = std::collections::HashSet::new();
    let mut winners = Vec::new();
    for s in strata {
        if s.is_empty() {
            continue;
        }
        for bin in &s.expose {
            if claimed.insert(bin.clone()) {
                winners.push((s.name.clone(), bin.clone()));
            }
        }
    }
    winners
}

/// Whether an exposed binary should run as **root** inside the stratum. Package
/// managers modify the stratum and need root; everything else runs as the
/// invoking user (design §2.1) so it can open the user's files and Wayland/X
/// socket — the difference between a GUI app that displays and one that can't.
fn runs_as_root(bin: &str) -> bool {
    matches!(
        bin.trim(),
        "apt" | "apt-get" | "apt-cache" | "aptitude" | "dpkg" | "dpkg-query"
            | "dpkg-reconfigure" | "add-apt-repository" | "dnf" | "dnf5" | "microdnf"
            | "yum" | "rpm" | "pacman" | "apk" | "zypper"
    )
}

/// The bind list for a stratum: the always-bound set plus any shared mount that
/// corresponds to a real bind (`home`, `tmp`). `resolv` is copied, not bound;
/// `x11`/`wayland` ride on already-bound `/tmp` and `/run`.
fn bind_mounts(s: &Stratum) -> Vec<String> {
    let shares = effective_shares(s);
    let mut binds: Vec<String> = ALWAYS_BOUND.iter().map(|m| m.to_string()).collect();
    for m in ["home", "tmp"] {
        if shares.iter().any(|x| x == m) {
            binds.push(m.to_string());
        }
    }
    binds
}

/// The effective share set: the stratum's own list, or [`DEFAULT_SHARES`] when
/// it declared none.
fn effective_shares(s: &Stratum) -> Vec<String> {
    if s.share.is_empty() {
        DEFAULT_SHARES.iter().map(|m| m.to_string()).collect()
    } else {
        s.share.clone()
    }
}

/// Resolve the mirror URL for a stratum, honoring a `snapshot` pin. A snapshot
/// routes through the distro's time-stamped archive so the bootstrap is
/// reproducible; otherwise the explicit `mirror`, else the distro default.
fn resolve_mirror(s: &Stratum, backend: Backend) -> String {
    if let Some(stamp) = &s.snapshot {
        return match s.distro.trim().to_ascii_lowercase().as_str() {
            "debian" => format!("https://snapshot.debian.org/archive/debian/{stamp}/"),
            "ubuntu" => format!("https://snapshot.ubuntu.com/ubuntu/{stamp}/"),
            "arch" => arch_archive(stamp),
            _ => s.mirror.clone().unwrap_or_else(|| default_mirror(backend, &s.distro)),
        };
    }
    s.mirror.clone().unwrap_or_else(|| default_mirror(backend, &s.distro))
}

fn default_mirror(backend: Backend, distro: &str) -> String {
    match (backend, distro.trim().to_ascii_lowercase().as_str()) {
        (Backend::Debootstrap, "ubuntu") => "http://archive.ubuntu.com/ubuntu".to_string(),
        (Backend::Debootstrap, _) => "https://deb.debian.org/debian".to_string(),
        (Backend::Dnf, _) => String::new(),
        (Backend::Apk, _) => "https://dl-cdn.alpinelinux.org/alpine".to_string(),
        (Backend::Pacman, _) => "https://geo.mirror.pkgbuild.com".to_string(),
    }
}

/// Arch's packages of the day of a `snapshot`: `20260701T000000Z`, as it's
/// written for the others, or `2026-07-01`.
fn arch_archive(stamp: &str) -> String {
    let day: String = stamp.chars().filter(char::is_ascii_digit).take(8).collect();
    let (year, rest) = day.split_at(day.len().min(4));
    let (month, day) = rest.split_at(rest.len().min(2));
    format!("https://archive.archlinux.org/repos/{year}/{month}/{day}")
}

fn default_suite(distro: &str) -> &'static str {
    match distro.trim().to_ascii_lowercase().as_str() {
        "ubuntu" => "noble",
        "fedora" => FEDORA_DEFAULT_RELEASE,
        "alpine" => "latest-stable",
        _ => "stable",
    }
}

/// Where to read which packages a distro has.
pub struct PackageList {
    /// Prints it.
    pub commands: Vec<String>,
    /// Whether that's where the stratum's packages would come from, too.
    pub its_mirror: bool,
}

/// A stratum's [`PackageList`], for the distros the engine builds itself.
pub fn package_list(s: &Stratum) -> Option<PackageList> {
    let backend = backend_for(&s.distro)?;
    let get = format!("{GET} --retry 3");
    let suite = s.suite.as_deref().unwrap_or(default_suite(&s.distro));
    let mirror = resolve_mirror(s, backend);
    let mirror = mirror.trim_end_matches('/');
    let commands = match backend {
        Backend::Debootstrap => components(&s.distro)
            .split(',')
            .map(|part| shell_quote(&format!("{mirror}/dists/{suite}/{part}/binary-amd64/Packages.xz")))
            .map(|url| format!("{get} {url} | xz -dc | grep -E '^(Package|Provides): '"))
            .collect(),
        Backend::Apk => ["main", "community"]
            .map(|repo| shell_quote(&format!("{mirror}/{suite}/{repo}/x86_64/APKINDEX.tar.gz")))
            .map(|url| format!("{get} {url} | tar -xziO APKINDEX | grep -E '^[Pp]:'"))
            .to_vec(),
        Backend::Pacman => ["core", "extra"]
            .map(|repo| shell_quote(&format!("{mirror}/{repo}/os/x86_64/{repo}.db")))
            .map(|url| {
                format!(
                    "{get} {url} | tar -xzO --wildcards '*/desc' | awk '/^%/ {{ p = $0; next }} NF && p == \"%NAME%\" {{ print \"Package: \" $0 }} \
                     NF && p == \"%PROVIDES%\" {{ print \"Provides: \" $0 }}'"
                )
            })
            .to_vec(),
        // dnf picks its own mirrors, so this one being down says nothing. The
        // release in it is the default's, unless there is a newer one.
        Backend::Dnf => {
            let release = match &s.suite {
                Some(r) => shell_quote(r),
                None => format!("$({get} {FEDORA_RELEASES} | grep -o 'href=\"[0-9]*/' | tr -dc '0-9\\n' | sort -n | tail -n1)"),
            };
            let places = ["releases/$r/Everything/x86_64/os", "updates/$r/Everything/x86_64"];
            let names = crate::dnf::names_commands(&places.map(|p| format!("https://dl.fedoraproject.org/pub/fedora/linux/{p}")));
            names.into_iter().map(|names| format!("r={release}\n{names}")).collect()
        }
    };
    Some(PackageList { commands, its_mirror: backend != Backend::Dnf })
}

/// Build the bootstrap command line for a backend. debootstrap needs the caller
/// to have resolved a keyring path; dnf bakes its verification into the command.
fn bootstrap_cmd(s: &Stratum, backend: Backend, root: &str, keyring: Option<&str>) -> Result<String> {
    match backend {
        Backend::Debootstrap => {
            let keyring = keyring.ok_or_else(|| {
                anyhow::anyhow!("internal: debootstrap bootstrap without a resolved keyring")
            })?;
            Ok(debootstrap_cmd(s, root, keyring))
        }
        Backend::Dnf => Ok(dnf_bootstrap_cmd(s, root)),
        Backend::Apk => Ok(apk_bootstrap_cmd(s, root)),
        Backend::Pacman => Ok(pacman_bootstrap_cmd(s, root)),
    }
}

/// The `debootstrap` command line. `--variant=minbase` keeps the rootfs small.
/// `--arch=amd64` is passed explicitly: without `dpkg` on the host, debootstrap's
/// arch auto-detect falls back to `uname -m` → `x86_64`, which Debian doesn't
/// recognize (`Unknown architecture: x86_64`) — it wants `amd64`. Our ISO is
/// x86_64-only, so amd64 is correct for both Debian and Ubuntu. `--keyring=<path>`
/// is passed so signatures are actually verified: debootstrap does NOT fail on a
/// missing keyring, it warns and bootstraps unverified, so [`ensure_keyring`]
/// installs the keyring and we point at it here (never `--no-check-gpg` — a
/// manifest disabling verification is a marketplace finding, see docs §9).
fn debootstrap_cmd(s: &Stratum, root: &str, keyring: &str) -> String {
    let suite = s.suite.clone().unwrap_or_else(|| default_suite(&s.distro).to_string());
    let mirror = resolve_mirror(s, Backend::Debootstrap);
    format!(
        "debootstrap --variant=minbase --arch=amd64 --components={} --keyring={} {} {} {}",
        components(&s.distro),
        shell_quote(keyring),
        shell_quote(&suite),
        shell_quote(root),
        shell_quote(&mirror),
    )
}

/// The parts of the archive a stratum gets its packages from. Most of what
/// people want from Ubuntu is in its `universe`.
fn components(distro: &str) -> &'static str {
    if id(distro) == "ubuntu" { "main,universe" } else { "main" }
}

/// The lines debootstrap leaves out of sources.list: security fixes and
/// updates. None for a dated snapshot, which is meant to stay as it is, a mirror
/// that may not have them, or Debian's rolling releases, which have neither.
fn update_sources(s: &Stratum) -> Option<String> {
    if s.snapshot.is_some() || s.mirror.is_some() {
        return None;
    }
    let suite = s.suite.as_deref().unwrap_or(default_suite(&s.distro));
    let parts = components(&s.distro).replace(',', " ");
    match id(&s.distro).as_str() {
        "debian" if !matches!(suite, "sid" | "unstable" | "testing" | "experimental") => Some(format!(
            "deb https://deb.debian.org/debian-security {suite}-security {parts}\n\
             deb https://deb.debian.org/debian {suite}-updates {parts}\n"
        )),
        "ubuntu" => Some(format!(
            "deb http://security.ubuntu.com/ubuntu {suite}-security {parts}\n\
             deb http://archive.ubuntu.com/ubuntu {suite}-updates {parts}\n"
        )),
        _ => None,
    }
}

/// The path to a Fedora release's primary signing key, shipped by Arch's
/// `distribution-gpg-keys` package.
fn fedora_key_path(releasever: &str) -> String {
    format!("/usr/share/distribution-gpg-keys/fedora/RPM-GPG-KEY-fedora-{releasever}-primary")
}

/// A throwaway dnf `.repo` file for bootstrapping Fedora `$releasever` off a
/// non-Fedora host. Defaults to the **metalink** (the full mirror list, so dnf
/// fails over when a mirror is down — a single baseurl does not, and one dead
/// mirror killed the whole bootstrap in testing). A custom `mirror` switches to a
/// `baseurl` (one host, the user's choice). `$releasever`/`$basearch` are dnf
/// variables it expands itself; `gpgcheck=1` + the distribution-gpg-keys key
/// enforce verification.
fn fedora_repo_file(mirror: Option<&str>) -> String {
    let key = "file:///usr/share/distribution-gpg-keys/fedora/RPM-GPG-KEY-fedora-$releasever-primary";
    let (fedora_src, updates_src) = match mirror {
        Some(m) => (
            format!("baseurl={m}/releases/$releasever/Everything/$basearch/os/"),
            format!("baseurl={m}/updates/$releasever/Everything/$basearch/"),
        ),
        None => (
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch".to_string(),
            "metalink=https://mirrors.fedoraproject.org/metalink?repo=updates-released-f$releasever&arch=$basearch".to_string(),
        ),
    };
    format!(
        "[fedora]\nname=Fedora $releasever\n{fedora_src}\nenabled=1\ngpgcheck=1\ngpgkey={key}\n\
         [updates]\nname=Fedora $releasever updates\n{updates_src}\nenabled=1\ngpgcheck=1\ngpgkey={key}\n"
    )
}

/// The `dnf5 --installroot` bootstrap command. Runs from the Arch host, which has
/// no Fedora repos, so it writes a temp `.repo` (see [`fedora_repo_file`]) and
/// points dnf at it via `reposdir`. Uses **`dnf5`** — Arch's current dnf; the
/// legacy `dnf` command (dnf4) isn't installed and its package conflicts with
/// dnf5. `--releasever` is required (dnf can't detect it off an Arch host);
/// `install_weak_deps=False` keeps the tree minimal. The temp repo dir is cleaned
/// via a trap regardless of outcome.
fn dnf_bootstrap_cmd(s: &Stratum, root: &str) -> String {
    let rel = s.suite.clone().unwrap_or_else(|| FEDORA_DEFAULT_RELEASE.to_string());
    let repo = fedora_repo_file(s.mirror.as_deref());
    format!(
        "d=\"$(mktemp -d)\" && trap 'rm -rf \"$d\"' EXIT && \
         cat > \"$d/manifest-fedora.repo\" <<'REPO'\n\
         {repo}REPO\n\
         dnf5 -y --installroot={root_q} --releasever={rel_q} \
         --setopt=install_weak_deps=False --setopt=reposdir=\"$d\" \
         install fedora-release dnf coreutils bash",
        repo = repo,
        root_q = shell_quote(root),
        rel_q = shell_quote(&rel),
    )
}

/// The Alpine bootstrap command. Alpine's tooling and signing keys aren't
/// packaged on Arch, so — the standard cross-distro path — it downloads
/// `apk.static` and `alpine-keys` over HTTPS from the official CDN, then runs
/// `apk.static --keys-dir …` so the index/packages are **signature-verified**
/// (never `--allow-untrusted`). Versions are resolved from the branch's APKINDEX
/// (they change). The rootfs's `/etc/apk/repositories` is written so a later
/// in-stratum `apk add` works; `alpine-base` pulls `alpine-keys` into the rootfs,
/// so that stays verified too. musl throughout — Alpine binaries run only through
/// their own shims (which chroot into this rootfs, resolving Alpine's `ld-musl`).
fn apk_bootstrap_cmd(s: &Stratum, root: &str) -> String {
    let branch = s.suite.clone().unwrap_or_else(|| default_suite(&s.distro).to_string());
    let mirror = s.mirror.clone().unwrap_or_else(|| default_mirror(Backend::Apk, &s.distro));
    format!(
        "set -e\n\
         d=\"$(mktemp -d)\"; trap 'rm -rf \"$d\"' EXIT\n\
         M={mirror_q}; BR={branch_q}; ROOT={root_q}; A=\"$M/$BR/main/x86_64\"\n\
         mkdir -p \"$ROOT\"\n\
         {GET} \"$A/APKINDEX.tar.gz\" | tar -xziO APKINDEX > \"$d/idx\"\n\
         av=$(awk '/^P:apk-tools-static$/{{f=1}} f&&/^V:/{{print substr($0,3); exit}}' \"$d/idx\")\n\
         kv=$(awk '/^P:alpine-keys$/{{f=1}} f&&/^V:/{{print substr($0,3); exit}}' \"$d/idx\")\n\
         [ -n \"$av\" ] && [ -n \"$kv\" ] || {{ echo 'strata: could not resolve apk-tools-static/alpine-keys from the Alpine APKINDEX' >&2; exit 1; }}\n\
         {GET} \"$A/apk-tools-static-$av.apk\" | tar -xzi -C \"$d\" 2>/dev/null\n\
         {GET} \"$A/alpine-keys-$kv.apk\" | tar -xzi -C \"$d\" 2>/dev/null\n\
         kd=\"$d/usr/share/apk/keys/x86_64\"; [ -d \"$kd\" ] || kd=\"$d/usr/share/apk/keys\"\n\
         \"$d/sbin/apk.static\" --keys-dir \"$kd\" --arch x86_64 -X \"$M/$BR/main\" -X \"$M/$BR/community\" --root \"$ROOT\" --initdb --no-cache add alpine-base\n\
         mkdir -p \"$ROOT/etc/apk\"; printf '%s\\n%s\\n' \"$M/$BR/main\" \"$M/$BR/community\" > \"$ROOT/etc/apk/repositories\"",
        mirror_q = shell_quote(&mirror),
        branch_q = shell_quote(&branch),
        root_q = shell_quote(root),
    )
}

/// The key Arch's releases are signed with, Pierre Schmitz's, as
/// <https://archlinux.org/download/> names it: 3E80CA1A8B89F69CBA57D98A76A5EF9054449A5C.
const ARCH_RELEASE_KEY: &str = include_str!("../data/arch/release-key.asc");

/// Arch from its monthly bootstrap archive, which is a whole small Arch. It's
/// checked with [`ARCH_RELEASE_KEY`], and has the keys that every package after it is
/// checked with. A folder of its own for the download: one that failed to
/// arrive whole is a failed check, and [`retried`] starts anew. It has no
/// os-release until [`arch_first_steps`] is through, for one cut off before that
/// is made again.
fn pacman_bootstrap_cmd(s: &Stratum, root: &str) -> String {
    // The archive of old packages has no bootstrap archives. A newer one is
    // taken back to the day by the first `-Syyuu`.
    let place = match &s.mirror {
        Some(m) if s.snapshot.is_none() => m.trim_end_matches('/').to_string(),
        _ => default_mirror(Backend::Pacman, "arch"),
    };
    let key: String = ARCH_RELEASE_KEY.lines().skip_while(|l| !l.is_empty()).filter(|l| !l.starts_with(['=', '-'])).collect();
    let archive = "archlinux-bootstrap-x86_64.tar.zst";
    format!(
        "set -e; mkdir -p \"$(dirname {root})\"; d=\"$(mktemp -d {root}.XXXXXX)\"; trap 'rm -rf \"$d\"' EXIT\n\
         echo {key} | base64 -d > \"$d/key.gpg\"\n\
         {GET} -o \"$d/a\" {url}; {GET} -o \"$d/a.sig\" {url}.sig\n\
         gpgv --keyring \"$d/key.gpg\" \"$d/a.sig\" \"$d/a\" || {{ echo \"strata: Arch's bootstrap archive isn't signed with its release key\" >&2; exit 1; }}\n\
         rm -rf --one-file-system -- {root}; mkdir {root}\n\
         tar -xf \"$d/a\" --zstd --strip-components=1 --numeric-owner --xattrs -C {root} root.x86_64\n\
         rm -f {root}/etc/os-release; {{ {servers}; }} > {root}/etc/pacman.d/mirrorlist",
        key = shell_quote(&key),
        url = shell_quote(&format!("{place}/iso/latest/{archive}")),
        root = shell_quote(root),
        servers = arch_servers(s)
            .iter()
            .map(|m| format!("echo {}", shell_quote(&format!("Server = {m}/$repo/os/$arch"))))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Where an Arch stratum's packages come from, best first.
fn arch_servers(s: &Stratum) -> Vec<String> {
    let first = resolve_mirror(s, Backend::Pacman).trim_end_matches('/').to_string();
    match s.snapshot.is_some() || s.mirror.is_some() {
        true => vec![first],
        false => vec![first, "https://fastly.mirror.pkgbuild.com".into()],
    }
}

/// What makes a new Arch ready to be used: its keys, and the packages of today, or
/// of the day of its `snapshot`. The stratum's own `packages` come in the same step.
fn arch_first_steps(packages: &[String]) -> String {
    let more = packages.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
    let up_to_date = in_a_chroot(&format!("-Syyuu --needed {more}"));
    format!("pacman-key --init && pacman-key --populate archlinux && {up_to_date} && ln -sf ../usr/lib/os-release /etc/os-release")
}

/// pacman where the root isn't a mount, which it can't tell the free space of, and
/// nothing may be sandboxed. What it downloaded isn't kept.
fn in_a_chroot(args: &str) -> String {
    format!(
        "sed '/^CheckSpace/d' /etc/pacman.conf > /tmp/pacman.conf && pacman --config /tmp/pacman.conf --disable-sandbox --noconfirm {args} && \
         rm -f /tmp/pacman.conf /var/cache/pacman/pkg/*"
    )
}

/// Install packages on any distro with a package manager we know, for strata
/// that [`Backend`] doesn't cover.
pub fn install_cmd(distro: &str, packages: &[String]) -> Option<String> {
    let list = packages.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
    Some(match id(distro).as_str() {
        "debian" | "ubuntu" | "devuan" => in_stratum_install_cmd(Backend::Debootstrap, packages),
        "fedora" | "centos" => in_stratum_install_cmd(Backend::Dnf, packages),
        "alpine" => in_stratum_install_cmd(Backend::Apk, packages),
        "arch" => in_stratum_install_cmd(Backend::Pacman, packages),
        "void" | "void-musl" => format!("xbps-install -Syu xbps && xbps-install -Syu {list}"),
        "opensuse" => format!("zypper --non-interactive install {list}"),
        "gentoo" => format!("emerge --noreplace {list}"),
        _ => return None,
    })
}

/// The command run *inside* the stratum to install its `packages`.
fn in_stratum_install_cmd(backend: Backend, packages: &[String]) -> String {
    let list = packages.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
    match backend {
        Backend::Debootstrap => {
            // Update indices then install; noninteractive so apt never prompts.
            format!("export DEBIAN_FRONTEND=noninteractive; apt-get update && apt-get install -y {list}")
        }
        Backend::Dnf => format!("dnf install -y {list}"),
        Backend::Apk => format!("apk add {list}"),
        Backend::Pacman => format!("pacman -Syu --needed --noconfirm {list}"),
    }
}

/// Where a stratum finds the host's terminfo: a place no distro's package uses,
/// beside the stratum's own.
const HOST_TERMINFO: &str = "usr/share/host-terminfo";

/// The part of the enter helper that shows an app the host's fonts and icons
/// together with the stratum's own, read-only. A package manager runs without
/// it: what it installs has to land in the stratum. These folders used to be the
/// host's own there, so a stratum's packages left files in the host's
/// `/usr/share` that no host package owned, and pacman later refused to install
/// over them.
///
/// The empty top layer is for themes both sides have. Each one's
/// `icon-theme.cache` lists only its own icons, and GTK trusts it, so it's taken
/// out of the picture. The fresh date on the folders keeps the font and icon
/// caches from being believed when only the other side's files changed.
///
/// Without overlayfs (its module is gone once a kernel update waits for a
/// restart) the host's folder is shown alone.
///
/// It sits inside a single-quoted script, so no single quotes.
const HOST_LOOKS: &str = r#"    for share in fonts icons; do
      own="$root/usr/share/$share"; host="/usr/share/$share"; top="$root/mnt/$share"
      [ -d "$host" ] || continue
      (umask 022
      mkdir -p "$own" "$root/mnt"
      mount -t tmpfs -o mode=755 tmpfs "$root/mnt" && mkdir "$top" || exit
      for dir in "$own"/*/; do
        dir=$(basename "$dir")
        { [ -d "$host/$dir" ] && [ ! -L "$own/$dir" ]; } || continue
        mkdir "$top/$dir"
        [ "$share" != icons ] || mknod "$top/$dir/icon-theme.cache" c 0 0
      done) 2>/dev/null
      mount -t overlay -o "ro,lowerdir=$top:$own:$host" strata "$own" 2>/dev/null || mount --bind -o ro "$host" "$own" 2>/dev/null
      umount -l "$root/mnt" 2>/dev/null
    done
"#;

/// The per-stratum "enter" helper: create a private mount namespace, bind the
/// stratum's mounts (auto-unmounted when the process exits — nothing to leak on
/// rollback), copy in resolv.conf if shared, set a standard PATH, then chroot and
/// exec. Two modes (the shim picks; see [`shim_script`]):
///   `root` — run the command as root (package managers).
///   `user` — drop to the invoking user (their uid passed as an argument, since
///            sudo resets the environment) and export their display env, so GUI
///            foreign apps can reach the shared Wayland/X socket. Pure text.
///
/// Neither mode can write to the host's `/usr/share`: see [`HOST_LOOKS`].
///
/// Anyone may run it as root in `user` mode ([`write_sudoers`]), so what it's
/// given can't be trusted: the groups are looked up here. Taken from the
/// caller, they were a way into any group, `disk` included.
fn enter_helper_script(s: &Stratum) -> String {
    let root = stratum_root(&s.name);
    let binds = bind_mounts(s).join(" ");
    let copy_resolv = if effective_shares(s).iter().any(|x| x == "resolv") {
        // rm first: the stratum's resolv.conf may be a dangling symlink (Fedora),
        // which `cp` onto would try to follow. Remove, then copy the host's file.
        "rm -f \"$root/etc/resolv.conf\"; cp -L /etc/resolv.conf \"$root/etc/resolv.conf\" 2>/dev/null || true\n  "
    } else {
        ""
    };
    let host_terminfo = format!(
        "(umask 022; mkdir -p \"$root/{HOST_TERMINFO}\") 2>/dev/null\n  \
         mount --bind -o ro /usr/share/terminfo \"$root/{HOST_TERMINFO}\" 2>/dev/null\n  "
    );
    format!(
        "#!/bin/sh\n\
         # ManifestOS strata: enter '{name}' in a private mount namespace and exec.\n\
         # Generated by `manifest` — do not edit; re-run install to regenerate.\n\
         # usage: enter-{name} root <cmd> [args...]\n\
         #        enter-{name} user <uid> <gid> <groups> <home> <disp> <wl> <xrd> <xauth> <cmd> [args...]\n\
         set -e\n\
         root={root_q}\n\
         [ -d \"$root\" ] || {{ echo \"strata: stratum '{name}' not installed ($root)\" >&2; exit 1; }}\n\
         exec unshare --mount --propagation private -- /bin/sh -c '\n  \
         root=$1; mode=$2; shift 2\n  \
         for m in {binds}; do\n    \
         {{ [ -d \"/$m\" ] && [ -d \"$root/$m\" ]; }} && mount --rbind \"/$m\" \"$root/$m\"\n  \
         done\n  \
         {host_terminfo}\
         {copy_resolv}export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin TERMINFO_DIRS=/etc/terminfo:/lib/terminfo:/usr/share/terminfo:/{HOST_TERMINFO}\n  \
         if [ \"$mode\" = user ]; then\n    \
         uid=$1; gid=$2; groups=$3; home=$4; disp=$5; wl=$6; xrd=$7; xauth=$8; shift 8\n    \
         [ \"${{SUDO_UID:-$uid}}\" = \"$uid\" ] || {{ echo \"strata: refusing to run as uid $uid (caller is $SUDO_UID)\" >&2; exit 1; }}\n    \
         gid=$(id -g \"$uid\") && groups=$(id -G \"$uid\" | tr \" \" ,) || exit 1\n\
         {HOST_LOOKS}    \
         export HOME=\"$home\" DISPLAY=\"$disp\" WAYLAND_DISPLAY=\"$wl\" XDG_RUNTIME_DIR=\"$xrd\" XAUTHORITY=\"$xauth\"\n    \
         exec chroot --userspec=\"$uid:$gid\" --groups=\"$groups\" \"$root\" /usr/bin/env \"$@\"\n  \
         fi\n  \
         exec chroot \"$root\" /usr/bin/env \"$@\"\n\
         ' sh \"$root\" \"$@\"\n",
        name = s.name,
        root_q = shell_quote(&root),
        binds = binds,
        copy_resolv = copy_resolv,
    )
}

/// A single exposed-binary shim handing off to the stratum's enter helper (via
/// sudo — the mount/chroot setup needs root). Two shapes:
///
/// **Package managers** (`runs_as_root`) run as root and then **auto-expose**:
/// they diff the stratum's bin dirs around the run and, for each newly-installed
/// binary the host doesn't already have (so host tools are never shadowed), call
/// `manifest strata add --expose` to shim it. So `apt install htop` makes `htop`
/// usable with no separate expose step.
///
/// **Everything else** runs as the invoking user with their display env forwarded
/// (`id`/`$HOME`/`$WAYLAND_DISPLAY`/… captured here, before sudo strips them) so
/// GUI/TUI apps reach the shared Wayland/X socket.
fn shim_script(stratum: &str, bin: &str) -> String {
    let helper = enter_helper_path(stratum);
    let bin_q = shell_quote(bin);
    if runs_as_root(bin) {
        let root_q = shell_quote(&stratum_root(stratum));
        let stratum_q = shell_quote(stratum);
        format!(
            "#!/bin/sh\n\
             # ManifestOS strata shim → {stratum}:{bin} (root + auto-expose; generated, do not edit)\n\
             __root={root_q}\n\
             __b=$(mktemp 2>/dev/null || echo \"/tmp/.mos-shim-$$\")\n\
             ls \"$__root/usr/bin\" \"$__root/bin\" \"$__root/usr/local/bin\" 2>/dev/null | sort -u > \"$__b\"\n\
             sudo {helper} root {bin_q} \"$@\"\n\
             __rc=$?\n\
             __add=\n\
             for __x in $(ls \"$__root/usr/bin\" \"$__root/bin\" \"$__root/usr/local/bin\" 2>/dev/null | sort -u | grep -Fxvf \"$__b\"); do\n  \
             command -v \"$__x\" >/dev/null 2>&1 || __add=\"$__add $__x\"\n\
             done\n\
             rm -f \"$__b\"\n\
             [ -n \"$__add\" ] && sudo manifest strata add {stratum_q} --expose $__add >/dev/null 2>&1\n\
             exit $__rc\n",
        )
    } else {
        format!(
            "#!/bin/sh\n\
             # ManifestOS strata shim → {stratum}:{bin} (user; generated, do not edit)\n\
             exec sudo {helper} user \"$(id -u)\" \"$(id -g)\" \"$(id -G | tr ' ' ,)\" \
             \"${{HOME:-/root}}\" \"${{DISPLAY-}}\" \"${{WAYLAND_DISPLAY-}}\" \
             \"${{XDG_RUNTIME_DIR-}}\" \"${{XAUTHORITY-}}\" {bin_q} \"$@\"\n",
        )
    }
}

/// The strata shell-integration text, sourced by *interactive* bash and zsh
/// (profile.d is not enough — zsh never reads it, and it only covers login
/// shells). It puts the exposed-binary dir (`/strata/.bin`) on PATH so shimmed
/// foreign binaries are findable in a normal terminal, and installs a
/// command-not-found handler that maps an uninstalled package manager to its
/// distro, offers to add a stratum, then makes the new shim usable in the
/// *current* shell and retries the command. Only bootstrappable distros are
/// mapped, so the offer never dead-ends; both bash (`command_not_found_handle`)
/// and zsh (`command_not_found_handler`) hooks are defined.
fn cnf_handler_script() -> &'static str {
    // Kept in sync with iso/manifest-os/airootfs/etc/manifest-os/strata-cnf.sh
    // (the baked copy for the live ISO). Raw string so the shell is readable.
    r#"# ManifestOS strata — shell integration (PATH + command-not-found).
# Generated; edits are overwritten. Sourced by interactive bash/zsh.
case ":$PATH:" in
  *:/strata/.bin:*) ;;
  *) PATH="/strata/.bin:$PATH"; export PATH ;;
esac
__manifest_cnf() {
  cmd=$1
  if [ "$cmd" = paru ] && [ -d /etc/pacman.d ]; then
    printf '\n%s is not installed — it is the AUR helper.\n' "$cmd" >&2
    if [ -t 0 ] && [ -t 2 ]; then
      printf 'Install paru now? (uses a cached build if present, else ~20-30 min source build) [y/N] ' >&2
      read -r __r
      case $__r in
        [yY]|[yY][eE][sS])
          manifest paru || return $?
          hash -r 2>/dev/null
          "$@"
          return $?
          ;;
      esac
    fi
    printf 'Install it with:  manifest paru   (no sudo — it builds paru as you, escalates itself)\n' >&2
    return 127
  fi
  if [ "$cmd" = waydroid ] || [ "$cmd" = android-install ]; then
    printf '\n%s is not set up — Android apps run via Waydroid.\n' "$cmd" >&2
    if [ -t 0 ] && [ -t 2 ]; then
      printf 'Set up Android (Waydroid) now? [y/N] ' >&2
      read -r __r
      case $__r in
        [yY]|[yY][eE][sS])
          manifest android || return $?
          hash -r 2>/dev/null
          "$@"
          return $?
          ;;
      esac
    fi
    printf 'Set it up with:  manifest android   (no sudo — it escalates itself)\n' >&2
    return 127
  fi
  case $cmd in
    apt|apt-get|apt-cache|dpkg|dpkg-query|add-apt-repository) distro=debian ;;
    dnf|dnf5|yum|rpm|rpm2cpio) distro=fedora ;;
    apk) distro=alpine ;;
    *)
      # Having this hook turns off the shell's own message, so give it here.
      if [ -n "${ZSH_VERSION-}" ]; then
        printf 'zsh: command not found: %s\n' "$cmd" >&2
      else
        printf 'bash: %s: command not found\n' "$cmd" >&2
      fi
      return 127
      ;;
  esac
  printf '\n%s is not installed — it comes from %s.\n' "$cmd" "$distro" >&2
  if [ -t 0 ] && [ -t 2 ]; then
    printf 'Add a %s stratum and put %s on your PATH? [y/N] ' "$distro" "$cmd" >&2
    read -r __r
    case $__r in
      [yY]|[yY][eE][sS])
        sudo manifest strata add "$distro" --expose "$cmd" || return $?
        case ":$PATH:" in *:/strata/.bin:*) ;; *) PATH="/strata/.bin:$PATH"; export PATH ;; esac
        hash -r 2>/dev/null
        "$@"
        return $?
        ;;
    esac
  fi
  printf 'Add it with:  sudo manifest strata add %s --expose %s\n' "$distro" "$cmd" >&2
  return 127
}
command_not_found_handle() { __manifest_cnf "$@"; }
command_not_found_handler() { __manifest_cnf "$@"; }
"#
}

/// profile.d drop-in adding the shim dir to PATH for login shells.
fn profile_d_script() -> String {
    format!(
        "# ManifestOS strata — expose foreign-distro binaries on PATH (generated)\n\
         case \":$PATH:\" in\n  \
         *:{bin}:*) ;;\n  \
         *) PATH=\"{bin}:$PATH\" ;;\n\
         esac\n\
         export PATH\n",
        bin = BIN_DIR,
    )
}

/// Single-quote a value for safe use in a `/bin/sh` command line.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_stratum_gets_the_systems_language() {
        let deb = locale_cmd(Backend::Debootstrap, "de_DE.UTF-8").unwrap();
        assert!(deb.contains("'locales'") && deb.contains("echo 'de_DE.UTF-8 UTF-8' >> /etc/locale.gen && locale-gen"));
        assert!(locale_cmd(Backend::Dnf, "pt_BR.UTF-8").unwrap().contains("glibc-langpack-pt"));
        for none in ["C.UTF-8", "de_DE@euro", "de_DE.ISO-8859-1", "x'y.UTF-8"] {
            assert_eq!(locale_cmd(Backend::Debootstrap, none), None, "{none}");
        }
        assert_eq!(locale_cmd(Backend::Apk, "de_DE.UTF-8"), None);
    }

    #[test]
    fn a_failed_download_is_tried_again() {
        let run = |cmd: &str| {
            let quick = retried(cmd).replace("sleep 10", "true");
            std::process::Command::new("sh").args(["-c", &quick]).output().unwrap()
        };
        let file = std::env::temp_dir().join(format!("manifest-retried-{}", std::process::id()));
        let count = format!("set -e; echo x >> '{0}'; [ $(wc -l < '{0}') = 3 ]; true", file.display());
        assert!(run(&count).status.success());
        assert_eq!(std::fs::read_to_string(&file).unwrap().lines().count(), 3);
        std::fs::remove_file(&file).unwrap();
        assert_eq!(run("exit 7").status.code(), Some(1));
        assert!(run("case $PATH in *:/sbin:*) ;; *) exit 1 ;; esac").status.success());
    }

    #[test]
    fn a_new_debian_gets_security_fixes_and_ubuntu_its_universe() {
        let deb = update_sources(&stratum("d", "debian")).unwrap();
        assert!(deb.contains("debian-security stable-security main\n") && deb.contains("stable-updates main\n"));
        let ubuntu = stratum("u", "ubuntu");
        assert!(update_sources(&ubuntu).unwrap().contains("noble-security main universe\n"));
        assert!(debootstrap_cmd(&ubuntu, "/r", "/k").contains("--components=main,universe "));
        let with = |f: fn(&mut Stratum)| {
            let mut s = stratum("d", "debian");
            f(&mut s);
            update_sources(&s)
        };
        assert_eq!(with(|s| s.suite = Some("sid".into())), None);
        assert_eq!(with(|s| s.snapshot = Some("20260701T000000Z".into())), None);
        assert_eq!(with(|s| s.mirror = Some("https://example.org/debian".into())), None);
    }

    #[test]
    fn a_packages_programs_are_told_from_its_other_files() {
        let files = "/.\n/usr/bin\n/usr/bin/htop\n/usr/share/man/man1/htop.1.gz\nusr/bin/figlet\n/usr/games/cowsay\n/usr/lib/x/bin/no\n";
        assert_eq!(programs_in(files), ["cowsay", "figlet", "htop"]);
    }

    #[test]
    fn fedoras_releases_are_read_off_its_page() {
        assert_eq!(fedora_releases(r#"<a href="/pub">x</a><a href="9/">9/</a><a href="44/">44/</a><a href="test/">"#), [9, 44]);
    }

    #[test]
    fn the_tools_a_stratum_needs_are_known_up_front() {
        assert_eq!(host_tools(&[stratum("v", "void")]), Vec::<&str>::new());
        assert_eq!(
            host_tools(&[stratum("a", "debian"), stratum("b", "debian")]),
            ["debootstrap", "dpkg", "debian-archive-keyring"]
        );
    }

    #[test]
    fn arch_is_built_from_what_its_release_key_signed() {
        let mut arch = stratum("arch", "arch");
        assert!(can_build(&arch));
        let cmd = pacman_bootstrap_cmd(&arch, "/r");
        let check = cmd.find("gpgv ").unwrap();
        assert!(cmd.find("/iso/latest/").unwrap() < check && check < cmd.find("tar -xf").unwrap(), "{cmd}");
        assert_eq!(arch_servers(&arch).len(), 2);
        // The key is whole: the armor's own lines aren't in it.
        assert!(cmd.contains("echo 'mDMEY1") && !cmd.contains("BEGIN PGP") && !cmd.contains("=FFYH"));
        // The packages of a day, but the archive has no bootstrap.
        arch.snapshot = Some("20260701T000000Z".into());
        assert_eq!(arch_servers(&arch), ["https://archive.archlinux.org/repos/2026/07/01"]);
        assert!(pacman_bootstrap_cmd(&arch, "/r").contains("https://geo.mirror.pkgbuild.com/iso/latest/"));
        assert_eq!(arch_archive("2026-07-01"), arch_archive("20260701T000000Z"));
        assert!(package_list(&arch).unwrap().commands[1].contains("/2026/07/01/extra/os/x86_64/extra.db"));
    }

    #[test]
    fn distros_only_bedrock_can_fetch_pass_the_check() {
        assert!(check(&[stratum("v", "Void")]).is_ok());
        assert!(check(&[stratum("x", "plan9")]).is_err());
        assert!(check(&[stratum("a/b", "debian")]).is_err());
        let mut ctx = Ctx::new(true);
        assert_eq!(check_here(&[stratum("v", "void")], &ctx).is_ok(), brl::here(&ctx), "on Bedrock Linux it can");
        ctx.before_bedrock = true;
        assert!(check_here(&[stratum("v", "void")], &ctx).is_ok());
        assert!(!can_build(&stratum("v", "void")) && can_build(&stratum("d", "debian")));
    }

    /// A shell doesn't split a pattern that comes from a variable at its `|`.
    #[test]
    fn strata_install_finds_a_stratum_by_any_of_its_ids() {
        let script = strata_install_script();
        let test = |id: &str| {
            let line = script.lines().find(|l| l.contains("\"|$id|\"")).unwrap().trim();
            let sh = format!("f() {{ id={id}; name=x; {line}\nreturn 1; }}; f 'debian|ubuntu'");
            std::process::Command::new("sh").args(["-c", &sh]).output().unwrap().status.success()
        };
        assert!(test("debian") && test("ubuntu") && !test("fedora") && !test("deb"));
    }

    fn stratum(name: &str, distro: &str) -> Stratum {
        Stratum { name: name.to_string(), ..Stratum::of(distro) }
    }

    /// The helper, with the programs it runs as root replaced: what does
    /// someone get who asks for the root and disk groups?
    #[test]
    fn nobody_gets_groups_that_arent_theirs() {
        let dir = std::env::temp_dir().join(format!("manifest-enter-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("root")).unwrap();
        let tool = |name: &str, text: &str| {
            std::fs::write(dir.join(name), format!("#!/bin/sh\n{text}\n")).unwrap();
            assert!(std::process::Command::new("chmod").arg("+x").arg(dir.join(name)).status().unwrap().success());
        };
        tool("unshare", "while [ \"$1\" != -- ]; do shift; done; shift; exec \"$@\"");
        tool("mount", "exit 1");
        tool("umount", "exit 1");
        tool("mknod", "exit 1");
        tool("id", "[ \"$1 $2\" = '-g 1000' ] && echo 1000; [ \"$1 $2\" = '-G 1000' ] && echo '1000 998'; true");
        tool("chroot", "echo \"$1 $2\"");
        let helper = enter_helper_script(&stratum("debian", "debian"))
            .replace(&shell_quote(&stratum_root("debian")), &shell_quote(dir.join("root").to_str().unwrap()))
            .replace("export PATH=", &format!("export PATH={}:", dir.display()));
        std::fs::write(dir.join("enter"), helper).unwrap();
        let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
        let out = std::process::Command::new("sh")
            .arg(dir.join("enter"))
            .args(["user", "1000", "0", "0,6", "/home/x", "", "", "", "", "true"])
            .env("PATH", path)
            .env("SUDO_UID", "1000")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "--userspec=1000:1000 --groups=1000,998\n", "{out:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shim_target_reads_every_generated_shape() {
        // Both shapes `shim_script` writes today map back to (stratum, bin).
        let root = shim_script("debian", "apt");
        assert_eq!(shim_target(&root), Some(("debian".into(), "apt".into())));
        let user = shim_script("ubuntu-noble", "htop");
        assert_eq!(shim_target(&user), Some(("ubuntu-noble".into(), "htop".into())));
        // The older one-mode shape.
        let old = "#!/bin/sh\nexec sudo /strata/.libexec/enter-fedora 'dnf' \"$@\"\n";
        assert_eq!(shim_target(old), Some(("fedora".into(), "dnf".into())));
        // Not a shim.
        assert_eq!(shim_target("#!/bin/sh\necho hi \"$@\"\n"), None);
    }

    #[test]
    fn stratum_names_must_be_bare_words() {
        for ok in ["debian", "ubuntu-noble", "fedora_42", "alpine3.20"] {
            assert!(validate_stratum_name(ok).is_ok(), "{ok}");
        }
        for bad in ["", ".", "..", ".bin", ".libexec", "../etc", "a/b", "-rf", "deb ian", "*"] {
            assert!(validate_stratum_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn menu_entries_are_this_strata_generated_ones_only() {
        let gen = "# Generated by ManifestOS strata — launches via the shim; do not edit.\n[Desktop Entry]\n";
        let files: Vec<(String, String)> = [
            ("strata-debian-chromium.desktop", gen),
            ("strata-debian-sid-firefox.desktop", gen), // another stratum, debian-sid
            ("strata-debianx-foo.desktop", gen),        // not `debian-`
            ("strata-debian-handmade.desktop", "[Desktop Entry]\n"), // not ours
            ("manifest-strata-install.desktop", gen),   // the shared .deb/.rpm handler
            ("strata-debian-notes.txt", gen),
        ]
        .iter()
        .map(|(f, c)| (f.to_string(), c.to_string()))
        .collect();
        let others = vec!["debian-sid".to_string(), "fedora".to_string()];
        assert_eq!(owned_menu_entries(&files, "debian", &others), vec!["strata-debian-chromium.desktop"]);
        // Once debian-sid is the one being removed, its entry is found.
        assert_eq!(
            owned_menu_entries(&files, "debian-sid", &["debian".to_string()]),
            vec!["strata-debian-sid-firefox.desktop"]
        );
    }

    #[test]
    fn mounts_under_finds_nested_mounts_deepest_first() {
        let mi = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
90 22 0:5 / /strata/debian/dev rw shared:2 - devtmpfs dev rw
91 90 0:6 / /strata/debian/dev/pts rw shared:3 - devpts devpts rw
92 22 259:2 /home /strata/debian/home rw shared:1 - ext4 /dev/nvme0n1p2 rw
93 22 0:7 / /strata/debian-sid/proc rw - proc proc rw
94 22 0:8 / /strata/deb\\040x/tmp rw - tmpfs tmpfs rw
";
        assert_eq!(
            mounts_under(mi, "/strata/debian"),
            vec!["/strata/debian/dev/pts", "/strata/debian/home", "/strata/debian/dev"]
        );
        assert_eq!(mounts_under(mi, "/strata/deb x"), vec!["/strata/deb x/tmp"]);
        assert!(mounts_under(mi, "/strata/fedora").is_empty());
    }

    #[test]
    fn path_within_is_by_component() {
        assert!(path_is_within("/strata/debian", "/strata/debian"));
        assert!(path_is_within("/strata/debian/usr", "/strata/debian/"));
        assert!(!path_is_within("/strata/debian-sid", "/strata/debian"));
        assert!(!path_is_within("/strata", "/strata/debian"));
    }

    #[test]
    fn freed_bare_names_go_to_the_first_remaining_exposer() {
        let mut ubuntu = stratum("ubuntu", "ubuntu");
        ubuntu.expose = vec!["apt".into(), "htop".into()];
        let mut sid = stratum("sid", "debian");
        sid.expose = vec!["apt".into(), "tree".into()];
        let freed = vec!["apt".to_string(), "tree".to_string(), "gone".to_string()];
        assert_eq!(
            bare_reassignments(&freed, &[ubuntu, sid]),
            vec![("ubuntu".into(), "apt".into()), ("sid".into(), "tree".into())]
        );
        assert!(bare_reassignments(&freed, &[]).is_empty());
    }

    #[test]
    fn remove_dry_run_of_a_missing_stratum_fails_cleanly() {
        let ctx = Ctx::new(true);
        let err = remove("no-such-stratum-here", &[], &ctx).unwrap_err().to_string();
        assert!(err.contains("no stratum named"), "{err}");
        assert!(remove("../etc", &[], &ctx).is_err());
    }

    #[test]
    fn backend_selection_maps_known_distros() {
        assert_eq!(backend_for("debian"), Some(Backend::Debootstrap));
        assert_eq!(backend_for("Ubuntu"), Some(Backend::Debootstrap));
        assert_eq!(backend_for("fedora"), Some(Backend::Dnf));
        assert_eq!(backend_for("alpine"), Some(Backend::Apk));
        assert_eq!(backend_for("plan9"), None);
    }

    #[test]
    fn default_shares_used_when_none_declared() {
        let s = stratum("debian", "debian");
        assert_eq!(effective_shares(&s), DEFAULT_SHARES);
        // An explicit list wins verbatim.
        let mut s2 = stratum("d", "debian");
        s2.share = vec!["home".into(), "resolv".into()];
        assert_eq!(effective_shares(&s2), vec!["home".to_string(), "resolv".to_string()]);
    }

    #[test]
    fn bind_mounts_always_include_base_and_add_home_tmp_when_shared() {
        let s = stratum("debian", "debian"); // default shares include home + tmp
        let binds = bind_mounts(&s);
        for base in ALWAYS_BOUND {
            assert!(binds.contains(&base.to_string()), "missing base bind {base}");
        }
        assert!(binds.contains(&"home".to_string()));
        assert!(binds.contains(&"tmp".to_string()));

        // A stratum sharing neither home nor tmp binds only the base set.
        let mut s2 = stratum("d", "debian");
        s2.share = vec!["resolv".into()];
        let binds2 = bind_mounts(&s2);
        assert!(!binds2.contains(&"home".to_string()));
        assert!(!binds2.contains(&"tmp".to_string()));
        assert_eq!(binds2.len(), ALWAYS_BOUND.len());
    }

    #[test]
    fn snapshot_pins_route_through_the_snapshot_archive() {
        let mut s = stratum("debian", "debian");
        s.snapshot = Some("20260701T000000Z".into());
        assert_eq!(
            resolve_mirror(&s, Backend::Debootstrap),
            "https://snapshot.debian.org/archive/debian/20260701T000000Z/"
        );
        let mut u = stratum("ubuntu", "ubuntu");
        u.snapshot = Some("20260701T000000Z".into());
        assert_eq!(
            resolve_mirror(&u, Backend::Debootstrap),
            "https://snapshot.ubuntu.com/ubuntu/20260701T000000Z/"
        );
    }

    #[test]
    fn mirror_defaults_and_explicit_override() {
        let s = stratum("debian", "debian");
        assert_eq!(resolve_mirror(&s, Backend::Debootstrap), "https://deb.debian.org/debian");
        let u = stratum("ubuntu", "ubuntu");
        assert_eq!(resolve_mirror(&u, Backend::Debootstrap), "http://archive.ubuntu.com/ubuntu");
        // An explicit mirror wins when there's no snapshot pin.
        let mut e = stratum("debian", "debian");
        e.mirror = Some("https://my.mirror/debian".into());
        assert_eq!(resolve_mirror(&e, Backend::Debootstrap), "https://my.mirror/debian");
    }

    #[test]
    fn bootstrap_cmd_is_minbase_and_verifies_signatures() {
        let mut s = stratum("debian", "debian");
        s.suite = Some("bookworm".into());
        let (_, keyring) = keyring_for("debian").unwrap();
        let cmd = debootstrap_cmd(&s, "/strata/debian", keyring);
        assert!(cmd.contains("debootstrap --variant=minbase"), "{cmd}");
        // Explicit arch: without dpkg, debootstrap can't map x86_64 → amd64 itself.
        assert!(cmd.contains("--arch=amd64"), "{cmd}");
        assert!(cmd.contains("'bookworm'"), "{cmd}");
        assert!(cmd.contains("'/strata/debian'"), "{cmd}");
        assert!(cmd.contains("'https://deb.debian.org/debian'"), "{cmd}");
        // Signature verification must be enforced: an explicit --keyring, never
        // --no-check-gpg (debootstrap silently skips verification without one).
        assert!(cmd.contains("--keyring='/usr/share/keyrings/debian-archive-keyring.gpg'"), "{cmd}");
        assert!(!cmd.contains("--no-check-gpg"), "GPG verification must stay on: {cmd}");
    }

    #[test]
    fn keyring_maps_debian_and_ubuntu_to_official_packages() {
        assert_eq!(
            keyring_for("debian"),
            Some(("debian-archive-keyring", "/usr/share/keyrings/debian-archive-keyring.gpg"))
        );
        assert_eq!(
            keyring_for("Ubuntu"),
            Some(("ubuntu-keyring", "/usr/share/keyrings/ubuntu-archive-keyring.gpg"))
        );
        assert_eq!(keyring_for("fedora"), None);
    }

    #[test]
    fn default_suite_per_distro() {
        let s = stratum("ubuntu", "ubuntu");
        let (_, uk) = keyring_for("ubuntu").unwrap();
        let cmd = debootstrap_cmd(&s, "/r", uk);
        assert!(cmd.contains("'noble'"), "{cmd}"); // ubuntu default
        let d = stratum("debian", "debian");
        let (_, dk) = keyring_for("debian").unwrap();
        let cmd = debootstrap_cmd(&d, "/r", dk);
        assert!(cmd.contains("'stable'"), "{cmd}"); // debian default
    }

    #[test]
    fn backend_selection_maps_fedora_and_used_backends() {
        assert_eq!(backend_for("fedora"), Some(Backend::Dnf));
        let d = stratum("debian", "debian");
        let f = stratum("fedora", "fedora");
        let used = used_backends(&[d, f]);
        assert!(used.contains(&Backend::Debootstrap));
        assert!(used.contains(&Backend::Dnf));
        assert!(!used.contains(&Backend::Apk));
    }

    #[test]
    fn dnf_bootstrap_verifies_and_pins_releasever() {
        // Default release when suite is unset.
        let s = stratum("fedora", "fedora");
        let cmd = dnf_bootstrap_cmd(&s, "/strata/fedora");
        assert!(cmd.contains("dnf5 -y"), "must use dnf5 (dnf4 conflicts): {cmd}");
        assert!(cmd.contains(&format!("--releasever='{FEDORA_DEFAULT_RELEASE}'")), "{cmd}");
        assert!(cmd.contains("--installroot='/strata/fedora'"), "{cmd}");
        assert!(cmd.contains("--setopt=install_weak_deps=False"), "{cmd}");
        assert!(cmd.contains("--setopt=reposdir="), "{cmd}");
        // Default source is the metalink (mirror failover), for both repos.
        assert!(cmd.contains("metalink=https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever"), "{cmd}");
        assert!(cmd.contains("repo=updates-released-f$releasever"), "{cmd}");
        // Verification enforced: gpgcheck on + the distribution-gpg-keys key, never off.
        assert!(cmd.contains("gpgcheck=1"), "{cmd}");
        assert!(cmd.contains("gpgkey=file:///usr/share/distribution-gpg-keys/fedora/RPM-GPG-KEY-fedora-$releasever-primary"), "{cmd}");
        assert!(!cmd.contains("nogpgcheck") && !cmd.contains("gpgcheck=0"), "{cmd}");
        // Temp repo dir is cleaned up.
        assert!(cmd.contains("trap 'rm -rf \"$d\"' EXIT"), "{cmd}");
    }

    #[test]
    fn dnf_bootstrap_custom_mirror_uses_baseurl() {
        let mut s = stratum("fedora", "fedora");
        s.suite = Some("41".into());
        s.mirror = Some("https://my.mirror/fedora".into());
        let cmd = dnf_bootstrap_cmd(&s, "/r");
        assert!(cmd.contains("--releasever='41'"), "{cmd}");
        // A custom mirror switches metalink → baseurl (their single host).
        assert!(cmd.contains("baseurl=https://my.mirror/fedora/releases/$releasever/Everything/$basearch/os/"), "{cmd}");
        assert!(!cmd.contains("metalink="), "custom mirror must not also use metalink: {cmd}");
    }

    #[test]
    fn apk_bootstrap_verifies_and_resolves_versions() {
        let s = stratum("alpine", "alpine"); // default branch latest-stable
        let cmd = apk_bootstrap_cmd(&s, "/strata/alpine");
        assert!(cmd.contains("BR='latest-stable'"), "default branch: {cmd}");
        assert!(cmd.contains("'https://dl-cdn.alpinelinux.org/alpine'"), "{cmd}");
        // Resolves versions from the APKINDEX, downloads apk.static + keys.
        assert!(cmd.contains("apk-tools-static-$av.apk"), "{cmd}");
        assert!(cmd.contains("alpine-keys-$kv.apk"), "{cmd}");
        // Verification enforced: --keys-dir, never --allow-untrusted.
        assert!(cmd.contains("--keys-dir"), "{cmd}");
        assert!(!cmd.contains("--allow-untrusted"), "must verify: {cmd}");
        assert!(cmd.contains("add alpine-base"), "{cmd}");
        // Rootfs repos written so in-stratum `apk add` works.
        assert!(cmd.contains("/etc/apk/repositories"), "{cmd}");
    }

    #[test]
    fn in_stratum_install_dnf_and_apk_shapes() {
        assert_eq!(
            in_stratum_install_cmd(Backend::Dnf, &["git".into()]),
            "dnf install -y 'git'"
        );
        assert_eq!(
            in_stratum_install_cmd(Backend::Apk, &["git".into()]),
            "apk add 'git'"
        );
    }

    #[test]
    fn in_stratum_install_is_noninteractive() {
        let cmd = in_stratum_install_cmd(Backend::Debootstrap, &["gcc".into(), "make".into()]);
        assert!(cmd.contains("DEBIAN_FRONTEND=noninteractive"), "{cmd}");
        assert!(cmd.contains("apt-get update"), "{cmd}");
        assert!(cmd.contains("apt-get install -y 'gcc' 'make'"), "{cmd}");
    }

    #[test]
    fn enter_helper_uses_private_mount_ns_and_chroots() {
        let mut s = stratum("debian", "debian");
        s.share = vec!["home".into(), "resolv".into(), "tmp".into()];
        let script = enter_helper_script(&s);
        assert!(script.starts_with("#!/bin/sh"), "{script}");
        assert!(script.contains("unshare --mount --propagation private"), "{script}");
        assert!(script.contains("mount --rbind"), "{script}");
        assert!(script.contains("cp -L /etc/resolv.conf"), "{script}"); // resolv shared
        assert!(script.contains("exec chroot \"$root\" /usr/bin/env \"$@\""), "{script}");
        // Base binds + the shared home/tmp all appear in the mount loop.
        assert!(script.contains("for m in proc sys dev run home tmp;"), "{script}");
        // The host's terminfo is beside the stratum's own, for TUIs under a
        // terminal the stratum doesn't know.
        assert!(script.contains("mount --bind -o ro /usr/share/terminfo \"$root/usr/share/host-terminfo\""), "{script}");
        assert!(script.contains(":/usr/share/terminfo:/usr/share/host-terminfo\n"), "{script}");
    }

    #[test]
    fn a_stratum_cannot_write_into_the_hosts_usr_share() {
        let script = enter_helper_script(&stratum("debian", "debian"));
        for line in script.lines().filter(|l| l.contains("mount ") && l.contains("/usr/share")) {
            assert!(line.contains("-o ro ") || line.contains("-o \"ro,"), "{line}");
        }
        // Fonts and icons are for apps: a package manager gets the stratum's own.
        let (before, after) = script.split_once("if [ \"$mode\" = user ]; then").unwrap();
        let (apps, package_managers) = after.split_once("\n  fi\n").unwrap();
        assert!(apps.contains("for share in fonts icons"));
        assert!(!before.contains("icons") && !package_managers.contains("icons"));
    }

    #[test]
    fn the_enter_helper_is_valid_shell_inside_and_out() {
        let script = enter_helper_script(&stratum("debian", "debian"));
        let valid = |sh: &str| std::process::Command::new("sh").args(["-n", "-c", sh]).status().unwrap().success();
        assert!(valid(&script));
        // The part unshare runs is one single-quoted argument.
        let inner = script.split_once("/bin/sh -c '").unwrap().1.split_once("\n' sh ").unwrap().0;
        assert!(!inner.contains('\''), "{inner}");
        assert!(valid(inner), "{inner}");
    }

    #[test]
    fn an_older_helper_is_rewritten_with_the_shares_it_had() {
        for share in [vec![], vec!["home", "resolv", "wayland"], vec!["tmp", "wayland"], vec!["wayland"]] {
            let mut s = stratum("debian", "debian");
            s.share = share.iter().map(|x| x.to_string()).collect();
            let helper = enter_helper_script(&s);
            s.share = shares_in(&helper);
            assert_eq!(enter_helper_script(&s), helper, "{share:?}");
        }
    }

    #[test]
    fn menu_icons_are_found_in_the_stratum() {
        let dir = std::env::temp_dir().join(format!("manifest-icons-{}", std::process::id()));
        let (stratum, host) = (dir.join("stratum"), dir.join("host"));
        let put = |root: &Path, file: &str| {
            let path = root.join("usr/share").join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        };
        for size in ["48x48", "256x256", "symbolic"] {
            put(&stratum, &format!("icons/hicolor/{size}/apps/gimp.png"));
        }
        put(&stratum, "icons/hicolor/256x256/apps/both.png");
        put(&stratum, "icons/hicolor/scalable/apps/both.svg");
        put(&stratum, "icons/hicolor/48x48/apps/firefox.png");
        put(&stratum, "pixmaps/xterm.xpm");
        put(&host, "icons/hicolor/48x48/apps/firefox.png");
        let icon = |name: &str| rewrite_icons(&format!("Icon={name}\n"), &stratum, &host).trim().replace(stratum.to_str().unwrap(), "S");
        assert_eq!(icon("gimp"), "Icon=S/usr/share/icons/hicolor/256x256/apps/gimp.png");
        assert_eq!(icon("both"), "Icon=S/usr/share/icons/hicolor/scalable/apps/both.svg");
        assert_eq!(icon("xterm"), "Icon=S/usr/share/pixmaps/xterm.xpm");
        assert_eq!(icon("/usr/share/pixmaps/xterm.xpm"), "Icon=S/usr/share/pixmaps/xterm.xpm");
        // The host has these, or nobody does.
        for same in ["firefox", "unknown", "../x", ""] {
            assert_eq!(icon(same), format!("Icon={same}"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enter_helper_omits_resolv_copy_when_not_shared() {
        let mut s = stratum("debian", "debian");
        s.share = vec!["home".into()]; // no resolv
        let script = enter_helper_script(&s);
        assert!(!script.contains("cp -L /etc/resolv.conf"), "{script}");
    }

    #[test]
    fn bare_shim_winner_is_first_stratum_in_order() {
        let mut d = stratum("debian", "debian");
        d.expose = vec!["apt".into(), "tree".into()];
        let mut u = stratum("ubuntu", "ubuntu");
        u.expose = vec!["apt".into()]; // collides with debian's apt
        let winners = bare_shim_winners(&[d, u]);
        // debian wins bare `apt` and `tree`; ubuntu's apt gets no bare shim.
        assert!(winners.contains(&("debian".into(), "apt".into())));
        assert!(winners.contains(&("debian".into(), "tree".into())));
        assert!(!winners.contains(&("ubuntu".into(), "apt".into())));
        assert_eq!(winners.len(), 2);
    }

    #[test]
    fn prefixed_name_is_stratum_dash_bin() {
        assert_eq!(prefixed_name("ubuntu", "apt"), "ubuntu-apt");
    }

    #[test]
    fn runs_as_root_only_for_package_managers() {
        for p in ["apt", "apt-get", "dpkg", "dnf", "dnf5", "rpm", "pacman", "apk"] {
            assert!(runs_as_root(p), "{p} should run as root");
        }
        for u in ["chromium", "gcc", "gimp", "code", "vim", "firefox"] {
            assert!(!runs_as_root(u), "{u} should run as the user");
        }
    }

    #[test]
    fn shim_root_for_package_managers_auto_exposes() {
        let shim = shim_script("debian", "apt");
        assert!(shim.starts_with("#!/bin/sh"), "{shim}");
        assert!(shim.contains("sudo /strata/.libexec/enter-debian root 'apt' \"$@\""), "{shim}");
        // Diffs the stratum's bins and exposes new ones the host lacks.
        assert!(shim.contains("__root='/strata/debian'"), "{shim}");
        assert!(shim.contains("grep -Fxvf"), "diff before/after: {shim}");
        assert!(shim.contains("command -v \"$__x\" >/dev/null 2>&1 || __add"), "skip host tools: {shim}");
        assert!(shim.contains("sudo manifest strata add 'debian' --expose $__add"), "{shim}");
    }

    #[test]
    fn shim_user_for_apps_forwards_identity_and_display() {
        let shim = shim_script("debian", "chromium");
        // user mode, invoking user's identity + display env captured before sudo.
        assert!(shim.contains("enter-debian user \"$(id -u)\" \"$(id -g)\""), "{shim}");
        assert!(shim.contains("$(id -G | tr ' ' ,)"), "supplementary groups (GPU access): {shim}");
        assert!(shim.contains("${WAYLAND_DISPLAY-}"), "{shim}");
        assert!(shim.contains("${XDG_RUNTIME_DIR-}"), "{shim}");
        assert!(shim.contains("'chromium' \"$@\""), "{shim}");
    }

    #[test]
    fn enter_helper_has_root_and_user_modes() {
        let s = stratum("debian", "debian");
        let script = enter_helper_script(&s);
        assert!(script.contains("if [ \"$mode\" = user ]; then"), "{script}");
        // Drop via GNU chroot's own --userspec/--groups (host coreutils) — not the
        // stratum's setpriv, which on Alpine is BusyBox's and lacks --reuid.
        assert!(script.contains("chroot --userspec=\"$uid:$gid\" --groups=\"$groups\" \"$root\""), "{script}");
        assert!(script.contains("export HOME=\"$home\" DISPLAY=\"$disp\" WAYLAND_DISPLAY=\"$wl\""), "{script}");
        // Passwordless safety: a caller can only run as themselves ($SUDO_UID),
        // never as an arbitrary uid — otherwise the sudoers rule would be root.
        assert!(script.contains("[ \"${SUDO_UID:-$uid}\" = \"$uid\" ]"), "{script}");
    }

    #[test]
    fn rewrite_desktop_points_exec_at_the_shim() {
        let src = "[Desktop Entry]\nName=Chromium\nExec=/usr/bin/chromium %U\n\
                   TryExec=/usr/bin/chromium\nDBusActivatable=true\nIcon=chromium\n\
                   [Desktop Action new-window]\nExec=/usr/bin/chromium --new-window\n";
        let out = rewrite_desktop(src, "/strata/.bin/chromium");
        assert!(out.contains("Exec=/strata/.bin/chromium %U"), "{out}");
        assert!(out.contains("Exec=/strata/.bin/chromium --new-window"), "action rewritten: {out}");
        assert!(out.contains("TryExec=/strata/.bin/chromium"), "{out}");
        assert!(out.contains("DBusActivatable=false"), "{out}");
        // Untouched fields survive.
        assert!(out.contains("Name=Chromium"), "{out}");
        assert!(out.contains("Icon=chromium"), "{out}");
        assert!(out.starts_with("# Generated by ManifestOS strata"), "{out}");
    }

    #[test]
    fn desktop_exec_bin_extracts_program_basename() {
        // Plain path + field code.
        assert_eq!(
            desktop_exec_bin("[Desktop Entry]\nExec=/usr/bin/firefox %u\n").as_deref(),
            Some("firefox")
        );
        // Bare name, no path.
        assert_eq!(desktop_exec_bin("Exec=foot\n").as_deref(), Some("foot"));
        // First Exec wins (top-level, not a Desktop Action further down).
        assert_eq!(
            desktop_exec_bin("Name=X\nExec=/usr/bin/chromium %U\n[Action]\nExec=/usr/bin/other\n")
                .as_deref(),
            Some("chromium")
        );
        // No Exec at all.
        assert_eq!(desktop_exec_bin("[Desktop Entry]\nName=X\n"), None);
    }

    #[test]
    fn a_mistyped_command_still_says_it_was_not_found() {
        let run = |shell: &str, cmd: &str| {
            let script = format!("{}\n{cmd}", cnf_handler_script());
            std::process::Command::new(shell).args(["-c", &script]).output()
        };
        let out = run("bash", "no-such-program --flag").unwrap();
        assert_eq!(out.status.code(), Some(127));
        assert_eq!(String::from_utf8_lossy(&out.stderr), "bash: no-such-program: command not found\n");
        // Not every machine that builds this has zsh.
        if let Ok(out) = run("zsh", "no-such-program") {
            assert_eq!(out.status.code(), Some(127));
            assert_eq!(String::from_utf8_lossy(&out.stderr), "zsh: command not found: no-such-program\n");
        }
    }

    #[test]
    fn cnf_handler_maps_pkg_managers_and_defines_both_hooks() {
        let s = cnf_handler_script();
        // Puts the shim dir on PATH (the whole point — profile.d doesn't reach zsh).
        assert!(s.contains("PATH=\"/strata/.bin:$PATH\""), "{s}");
        assert!(s.contains("apt|apt-get|apt-cache|dpkg|dpkg-query|add-apt-repository) distro=debian"), "{s}");
        assert!(s.contains("dnf|dnf5|yum|rpm|rpm2cpio) distro=fedora"), "{s}");
        assert!(s.contains("apk) distro=alpine"), "{s}");
        // All four backends are bootstrappable now, so all are offered.
        // Both shells' hooks + the actionable command.
        assert!(s.contains("command_not_found_handle()"), "bash hook: {s}");
        assert!(s.contains("command_not_found_handler()"), "zsh hook: {s}");
        assert!(s.contains("sudo manifest strata add \"$distro\" --expose \"$cmd\""), "{s}");
        // paru (native AUR helper, not a stratum) offers to install itself —
        // WITHOUT sudo (makepkg refuses root; the command escalates itself).
        assert!(s.contains("if [ \"$cmd\" = paru ] && [ -d /etc/pacman.d ]; then"), "paru branch: {s}");
        assert!(s.contains("manifest paru || return"), "paru install command: {s}");
        assert!(!s.contains("sudo manifest paru"), "paru must NOT be offered with sudo: {s}");
        assert!(!s.contains("sudo manifest android"), "android must NOT be offered with sudo: {s}");
    }

    #[test]
    fn strata_install_handles_deb_and_rpm_with_offer() {
        let s = strata_install_script();
        assert!(s.starts_with("#!/bin/sh"), "{s}");
        assert!(s.contains("*.deb)") && s.contains("*.rpm)"), "dispatch: {s}");
        assert!(s.contains("find_stratum 'debian|ubuntu'"), "deb→debian/ubuntu: {s}");
        assert!(s.contains("find_stratum 'fedora|rhel|centos|rocky|almalinux'"), "rpm→fedora-family: {s}");
        // Offers to add a stratum if none is set up (the "add if used" pattern).
        assert!(s.contains("sudo manifest strata add debian --expose apt dpkg"), "{s}");
        assert!(s.contains("sudo manifest strata add fedora --expose dnf rpm"), "{s}");
        // Installs through the root enter-helper.
        assert!(s.contains("/strata/.libexec/enter-") && s.contains("apt-get install -y"), "{s}");
        assert!(s.contains("dnf install -y"), "{s}");
        // Android bundles picked here by mistake are handed off to android-install.
        assert!(s.contains("*.apk|*.apkm|*.apks|*.xapk)"), "android delegation case: {s}");
        assert!(s.contains("android-install \"$f\""), "delegates to android-install: {s}");
    }

    #[test]
    fn deb_rpm_handler_opens_with_strata_install() {
        let d = deb_rpm_handler_desktop();
        assert!(d.contains("Exec=/usr/local/bin/manifest-install-gui %f"), "{d}");
        assert!(d.contains("application/vnd.debian.binary-package"), "deb mime: {d}");
        assert!(d.contains("application/x-rpm"), "rpm mime: {d}");
    }

    #[test]
    fn profile_d_prepends_bin_dir_idempotently() {
        let p = profile_d_script();
        assert!(p.contains("/strata/.bin"), "{p}");
        assert!(p.contains("case \":$PATH:\""), "{p}"); // guarded against double-add
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
        assert_eq!(shell_quote("plain"), "'plain'");
    }
}
