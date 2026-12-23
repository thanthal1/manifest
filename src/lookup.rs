//! Look up every package a manifest asks for before anything is changed.
//!
//! A misspelled name otherwise shows up late: pacman refuses the whole list
//! after the system upgrade, or paru does after half an hour of building
//! itself, and for an installer both come after the disk was erased.

use crate::exec::Ctx;
use crate::{install, manifest::Manifest};
use anyhow::{bail, Context, Result};
use std::collections::HashSet;
use std::process::Command;

const AUR_RPC: &str = "https://aur.archlinux.org/rpc/v5";
/// How many names go into one question to the AUR, to keep its URL short.
const AUR_BATCH: usize = 50;

/// Check that every package `manifest` asks for exists, in the repositories an
/// install would enable or in the AUR. The package lists are downloaded to a
/// folder of their own, so nothing on this system changes; that also shows that
/// its mirrors work. An error names every package that can't be found.
pub fn check(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let (wanted, repos) = install::packages(manifest)?;
    if ctx.dry_run {
        println!("  · would look up {} packages", wanted.len());
        return Ok(());
    }
    let dir = std::env::temp_dir().join(format!("manifest-lookup-{}", std::process::id()));
    std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let found = look_up(&wanted, &repos, &dir, ctx);
    // pacman's files in there are root's.
    let _ = ctx.output(true, "rm", &["-rf", "--", &dir.to_string_lossy()]);
    let unknown = found?;
    if !unknown.is_empty() {
        bail!(not_found(&unknown));
    }
    println!("  · all {} packages exist", wanted.len());
    Ok(())
}

fn look_up(wanted: &[String], repos: &[&str], dir: &std::path::Path, ctx: &Ctx) -> Result<Vec<String>> {
    let (conf, db) = (dir.join("pacman.conf"), dir.join("db"));
    let ours = std::fs::read_to_string("/etc/pacman.conf").context("reading /etc/pacman.conf")?;
    std::fs::write(&conf, with_repos(&ours, repos))?;
    std::fs::create_dir(&db)?;
    let place = ["--config".into(), conf.to_string_lossy().into_owned(), "--dbpath".into(), db.to_string_lossy().into_owned()];
    let mut sync = vec!["-Sy", "--disable-download-timeout", "--logfile", "/dev/null"];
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
fn with_repos(conf: &str, repos: &[&str]) -> String {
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
    fn every_missing_package_is_named() {
        assert!(not_found(&["fierfox".into()]).contains("`fierfox`"));
        assert!(not_found(&["fierfox".into(), "gti".into()]).contains("fierfox, gti"));
    }
}
