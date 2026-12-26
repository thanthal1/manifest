//! `repos.custom`: package repositories besides Arch's, each with the key its
//! packages are signed with.
//!
//! They're all in one file, [`FILE`], which pacman.conf includes last: Arch's
//! repositories go first, so one of these can add packages but not replace
//! Arch's. The file is the engine's and is written whole, so a repository
//! that's gone from the manifest is gone from the system, and so is the trust
//! in its key.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::CustomRepo;
use anyhow::{bail, Context, Result};
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::process::{Command, Stdio};

const FILE: &str = "/etc/pacman.d/manifest-repos.conf";
const PACMAN_CONF: &str = "/etc/pacman.conf";
const INCLUDE: &str = "Include = /etc/pacman.d/manifest-repos.conf";
const NOTE: &str = "# The manifest's own repositories (repos.custom)";

/// Names pacman.conf already gives a meaning, or another field sets up.
const TAKEN: &[&str] = &["options", "core", "extra", "multilib", "cachyos", "core-testing", "extra-testing", "multilib-testing"];

/// What can be said about them without touching anything.
pub fn check(repos: &[CustomRepo]) -> Result<()> {
    for (i, r) in repos.iter().enumerate() {
        let name = &r.name;
        let plain = name.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !plain || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) {
            bail!("`{name}` can't be the name of a repository: use letters, digits, `.`, `_` and `-`");
        }
        if TAKEN.contains(&name.as_str()) {
            bail!("repos.custom can't be called `{name}`: that name is taken");
        }
        if repos[..i].iter().any(|other| other.name == *name && other.base == r.base) {
            bail!("repos.custom has `{name}` twice");
        }
        let address = ["https://", "http://", "file:///"].iter().any(|s| r.server.starts_with(s));
        if !address || r.server.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("repository `{name}`: `{}` isn't the address of a server", r.server);
        }
        if !r.base.apt() && (r.suite.is_some() || !r.components.is_empty()) {
            bail!("repository `{name}`: `suite` and `components` are for Debian. Add `\"base\": \"debian\"` if it's one of those");
        }
        let words = r.suite.iter().chain(&r.components);
        if words.into_iter().any(|w| w.is_empty() || w.chars().any(|c| c.is_whitespace() || c.is_control())) {
            bail!("repository `{name}`: its `suite` and `components` are one word each");
        }
        if r.key.contains("PRIVATE KEY") {
            bail!("repository `{name}`: that's its private key. Take it out, and give the public one.");
        }
        if !r.key.trim_start().starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----") {
            bail!(
                "repository `{name}` needs the `key` its packages are signed with: the public key's text, \
                 from `-----BEGIN PGP PUBLIC KEY BLOCK-----` on"
            );
        }
    }
    Ok(())
}

/// Make the system's repositories those of these that are for pacman, and trust
/// their keys. [`crate::apt`] does apt's.
pub fn apply(repos: &[CustomRepo], ctx: &Ctx) -> Result<()> {
    let repos: Vec<&CustomRepo> = repos.iter().filter(|r| r.base == Base::Arch).collect();
    let before = std::fs::read_to_string(FILE).unwrap_or_default();
    if repos.is_empty() && before.is_empty() {
        return Ok(());
    }
    let conf = std::fs::read_to_string(PACMAN_CONF).with_context(|| format!("reading {PACMAN_CONF}"))?;
    let mut ours = Vec::new();
    for r in &repos {
        if conf.lines().any(|l| l.trim() == format!("[{}]", r.name)) {
            println!("  · {PACMAN_CONF} already has a [{}] of its own: leaving that one", r.name);
            continue;
        }
        println!("  · repository {}: {}", r.name, r.server);
        let keys = fingerprints(&r.key).with_context(|| format!("repository `{}`", r.name))?;
        ours.push((*r, keys));
    }
    let after = file(&ours);
    let (old, new) = (keys_in(&before), keys_in(&after));

    // The keys before the file that needs them, so a failure in between never
    // leaves pacman with a repository it can't check.
    for (r, keys) in &ours {
        trust(&r.key, keys, ctx)?;
    }
    if ours.is_empty() {
        ctx.write_root(PACMAN_CONF, &without_include(&conf))?;
        ctx.sudo("rm", &["-f", FILE])?;
    } else {
        ctx.write_root(FILE, &after)?;
        if !conf.lines().any(|l| l.trim() == INCLUDE) {
            ctx.write_root(PACMAN_CONF, &format!("{}\n\n{NOTE}\n{INCLUDE}\n", conf.trim_end()))?;
        }
    }
    for gone in old.iter().filter(|k| !new.contains(k)) {
        println!("  · no longer trusting the key {gone}");
        ctx.sudo("pacman-key", &["--delete", gone])?;
    }
    Ok(())
}

fn trust(key: &str, fingerprints: &[String], ctx: &Ctx) -> Result<()> {
    let sign: String = fingerprints.iter().map(|f| format!(" && pacman-key --lsign-key {f}")).collect();
    let script = format!(
        "f=$(mktemp) && trap 'rm -f \"$f\"' EXIT && printf '%s\\n' '{}' > \"$f\" && pacman-key --add \"$f\"{sign}",
        key.trim().replace('\'', "'\\''")
    );
    ctx.shell(&script, true).context("pacman doesn't accept its key")
}

/// The fingerprints of the public keys in `key`, as gpg reads them.
fn fingerprints(key: &str) -> Result<Vec<String>> {
    // A home of its own: gpg wants one even to read, and someone who never used
    // gpg has none.
    let home = std::env::temp_dir().join(format!("manifest-gpg-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&home).with_context(|| format!("creating {}", home.display()))?;
    let found = fingerprints_in(key, &home);
    let _ = std::fs::remove_dir_all(&home);
    found
}

fn fingerprints_in(key: &str, home: &Path) -> Result<Vec<String>> {
    let mut gpg = Command::new("gpg")
        .arg("--homedir")
        .arg(home)
        .args(["--batch", "--no-options", "--with-colons", "--show-keys"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running gpg")?;
    gpg.stdin.take().context("gpg has no input")?.write_all(key.as_bytes())?;
    let out = gpg.wait_with_output()?;
    let found = primary_keys(&String::from_utf8_lossy(&out.stdout));
    if !out.status.success() || found.is_empty() {
        bail!("its key isn't one gpg can read: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(found)
}

/// Each primary key's fingerprint: the `fpr` line that follows a `pub` one.
fn primary_keys(colons: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut after_pub = false;
    for line in colons.lines() {
        let mut fields = line.split(':');
        match fields.next() {
            Some("pub") => after_pub = true,
            Some("fpr") if after_pub => {
                out.extend(fields.nth(8).filter(|f| !f.is_empty()).map(String::from));
                after_pub = false;
            }
            _ => {}
        }
    }
    out
}

fn file(repos: &[(&CustomRepo, Vec<String>)]) -> String {
    let mut out = String::from("# Written by manifest (repos.custom). Changes here are lost: edit the manifest.\n");
    for (r, keys) in repos {
        out.push_str(&section(r, sig_level(&r.server)));
        for k in keys {
            out.push_str(&format!("# key {k}\n"));
        }
    }
    out
}

/// Packages always have to be signed. The list of them is checked too if it's
/// signed, but not on a GitHub release: that caches the list and its signature
/// apart, so just after an upload they don't belong together, and pacman then
/// refuses to install anything at all.
fn sig_level(server: &str) -> &'static str {
    if server.starts_with("https://github.com/") && server.contains("/releases/download/") {
        "Required DatabaseNever"
    } else {
        "Required DatabaseOptional"
    }
}

fn section(r: &CustomRepo, sig_level: &str) -> String {
    format!("\n[{}]\nSigLevel = {sig_level}\nServer = {}\n", r.name, r.server)
}

fn keys_in(file: &str) -> Vec<String> {
    file.lines().filter_map(|l| l.strip_prefix("# key ")).map(String::from).collect()
}

fn without_include(conf: &str) -> String {
    let kept: Vec<&str> = conf.lines().filter(|l| ![INCLUDE, NOTE].contains(&l.trim())).collect();
    kept.join("\n").trim_end().to_string() + "\n"
}

/// `conf` with exactly these repositories, for reading package lists only:
/// nothing is installed from it, so it doesn't need their keys yet.
pub fn for_lookup(conf: &str, repos: &[CustomRepo]) -> String {
    let mut out = without_include(conf);
    for r in repos.iter().filter(|r| r.base == Base::Arch && !conf.lines().any(|l| l.trim() == format!("[{}]", r.name))) {
        out.push_str(&section(r, "Never"));
    }
    out
}

/// The repositories this system has from a manifest, for `manifest export`.
pub fn capture() -> Vec<CustomRepo> {
    match Base::here() {
        Base::Arch => {}
        Base::Debian | Base::Ubuntu => return crate::apt::custom(),
        Base::Fedora => return crate::dnf::custom(),
        Base::OpenSuse => return crate::zypp::custom(),
    }
    std::fs::read_to_string(FILE).map(|f| read(&f, export_key)).unwrap_or_default()
}

fn export_key(fingerprint: &str) -> Option<String> {
    let out = Command::new("gpg")
        .args(["--batch", "--no-options", "--homedir", "/etc/pacman.d/gnupg", "--no-permission-warning", "--armor", "--export", fingerprint])
        .output()
        .ok()?;
    let key = String::from_utf8(out.stdout).ok()?;
    (!key.is_empty()).then_some(key)
}

fn pacmans(name: &str, server: &str, key: &str) -> CustomRepo {
    CustomRepo { base: Base::Arch, name: name.into(), server: server.into(), key: key.into(), suite: None, components: Vec::new() }
}

fn read(file: &str, key: impl Fn(&str) -> Option<String>) -> Vec<CustomRepo> {
    let mut out: Vec<CustomRepo> = Vec::new();
    for line in file.lines() {
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push(pacmans(name, "", ""));
        } else if let Some(r) = out.last_mut() {
            if let Some(server) = line.strip_prefix("Server = ") {
                r.server = server.into();
            } else if let Some(fpr) = line.strip_prefix("# key ") {
                r.key.push_str(&key(fpr).unwrap_or_default());
            }
        }
    }
    // One without its key wouldn't be accepted back.
    out.retain(|r| !r.key.is_empty() && !r.server.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "-----BEGIN PGP PUBLIC KEY BLOCK-----\n\nabc\n-----END PGP PUBLIC KEY BLOCK-----\n";

    fn repo(name: &str, server: &str, key: &str) -> CustomRepo {
        pacmans(name, server, key)
    }

    #[test]
    fn a_github_releases_list_isnt_checked_but_its_packages_are() {
        let level = |server: &str| file(&[(&repo("mine", server, KEY), vec![])]);
        assert!(level("https://github.com/me/mine/releases/download/repo").contains("\nSigLevel = Required DatabaseNever\n"));
        for other in ["https://example.org/releases/download/x", "https://github.com.example.org/a/releases/download/x", "https://me.github.io/repo"] {
            assert!(level(other).contains("\nSigLevel = Required DatabaseOptional\n"), "{other}");
        }
    }

    #[test]
    fn a_repository_needs_a_plain_name_an_address_and_a_public_key() {
        let ok = repo("mine", "https://example.org/$arch", KEY);
        assert!(check(std::slice::from_ref(&ok)).is_ok());
        for (bad, why) in [
            (repo("a]\n[b", "https://x", KEY), "name"),
            (repo("extra", "https://x", KEY), "taken"),
            (repo("m", "https://x\nSigLevel = Never", KEY), "address"),
            (repo("m", "ftp://x", KEY), "address"),
            (repo("m", "https://x", ""), "needs the `key`"),
            (repo("m", "https://x", "-----BEGIN PGP PRIVATE KEY BLOCK-----"), "private key"),
        ] {
            let e = check(&[bad]).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
        assert!(check(&[ok.clone(), ok]).unwrap_err().to_string().contains("twice"));
    }

    #[test]
    fn the_file_is_read_back_as_it_was_written() {
        let r = repo("mine", "https://example.org/x", KEY);
        let text = file(&[(&r, vec!["ABCD".into()])]);
        assert!(text.contains("\n[mine]\nSigLevel = Required DatabaseOptional\nServer = https://example.org/x\n"), "{text}");
        assert_eq!(keys_in(&text), ["ABCD"]);
        assert_eq!(read(&text, |f| (f == "ABCD").then(|| KEY.into())), [r]);
        assert!(read(&text, |_| None).is_empty());
    }

    #[test]
    fn taking_the_include_out_leaves_the_rest() {
        let conf = "[options]\n\n[core]\nInclude = /etc/pacman.d/mirrorlist\n";
        let with = format!("{}\n\n{NOTE}\n{INCLUDE}\n", conf.trim_end());
        assert_eq!(without_include(&with), conf);
        let look = for_lookup(&with, &[repo("mine", "https://x", KEY)]);
        assert_eq!(look, format!("{conf}\n[mine]\nSigLevel = Never\nServer = https://x\n"));
        assert_eq!(for_lookup(&look, &[repo("mine", "https://y", KEY)]), look);
    }

    #[test]
    fn only_primary_keys_are_named() {
        let colons = "pub:-:255:22:A:1:::-:::scSC::::::23::0:\nfpr:::::::::AAAA:\nuid:-::::1::B::x::::::::::0:\nsub:-:255:18:C:1::::::e::::::23:\nfpr:::::::::BBBB:\n";
        assert_eq!(primary_keys(colons), ["AAAA"]);
    }
}
