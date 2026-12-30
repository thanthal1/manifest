//! Strata on Bedrock Linux: ones Bedrock itself runs, not chroots of ours.
//!
//! Every distribution on Bedrock is a peer, the one the engine runs in
//! included, so a declared stratum joins them. Bedrock then does what
//! [`crate::strata`]'s shims and enter helpers do elsewhere: programs, menu
//! entries, users and `/home` are shared among all of them.
//!
//! The root filesystem is still built by the distribution's own tool with its
//! signatures checked, off to the side in [`STAGE`], and `brl import` takes it
//! in when it's complete. So a build that fails never becomes a half stratum.
//! `brl fetch` could build it too, but believes whatever the mirror sends: it's
//! used, with a warning, for distributions there's no checked way to build.
//!
//! An installer applies a manifest before it converts the system. The strata
//! are built then, while there's a network and someone watching, and a service
//! has them join on the first boot ([`finish`]).

use crate::exec::{as_root, itself, Ctx};
use crate::manifest::{BedrockSettings, Stratum};
use crate::strata::{self, shell_quote};
use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const STAGE: &str = "/var/lib/manifest-os/strata";
const STRATA: &str = "/bedrock/strata";
pub const BRL: &str = "/bedrock/bin/brl";
const STRAT: &str = "/bedrock/bin/strat";
const UNIT: &str = "manifest-strata.service";

/// What `brl fetch` supports on a PC, and isn't experimental in it.
const FETCHABLE: &[&str] = &[
    "alpine", "arch", "centos", "debian", "devuan", "fedora", "gentoo", "opensuse", "ubuntu", "void", "void-musl",
];
/// Bedrock's own names in /bedrock/strata.
const RESERVED: &[&str] = &["bedrock", "init", "local", "hijacked"];

/// Whether Bedrock runs this system, not just waits for its first boot.
pub fn running() -> bool {
    Path::new("/bedrock/run/enabled_strata").is_dir()
}

/// Whether strata here are Bedrock's: it runs already, or is about to.
pub fn here(ctx: &Ctx) -> bool {
    ctx.before_bedrock || running()
}

pub fn can_fetch(distro: &str) -> bool {
    FETCHABLE.contains(&distro)
}

/// The stratum the engine runs in: the "host", as far as packages go.
fn own() -> String {
    // Where `brl which` finds it too, with four programs.
    #[cfg(target_os = "linux")]
    {
        let mut name = [0u8; 256];
        // SAFETY: the names are C strings, and it's told how much fits.
        let length = unsafe {
            libc::getxattr(c"/".as_ptr(), c"user.bedrock.stratum".as_ptr(), name.as_mut_ptr().cast(), name.len())
        };
        if let Some(name) = usize::try_from(length).ok().and_then(|n| name.get(..n)).filter(|n| !n.is_empty()) {
            return String::from_utf8_lossy(name).trim_matches(['\0', '\n', ' ']).to_string();
        }
    }
    let out = Command::new(BRL).arg("which").output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default()
}

fn exists(name: &str) -> bool {
    Path::new(STRATA).join(name).is_dir() && !half_made(name)
}

/// Left by a `brl fetch` or `brl import` that was cut off, by a power cut say.
/// Bedrock doesn't use it, and refuses to make another in its place.
fn half_made(name: &str) -> bool {
    ["brl-bootstrap", "brl-import"].iter().any(|d| Path::new(STRATA).join(name).join(d).is_dir())
}

/// Every other distribution on this system, with its root filesystem.
pub fn others() -> Vec<(String, std::path::PathBuf)> {
    let own = own();
    let mut out: Vec<_> = std::fs::read_dir(STRATA)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir())) // aliases are links
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
        .filter(|(name, _)| *name != own && !RESERVED.contains(&name.as_str()))
        .collect();
    out.sort();
    out
}

pub fn apply(strata: &[Stratum], locale: Option<&str>, ctx: &Ctx) -> Result<()> {
    let own = if running() { own() } else { String::new() };
    for s in strata.iter().filter(|s| !s.is_empty()) {
        if RESERVED.contains(&s.name.as_str()) || s.name == own {
            bail!("stratum '{}': Bedrock Linux has one by that name already; pick another", s.name);
        }
    }
    let staged: Vec<Stratum> =
        strata.iter().filter(|s| !s.is_empty() && !exists(&s.name) && strata::can_build(s)).cloned().collect();
    if !staged.is_empty() {
        strata::ensure_host_tools(&staged, ctx)?;
        for s in &staged {
            stage(s, locale, ctx)?;
        }
    }
    if running() {
        for s in strata.iter().filter(|s| exists(&s.name) && !s.packages.is_empty()) {
            install_packages(s, ctx)?;
        }
        return finish(strata, ctx);
    }
    for s in strata.iter().filter(|s| !s.is_empty()) {
        let how = if strata::can_build(s) { "joins" } else { "is fetched by Bedrock Linux, given a network," };
        println!("  · stratum '{}' {how} on the first boot", s.name);
    }
    ctx.write_root(&format!("/etc/systemd/system/{UNIT}"), &unit(strata))?;
    ctx.sudo("systemctl", &["enable", UNIT])
}

/// Strata that are being built while something else goes on. They take the time that
/// one processor needs, and so do a system's packages.
pub struct Early {
    child: Child,
    log: std::path::PathBuf,
}

/// Start on those of `strata` that need nothing of this system but the tools it has
/// by then. Only on one that isn't finished: elsewhere someone looks on, and asks for
/// one thing at a time. `None` if there's nothing to start on.
pub fn begin(strata: &[Stratum], locale: Option<&str>, ctx: &Ctx) -> Result<Option<Early>> {
    let Some(exe) = itself().filter(|_| ctx.before_bedrock && !ctx.dry_run) else { return Ok(None) };
    let ready: Vec<&Stratum> = strata.iter().filter(|s| !s.is_empty() && strata::builds_alone(s)).collect();
    if ready.is_empty() {
        return Ok(None);
    }
    strata::ensure_host_tools(&ready.iter().map(|s| (*s).clone()).collect::<Vec<_>>(), ctx)?;
    let names = ready.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ");
    println!("  · building meanwhile: {names}");
    let log = std::env::temp_dir().join(format!("manifest-strata-{}.log", std::process::id()));
    let out = std::fs::File::create(&log).with_context(|| format!("creating {}", log.display()))?;
    let mut builder = Command::new(exe);
    builder.arg("__strata").stdin(Stdio::piped()).stdout(out.try_clone()?).stderr(out);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut builder, 0);
    let mut child = builder
        .spawn()
        .context("starting on the strata")?;
    let what = serde_json::to_vec(&(ready, locale))?;
    let told = child.stdin.take().expect("piped stdin").write_all(&what);
    let early = Early { child, log };
    told.context("starting on the strata")?;
    Ok(Some(early))
}

impl Early {
    /// Wait for them, and show what was done. What didn't work out is left for
    /// [`apply`], which builds whatever isn't there and says what's wrong with it.
    pub fn finish(mut self) {
        let done = self.child.wait().is_ok_and(|s| s.success());
        print!("{}", std::fs::read_to_string(&self.log).unwrap_or_default());
        if !done {
            println!("  · that didn't work out: once more, now that nothing else goes on");
        }
    }
}

/// Whatever ends this ends them.
impl Drop for Early {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = as_root("kill").args(["--", &format!("-{}", self.child.id())]).status();
            let _ = self.child.wait();
        }
        let _ = std::fs::remove_file(&self.log);
    }
}

/// What [`begin`] starts.
pub fn build_early() -> Result<()> {
    let (strata, locale): (Vec<Stratum>, Option<String>) = serde_json::from_reader(std::io::stdin())?;
    let mut ctx = Ctx::new(false);
    ctx.before_bedrock = true;
    strata.iter().try_for_each(|s| stage(s, locale.as_deref(), &ctx))
}

/// Build a stratum beside the others, not yet one of them.
fn stage(s: &Stratum, locale: Option<&str>, ctx: &Ctx) -> Result<()> {
    let done = format!("{STAGE}/{}", s.name);
    if ctx.check("test", &["-d", &done]) {
        return Ok(());
    }
    let part = format!("{done}.part");
    println!("  · stratum '{}' ({})", s.name, s.distro);
    ctx.sudo("rm", &["-rf", "--one-file-system", "--", &part])?;
    ctx.sudo("mkdir", &["-p", STAGE])?;
    strata::build(s, &part, locale, ctx)?;
    ctx.sudo("mv", &["-T", &part, &done])
}

/// Have Bedrock take in every declared stratum it doesn't have yet. One that
/// fails doesn't keep the others out, and is tried again on the next boot if
/// this is the first.
pub fn finish(strata: &[Stratum], ctx: &Ctx) -> Result<()> {
    let mut failed = Vec::new();
    for s in strata.iter().filter(|s| !s.is_empty() && !exists(&s.name)) {
        if let Err(e) = join(s, ctx) {
            failed.push(format!("stratum '{}': {e:#}", s.name));
        }
    }
    if !failed.is_empty() {
        bail!("{}", failed.join("\n"));
    }
    let unit = format!("/etc/systemd/system/{UNIT}");
    if Path::new(&unit).exists() {
        ctx.sudo("systemctl", &["disable", UNIT])?;
        ctx.sudo("rm", &["-f", &unit])?;
    }
    Ok(())
}

fn join(s: &Stratum, ctx: &Ctx) -> Result<()> {
    if half_made(&s.name) {
        println!("  · stratum '{}' was cut off while it was made: starting it again", s.name);
        ctx.sudo(BRL, &["remove", "-d", &s.name])?;
    }
    let staged = format!("{STAGE}/{}", s.name);
    if strata::can_build(s) {
        if !ctx.dry_run && !Path::new(&staged).is_dir() {
            bail!("it was never built: `manifest sync` builds it");
        }
        println!("  · stratum '{}' joins Bedrock Linux", s.name);
        ctx.sudo(BRL, &["import", &s.name, &staged])?;
        return ctx.sudo("rm", &["-rf", "--one-file-system", "--", &staged]);
    }
    println!("  · warning: Bedrock downloads {} without checking its signatures", s.distro);
    ctx.shell(&fetch_cmd(s), true).with_context(|| format!("Bedrock couldn't fetch {}", s.distro))?;
    if !s.packages.is_empty() {
        install_packages(s, ctx)?;
    }
    Ok(())
}

fn fetch_cmd(s: &Stratum) -> String {
    let mut cmd = format!("{BRL} fetch --name {}", shell_quote(&s.name));
    for (flag, value) in [("--release", &s.suite), ("--mirror", &s.mirror)] {
        if let Some(v) = value {
            cmd.push_str(&format!(" {flag} {}", shell_quote(v)));
        }
    }
    format!("{cmd} {}", shell_quote(&s.distro))
}

fn install_packages(s: &Stratum, ctx: &Ctx) -> Result<()> {
    let cmd = strata::install_cmd(&s.distro, &s.packages)
        .with_context(|| format!("stratum '{}': don't know how to install packages on {}", s.name, s.distro))?;
    println!("  · {} package(s) in stratum '{}'", s.packages.len(), s.name);
    ctx.shell(&inside(&s.name, &cmd), true)
}

/// A command line running `cmd` in a stratum, blind to the other ones.
pub fn inside(name: &str, cmd: &str) -> String {
    format!("{STRAT} -r {} /bin/sh -c {}", shell_quote(name), shell_quote(&format!("PATH={}; {cmd}", strata::PATH)))
}

pub fn remove(name: &str, ctx: &Ctx) -> Result<()> {
    if RESERVED.contains(&name) || name == own() {
        bail!("'{name}' is the system itself, not a stratum added to it");
    }
    let staged = format!("{STAGE}/{name}");
    let made = Path::new(STRATA).join(name).is_dir();
    if !made && !Path::new(&staged).is_dir() {
        bail!("no stratum named '{name}' on this system (`brl list` shows them)");
    }
    if made {
        // Not `--disable`: 0.7.31 documents it but doesn't know it.
        ctx.sudo(BRL, &["remove", "-d", name])?;
    }
    ctx.sudo("rm", &["-rf", "--one-file-system", "--", &staged])?;
    crate::bedrock::unpin(name, ctx)
}

/// `settings` with each exposed program pinned to its stratum, which puts it
/// ahead of the host's program of that name. The first stratum to expose a name
/// gets it, and what the manifest pins itself stays.
pub fn with_pins(settings: &BedrockSettings, strata: &[Stratum]) -> BedrockSettings {
    let mut out = settings.clone();
    for s in strata.iter().filter(|s| !s.is_empty()) {
        for bin in &s.expose {
            out.entry("cross-bin".into())
                .or_default()
                .entry(format!("{PIN}{bin}"))
                .or_insert_with(|| Value::String(format!("{}:$PATH/{bin}", s.name)));
        }
    }
    out
}

pub const PIN: &str = "pin/bin/";

/// For the first boot. The network only matters to a stratum that's fetched.
fn unit(strata: &[Stratum]) -> String {
    let fetches = strata.iter().any(|s| !s.is_empty() && !strata::can_build(s));
    let after = if fetches { "network-online.target\nWants=network-online.target" } else { "local-fs.target" };
    format!(
        "# Written by manifest; gone once it has worked.\n\
         [Unit]\n\
         Description=Add the other distributions to Bedrock Linux\n\
         After={after}\n\
         ConditionPathExists=/bedrock/run/enabled_strata\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=manifest bedrock\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strata(v: Value) -> Vec<Stratum> {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn exposed_programs_are_pinned_once_and_the_manifests_own_pins_stay() {
        let s = strata(json!([
            {"name": "deb", "distro": "debian", "expose": ["apt", "git"]},
            {"name": "sid", "distro": "debian", "expose": ["apt", "gcc"]},
        ]));
        let settings = serde_json::from_value(json!({"cross-bin": {"pin/bin/git": "arch:$PATH/git"}})).unwrap();
        assert_eq!(
            serde_json::to_value(with_pins(&settings, &s)).unwrap(),
            json!({"cross-bin": {
                "pin/bin/apt": "deb:$PATH/apt",
                "pin/bin/gcc": "sid:$PATH/gcc",
                "pin/bin/git": "arch:$PATH/git",
            }})
        );
        assert!(with_pins(&BedrockSettings::default(), &[]).is_empty());
    }

    #[test]
    fn only_a_fetched_stratum_waits_for_the_network() {
        assert!(!unit(&strata(json!([{"name": "d", "distro": "debian"}]))).contains("network"));
        assert!(unit(&strata(json!([{"name": "v", "distro": "void"}]))).contains("Wants=network-online.target\n"));
    }

    #[test]
    fn fetching_passes_on_the_release_and_mirror() {
        let s = strata(json!([{"name": "v", "distro": "void", "mirror": "https://x/y"}]));
        assert_eq!(fetch_cmd(&s[0]), "/bedrock/bin/brl fetch --name 'v' --mirror 'https://x/y' 'void'");
    }
}
