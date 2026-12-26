//! `repos.snapshot`: Arch's packages as they were on one day, from the Arch
//! Linux Archive, so the same manifest installs the same versions anywhere and
//! at any time. Another day is an update, or its undo. Without the field the
//! system has the newest packages, as Arch means it to.
//!
//! pacman.conf's Arch repositories read a file of the engine's ([`FILE`]) in
//! place of the mirror list, which stays as it is for when the day is taken out
//! again. The package lists come from the archive. The packages come from the
//! first mirror where it still has that version, since it's quicker, and else from
//! the archive too; pacman checks each against the list either way.
//!
//! `repos.rolling` names packages that stay at their newest all the same, and
//! CachyOS's come from what it keeps of that day: see [`crate::beside`]. The AUR
//! and `repos.custom` have no archive, so they aren't pinned. A stratum has a
//! `snapshot` of its own.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::Manifest;
use anyhow::{bail, Context, Result};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

const PACMAN_CONF: &str = "/etc/pacman.conf";
const MIRRORS: &str = "/etc/pacman.d/mirrorlist";
const FILE: &str = "/etc/pacman.d/manifest-snapshot";
const DAY: &str = "# snapshot ";
const ROLLING: &str = "# rolling ";
/// The manifest asked for CachyOS's repository, which is out of use.
const CACHYOS: &str = "# cachyos";
/// Before a line of pacman.conf that's out of use while there's a day.
const HIDDEN: &str = "#manifest-snapshot# ";
const BEGIN: &str = "# >>> repos.snapshot (managed by manifest)";
const END: &str = "# <<< repos.snapshot";
const ARCHIVE: &str = "https://archive.archlinux.org/repos";
/// The archive's first day.
const FIRST: &str = "2013-08-31";

/// Where a change of the day goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Moved {
    Not,
    /// To newer packages: another day, or none.
    On,
    /// To older ones.
    Back,
}

/// Whether `date` is a day the archive can have.
pub fn check(date: &str) -> Result<()> {
    match (day(date), day(FIRST)) {
        (Some(d), Some(first)) if d >= first => Ok(()),
        (Some(_), _) => bail!("repos.snapshot: the archive begins on {FIRST}"),
        (None, _) => bail!("repos.snapshot: `{date}` isn't a day, as in \"2026-12-22\""),
    }
}

/// What only the archive and this system can tell. Nothing has changed when
/// this refuses.
pub fn check_here(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let date = manifest.repos.snapshot.as_deref();
    if ctx.dry_run || date == current().as_deref() {
        return Ok(());
    }
    if crate::pkglock::pin_status() {
        bail!("every package is held at its version, so they can't move to another day: run `manifest pin-versions off` first");
    }
    date.map_or(Ok(()), |date| exists(date, &manifest.base))
}

/// Whether the archive of `base` has that day.
pub fn exists(date: &str, base: &crate::base::Spec) -> Result<()> {
    if base.distro.apt() {
        return crate::apt::exists(date, base);
    }
    let list = format!("{}/core.db", server(date).replace("$repo", "core").replace("$arch", "x86_64"));
    ask(&list, "Arch's", date)
}

/// Whether there's a `list` in an archive, `whose` it is.
pub(crate) fn ask(list: &str, whose: &str, date: &str) -> Result<()> {
    let out = Command::new("curl")
        .args(["-sSL", "--head", "--retry", "3", "--connect-timeout", "20", "--max-time", "60", "-o", "/dev/null", "-L", "-w", "%{http_code}", list])
        .output()
        .context("running curl")?;
    match String::from_utf8_lossy(&out.stdout).trim() {
        "200" => Ok(()),
        "404" => bail!("repos.snapshot: {whose} archive has no packages of {date}. A day is there from the day after"),
        "000" | "" => bail!("couldn't reach {whose} archive: {}", String::from_utf8_lossy(&out.stderr).trim()),
        code => bail!("{whose} archive answered {code}; try again later"),
    }
}

/// The day this system's packages are of, if it's on one.
pub fn current() -> Option<String> {
    match Base::here() {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::day(),
        Base::Fedora | Base::OpenSuse => return None,
    }
    let conf = std::fs::read_to_string(PACMAN_CONF).ok()?;
    conf.lines().any(|l| included(l) == Some(FILE)).then_some(())?;
    std::fs::read_to_string(FILE).ok()?.lines().find_map(|l| l.strip_prefix(DAY)).map(|d| d.trim().to_string())
}

/// How many days ago `date` was.
pub fn age(date: &str) -> Option<i64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() / 86400;
    Some(i64::try_from(now).ok()? - day(date)?)
}

/// What to know about a system that stays on `date`.
pub fn about(date: &str) -> String {
    let ago = match age(date) {
        Some(1) => ", yesterday".to_string(),
        Some(n) if n > 1 => format!(", {n} days ago"),
        _ => String::new(),
    };
    let but = match rolling() {
        names if names.is_empty() => String::new(),
        names => format!(", other than {}", names.join(", ")),
    };
    format!(
        "{}'s packages are those of {date}{ago} (repos.snapshot){but}. Nothing newer is installed, security fixes \
         included, until the manifest has a later day.",
        Base::here().name()
    )
}

/// The `repos.rolling` this system was set up with.
pub fn rolling() -> Vec<String> {
    let file = current().and_then(|_| std::fs::read_to_string(FILE).ok()).unwrap_or_default();
    let names = file.lines().find_map(|l| l.strip_prefix(ROLLING)).unwrap_or_default();
    names.split_whitespace().map(String::from).collect()
}

/// Whether this system is on a day and has `repos.cachyos` all the same.
pub fn cachyos() -> bool {
    current().is_some() && std::fs::read_to_string(FILE).is_ok_and(|f| f.lines().any(|l| l == CACHYOS))
}

/// Have pacman read the packages `manifest` asks for: those of a day, or the
/// newest. Nothing has changed when this can't get what it needs.
pub fn apply(manifest: &Manifest, ctx: &Ctx) -> Result<Moved> {
    let (was, date) = (current(), manifest.repos.snapshot.as_deref());
    let to = moved(was.as_deref(), date);
    let Some(date) = date else {
        if was.is_some() {
            println!("  · Arch's newest packages again");
            unpin(ctx)?;
        }
        return Ok(to);
    };
    println!("  · Arch's packages as of {date}");
    if manifest.repos.cachy_optimized_packages {
        println!("  · note: CachyOS's optimized builds aren't kept by day, so these are Arch's own (repos.cachy_optimized_packages)");
    }
    let beside = crate::beside::gather(manifest, date, ctx)?;
    if ctx.dry_run {
        return Ok(to);
    }
    let conf = std::fs::read_to_string(PACMAN_CONF).with_context(|| format!("reading {PACMAN_CONF}"))?;
    let mut pinned = pin(&conf, FILE)?;
    if beside {
        pinned = with_beside(&pinned);
    }
    let mut file = servers(date, &std::fs::read_to_string(MIRRORS).unwrap_or_default());
    if !manifest.repos.rolling.is_empty() {
        file.push_str(&format!("{ROLLING}{}\n", manifest.repos.rolling.join(" ")));
    }
    if manifest.repos.cachyos {
        file.push_str(&format!("{CACHYOS}\n"));
    }
    ctx.write_root(FILE, &file)?;
    if pinned != conf {
        ctx.write_root(PACMAN_CONF, &pinned)?;
    }
    Ok(to)
}

/// Back to the mirrors, and to every repository there was.
fn unpin(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run {
        return Ok(());
    }
    let conf = std::fs::read_to_string(PACMAN_CONF).with_context(|| format!("reading {PACMAN_CONF}"))?;
    ctx.write_root(PACMAN_CONF, &without(&conf))?;
    ctx.sudo("rm", &["-rf", FILE, crate::beside::DIR])
}

pub(crate) fn moved(was: Option<&str>, to: Option<&str>) -> Moved {
    match (was.and_then(day), to.and_then(day)) {
        (was, to) if was == to => Moved::Not,
        (Some(was), Some(to)) if to < was => Moved::Back,
        (None, Some(_)) => Moved::Back,
        _ => Moved::On,
    }
}

/// `conf`, a pacman.conf, reading the packages of `date`, or of now, whichever
/// this system's own does. What it includes for that is written to `dir`.
pub fn conf_for(conf: &str, date: Option<&str>, dir: &Path) -> Result<String> {
    let Some(date) = date else { return Ok(without(conf)) };
    let file = dir.join("manifest-snapshot");
    std::fs::write(&file, servers(date, &std::fs::read_to_string(MIRRORS).unwrap_or_default()))
        .with_context(|| format!("writing {}", file.display()))?;
    pin(conf, &file.to_string_lossy())
}

/// `conf` with every repository that has the mirror list having `file` instead,
/// and CachyOS's out of use.
fn pin(conf: &str, file: &str) -> Result<String> {
    let mut out = String::new();
    let (mut section, mut core) = (String::new(), false);
    for line in without(conf).lines() {
        if let Some(name) = header(line) {
            section = name.into();
        }
        if section.starts_with("cachyos") && !line.trim().is_empty() {
            out.push_str(&format!("{HIDDEN}{line}\n"));
        } else if included(line) == Some(MIRRORS) {
            core |= section == "core";
            out.push_str(&format!("Include = {file}\n"));
        } else {
            out.push_str(&format!("{line}\n"));
        }
    }
    if !core {
        bail!("repos.snapshot: [core] in {PACMAN_CONF} has to have `Include = {MIRRORS}`");
    }
    Ok(out)
}

/// `conf` as it is without a day.
pub fn without(conf: &str) -> String {
    let mut out = String::new();
    let mut ours = false;
    for line in conf.lines() {
        match line.trim() {
            BEGIN => ours = true,
            END => ours = false,
            _ if ours => {}
            _ if included(line) == Some(FILE) => out.push_str(&format!("Include = {MIRRORS}\n")),
            _ => out.push_str(&format!("{}\n", line.strip_prefix(HIDDEN).unwrap_or(line))),
        }
    }
    out
}

/// `conf` with [`crate::beside`]'s repository ahead of the others.
pub fn with_beside(conf: &str) -> String {
    if conf.contains(BEGIN) {
        return conf.into();
    }
    let ours = format!("{BEGIN}\n{}{END}\n", crate::beside::section());
    let mut out = String::new();
    let mut done = false;
    for line in conf.lines() {
        if !done && header(line).is_some_and(|s| s != "options") {
            out.push_str(&ours);
            done = true;
        }
        out.push_str(&format!("{line}\n"));
    }
    out
}

/// The section a line of pacman.conf begins.
fn header(line: &str) -> Option<&str> {
    line.trim().strip_prefix('[')?.strip_suffix(']')
}

/// The file a line of pacman.conf includes.
fn included(line: &str) -> Option<&str> {
    let (key, file) = line.split_once('=')?;
    (key.trim() == "Include").then(|| file.trim())
}

fn server(date: &str) -> String {
    format!("{ARCHIVE}/{}/$repo/os/$arch", date.replace('-', "/"))
}

fn servers(date: &str, mirrors: &str) -> String {
    let mut out = format!(
        "# Written by manifest (repos.snapshot). Changes here are lost: edit the manifest.\n{DAY}{date}\n\
         # Asked for packages first, never for what there is.\n"
    );
    // Just one: a package that left one has left them all, and asking takes time.
    if let Some((_, mirror)) = mirrors.lines().filter_map(|l| l.split_once('=')).find(|(key, _)| key.trim() == "Server") {
        out.push_str(&format!("CacheServer = {}\n", mirror.trim()));
    }
    out.push_str(&format!("Server = {}\n", server(date)));
    out
}

/// `2026-12-22` as days since 1970, or `None` if there's no such day.
pub(crate) fn day(date: &str) -> Option<i64> {
    let shape = date.len() == 10 && date.bytes().enumerate().all(|(i, b)| if [4, 7].contains(&i) { b == b'-' } else { b.is_ascii_digit() });
    if !shape {
        return None;
    }
    let (y, m, d): (i64, i64, i64) = (date[..4].parse().ok()?, date[5..7].parse().ok()?, date[8..].parse().ok()?);
    let leap = y % 4 == 0 && (y % 100 != 0 || y % 400 == 0);
    let long = match m {
        2 => 28 + i64::from(leap),
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if !(1..=long).contains(&d) {
        return None;
    }
    // Years that begin in March, so a leap day is the last one.
    let (y, m) = if m > 2 { (y, m - 3) } else { (y - 1, m + 9) };
    Some(365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + d - 1 - 719_468)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONF: &str = "[options]\nSigLevel = Required\n#[core-testing]\n#Include = /etc/pacman.d/mirrorlist\n\n[core]\n\
                        Include = /etc/pacman.d/mirrorlist\n\n[extra]\nInclude = /etc/pacman.d/mirrorlist\n\n[cachyos]\n\
                        Include = /etc/pacman.d/cachyos-mirrorlist\n\n[mine]\nServer = https://x\n";

    #[test]
    fn days() {
        assert_eq!((day("1970-01-01"), day("2000-03-01"), day("2026-12-22")), (Some(0), Some(11017), Some(20809)));
        assert!(day("2024-02-29").is_some());
        for no in ["2026-02-29", "2026-13-01", "2026-00-10", "2026-04-31", "2026/12/22", "2026-1-1", "26-12-22", "", "2026-12-2é"] {
            assert!(check(no).is_err(), "{no}");
        }
        assert!(check("2013-08-30").unwrap_err().to_string().contains("begins on"));
        assert!(check(FIRST).is_ok());
    }

    #[test]
    fn pacman_conf_goes_to_a_day_and_back() {
        let there = pin(CONF, FILE).unwrap();
        assert_eq!(there.matches(&format!("\nInclude = {FILE}\n")).count(), 2, "{there}");
        assert!(there.contains("#Include = /etc/pacman.d/mirrorlist"));
        assert!(there.contains("\n#manifest-snapshot# [cachyos]\n#manifest-snapshot# Include = /etc/pacman.d/cachyos-mirrorlist\n"));
        assert!(there.contains("\n[mine]\nServer = https://x\n"));
        let beside = with_beside(&there);
        assert!(beside.find("[manifest-beside]").unwrap() < beside.find("[core]").unwrap());
        assert!(beside.find("[manifest-beside]").unwrap() > beside.find("[options]").unwrap());
        // Again, and to another file, from wherever it is.
        assert_eq!(with_beside(&beside), beside);
        assert_eq!(pin(&beside, FILE).unwrap(), there);
        assert_eq!(without(&beside), CONF);
        assert!(pin("[core]\nServer = https://x\n", FILE).is_err());
    }

    #[test]
    fn lists_come_from_the_archive_alone() {
        let mirrors = "## Ireland\n#Server = https://off/$repo\nServer = https://a/$repo/os/$arch\nServer=https://b/$repo/os/$arch\n\
                       Server = https://c\nServer = https://d\n";
        let got = servers("2026-12-22", mirrors);
        let listed: Vec<_> = got.lines().filter(|l| l.starts_with("Server")).collect();
        assert_eq!(listed, ["Server = https://archive.archlinux.org/repos/2026/12/22/$repo/os/$arch"]);
        assert_eq!(got.matches("CacheServer = https://").count(), 1);
        assert!(got.contains("CacheServer = https://a/$repo/os/$arch\n") && !got.contains("https://off"));
        assert!(got.contains("\n# snapshot 2026-12-22\n"));
    }

    #[test]
    fn older_and_newer() {
        let m = |a, b| moved(a, b);
        assert_eq!(m(None, None), Moved::Not);
        assert_eq!(m(Some("2026-12-22"), Some("2026-12-22")), Moved::Not);
        assert_eq!(m(None, Some("2026-12-22")), Moved::Back);
        assert_eq!(m(Some("2026-12-22"), Some("2026-12-01")), Moved::Back);
        assert_eq!(m(Some("2026-12-01"), Some("2026-12-22")), Moved::On);
        assert_eq!(m(Some("2026-12-01"), None), Moved::On);
    }
}
