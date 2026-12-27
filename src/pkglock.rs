//! Package version tracking + update rollback.
//!
//! Newest-by-default is best for security, so Manifest OS never holds packages
//! back on its own. But a `pacman -Syu` can still break a system, and the fix is
//! almost always "put the previous versions back". This module is that safety
//! net: every package transaction snapshots the **exact installed version** of
//! every package — official *and* AUR/foreign (`pacman -Q` lists both) — into a
//! small git repo, so any past state is nameable and restorable.
//!
//! Two halves:
//!   * **pure logic** (parse/render a lockfile, diff two version sets, name a
//!     change accurately, plan a downgrade) — unit-tested, no system access;
//!   * **runtime** (`snapshot`, `restore`) — capture `pacman -Q`, commit to the
//!     version-history repo, and downgrade via `pacman -U` from the local cache
//!     (falling back to the Arch Linux Archive).
//!
//! The version repo (`/var/lib/manifest-os/versions`) is deliberately *separate*
//! from the manifest rollback history ([`crate::history`]): package snapshots
//! land on every pacman run, and mixing them in would wreck `rollback N`'s
//! "N applies ago" counting.

use crate::base::Base;
use crate::exec::{self, as_root, Ctx};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

/// Root-only git repo holding the version lockfile timeline.
pub const DIR: &str = "/var/lib/manifest-os/versions";
/// The single tracked file: `name version` per line, sorted.
pub const LOCK_FILE: &str = "packages.lock";
/// Pacman hook that runs [`snapshot`] after every package transaction. Written
/// at install time on systems that don't have the `manifest-os` *package*.
const HOOK_PATH: &str = "/etc/pacman.d/hooks/96-manifest-versions.hook";
/// The same hook, shipped by the `manifest-os` package and therefore always
/// pointing at `/usr/bin/manifest`. A same-named file in pacman's HookDir
/// ([`HOOK_PATH`]) overrides this one, so when this exists the override is both
/// redundant and the only copy that can go stale.
const PACKAGED_HOOK: &str = "/usr/share/libalpm/hooks/96-manifest-versions.hook";
/// Where pacman keeps downloaded package files (the downgrade source of truth).
const CACHE_DIR: &str = "/var/cache/pacman/pkg";
/// Arch Linux Archive — historical package files for official-repo downgrades.
const ALA: &str = "https://archive.archlinux.org/packages";

// ---------------------------------------------------------------------------
// pure logic
// ---------------------------------------------------------------------------

/// Parse `name version` lines (a lockfile or raw `pacman -Q`) into name→version.
/// Blank lines and malformed rows are skipped.
pub fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() {
                return None;
            }
            let (name, ver) = l.split_once(char::is_whitespace)?;
            let ver = ver.trim();
            (!name.is_empty() && !ver.is_empty()).then(|| (name.to_string(), ver.to_string()))
        })
        .collect()
}

/// Render name→version as sorted `name version` lines (BTreeMap is ordered).
pub fn render(map: &BTreeMap<String, String>) -> String {
    let mut s = String::new();
    for (name, ver) in map {
        s.push_str(name);
        s.push(' ');
        s.push_str(ver);
        s.push('\n');
    }
    s
}

/// What moved between two version sets.
#[derive(Debug, Default, PartialEq)]
pub struct Change {
    /// `(name, old_version, new_version)` — same package, different version.
    pub upgraded: Vec<(String, String, String)>,
    /// `(name, version)` — present now, absent before.
    pub added: Vec<(String, String)>,
    /// `(name, version)` — present before, absent now.
    pub removed: Vec<(String, String)>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        self.upgraded.is_empty() && self.added.is_empty() && self.removed.is_empty()
    }
}

/// Diff `old` → `new`. "upgraded" covers any version change (up or down).
pub fn diff(old: &BTreeMap<String, String>, new: &BTreeMap<String, String>) -> Change {
    let mut c = Change::default();
    for (name, nv) in new {
        match old.get(name) {
            Some(ov) if ov != nv => c.upgraded.push((name.clone(), ov.clone(), nv.clone())),
            Some(_) => {}
            None => c.added.push((name.clone(), nv.clone())),
        }
    }
    for (name, ov) in old {
        if !new.contains_key(name) {
            c.removed.push((name.clone(), ov.clone()));
        }
    }
    c
}

/// A short, accurate one-line name for a snapshot, e.g.
/// `"23 upgraded, +2, -1 — linux 6.15.1→6.16, mesa 25.1→25.2, systemd 256→257"`.
/// Highlights a few notable packages (kernel/graphics/init first) so the entry
/// reads meaningfully in a list, then the counts.
pub fn summarize(c: &Change) -> String {
    if c.is_empty() {
        return "no version changes".to_string();
    }
    let mut parts = Vec::new();
    if !c.upgraded.is_empty() {
        parts.push(format!("{} upgraded", c.upgraded.len()));
    }
    if !c.added.is_empty() {
        parts.push(format!("+{}", c.added.len()));
    }
    if !c.removed.is_empty() {
        parts.push(format!("-{}", c.removed.len()));
    }
    let counts = parts.join(", ");

    // Pick up to 3 notable upgrades to spell out. Prefer headline packages, then
    // fall back to whatever's first (the list is already alphabetical).
    const NOTABLE: [&str; 6] = ["linux", "linux-cachyos", "mesa", "systemd", "nvidia", "glibc"];
    let mut highlights: Vec<&(String, String, String)> = c
        .upgraded
        .iter()
        .filter(|(n, _, _)| NOTABLE.iter().any(|h| n == h || n.starts_with("linux-")))
        .collect();
    for u in &c.upgraded {
        if highlights.len() >= 3 {
            break;
        }
        if !highlights.iter().any(|h| h.0 == u.0) {
            highlights.push(u);
        }
    }
    highlights.truncate(3);

    if highlights.is_empty() {
        return counts;
    }
    let detail = highlights
        .iter()
        .map(|(n, o, nw)| match (short_ver(o), short_ver(nw)) {
            // Only packaged anew.
            (short, same) if short == same => format!("{n} {o}→{nw}"),
            (old, new) => format!("{n} {old}→{new}"),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("{counts} — {detail}")
}

/// Trim a pacman version to something readable: drop the `epoch:` prefix and the
/// `-pkgrel` suffix for display (e.g. `1:25.1.7-2` → `25.1.7`). The lockfile
/// still stores the full version; this is cosmetic, for the summary line only.
fn short_ver(v: &str) -> &str {
    let v = v.split_once(':').map(|(_, r)| r).unwrap_or(v);
    v.rsplit_once('-').map(|(l, _)| l).unwrap_or(v)
}

/// Packages to move to restore `target`: every package whose *current* version
/// differs from the target's and that still exists in the target set. Returned
/// as `(name, target_version)`. Packages absent from `target` (installed since)
/// are left alone — restoring versions shouldn't uninstall things.
pub fn downgrade_targets(
    current: &BTreeMap<String, String>,
    target: &BTreeMap<String, String>,
) -> Vec<(String, String)> {
    target
        .iter()
        .filter(|(name, tv)| current.get(*name).is_some_and(|cv| cv != *tv))
        .map(|(n, v)| (n.clone(), v.clone()))
        .collect()
}

// ---------------------------------------------------------------------------
// runtime — capture
// ---------------------------------------------------------------------------

/// The current installed version of every package, incl. AUR / foreign. Empty
/// where there's no package manager to ask — callers treat that as "nothing to
/// snapshot".
pub fn capture() -> BTreeMap<String, String> {
    crate::packages::versions()
}

// ---------------------------------------------------------------------------
// runtime — snapshot into the version-history git repo
// ---------------------------------------------------------------------------

/// Snapshot the current version set and commit it if it changed since the last
/// snapshot, naming the commit for what actually moved. Invoked by the pacman
/// hook after every transaction, so it must be quiet and cheap when nothing
/// changed. Best-effort: never fails the pacman transaction that triggered it.
pub fn snapshot(ctx: &Ctx) -> Result<()> {
    let current = capture();
    if current.is_empty() {
        return Ok(()); // non-Arch / dry dev box — nothing to record.
    }
    ensure_repo(ctx)?;

    let previous = read_lock_at("HEAD").map(|s| parse(&s)).unwrap_or_default();
    let change = diff(&previous, &current);
    if change.is_empty() && !previous.is_empty() {
        return Ok(()); // versions unchanged since last snapshot.
    }

    ctx.write_root(&format!("{DIR}/{LOCK_FILE}"), &render(&current))?;
    ctx.sudo("git", &["-C", DIR, "add", LOCK_FILE])?;
    // With a previous one, `change` says already that there's a difference.
    if previous.is_empty() && ctx.sudo_check("git", &["-C", DIR, "diff", "--cached", "--quiet"]) {
        return Ok(());
    }
    let stamp = if ctx.dry_run { String::new() } else { exec::clock(exec::now(), false, c"%Y-%m-%d %H:%M") };
    let name = if previous.is_empty() {
        format!("baseline — {} packages", current.len())
    } else {
        summarize(&change)
    };
    let msg = format!("{name} ({stamp})");
    ctx.sudo("git", &["-C", DIR, "commit", "-q", "-m", &msg])?;
    println!("  · package versions snapshotted — {name}");
    Ok(())
}

/// Tell systemd that what it does after an update is done.
///
/// A hook of systemd's own marks `/usr` as changed after nearly every transaction,
/// and the next start then does again what pacman and the hooks before that one
/// did already: the linker's cache, the accounts, the hardware database and the
/// journal's messages. The first of those holds everything up for 600 ms.
///
/// Not in a system that's being installed: its first start does it all.
pub fn spare_the_next_start() {
    const DONE: &str = "/usr/lib/systemd/systemd-update-done";
    let runs = Path::new("/run/systemd/system").is_dir();
    if exec::is_root() && Base::here() == Base::Arch && runs && only_marked(Path::new("/")) {
        let _ = Command::new(DONE).status();
    }
}

/// Whether the system in `root` is marked as changed since it last started, and
/// pacman has been through everything since the last package changed. It has the
/// linker's cache made after that.
fn only_marked(root: &Path) -> bool {
    let at = |path: &str| std::fs::metadata(root.join(path)).and_then(|m| m.modified()).ok();
    let (Some(usr), Some(started)) = (at("usr"), at("etc/.updated")) else { return false };
    let (Some(packages), Some(cache)) = (at("var/lib/pacman/local"), at("etc/ld.so.cache")) else { return false };
    usr > started && cache >= packages
}

/// Install the pacman hook that snapshots versions after every transaction, and
/// seed an initial baseline. Called from [`crate::export::enable_tracking`] at
/// the end of an install so a fresh system tracks versions from first boot.
/// Idempotent. Best-effort: a failure here must not fail the install.
pub fn enable_hook(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run {
        println!("  · would snapshot package versions for rollback, from a hook");
        return Ok(());
    }
    if ctx.base.apt() {
        crate::apt::track(ctx)?;
    } else if ctx.base == Base::Fedora {
        crate::dnf::track(ctx)?;
    } else if ctx.base == Base::OpenSuse {
        crate::zypp::track(ctx)?;
    } else if std::path::Path::new(PACKAGED_HOOK).exists() {
        repair_hook(ctx);
    } else {
        write_hook(ctx, &hook_text(&hook_exe()))?;
    }
    // Seed the baseline now so there's a snapshot to roll back *to* even before
    // the first upgrade.
    snapshot(ctx)?;
    println!("  · package-version tracking on — snapshots whenever packages change");
    Ok(())
}

/// Which `manifest` the hook should call.
///
/// pacman requires an absolute path here, so the path is baked into a file at
/// setup time — and a baked absolute path is stale forever (the same trap as the
/// VM's `compose.yaml`). Using `current_exe()` alone bakes in wherever the binary
/// happened to be that day: a system that enabled tracking from a locally-built
/// `/usr/local/bin/manifest` keeps pointing there after the package installs to
/// `/usr/bin/manifest`, and then **every** pacman transaction ends in
/// `call to execv failed (No such file or directory)`. So prefer the packaged
/// location whenever it exists.
pub(crate) fn hook_exe() -> String {
    const PACKAGED: &str = "/usr/bin/manifest";
    if std::path::Path::new(PACKAGED).exists() {
        return PACKAGED.to_string();
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| PACKAGED.to_string())
}

/// Drop the runtime hook once the package owns one, or rewrite it if it points
/// at a `manifest` that isn't there any more.
///
/// Runs from `manifest __refresh-integration`, which the package's
/// PostTransaction hook invokes on every upgrade — so `pacman -Syu` alone
/// repairs a system whose hook was baked with an old path. Best-effort: this
/// must never fail an upgrade.
pub fn repair_hook(ctx: &Ctx) {
    // Packaged systems: hand the job to the package's copy. Removing the
    // override is the repair — the package's path can never go stale, whereas
    // any runtime-written one is a baked absolute path waiting to rot.
    if std::path::Path::new(PACKAGED_HOOK).exists() {
        if std::path::Path::new(HOOK_PATH).exists() {
            println!("  · the engine's package has the package-version hook now — dropping the old override");
            let _ = ctx.sudo("rm", &["-f", HOOK_PATH]);
        }
        return;
    }
    let Ok(existing) = std::fs::read_to_string(HOOK_PATH) else { return };
    let stale = existing
        .lines()
        .find_map(|l| l.trim().strip_prefix("Exec = "))
        .and_then(|cmd| cmd.split_whitespace().next())
        .is_some_and(|exe| !std::path::Path::new(exe).exists());
    if !stale {
        return;
    }
    println!("  · repairing the package-version hook (it pointed at a manifest that has moved)");
    let _ = write_hook(ctx, &hook_text(&hook_exe()));
}

fn write_hook(ctx: &Ctx, hook: &str) -> Result<()> {
    ctx.write_root(HOOK_PATH, hook)
}

/// The hook file itself. Pure — unit-tested.
fn hook_text(exe: &str) -> String {
    format!(
        "# Managed by Manifest OS — snapshot package versions for update rollback.\n\
         [Trigger]\n\
         Operation = Install\n\
         Operation = Remove\n\
         Operation = Upgrade\n\
         Type = Package\n\
         Target = *\n\n\
         [Action]\n\
         Description = Snapshotting package versions (Manifest OS)...\n\
         When = PostTransaction\n\
         Exec = {exe} snapshot-packages\n"
    )
}

// ---------------------------------------------------------------------------
// runtime — restore (downgrade) to a recorded snapshot
// ---------------------------------------------------------------------------

/// Restore the exact package versions recorded at `reference` (default: the
/// snapshot before the current one). Resolves each downgrade's package file from
/// the local pacman cache, then the Arch Linux Archive, and applies them in one
/// `pacman -U`. Anything it can't find (a cache-cleared AUR build, usually) is
/// listed so the user knows what to rebuild.
pub fn restore(reference: Option<&str>, ctx: &Ctx) -> Result<()> {
    let refspec = crate::history::refspec(reference)?;
    let target = parse(&read_lock_at(&refspec).with_context(|| {
        format!("no version snapshot at `{refspec}` — see `manifest history --versions`")
    })?);
    if target.is_empty() {
        bail!("the snapshot at `{refspec}` is empty");
    }

    let current = capture();
    let targets = downgrade_targets(&current, &target);
    if targets.is_empty() {
        println!("✓ Already at the versions recorded in {refspec} — nothing to restore.");
        return Ok(());
    }

    println!("↩ Restoring {} package version(s) from {refspec}:\n", targets.len());
    let mut files = Vec::new();
    let mut missing = Vec::new();
    let there = match ctx.base {
        Base::Fedora => crate::dnf::available(&targets, ctx)?,
        Base::OpenSuse => crate::zypp::available(&targets, ctx)?,
        Base::Debian | Base::Ubuntu => crate::apt::available(&targets, ctx),
        Base::Arch => package_files(&targets, ctx),
    };
    for (name, ver) in &targets {
        match there.get(name) {
            Some(path) => {
                println!("  · {name} → {}", short_ver(ver));
                files.push(path.clone());
            }
            None => missing.push(format!("{name} {ver}")),
        }
    }

    if !missing.is_empty() {
        println!(
            "\n  ! couldn't find package files for {} package(s) (cache cleared / AUR):",
            missing.len()
        );
        for m in &missing {
            println!("      {m}");
        }
        println!("    These stay at their current version — rebuild AUR ones manually if needed.");
    }
    if files.is_empty() {
        bail!("no package files available to restore — nothing changed");
    }

    match ctx.base {
        Base::Arch => {
            let mut args = vec!["-U", "--noconfirm"];
            args.extend(files.iter().map(String::as_str));
            ctx.sudo("pacman", &args)?;
        }
        Base::Debian | Base::Ubuntu => crate::apt::install_files(&files, ctx)?,
        Base::Fedora => crate::dnf::go_back(&files, ctx)?,
        Base::OpenSuse => crate::zypp::go_back(&files, ctx)?,
    }
    println!("\n✓ Restored {} package(s) from {refspec}.", files.len());
    if !missing.is_empty() {
        println!("  ({} could not be restored — see above.)", missing.len());
    }
    Ok(())
}

/// The package files for these versions: from the local pacman cache first (most
/// reliable — pacman keeps downloaded packages by default), then the Arch Linux
/// Archive for official-repo packages. Returns local paths ready for `pacman -U`,
/// by name (Archive files are downloaded into the cache first). Without those
/// neither has (typically an AUR/foreign package whose cache was cleared).
fn package_files(targets: &[(String, String)], ctx: &Ctx) -> BTreeMap<String, String> {
    let entries = std::fs::read_dir(CACHE_DIR).into_iter().flatten().flatten();
    let cached: Vec<String> = entries.filter_map(|e| e.file_name().into_string().ok()).filter(|f| is_pkg_file(f)).collect();
    let mut found = BTreeMap::new();
    let mut missing = Vec::new();
    for (name, version) in targets {
        // `<name>-<version>-<arch>.pkg.tar.*`
        let start = format!("{name}-{version}-");
        match cached.iter().find(|f| f.starts_with(&start)) {
            Some(file) => _ = found.insert(name.clone(), format!("{CACHE_DIR}/{file}")),
            None => missing.push((name, start)),
        }
    }
    // The Archive has only official-repo packages. Try the common arch/extension
    // combos, each for all that aren't found yet at once.
    for end in ["x86_64.pkg.tar.zst", "any.pkg.tar.zst", "x86_64.pkg.tar.xz", "any.pkg.tar.xz"] {
        if missing.is_empty() {
            break;
        }
        let from = |(name, start): &(&String, String)| {
            let first = name.chars().next().unwrap_or_default();
            (format!("{ALA}/{first}/{name}/{start}{end}"), format!("{CACHE_DIR}/{start}{end}"))
        };
        download(&missing.iter().map(from).collect::<Vec<_>>(), ctx);
        missing.retain(|(name, start)| {
            let file = format!("{CACHE_DIR}/{start}{end}");
            let there = !ctx.dry_run && std::path::Path::new(&file).exists();
            if there {
                found.insert(name.to_string(), file);
            }
            !there
        });
    }
    found
}

/// Download these addresses to these files as root, several at once. Whatever isn't
/// there or fails leaves no file.
pub(crate) fn download(files: &[(String, String)], ctx: &Ctx) {
    if files.is_empty() {
        return;
    }
    // -f fails on 404 so a miss doesn't leave a 0-byte/HTML file behind.
    let mut args = vec!["-fsSL", "--connect-timeout", "20", "--speed-limit", "1", "--speed-time", "60", "--remove-on-error"];
    args.extend(["--parallel", "--parallel-max", "5"]);
    args.extend(files.iter().flat_map(|(from, to)| ["-o", to, from]));
    // It fails if one of them does. The others are there.
    let _ = ctx.sudo("curl", &args);
}

fn is_pkg_file(name: &str) -> bool {
    (name.ends_with(".pkg.tar.zst") || name.ends_with(".pkg.tar.xz")) && !name.ends_with(".sig")
}

// ---------------------------------------------------------------------------
// version pin — hold every package at its current version
// ---------------------------------------------------------------------------
//
// Newest-by-default is the secure default, so this is opt-in. When on, a managed
// `IgnorePkg = *` under pacman's `[options]` makes `pacman -Syu` hold everything
// at its current version (upgrades are skipped, not applied) — "use exact
// versions". Toggling off removes the line and upgrades flow again. The block is
// marker-delimited so we only ever touch our own line.

const PACMAN_CONF: &str = "/etc/pacman.conf";
const PIN_BEGIN: &str = "# >>> Manifest OS version pin (managed) — hold all packages";
const PIN_END: &str = "# <<< Manifest OS version pin";

/// Whether the managed pin block is present in a pacman.conf's text.
pub fn is_pinned(conf: &str) -> bool {
    conf.lines().any(|l| l.trim() == PIN_BEGIN)
}

/// Return `conf` with the managed pin block added (`on`) or removed (`off`).
/// Idempotent. Adding inserts the block right after the `[options]` header;
/// `None` if there's no `[options]` section to anchor to.
pub fn set_pin_text(conf: &str, on: bool) -> Option<String> {
    // Always strip any existing managed block first (clean idempotent state).
    let mut out: Vec<String> = Vec::new();
    let mut skipping = false;
    for line in conf.lines() {
        let t = line.trim();
        if t == PIN_BEGIN {
            skipping = true;
            continue;
        }
        if skipping {
            if t == PIN_END {
                skipping = false;
            }
            continue;
        }
        out.push(line.to_string());
    }
    if !on {
        return Some(out.join("\n") + "\n");
    }
    // Insert the block after the [options] header.
    let idx = out.iter().position(|l| l.trim() == "[options]")?;
    let block = [
        PIN_BEGIN.to_string(),
        "IgnorePkg = *".to_string(),
        PIN_END.to_string(),
    ];
    out.splice(idx + 1..idx + 1, block);
    Some(out.join("\n") + "\n")
}

/// Read the pin state from the live pacman.conf.
pub fn pin_status() -> bool {
    match Base::here() {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::pinned(),
        Base::Fedora => return crate::dnf::pinned(),
        Base::OpenSuse => return crate::zypp::pinned(),
    }
    std::fs::read_to_string(PACMAN_CONF).map(|c| is_pinned(&c)).unwrap_or(false)
}

/// Turn the version pin on or off in the live pacman.conf.
pub fn set_pin(on: bool, ctx: &Ctx) -> Result<()> {
    if ctx.base.apt() {
        crate::apt::set_pin(on, ctx)?;
    } else if ctx.base == Base::Fedora {
        crate::dnf::set_pin(on, ctx)?;
    } else if ctx.base == Base::OpenSuse {
        crate::zypp::set_pin(on, ctx)?;
    } else {
        let conf = std::fs::read_to_string(PACMAN_CONF)
            .with_context(|| format!("reading {PACMAN_CONF}"))?;
        let updated = set_pin_text(&conf, on)
            .context("no [options] section in pacman.conf to anchor the version pin")?;
        ctx.write_root(PACMAN_CONF, &updated)?;
    }
    if on {
        println!("✓ Version pin ON — an update now holds every package at its current version.");
        println!("  Turn it off with `manifest pin-versions off` to resume normal updates.");
    } else {
        println!("✓ Version pin OFF — normal (newest) updates resume.");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// runtime — the version-history git repo + listing
// ---------------------------------------------------------------------------

/// List recorded version snapshots, newest first (for `manifest history
/// --versions` and the GUI).
pub fn show() -> Result<()> {
    let newest = crate::history::recorded_in(std::path::Path::new(DIR), LOCK_FILE, git)
        .context("couldn't read the history of package versions")?;
    if newest.is_none() {
        println!("No package version snapshots yet — they start on your next package change.");
        return Ok(());
    }
    let log = capture_git(&["log", "--format=%h  %ci  %s"])?;
    println!("Package version snapshots (newest first):\n");
    println!("{}", log.trim_end());
    println!("\nRestore one with `manifest restore-versions [<ref>]` (default: the previous).");
    Ok(())
}

/// The recorded version sets, newest first, for a front-end's list.
pub fn entries() -> Vec<crate::history::Entry> {
    let log = capture_git(&["log", "--format=%H%x09%cI%x09%s"]).unwrap_or_default();
    // The date in brackets behind the name is the entry's own.
    let title = |s: &str| ("versions", s.rsplit_once(" (").map_or(s, |(t, _)| t).to_string());
    crate::history::entries(&log, title)
}

fn ensure_repo(ctx: &Ctx) -> Result<()> {
    // World-readable, unlike the manifest history (0700): a version lockfile is
    // just `pacman -Q` output — no secrets — and the desktop app lists snapshots
    // from here without needing root (only restoring, which changes the system,
    // does). Restore still goes through pkexec.
    exec::ensure_repo(DIR, "755", ctx)
}

/// git, for reading. Anyone may read this history, so that takes no password; but
/// git wants to be told that it's fine that it's root's.
fn git() -> Command {
    let open = |path: &str| std::fs::metadata(format!("{DIR}/.git/{path}")).is_ok_and(|m| m.mode() & 0o005 == 0o005);
    if exec::is_root() || !open("objects") || std::fs::File::open(format!("{DIR}/.git/HEAD")).is_err() {
        return as_root("git");
    }
    let mut c = Command::new("git");
    c.args(["-c", &format!("safe.directory={DIR}")]);
    c
}

/// Read the lockfile at a git ref (`HEAD`, `HEAD~1`, a short hash…). `None` when
/// the repo or that revision doesn't exist yet.
fn read_lock_at(refspec: &str) -> Option<String> {
    capture_git(&["show", &format!("{refspec}:{LOCK_FILE}")]).ok()
}

fn capture_git(args: &[&str]) -> Result<String> {
    let out = git()
        .args(["-C", DIR])
        .args(args)
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect()
    }

    #[test]
    fn parse_and_render_round_trip() {
        let text = "firefox 1.2.3-1\nlinux 6.16.arch1-1\n";
        let m = parse(text);
        assert_eq!(m.get("firefox").map(String::as_str), Some("1.2.3-1"));
        assert_eq!(m.get("linux").map(String::as_str), Some("6.16.arch1-1"));
        // render is sorted; firefox < linux, so order matches.
        assert_eq!(render(&m), text);
    }

    #[test]
    fn parse_skips_blank_and_malformed() {
        let m = parse("\n  \nfoo 1.0\nbar\n\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m.get("foo").map(String::as_str), Some("1.0"));
    }

    #[test]
    fn diff_classifies_upgrade_add_remove() {
        let old = map(&[("a", "1"), ("b", "1"), ("gone", "9")]);
        let new = map(&[("a", "2"), ("b", "1"), ("fresh", "1")]);
        let c = diff(&old, &new);
        assert_eq!(c.upgraded, vec![("a".into(), "1".into(), "2".into())]);
        assert_eq!(c.added, vec![("fresh".into(), "1".into())]);
        assert_eq!(c.removed, vec![("gone".into(), "9".into())]);
        assert!(!c.is_empty());
    }

    #[test]
    fn diff_of_identical_is_empty() {
        let m = map(&[("a", "1"), ("b", "2")]);
        assert!(diff(&m, &m).is_empty());
    }

    #[test]
    fn short_ver_strips_epoch_and_pkgrel() {
        assert_eq!(short_ver("1:25.1.7-2"), "25.1.7");
        assert_eq!(short_ver("6.16.arch1-1"), "6.16.arch1");
        assert_eq!(short_ver("1.0"), "1.0");
    }

    #[test]
    fn summarize_highlights_kernel_and_counts() {
        let old = map(&[("linux", "6.15.1-1"), ("zzz", "1-1"), ("old", "1-1")]);
        let new = map(&[("linux", "6.16-1"), ("zzz", "2-1"), ("new", "1-1")]);
        let s = summarize(&diff(&old, &new));
        assert!(s.contains("2 upgraded"), "{s}");
        assert!(s.contains("+1"), "{s}"); // new
        assert!(s.contains("-1"), "{s}"); // old removed
        assert!(s.contains("linux 6.15.1→6.16"), "{s}"); // kernel highlighted first
    }

    #[test]
    fn summarize_empty_change() {
        assert_eq!(summarize(&Change::default()), "no version changes");
    }

    #[test]
    fn a_start_is_only_spared_what_pacman_did() {
        let dir = std::env::temp_dir().join(format!("manifest-marked-{}", std::process::id()));
        for d in ["usr", "etc", "var/lib/pacman/local"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let set = |path: &str, second: u64| {
            let f = std::fs::File::open(dir.join(path)).unwrap();
            f.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(second)).unwrap();
        };
        set("usr", 13);
        assert!(!only_marked(&dir), "it never started");
        std::fs::write(dir.join("etc/.updated"), "").unwrap();
        std::fs::write(dir.join("etc/ld.so.cache"), "").unwrap();
        for (updated, local, cache, usr, marked) in
            [(5, 11, 12, 13, true), (13, 11, 12, 13, false), (5, 11, 10, 13, false), (5, 11, 11, 13, true)]
        {
            set("etc/.updated", updated);
            set("var/lib/pacman/local", local);
            set("etc/ld.so.cache", cache);
            set("usr", usr);
            assert_eq!(only_marked(&dir), marked, "{updated} {local} {cache} {usr}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn downgrade_targets_only_changed_and_still_present() {
        let current = map(&[("a", "2"), ("b", "1"), ("since", "1")]);
        let target = map(&[("a", "1"), ("b", "1"), ("gone", "9")]);
        let t = downgrade_targets(&current, &target);
        // a: changed → include at target ver. b: same → skip. gone: not installed
        // now → skip (don't reinstall). since: not in target → left alone.
        assert_eq!(t, vec![("a".into(), "1".into())]);
    }

    #[test]
    fn pin_adds_and_removes_a_managed_block() {
        let conf = "[options]\nHoldPkg = pacman glibc\nArchitecture = auto\n\n[core]\nInclude = /x\n";
        let on = set_pin_text(conf, true).unwrap();
        assert!(is_pinned(&on));
        assert!(on.contains("IgnorePkg = *"));
        // Inserted under [options], not into [core].
        let opts = on.find("[options]").unwrap();
        let core = on.find("[core]").unwrap();
        assert!(on.find("IgnorePkg = *").unwrap() > opts);
        assert!(on.find("IgnorePkg = *").unwrap() < core);
        // Toggling off restores the original (idempotent, marker-clean).
        let off = set_pin_text(&on, false).unwrap();
        assert!(!is_pinned(&off));
        assert!(!off.contains("IgnorePkg = *"));
    }

    #[test]
    fn pin_on_is_idempotent() {
        let conf = "[options]\nArchitecture = auto\n";
        let once = set_pin_text(conf, true).unwrap();
        let twice = set_pin_text(&once, true).unwrap();
        assert_eq!(once, twice);
        assert_eq!(twice.matches("IgnorePkg = *").count(), 1);
    }

    #[test]
    fn pin_without_options_section_is_none() {
        assert!(set_pin_text("[core]\nInclude = /x\n", true).is_none());
    }

    #[test]
    fn is_pkg_file_accepts_pkgs_not_sigs() {
        assert!(is_pkg_file("firefox-1.2.3-1-x86_64.pkg.tar.zst"));
        assert!(is_pkg_file("foo-1-1-any.pkg.tar.xz"));
        assert!(!is_pkg_file("firefox-1.2.3-1-x86_64.pkg.tar.zst.sig"));
        assert!(!is_pkg_file("firefox.txt"));
    }

    /// pacman needs an absolute path here, so one gets baked into a file at
    /// setup time — and a baked absolute path is stale forever. A system that
    /// enabled tracking from a locally-built /usr/local/bin/manifest kept
    /// pointing there after the package installed to /usr/bin/manifest, and
    /// every pacman transaction since ended in "call to execv failed (No such
    /// file or directory)". Observed on a real machine.
    #[test]
    fn the_hook_points_at_the_packaged_manifest() {
        let h = hook_text("/usr/bin/manifest");
        assert!(h.contains("Exec = /usr/bin/manifest snapshot-packages"), "{h}");
        assert!(h.contains("When = PostTransaction"), "must not abort a transaction: {h}");
        // Absolute, always — pacman rejects a bare command name.
        assert!(!h.contains("Exec = manifest "), "{h}");
        // The packaged location wins when it exists, which is the whole point:
        // this test binary is somewhere under target/, not /usr/bin.
        if std::path::Path::new("/usr/bin/manifest").exists() {
            assert_eq!(hook_exe(), "/usr/bin/manifest");
        }
    }

    /// The package ships its own copy of this hook (PKGBUILD →
    /// /usr/share/libalpm/hooks). It must stay behaviourally identical to the
    /// runtime-written one, minus the bakeable path — otherwise a fresh install,
    /// which deletes the runtime copy in favour of the packaged one, silently
    /// stops snapshotting versions.
    #[test]
    fn the_packaged_hook_matches_the_runtime_one() {
        let shipped = include_str!("../data/alpm-hooks/96-manifest-versions.hook");
        assert!(shipped.contains("Exec = /usr/bin/manifest snapshot-packages"), "{shipped}");
        assert!(shipped.contains("When = PostTransaction"), "{shipped}");
        // Same trigger set, or the two copies snapshot different events.
        for line in hook_text("/usr/bin/manifest")
            .lines()
            .filter(|l| l.starts_with("Operation = ") || *l == "Type = Package" || *l == "Target = *")
        {
            assert!(shipped.contains(line), "packaged hook is missing `{line}`");
        }
    }

    /// The repair only fires on a hook whose target has actually gone away —
    /// rewriting a good one on every upgrade would be churn.
    #[test]
    fn a_stale_hook_is_detected_by_its_missing_target() {
        let missing = hook_text("/usr/local/bin/manifest-that-is-not-there");
        let exe = missing
            .lines()
            .find_map(|l| l.trim().strip_prefix("Exec = "))
            .and_then(|c| c.split_whitespace().next())
            .expect("an Exec line");
        assert!(!std::path::Path::new(exe).exists(), "this one is stale");
        // A target that definitely exists: this very test binary. (Not /bin/sh —
        // these tests also run on the Windows dev host.)
        let here = std::env::current_exe().expect("the test binary's own path");
        let here = here.to_string_lossy();
        assert!(!here.contains(char::is_whitespace), "the Exec parse splits on whitespace");
        let good = hook_text(&here);
        let exe = good
            .lines()
            .find_map(|l| l.trim().strip_prefix("Exec = "))
            .and_then(|c| c.split_whitespace().next())
            .expect("an Exec line");
        assert!(std::path::Path::new(exe).exists(), "this one is fine, leave it alone");
    }
}
