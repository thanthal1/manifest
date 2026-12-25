//! pacman repo configuration and paru bootstrap.
//!
//! Everything here is idempotent: each step checks whether it's already done
//! before acting, so `manifest install` is safe to re-run on the same VM.

use crate::exec::{quote as shell_quote, Ctx};
use crate::kernel::Kernel;
use crate::manifest::{Manifest, Repos};
use crate::placement;
use crate::snapshot::Moved;
use anyhow::{bail, Result};
use std::collections::HashSet;

const PACMAN_CONF: &str = "/etc/pacman.conf";
// Bootstrap from the *source* paru package, not paru-bin. The prebuilt -bin
// binary links against a fixed libalpm soname and breaks whenever pacman bumps
// its ABI (e.g. libalpm.so.15 -> .16). Building from source links against the
// installed libalpm, so it is always ABI-correct on a freshly upgraded system.
const PARU_AUR: &str = "https://aur.archlinux.org/paru.git";

/// The repositories a manifest adds to Arch's own, by pacman.conf section.
pub fn extra_repos(manifest: &Manifest, kernel: &Kernel) -> Vec<&'static str> {
    let mut repos = Vec::new();
    if needs_multilib(manifest, kernel) {
        repos.push("multilib");
    }
    if needs_cachyos(manifest, kernel) {
        repos.push("cachyos");
    }
    repos
}

fn needs_multilib(manifest: &Manifest, kernel: &Kernel) -> bool {
    manifest.repos.multilib || crate::graphics::needs_multilib(manifest, kernel)
}

fn needs_cachyos(manifest: &Manifest, kernel: &Kernel) -> bool {
    manifest.repos.cachyos || kernel.needs_cachyos_repo
}

/// Step 3 — enable multilib / CachyOS repos as declared, then refresh the
/// package databases so later steps can see them. CachyOS is also implied by
/// `kernel: "cachy"`, since linux-cachyos lives in that repo.
///
/// Returns where the packages went if `repos.snapshot` changed.
pub fn enable_repos(manifest: &Manifest, kernel: &Kernel, ctx: &Ctx) -> Result<Moved> {
    let repos = &manifest.repos;
    let needs_cachy = needs_cachyos(manifest, kernel);

    if needs_multilib(manifest, kernel) {
        if ctx.check("grep", &["-q", r"^\[multilib\]", PACMAN_CONF]) {
            println!("  · multilib already enabled");
        } else {
            println!("  · enabling [multilib]");
            // Uncomment the [multilib] header and its adjacent Include line.
            ctx.sudo(
                "sed",
                &["-i", r"/\[multilib\]/,/Include/ s/^#//", PACMAN_CONF],
            )?;
        }
    }

    // After multilib, which moves with the others.
    let moved = crate::snapshot::apply(manifest, ctx)?;

    // On a day, what's CachyOS's comes another way (beside.rs).
    if needs_cachy && repos.snapshot.is_none() {
        if repo_present(ctx, "cachyos") {
            println!("  · cachyos repo already present");
        } else {
            println!("  · adding cachyos repo + signing key");
            add_cachyos_repo(ctx)?;
            // The cachyos-repo script enables the v3/v4 *optimized package* repos
            // whenever the CPU supports them — which reroutes the whole base
            // system (gcc, pipewire, …) through the single CachyOS CDN. That's an
            // install-killing single point of failure when the CDN is flaky, and
            // usually not what someone who just set `kernel: "cachy"` wanted. So
            // unless they explicitly opted into optimized packages, disable those
            // repos: linux-cachyos still installs from plain [cachyos], and every
            // other package comes from Arch's many mirrors. Done here (freshly
            // added) so a re-sync doesn't reprocess an already-edited config.
            if repos.cachy_optimized_packages {
                println!("  · keeping CachyOS v3/v4 optimized package repos (opted in)");
            } else {
                disable_optimized_cachyos_repos(ctx)?;
            }
        }
    }
    crate::repos::apply(&repos.custom, ctx)?;
    Ok(moved)
}

/// Whether what `repos` asks for can be.
pub fn check_repos(repos: &Repos) -> Result<()> {
    crate::repos::check(&repos.custom)?;
    if let Some(name) = repos.rolling.iter().find(|n| !plain_name(n)) {
        bail!("repos.rolling: `{name}` isn't a package's name");
    }
    repos.snapshot.as_deref().map_or(Ok(()), crate::snapshot::check)
}

fn plain_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric()) && name.chars().all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c))
}

/// Comment out the CachyOS *optimized* repos (`[cachyos-v3]`, `[cachyos-v4]`,
/// `[cachyos-core-v3]`, `[cachyos-znver4]`, …) in the live pacman.conf, leaving
/// plain `[cachyos]` (which carries linux-cachyos) intact.
fn disable_optimized_cachyos_repos(ctx: &Ctx) -> Result<()> {
    let conf = std::fs::read_to_string(PACMAN_CONF).unwrap_or_default();
    if conf.is_empty() {
        return Ok(());
    }
    let edited = without_optimized_cachyos(&conf);
    if edited != conf {
        println!(
            "  · disabled CachyOS v3/v4 optimized repos — base packages come from Arch mirrors\n\
             \x20   (set repos.cachy_optimized_packages: true to keep the optimized builds)"
        );
        ctx.write_root(PACMAN_CONF, &edited)?;
    }
    Ok(())
}

/// Return `conf` with every CachyOS *optimized* repo block commented out, plain
/// `[cachyos]` untouched. A block is its `[header]` plus the following lines up
/// to the next section header or a blank line. Pure — unit-tested.
fn without_optimized_cachyos(conf: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in conf.lines() {
        let t = line.trim();
        if t.starts_with('[') && t.ends_with(']') {
            let name = &t[1..t.len() - 1];
            // An *optimized* CachyOS repo: cachyos + a v3/v4/znver ISA marker.
            // Plain "cachyos" (the kernel repo) has none, so it's kept.
            skipping = name.starts_with("cachyos")
                && (name.contains("v3") || name.contains("v4") || name.contains("znver"));
        } else if t.is_empty() {
            skipping = false; // blank line ends the block
        }
        if skipping && !t.is_empty() && !t.starts_with('#') {
            out.push('#');
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Full system upgrade. Run after enabling repos and before building any AUR
/// package. This is mandatory on Arch: a bare `pacman -Sy` (refresh without
/// upgrade) leaves the system in a partial-upgrade state, so a freshly built
/// AUR package can link against a newer libalpm than the one installed. Always
/// `-Syu`, never `-Sy`.
///
/// On a day of the archive (`pinned`), what's newer than it goes back too. The
/// lists are fetched again whatever their age when the day `moved`: an older one
/// looks up to date to pacman.
pub fn sync_system(pinned: bool, moved: Moved, ctx: &Ctx) -> Result<()> {
    if moved == Moved::On {
        // As `manifest update` does: after months, new packages are signed by
        // people this system doesn't know yet.
        ctx.shell(&with_retries("pacman -Syy --needed --noconfirm --disable-download-timeout archlinux-keyring", TRIES), true)?;
    }
    let how = match (pinned, moved) {
        (true, _) => "-Syyuu",
        (false, Moved::Not) => "-Syu",
        (false, _) => "-Syyu",
    };
    // --disable-download-timeout: don't abort a slow-but-progressing download
    // (a busy mirror trickling bytes) — pacman's default kills it at <1 B/s.
    // Retried: a mirror blip mid-`-Syu` shouldn't sink the install.
    ctx.shell(
        &with_retries(&format!("pacman {how} --noconfirm --disable-download-timeout"), TRIES),
        true,
    )
}

/// `build_jobs MB TRY` prints how many files to compile at a time when each may
/// take that much memory. If memory runs out, the build is killed, or something
/// else is. So 2 GB is left alone, and the rest is divided, up to one for each
/// processor. Each try after a failed one takes half as many.
///
/// It also has makepkg leave out debugging information, which Arch turns on. It
/// goes into packages of its own that paru doesn't install, and Rust programs
/// take 45% longer to build with it. The rest comes from makepkg's usual
/// settings: its own function reads them, the user's included.
const BUILD_SETUP: &str = r#"build_jobs() {
  jobs=$(awk -v each="$1" '/^MemAvailable/ { print int(($2 / 1024 - 2048) / each) }' /proc/meminfo)
  cores=$(nproc)
  [ "${jobs:-0}" -gt "$cores" ] && jobs=$cores
  [ "${jobs:-0}" -lt 1 ] && jobs=1
  jobs=$((jobs >> $2))
  [ "$jobs" -lt 1 ] && jobs=1
  echo "$jobs"
}
makepkg_conf=$(mktemp)
trap 'rm -f "$makepkg_conf"' EXIT
echo 'source_makepkg_config /etc/makepkg.conf; OPTIONS+=(!debug)' >"$makepkg_conf"
export MAKEPKG_CONF="$makepkg_conf"
"#;

/// What compiling one file can take, in MB: rustc over 2 GB when it links, and
/// C++ seldom more than 1.
const RUST_MB: u32 = 2560;
const C_MB: u32 = 1280;

/// [`with_retries`] for a `paru` command, which may build packages. Left alone,
/// `make` compiles one file at a time, however many processors there are. What
/// someone set in makepkg.conf wins over this.
pub fn with_builds(paru: &str) -> String {
    let jobs = format!("MAKEFLAGS=-j$(build_jobs {C_MB} \"$n\") CARGO_BUILD_JOBS=$(build_jobs {RUST_MB} \"$n\")");
    format!("{BUILD_SETUP}{}", with_retries(&format!("{jobs} {paru}"), TRIES))
}

/// How often a package command is tried: a poor connection drops more than once
/// in an install of a thousand packages, and a try only fetches what's missing.
pub const TRIES: u32 = 5;

/// Wrap a package command in a bounded retry loop. A single flaky mirror — the
/// CachyOS CDN especially, which pacman drops for a whole transaction after a
/// few errors ("too many errors from …, skipping") — must not sink an install on
/// a transient blip. pacman/paru resume cleanly (`--needed`), so re-running is
/// safe. `cmd` runs under `sh -c`; keep it a single pipeline.
///
/// The commands turn pacman's own timeout off, because it gives up on a mirror
/// after ten slow seconds. Alone, that leaves a connection that died silently
/// waiting forever, so [`STALL_WATCH`] runs beside the command.
pub fn with_retries(cmd: &str, tries: u32) -> String {
    format!(
        "{STALL_WATCH}\
         n=0; while :; do \
           watch_downloads & watcher=$!; \
           {cmd}; rc=$?; \
           kill \"$watcher\" 2>/dev/null; wait \"$watcher\" 2>/dev/null; \
           [ \"$rc\" = 0 ] && break; \
           n=$((n+1)); \
           if [ \"$n\" -ge {tries} ]; then echo '  · still failing after {tries} attempts — giving up' >&2; exit 1; fi; \
           echo \"  · package step failed (mirror hiccup?) — retry $n/{tries} in 12s\"; sleep 12; \
         done"
    )
}

/// A shell function that interrupts pacman when a download it started hasn't
/// grown for 90 seconds, so the retry loop starts it again. However slow a
/// download is, it's left alone while it moves. Only unfinished files newer
/// than this try count: installing takes as long as it takes, and an old try's
/// leftovers aren't a stall.
const STALL_WATCH: &str = r#"
root=; [ "$(id -u)" = 0 ] || root='sudo -n'
watch_downloads() {
    mark=$(mktemp) last= still=0
    trap 'rm -f "$mark"; exit 0' TERM
    while kill -0 $$ 2>/dev/null; do
        sleep 10 >/dev/null 2>&1 & wait $!
        now=$($root find /var/cache/pacman/pkg /var/lib/pacman/sync -name '*.part' -newer "$mark" -printf '%p %s ' 2>/dev/null)
        if [ -n "$now" ] && [ "$now" = "$last" ]; then still=$((still + 10)); else still=0; fi
        last=$now
        if [ "$still" -ge 90 ]; then
            echo '  · the download has not moved for 90 seconds: starting it again'
            $root pkill -INT -x pacman
            still=0
        fi
    done
    rm -f "$mark"
}
"#;

/// Whether a named repo is configured in pacman.conf.
fn repo_present(ctx: &Ctx, repo: &str) -> bool {
    ctx.check("grep", &["-q", &format!(r"^\[{repo}\]"), PACMAN_CONF])
}

/// Run the official CachyOS repo bootstrap, which imports the signing key and
/// appends the repos to pacman.conf.
fn add_cachyos_repo(ctx: &Ctx) -> Result<()> {
    // The script ends with an upgrade, which would put CachyOS's optimized builds
    // in place of all of Arch's packages before those repositories are switched
    // off again. `sync_system` upgrades once that's settled.
    //
    // Imported already, if that works, so the script doesn't have to.
    let imported = i32::from(trust_cachyos(ctx).is_ok());
    // cachyos-repo.sh fetches the signing key from a public keyserver, which
    // fails intermittently ("keyserver receive failed: Server indicated a
    // failure") — a flaky-keyserver problem, not ours. Retry the whole bootstrap
    // a few times before giving up. cachyos-repo.sh refuses to run unless
    // EUID==0 (no self-escalation), so it's invoked *with* sudo; the surrounding
    // curl/tar/mktemp stay at user level.
    // cachyos-repo.sh imports its signing key with `pacman-key --recv-keys` over
    // hkp, which fails intermittently ("Server indicated a failure") — and since
    // the script runs `set -e`, that aborts the whole install. Import the key
    // ourselves over HTTPS (the keyserver's web lookup, port 443 — no flaky hkp),
    // trying a few mirrors, then neuter the script's keyserver fetch so a
    // keyserver hiccup can't break a CachyOS install. cachyos-repo.sh refuses to
    // run unless EUID==0, so it's invoked with sudo; the wrapping shell stays at
    // user level for curl/tar/mktemp.
    let script = "\
        for attempt in 1 2 3; do \
          d=$(mktemp -d) && cd \"$d\" && \
          curl -fsSL --connect-timeout 20 --speed-limit 1 --speed-time 60 https://mirror.cachyos.org/cachyos-repo.tar.xz -o c.tar.xz && \
          tar xf c.tar.xz && cd cachyos-repo && \
          { [ \"$imported\" = 1 ] && sed -i '/pacman-key --recv-keys/s/.*/true/; /pacman-key --lsign-key/s/.*/true/' cachyos-repo.sh; true; } && \
          sed -i '/^ *pacman -Syu *$/s/.*/true/' cachyos-repo.sh && \
          yes | sudo ./cachyos-repo.sh && exit 0; \
          echo \"  · CachyOS repo attempt $attempt failed; retrying in 6s\"; sleep 6; \
        done; \
        echo 'CachyOS repo setup failed' >&2; exit 1";
    ctx.shell(&format!("imported={imported}; {script}"), false)
}

/// Trust the key CachyOS signs its packages with.
pub fn trust_cachyos(ctx: &Ctx) -> Result<()> {
    const KEY: &str = "F3B607488DB35A47";
    if ctx.sudo_check("pacman-key", &["--finger", KEY]) {
        return Ok(());
    }
    let script = format!(
        "for ks in keyserver.ubuntu.com keys.openpgp.org pgp.mit.edu; do \
          if curl -fsSL --max-time 20 \"https://$ks/pks/lookup?op=get&search=0x{KEY}\" 2>/dev/null | sudo pacman-key --add - >/dev/null 2>&1; then \
            sudo pacman-key --lsign-key {KEY} >/dev/null 2>&1 && {{ echo \"  · imported CachyOS key over HTTPS ($ks)\"; exit 0; }}; \
          fi; \
        done; echo \"couldn't get CachyOS's signing key\" >&2; exit 1"
    );
    ctx.shell(&script, false)
}

/// Step 4 — ensure paru exists. paru is the one hardcoded AUR helper.
/// Bootstrapped from the AUR: base-devel + git + a real `rust` toolchain, clone
/// the source `paru` package, `makepkg -si`.
///
/// makepkg refuses to run as root, so the clone/build run at user level; only
/// the dependency install uses sudo.
pub fn bootstrap_paru(ctx: &Ctx) -> Result<()> {
    // What every build needs, wherever paru came from: it doesn't ask for them
    // itself, and a build without them fails.
    let needed: Vec<&str> = ["base-devel", "git"].into_iter().filter(|p| !ctx.check("pacman", &["-Q", p])).collect();
    if !needed.is_empty() {
        println!("  · installing what builds need ({})", needed.join(", "));
        let install = format!("pacman -S --needed --noconfirm --disable-download-timeout {}", needed.join(" "));
        ctx.shell(&with_retries(&install, TRIES), true)?;
    }

    if ctx.check("sh", &["-c", "command -v paru"]) {
        println!("  · paru already installed");
        return Ok(());
    }

    // Fast path: a prebuilt `paru` package in the pacman cache — baked into the
    // ISO, or saved by an earlier build on this machine (see the end of this
    // fn). Building paru from source costs 20-30 min on modest hardware, so
    // reusing one is a big win for repeat installs and the VM test rig. This is
    // NOT the paru-bin trap: we *verify the binary actually runs* after
    // installing it, so a cache built against an older libalpm (which won't run)
    // cleanly falls back to a source build instead of shipping a broken paru.
    if !ctx.dry_run {
        if let Some(pkg) = cached_paru_pkg() {
            println!("  · found a cached paru ({pkg}) — trying it before a source build");
            let installed = ctx
                .sudo("pacman", &["-U", "--noconfirm", &pkg])
                .is_ok();
            if installed && ctx.check("sh", &["-c", "paru --version >/dev/null 2>&1"]) {
                println!("  · installed cached paru — skipped the ~20-30 min source build");
                return Ok(());
            }
            println!("  · cached paru unusable (libalpm bump?) — building from source instead");
        }
    }
    // paru's PKGBUILD needs a Rust toolchain (`cargo` makedepend). That dep is
    // provided by BOTH `rust` and `rustup`; with `--noconfirm`, makepkg can pull
    // `rustup`, whose `cargo` is a shim that dies with "rustup could not choose a
    // version of cargo to run" until a default toolchain is set — sinking the
    // whole install. So pin the provider to the real `rust` package up front (an
    // exact name → no ambiguity). If `rustup` is somehow already the provider,
    // don't fight it (installing `rust` would conflict); the build step below
    // sets a default toolchain instead.
    let rustup_present = ctx.check("sh", &["-c", "pacman -Qq rustup >/dev/null 2>&1"]);
    if !rustup_present {
        println!("  · installing rust to build it with");
        ctx.shell(&with_retries("pacman -S --needed --noconfirm --disable-download-timeout rust", TRIES), true)?;
    }

    println!("  · building paru from the AUR");
    let build = format!(
        "{BUILD_SETUP}cd \"$(mktemp -d)\" && \
         git clone --depth 1 {PARU_AUR} && \
         cd paru && \
         if command -v rustup >/dev/null 2>&1 && ! rustup default >/dev/null 2>&1; then \
             echo '  · configuring default rust toolchain for rustup'; \
             rustup default stable; \
         fi; \
         jobs=$(build_jobs {RUST_MB} 0); \
         echo \"  · building with $jobs parallel job(s)\"; \
         MAKEFLAGS=-j$jobs CARGO_BUILD_JOBS=$jobs makepkg -si --noconfirm && \
         {{ sudo cp -f paru-[0-9]*.pkg.tar.* /var/cache/pacman/pkg/ 2>/dev/null || true; }}"
    );
    ctx.shell(&build, false)
}

/// The newest prebuilt `paru` package in the pacman cache, if any. Skips the
/// `-debug` byproduct and `paru-bin` (the ABI-fragile prebuilt we never want) by
/// requiring a digit right after `paru-` (i.e. a version). Returns a full path
/// ready for `pacman -U`.
fn cached_paru_pkg() -> Option<String> {
    const CACHE: &str = "/var/cache/pacman/pkg";
    let mut hits: Vec<String> = std::fs::read_dir(CACHE)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|f| is_cached_paru(f))
        .collect();
    hits.sort();
    hits.pop().map(|f| format!("{CACHE}/{f}"))
}

/// A cache filename that's a real source `paru` package: `paru-<digit>…` ending
/// in `.pkg.tar.zst`/`.xz`, excluding `.sig`, `paru-bin-` and `paru-debug-`.
fn is_cached_paru(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("paru-") else {
        return false;
    };
    rest.starts_with(|c: char| c.is_ascii_digit())
        && (name.ends_with(".pkg.tar.zst") || name.ends_with(".pkg.tar.xz"))
}

/// Step 6 — install every package (plus the kernel package) via paru. paru
/// transparently resolves both official-repo and AUR packages in one call and
/// escalates with sudo internally, so it runs at user level.
pub fn install_packages(
    manifest: &Manifest,
    kernel: &Kernel,
    extra: &[String],
    ctx: &Ctx,
) -> Result<()> {
    let pkgs = wanted_packages(manifest, kernel, extra);
    println!("  {} package(s) total", pkgs.len());
    install(&pkgs, ctx)
}

/// Install those of `pkgs` that are missing, wherever they come from.
pub fn install(pkgs: &[String], ctx: &Ctx) -> Result<()> {
    // Route official-repo packages through plain `pacman` and only the rest
    // through the AUR. paru — a 20-30 min source build — is bootstrapped ONLY
    // when a package actually comes from the AUR, so an all-official manifest
    // (most of them) never pays for it. Membership comes from the enabled sync
    // databases; if they can't be read, everything falls back to paru, which
    // resolves both. (Groups/virtual names aren't literal package names, so they
    // route to paru too — correct, just not as fast.)
    let (official, aur) = partition_packages(pkgs, &official_packages(ctx));

    // What's installed is left alone. The upgrade before this brought it up to
    // date, unless it's newer than what the repositories have, and asking for it
    // again would then put the older one in its place, `--needed` or not.
    let installed = installed_packages(ctx);
    let (official, _) = drop_installed(official, &installed);
    if !official.is_empty() {
        println!("  · {} from official repos → pacman", official.len());
        let list = official.iter().map(|p| shell_quote(p)).collect::<Vec<_>>().join(" ");
        let cmd = format!("pacman -S --needed --noconfirm --disable-download-timeout {list}");
        ctx.shell(&with_retries(&cmd, TRIES), true)?;
    }

    // AUR packages that are already installed are left alone: installing only
    // adds what's missing (`manifest update` upgrades AUR packages). Asking
    // paru for them anyway fails the whole install when one has since left
    // the AUR — `--needed` can't help, because paru must resolve every target
    // first. Seen with `noctalia-shell` on a `manifest sync`.
    let (aur, present) = drop_installed(aur, &installed);
    if !present.is_empty() {
        println!("  · {} AUR package(s) already installed — leaving them as they are", present.len());
    }

    if aur.is_empty() {
        println!("  · no AUR packages to install — skipping the paru bootstrap");
        return Ok(());
    }

    // A name the AUR doesn't have either would only fail once paru is built. If
    // the AUR can't be asked, go on: paru says what's wrong.
    if !ctx.dry_run {
        if let Ok(unknown) = crate::lookup::unknown(&aur, &[]) {
            if !unknown.is_empty() {
                bail!(crate::lookup::not_found(&unknown));
            }
        }
    }

    println!("  · {} from the AUR → bootstrapping paru first", aur.len());
    bootstrap_paru(ctx)?;
    let list = aur.iter().map(|s| shell_quote(s)).collect::<Vec<_>>().join(" ");
    // don't let one slow mirror's trickle abort the whole desktop install
    ctx.shell(&with_builds(&format!("paru -S --needed --noconfirm --disable-download-timeout {list}")), false)
}

/// Install those of `packages`, which Arch's repositories have, that are
/// missing. One that's there is never asked for again: `--needed` doesn't leave
/// it alone if its version is newer than the repository's, but puts the older
/// one in its place. And asking takes a password, which a launcher can't give.
pub fn ensure(packages: &[&str], ctx: &Ctx) -> Result<()> {
    let missing: Vec<&str> = packages.iter().copied().filter(|p| !ctx.check("pacman", &["-Q", p])).collect();
    if missing.is_empty() {
        println!("  · already installed: {}", packages.join(", "));
        return Ok(());
    }
    let mut args = vec!["-S", "--needed", "--noconfirm"];
    args.extend(missing);
    ctx.sudo("pacman", &args)
}

/// Refuse, before anything is changed, a manifest that needs something built
/// from the AUR when this runs as root, from System Snapshots say: makepkg won't.
pub fn check_aur_as_root(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let root = ctx.output(false, "id", &["-u"]).is_ok_and(|id| id == "0");
    if !root {
        return Ok(());
    }
    let (mut packages, _) = crate::install::packages(manifest)?;
    // A graphics driver that can't be had is done without.
    let driver = crate::graphics::packages(manifest, crate::kernel::resolve(manifest.system.kernel.as_deref())?);
    packages.retain(|p| !driver.contains(p));
    let (_, aur) = partition_packages(&packages, &official_packages(ctx));
    let (missing, _) = drop_installed(aur, &installed_packages(ctx));
    // A group, or a name another package provides, isn't one to build.
    let missing: Vec<String> = missing.into_iter().filter(|p| ctx.output(false, "pacman", &["-Sp", p]).is_err()).collect();
    if !missing.is_empty() {
        bail!(
            "{} would have to be built from the AUR, which can't be done as root: run this in a terminal, without sudo",
            missing.join(", ")
        );
    }
    Ok(())
}

/// Everything to install: the kernel, then desktop-recipe packages, then the
/// manifest's own list, then git. De-duplicated, first occurrence wins. The
/// kernel's headers join only when something here builds modules with DKMS
/// (see kernel.rs).
///
/// git is the engine's own need: the applied-manifest history and the package
/// snapshots are git repositories, so without it there is no rollback.
pub fn wanted_packages(manifest: &Manifest, kernel: &Kernel, extra: &[String]) -> Vec<String> {
    let mut pkgs: Vec<String> = vec![kernel.package.to_string()];
    let mut needed = vec!["git".to_string()];
    if manifest.system.zram == Some(true) {
        needed.push("zram-generator".to_string());
    }
    if manifest.system.restore_points > Some(0) {
        needed.push("btrfs-progs".to_string());
    }
    needed.extend(crate::gestures::required_packages(&manifest.gestures, manifest.desktop.as_deref()));
    needed.extend(crate::printing::packages(manifest).into_iter().map(String::from));
    for p in extra.iter().chain(&placement::on_host(manifest)).chain(&needed) {
        if !pkgs.iter().any(|x| x == p) {
            pkgs.push(p.clone());
        }
    }
    if crate::kernel::builds_modules(&pkgs) && !pkgs.iter().any(|p| p == kernel.headers) {
        pkgs.insert(1, kernel.headers.to_string());
    }
    pkgs
}

/// Every package name available in the enabled sync repos (`pacman -Slq`), as a
/// set. Empty if the databases can't be read — the caller then treats every
/// package as AUR, the safe fallback that always resolves via paru. Read-only,
/// so no root needed.
fn official_packages(ctx: &Ctx) -> HashSet<String> {
    ctx.output(false, "pacman", &["-Slq"])
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// Split packages into `(official, aur)` by sync-repo membership. An empty
/// `official` set (databases unreadable) routes everything to AUR so paru still
/// resolves the lot — never a false "official" that would make `pacman -S` fail.
fn partition_packages(pkgs: &[String], official: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    if official.is_empty() {
        return (Vec::new(), pkgs.to_vec());
    }
    pkgs.iter().cloned().partition(|p| official.contains(p))
}

/// Every installed package's name (`pacman -Qq`), as a set. Empty if it can't
/// be read, which then drops nothing. Read-only, so no root needed.
fn installed_packages(ctx: &Ctx) -> HashSet<String> {
    ctx.output(false, "pacman", &["-Qq"])
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
        .unwrap_or_default()
}

/// Split packages into `(to_install, already_installed)`. Only exact package
/// names count as installed: a group or a virtual name never matches, so it
/// still goes to paru to resolve.
fn drop_installed(pkgs: Vec<String>, installed: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    pkgs.into_iter().partition(|p| !installed.contains(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(items: &[&str]) -> HashSet<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn git_is_always_installed_for_rollback() {
        let kernel = crate::kernel::resolve_bootable(None).unwrap();
        let wanted = |json: &str| wanted_packages(&Manifest::from_str(json).unwrap(), kernel, &["niri".to_string()]);
        assert_eq!(wanted(r#"{"schema_version":"1.0.0","packages":["htop"]}"#), ["linux", "niri", "htop", "git"]);
        assert_eq!(wanted(r#"{"schema_version":"1.0.0","packages":["git","niri"]}"#), ["linux", "niri", "git"]);
    }

    #[test]
    fn what_repos_can_be() {
        let m = |rest: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0","repos":{{{rest}}}}}"#)).unwrap();
        let ok = |rest: &str| check_repos(&m(rest).repos).is_ok();
        assert!(ok(r#""snapshot":"2026-12-22","cachyos":true,"cachy_optimized_packages":true,"rolling":["firefox","libstdc++"]"#));
        assert!(!ok(r#""snapshot":"yesterday""#));
        for no in ["debian:htop", "-Rdd", "a b", ""] {
            assert!(!ok(&format!(r#""rolling":["{no}"]"#)), "{no}");
        }
    }

    #[test]
    fn installed_aur_packages_are_not_requested_again() {
        let installed: HashSet<String> = ["noctalia-shell", "paru"].iter().map(|s| s.to_string()).collect();
        let pkgs = vec!["noctalia-shell".to_string(), "new-aur-pkg".to_string()];
        let (todo, present) = drop_installed(pkgs, &installed);
        assert_eq!(todo, vec!["new-aur-pkg".to_string()]);
        assert_eq!(present, vec!["noctalia-shell".to_string()]);
        // Unreadable local database: nothing is dropped.
        let (todo, present) = drop_installed(vec!["a".to_string()], &HashSet::new());
        assert_eq!((todo, present), (vec!["a".to_string()], Vec::new()));
    }

    #[test]
    fn partitions_packages_by_sync_membership() {
        let official = set(&["firefox", "linux", "mesa"]);
        let pkgs: Vec<String> =
            ["firefox", "paru", "wf-shell", "linux"].iter().map(|s| s.to_string()).collect();
        let (off, aur) = partition_packages(&pkgs, &official);
        assert_eq!(off, vec!["firefox".to_string(), "linux".to_string()]);
        assert_eq!(aur, vec!["paru".to_string(), "wf-shell".to_string()]);
    }

    #[test]
    fn empty_official_set_routes_everything_to_aur() {
        // db unreadable → nothing classified official → paru resolves all.
        let (off, aur) = partition_packages(&["a".to_string(), "b".to_string()], &HashSet::new());
        assert!(off.is_empty());
        assert_eq!(aur, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn without_optimized_cachyos_comments_v3_v4_keeps_plain() {
        let conf = "\
[options]
HoldPkg = pacman

[cachyos-v3]
Include = /etc/pacman.d/cachyos-v3-mirrorlist

[cachyos-core-v3]
Include = /etc/pacman.d/cachyos-v3-mirrorlist

[cachyos]
Include = /etc/pacman.d/cachyos-mirrorlist

[core]
Include = /etc/pacman.d/mirrorlist
";
        let out = without_optimized_cachyos(conf);
        // Optimized repos + their Include lines are commented.
        assert!(out.contains("#[cachyos-v3]"), "{out}");
        assert!(out.contains("#[cachyos-core-v3]"), "{out}");
        assert!(out.contains("#Include = /etc/pacman.d/cachyos-v3-mirrorlist"), "{out}");
        // Plain cachyos (the kernel repo), core and options are untouched.
        assert!(!out.contains("#[cachyos]"), "{out}");
        assert!(!out.contains("#[core]"), "{out}");
        assert!(!out.contains("#[options]"), "{out}");
        assert!(out.contains("\nInclude = /etc/pacman.d/cachyos-mirrorlist"), "{out}");
    }

    #[test]
    fn without_optimized_cachyos_is_a_noop_without_cachy_repos() {
        let conf = "[options]\nHoldPkg = pacman\n\n[core]\nInclude = /x\n";
        assert_eq!(without_optimized_cachyos(conf), conf);
    }

    #[test]
    fn with_retries_loops_and_bounds() {
        let run = |cmd: &str| std::process::Command::new("sh").args(["-c", &with_retries(cmd, 1)]).output().unwrap();
        assert!(run("true").status.success());
        let failed = run("false");
        assert_eq!(failed.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&failed.stderr).contains("after 1 attempts"));
    }

    #[test]
    fn builds_use_what_the_computer_has() {
        let sh = |script: &str| {
            let out = std::process::Command::new("sh").args(["-c", script]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let jobs = |mb: u32, attempt: u32| sh(&format!("{BUILD_SETUP}build_jobs {mb} {attempt}")).parse::<usize>().unwrap();
        let cores = sh("nproc").parse::<usize>().unwrap();
        assert!((1..=cores).contains(&jobs(1, 0)));
        assert_eq!((jobs(1 << 30, 0), jobs(1, 9)), (1, 1));
        let told = sh(&with_builds("sh -c 'echo $MAKEFLAGS $CARGO_BUILD_JOBS'"));
        let (make, cargo) = told.split_once(' ').unwrap();
        let (make, cargo): (usize, usize) = (make.strip_prefix("-j").unwrap().parse().unwrap(), cargo.parse().unwrap());
        assert!(1 <= cargo && cargo <= make && make <= cores, "{told}");
    }

    #[test]
    fn is_cached_paru_matches_source_pkgs_only() {
        assert!(is_cached_paru("paru-2.0.4-1-x86_64.pkg.tar.zst"));
        assert!(is_cached_paru("paru-1.11.2-1-x86_64.pkg.tar.xz"));
        // Not the ABI-fragile prebuilt, the debug byproduct, or a signature.
        assert!(!is_cached_paru("paru-bin-2.0.4-1-x86_64.pkg.tar.zst"));
        assert!(!is_cached_paru("paru-debug-2.0.4-1-x86_64.pkg.tar.zst"));
        assert!(!is_cached_paru("paru-2.0.4-1-x86_64.pkg.tar.zst.sig"));
        // Unrelated packages.
        assert!(!is_cached_paru("parui-0.1-1-x86_64.pkg.tar.zst"));
        assert!(!is_cached_paru("firefox-1-1-x86_64.pkg.tar.zst"));
    }
}
