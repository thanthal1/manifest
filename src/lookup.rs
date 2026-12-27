//! Look up every package a manifest asks for before anything is changed.
//!
//! A misspelled name otherwise shows up late: pacman refuses the whole list
//! after the system upgrade, or paru does after half an hour of building
//! itself, and for an installer both come after the disk was erased.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::{Manifest, Repos, Stratum};
use crate::{install, pacman, placement, strata};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const AUR_RPC: &str = "https://aur.archlinux.org/rpc/v5";
/// How many names go into one question to the AUR, to keep its URL short.
const AUR_BATCH: usize = 50;

/// Check that every package `manifest` asks for exists, in the repositories an
/// install would enable or in the AUR. The package lists are downloaded to a
/// folder of their own, so nothing on this system changes; that also shows that
/// its mirrors work. Those of its strata are looked up in their own distro. An
/// error names every package that can't be found.
pub fn check(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    pacman::check_repos(&manifest.repos)?;
    let (wanted, repos) = install::packages(manifest)?;
    let strata = placement::strata(manifest)?;
    if ctx.dry_run {
        println!("  · would look up {} packages", wanted.len() + strata.iter().map(|s| s.packages.len()).sum::<usize>());
        return Ok(());
    }
    if let Some(date) = &manifest.repos.snapshot {
        crate::snapshot::exists(date, &manifest.base)?;
    }
    let mut problems = Vec::new();
    let unknown = match manifest.base.distro {
        Base::Arch => in_arch(manifest, &wanted, &repos, ctx)?,
        _ => not_there(manifest, &wanted)?,
    };
    if !unknown.is_empty() {
        problems.push(match manifest.base.distro {
            Base::Arch => not_found(&unknown),
            base => format!("{} has no package called {}", base.name(), unknown.join(", ")),
        });
    } else {
        println!("  · all {} packages exist", wanted.len());
    }
    let answers: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = strata.iter().map(|s| scope.spawn(|| in_stratum(s))).collect();
        asked.into_iter().map(|a| a.join().expect("the lookup doesn't panic")).collect()
    });
    for (s, answer) in strata.iter().zip(answers) {
        match answer? {
            Some(unknown) if unknown.is_empty() => println!("  · {}: its packages exist too", s.name),
            Some(unknown) => problems.push(format!("{} has no package called {}", s.distro, unknown.join(", "))),
            None => println!("  · {}: its packages can't be looked up ahead of time", s.name),
        }
    }
    if !problems.is_empty() {
        bail!(problems.join("; "));
    }
    Ok(())
}

/// Every package `base` has, or had on the day `snapshot`, by the names it can be
/// asked for by. Not for Arch, whose names go to pacman.
pub fn list(base: &crate::base::Spec, snapshot: Option<&str>) -> Result<Arc<HashSet<String>>> {
    let day: serde_json::Map<_, _> = snapshot.map(|s| ("snapshot".to_string(), s.into())).into_iter().collect();
    let m = Manifest::from_str(&serde_json::json!({ "schema_version": "1.0.0", "base": base.value(), "repos": day }).to_string())?;
    names_of(&m)
}

fn names_of(m: &Manifest) -> Result<Arc<HashSet<String>>> {
    let commands = match m.base.distro {
        Base::Arch => bail!("pacman is asked about Arch's packages"),
        Base::Debian | Base::Ubuntu => crate::apt::list_commands(m),
        Base::Fedora => crate::dnf::list_commands(m),
        Base::OpenSuse => crate::zypp::list_commands(m),
    };
    names_from(&commands).with_context(|| format!("couldn't download {}'s package lists", m.base.distro.name()))
}

/// Those that aren't in the base's lists.
fn not_there(m: &Manifest, wanted: &[String]) -> Result<Vec<String>> {
    let list = names_of(m)?;
    Ok(wanted.iter().filter(|p| plain_name(p).is_some_and(|n| !list.contains(n))).cloned().collect())
}

/// Those neither Arch nor the AUR has.
fn in_arch(manifest: &Manifest, wanted: &[String], repos: &[&'static str], ctx: &Ctx) -> Result<Vec<String>> {
    let dir = std::env::temp_dir().join(format!("manifest-lookup-{}", std::process::id()));
    std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut found = look_up(wanted, repos, &manifest.repos, &dir.join("day"), ctx);
    if let (Ok(unknown), Some(_)) = (&found, &manifest.repos.snapshot) {
        // One that rolls can be newer than the day.
        let (rolling, rest): (Vec<_>, Vec<_>) = unknown.iter().cloned().partition(|n| manifest.repos.rolling.contains(n));
        if !rolling.is_empty() {
            let newest = Repos { snapshot: None, ..manifest.repos.clone() };
            found = look_up(&rolling, repos, &newest, &dir.join("newest"), ctx).map(|more| [rest, more].concat());
        }
    }
    // pacman's files in there are root's.
    let _ = ctx.output(true, "rm", &["-rf", "--", &dir.to_string_lossy()]);
    found
}

/// Those of a stratum's packages its distro doesn't have, or None if that can't
/// be found out from here. A list that can't be downloaded is an error where
/// the stratum would come from that very place: a mirror that's down or a
/// release that doesn't exist.
fn in_stratum(s: &Stratum) -> Result<Option<Vec<String>>> {
    let Some(list) = strata::package_list(s) else { return Ok(None) };
    let has = match names_from(&list.commands) {
        Ok(has) => has,
        Err(_) if !list.its_mirror => return Ok(None),
        Err(e) => bail!("stratum '{}': couldn't read {}'s package list: {e}", s.name, s.distro),
    };
    Ok(Some(s.packages.iter().filter(|p| plain_name(p).is_some_and(|n| !has.contains(n))).cloned().collect()))
}

/// The names in the package lists that `commands` print. An install asks for the same
/// list twice, to move the setup to its base and to look for what it lacks, so one
/// is kept for a while.
fn names_from(commands: &[String]) -> Result<Arc<HashSet<String>>> {
    type Kept = BTreeMap<Vec<String>, (Instant, Arc<HashSet<String>>)>;
    static KEPT: Mutex<Kept> = Mutex::new(BTreeMap::new());
    let kept = || KEPT.lock().expect("nothing panics with it");
    if let Some((_, names)) = kept().get(commands).filter(|(at, _)| at.elapsed() < Duration::from_secs(600)) {
        return Ok(names.clone());
    }
    let names = Arc::new(names_now(commands)?);
    kept().insert(commands.into(), (Instant::now(), names.clone()));
    Ok(names)
}

/// All of them at once, as each takes seconds to download and to read.
fn names_now(commands: &[String]) -> Result<HashSet<String>> {
    let lists: Vec<_> = std::thread::scope(|scope| {
        let asked: Vec<_> = commands.iter().map(|c| scope.spawn(|| names_in_one(c))).collect();
        asked.into_iter().map(|a| a.join().expect("the lookup doesn't panic")).collect()
    });
    let mut all = HashSet::new();
    for list in lists {
        all.extend(list?);
    }
    Ok(all)
}

fn names_in_one(command: &str) -> Result<HashSet<String>> {
    let out = Command::new("bash")
        .args(["-o", "pipefail", "-ec", command])
        .env("LC_ALL", "C") // far quicker for grep, and all names are ASCII
        .output()
        .context("running bash")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(names_provided(&String::from_utf8_lossy(&out.stdout)))
}

/// The package a request like `git=1:2.4`, `git/sid` or `git@edge` is for. None
/// for what isn't one name: a file, a group or a pattern.
fn plain_name(request: &str) -> Option<&str> {
    let name = request.split(['=', '/', '<', '>', '~', '@']).next().unwrap_or_default();
    let plain = !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || "._+-:".contains(c));
    plain.then(|| name.strip_suffix(":amd64").unwrap_or(name))
}

/// The names in a distro's package list: of packages, and of what they provide.
/// Reads Debian's `Packages`, Alpine's `APKINDEX` and Fedora's `primary.xml`,
/// the last already cut down to the elements that have names.
pub(crate) fn names_provided(list: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut add = |n: &str| {
        let n = n.trim().split([' ', '=', '<', '>', '~']).next().unwrap_or_default();
        out.insert(n.split(':').next().filter(|b| !b.is_empty()).unwrap_or(n).to_string());
    };
    for line in list.lines() {
        if let Some(n) = line.strip_prefix("Package: ").or(line.strip_prefix("P:")).or(line.strip_prefix("<name>")) {
            add(n);
        } else if let Some(n) = line.strip_prefix("<rpm:entry name=\"") {
            add(n.trim_end_matches('"'));
        } else if let Some(many) = line.strip_prefix("Provides: ") {
            many.split(',').for_each(&mut add);
        } else if let Some(many) = line.strip_prefix("p:") {
            many.split_whitespace().for_each(&mut add);
        }
    }
    out
}

fn look_up(wanted: &[String], extra: &[&str], repos: &Repos, dir: &std::path::Path, ctx: &Ctx) -> Result<Vec<String>> {
    let (conf, db) = (dir.join("pacman.conf"), dir.join("db"));
    let ours = std::fs::read_to_string("/etc/pacman.conf").context("reading /etc/pacman.conf")?;
    std::fs::create_dir(dir)?;
    let ours = crate::snapshot::conf_for(&with_repos(&ours, extra), repos.snapshot.as_deref(), dir)?;
    // What CachyOS has of that day has no list, but it's what it has now.
    let ours = with_repos(&ours, extra);
    std::fs::write(&conf, crate::repos::for_lookup(&ours, &repos.custom))?;
    std::fs::create_dir(&db)?;
    let place = ["--config".into(), conf.to_string_lossy().into_owned(), "--dbpath".into(), db.to_string_lossy().into_owned()];
    // pacman leaves a mirror that goes quiet for the next one, unless told not to.
    let mut sync = vec!["-Sy", "--logfile", "/dev/null"];
    sync.extend(place.iter().map(String::as_str));
    ctx.sudo("pacman", &sync).context("couldn't download the package lists")?;
    unknown(wanted, &place)
}

/// The names that neither pacman nor the AUR knows. `place` is extra arguments
/// for pacman: which configuration and databases to read. An error means the
/// question couldn't be answered, not that a package is missing.
pub fn unknown(names: &[String], place: &[String]) -> Result<Vec<String>> {
    let listed = Command::new("pacman").arg("-Slq").args(place).output().context("running pacman")?;
    if !listed.status.success() {
        bail!("couldn't read the package lists: {}", String::from_utf8_lossy(&listed.stderr).trim());
    }
    let listed = String::from_utf8_lossy(&listed.stdout);
    let listed: HashSet<&str> = listed.lines().map(str::trim).collect();
    // What isn't a package's name can be a group, something a package
    // provides, or `repo/name`: pacman resolves those one at a time.
    let rest: Vec<String> =
        names.iter().filter(|n| !listed.contains(n.as_str()) && !pacman_resolves(n, place)).cloned().collect();
    let mut unknown = Vec::new();
    for batch in rest.chunks(AUR_BATCH) {
        let mut args = vec!["-G".to_string(), format!("{AUR_RPC}/info")];
        args.extend(batch.iter().flat_map(|n| ["--data-urlencode".to_string(), format!("arg[]={n}")]));
        let known = ask_aur(&args)?;
        unknown.extend(batch.iter().filter(|n| !known.contains(*n)).cloned());
    }
    // paru also takes a name that an AUR package only provides.
    let mut missing = Vec::new();
    for name in unknown {
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || "@._+-".contains(c));
        if !plain || ask_aur(&[format!("{AUR_RPC}/search/{}?by=provides", name.replace('+', "%2B"))])?.is_empty() {
            missing.push(name);
        }
    }
    Ok(missing)
}

fn pacman_resolves(name: &str, place: &[String]) -> bool {
    Command::new("pacman")
        .args(["-Sddp", "--print-format", "%n"])
        .args(place)
        .args(["--", name])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// The names of the packages in the AUR's answer.
fn ask_aur(args: &[String]) -> Result<HashSet<String>> {
    let out = Command::new("curl")
        .args(["-fsS", "--retry", "4", "--retry-delay", "2", "--retry-connrefused", "--connect-timeout", "20", "--max-time", "60"])
        .args(args)
        .output()
        .context("running curl")?;
    if !out.status.success() {
        bail!("couldn't ask the AUR about packages: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    names_in(&out.stdout)
}

fn names_in(answer: &[u8]) -> Result<HashSet<String>> {
    let answer: serde_json::Value = serde_json::from_slice(answer).context("the AUR's answer isn't JSON")?;
    if let Some(error) = answer["error"].as_str() {
        bail!("the AUR answered: {error}");
    }
    let results = answer["results"].as_array().context("the AUR's answer has no results")?;
    Ok(results.iter().filter_map(|r| r["Name"].as_str()).map(String::from).collect())
}

/// What to tell someone whose manifest names packages that don't exist.
pub fn not_found(names: &[String]) -> String {
    match names {
        [one] => format!("there is no package called `{one}`, in the repositories or the AUR"),
        many => format!("these packages don't exist, in the repositories or the AUR: {}", many.join(", ")),
    }
}

/// `conf` with `repos` (see `pacman::extra_repos`) enabled, for reading package
/// lists only. CachyOS's isn't signature-checked here: its key arrives when the
/// repository is really added, and nothing is installed from this.
pub(crate) fn with_repos(conf: &str, repos: &[&str]) -> String {
    let mut out = conf.trim_end().to_string();
    out.push('\n');
    let has = |repo: &str| conf.lines().any(|l| l.trim() == format!("[{repo}]"));
    for repo in repos.iter().filter(|r| !has(r)) {
        out.push_str(&match *repo {
            "cachyos" => "\n[cachyos]\nSigLevel = Never\nServer = https://cdn77.cachyos.org/repo/$arch/$repo\n\
                          Server = https://mirror.cachyos.org/repo/$arch/$repo\n"
                .to_string(),
            arch => format!("\n[{arch}]\nInclude = /etc/pacman.d/mirrorlist\n"),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repositories_are_added_once() {
        let conf = "[options]\n#[multilib]\n#Include = /etc/pacman.d/mirrorlist\n[core]\nInclude = /etc/pacman.d/mirrorlist\n";
        let got = with_repos(conf, &["multilib", "cachyos"]);
        assert!(got.starts_with(conf));
        assert!(got.contains("\n[multilib]\nInclude = /etc/pacman.d/mirrorlist\n"));
        assert!(got.contains("\n[cachyos]\nSigLevel = Never\nServer = "));
        // a system that has them keeps its own
        assert_eq!(with_repos(&got, &["multilib", "cachyos"]), got);
        assert_eq!(with_repos(conf, &[]), conf);
    }

    #[test]
    fn the_aurs_answer_is_read_and_its_errors_are_not_an_empty_answer() {
        let got = names_in(br#"{"resultcount":1,"results":[{"Name":"paru","Version":"2"}],"type":"multiinfo"}"#).unwrap();
        assert_eq!(got, HashSet::from(["paru".to_string()]));
        assert!(names_in(br#"{"resultcount":0,"results":[],"type":"multiinfo"}"#).unwrap().is_empty());
        let limited = names_in(br#"{"error":"Rate limit reached","results":[],"type":"error"}"#).unwrap_err();
        assert!(limited.to_string().contains("Rate limit reached"));
        assert!(names_in(b"<html>").is_err());
    }

    #[test]
    fn each_distros_package_list_is_read() {
        let deb = names_provided("Package: htop\nVersion: 3\n\nPackage: exim4\nProvides: mail-transport-agent, x (= 1)\n");
        assert_eq!(deb, ["htop", "exim4", "mail-transport-agent", "x"].map(String::from).into());
        let apk = names_provided("C:Q1\nP:busybox\nV:1\np:/bin/sh cmd:sh=1 pkgconf\n");
        assert!(apk.contains("busybox") && apk.contains("pkgconf"));
        let rpm = names_provided("<name>git\n<rpm:entry name=\"perl(Git)\"\n<rpm:entry name=\"git-all\"\n");
        assert!(rpm.contains("git") && rpm.contains("git-all"));
    }

    #[test]
    fn only_a_package_name_can_be_missing() {
        assert_eq!(plain_name("git=1:2.4"), Some("git"));
        assert_eq!(plain_name("git/sid"), Some("git"));
        assert_eq!(plain_name("libc6:i386"), Some("libc6:i386"));
        assert_eq!(plain_name("libc6:amd64"), Some("libc6"));
        for not in ["@development-tools", "/usr/bin/x", "python3-*"] {
            assert_eq!(plain_name(not), None, "{not}");
        }
    }

    #[test]
    fn every_missing_package_is_named() {
        assert!(not_found(&["fierfox".into()]).contains("`fierfox`"));
        assert!(not_found(&["fierfox".into(), "gti".into()]).contains("fierfox, gti"));
    }
}
