//! Manifests kept on GitHub, or in any git repository: reading one from there,
//! and following it, so that a change made there comes to this system.
//!
//! `follow` in a system's manifest says where from and what to do about news. It
//! only ever counts in this system's own: one that's read from a repository can't
//! say that computers should take orders from it. Whoever can change the
//! repository can change every computer that installs its changes by itself.
//!
//! A new version isn't applied as it is, since this system's manifest has more in
//! it. What changed there since the version seen last is ([`crate::merge`]). So
//! that version is kept ([`State`]), and following starts with what's there then.
//! It also means that something taken back here (`manifest rollback`) stays so.
//!
//! systemd looks for news ([`set_up`]). Nobody's there to ask then, so what can't
//! be done without someone is left for them, and they're told.

use crate::exec::{self, Ctx};
use crate::manifest::Manifest;
use crate::{answers, diff, history, install, load, merge, packages, survey, update, users};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Where a manifest is kept, and what to do when it changes there.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Follow {
    /// The repository: `https://github.com/you/setup`, or whatever `git clone`
    /// takes. A link to the file on GitHub does as well.
    pub source: String,
    /// The repository's own default if it's left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Which file in it, `manifest.json` if it's left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub updates: Updates,
    #[serde(default)]
    pub every: Every,
}

/// What to do about news.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Updates {
    /// Apply it, with nobody there.
    Auto,
    /// Say that there is some. `manifest pull` applies it.
    #[default]
    Ask,
    /// Don't look: only `manifest pull` does.
    Off,
}

/// How often to look for news.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Every {
    #[default]
    Hour,
    Day,
    Week,
}

/// What this system knows of the repository, beside the history, which only root
/// can read.
const STATE: &str = "/var/lib/manifest-os/history/followed.json";
const SERVICE: &str = "/etc/systemd/system/manifest-follow.service";
const TIMER: &str = "/etc/systemd/system/manifest-follow.timer";
const TIMER_UNIT: &str = "manifest-follow.timer";
const DEFAULT_PATH: &str = "manifest.json";
/// Nothing anyone wrote is this big.
const LARGEST: usize = 8 << 20;

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
struct State {
    /// Which file this is about: [`Place::name`].
    place: String,
    /// The commit seen last, and the manifest in it.
    commit: String,
    text: String,
    /// A newer one that couldn't be applied. As long as it's halfway there, what
    /// comes next is compared with this one: what it brought isn't this system's own.
    #[serde(default)]
    tried: Option<String>,
    /// A newer one that isn't on this system.
    #[serde(default)]
    waiting: Option<Waiting>,
}

/// News that's there, but not applied.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
pub struct Waiting {
    commit: String,
    /// What it would change, for a person.
    pub changes: Vec<String>,
    /// Why it wasn't applied, if it was to be.
    pub problem: Option<String>,
}

// ---------------------------------------------------------------------------
// where it is
// ---------------------------------------------------------------------------

/// A file in a git repository.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Place {
    repo: String,
    branch: Option<String>,
    path: String,
}

impl Follow {
    /// Follow what someone called `address`: a repository, or a file on GitHub.
    pub fn at(address: &str, updates: Updates) -> Result<Follow> {
        let place = Place::of(address)
            .with_context(|| format!("`{address}` isn't a repository. It looks like https://github.com/you/setup"))?;
        let path = Some(place.path).filter(|p| p != DEFAULT_PATH);
        let follow = Follow { source: place.repo, branch: place.branch, path, updates, every: Every::default() };
        check(Some(&follow))?;
        Ok(follow)
    }

    fn place(&self) -> Result<Place> {
        let mut place = Place::of(&self.source)
            .with_context(|| format!("`follow.source` is `{}`, which isn't a repository", self.source))?;
        if self.branch.is_some() {
            place.branch.clone_from(&self.branch);
        }
        if let Some(path) = &self.path {
            place.path = path.trim_start_matches('/').to_string();
        }
        Ok(place)
    }
}

impl Place {
    /// What `address` names, if it's in a repository.
    fn of(address: &str) -> Option<Place> {
        let (address, branch) = match address.trim().rsplit_once('#') {
            Some((a, b)) if !b.is_empty() => (a, Some(b.to_string())),
            _ => (address.trim(), None),
        };
        let bare = address.strip_prefix("https://").unwrap_or(address);
        let bare = bare.strip_prefix("www.").unwrap_or(bare);
        let raw = bare.strip_prefix("raw.githubusercontent.com/");
        let on_github = raw.or_else(|| bare.strip_prefix("github.com/")).or_else(|| address.strip_prefix("github:"));
        let Some(rest) = on_github else {
            let git = address.starts_with("https://") && address.trim_end_matches('/').ends_with(".git");
            let git = git || ["git@", "ssh://", "file://"].iter().any(|p| address.starts_with(p));
            return git.then(|| Place { repo: address.into(), branch, path: DEFAULT_PATH.into() });
        };
        let rest = rest.split('?').next().unwrap_or_default();
        let mut parts = rest.split('/').filter(|p| !p.is_empty());
        let (owner, repo) = (parts.next()?, parts.next()?);
        let mut parts: Vec<&str> = parts.collect();
        let mut named = None;
        if raw.is_some() || ["blob", "tree", "raw", "edit"].contains(parts.first().unwrap_or(&"")) {
            if raw.is_none() {
                parts.remove(0);
            }
            if parts.starts_with(&["refs", "heads"]) {
                parts.drain(..2);
            }
            named = (!parts.is_empty()).then(|| parts.remove(0).to_string());
        }
        let mut path = parts.join("/");
        if path.is_empty() {
            path = DEFAULT_PATH.into();
        } else if !path.ends_with(".json") {
            path = format!("{path}/{DEFAULT_PATH}");
        }
        let repo = format!("https://github.com/{owner}/{}", repo.strip_suffix(".git").unwrap_or(repo));
        Some(Place { repo, branch: branch.or(named), path })
    }

    fn name(&self) -> String {
        format!("{}#{}:{}", self.repo, self.branch.as_deref().unwrap_or_default(), self.path)
    }

    /// As a person knows it.
    fn shown(&self) -> String {
        let repo = self.repo.strip_prefix("https://").unwrap_or(&self.repo);
        let branch = self.branch.as_ref().map(|b| format!(", branch {b}")).unwrap_or_default();
        if self.path == DEFAULT_PATH { format!("{repo}{branch}") } else { format!("{} in {repo}{branch}", self.path) }
    }

    fn check(&self) -> Result<()> {
        let Place { repo, branch, path } = self;
        let host = repo.split_once("://").map_or("", |(_, rest)| rest.split('/').next().unwrap_or_default());
        if repo.starts_with("https://") && host.contains('@') {
            bail!("`follow.source` has a name or password in it. The manifest isn't the place for one: use an SSH address with a key instead");
        }
        let odd = |s: &str| s.is_empty() || s.starts_with('-') || s.chars().any(|c| c.is_control() || c.is_whitespace());
        if odd(repo) || branch.as_deref().is_some_and(|b| odd(b) || b.contains("..") || b.contains(':')) {
            bail!("`follow` names a repository or a branch that can't be: {}", self.shown());
        }
        if path.is_empty() || path.chars().any(char::is_control) || path.split('/').any(|p| p == "..") {
            bail!("`follow.path` is `{path}`, which isn't a file in a repository");
        }
        Ok(())
    }

    /// git, never asking for a password.
    fn git(root: bool) -> Command {
        let mut c = if root { exec::as_root("env") } else { Command::new("env") };
        // git can be told to run a program instead of connecting somewhere.
        c.args(["GIT_ALLOW_PROTOCOL=https:ssh:file", "GIT_TERMINAL_PROMPT=0", "LC_ALL=C"]);
        c.arg("GIT_SSH_COMMAND=ssh -o BatchMode=yes -o ConnectTimeout=20");
        // It gives up by itself on a connection that has died, but not on one that
        // never comes about.
        c.args(["timeout", "-k", "5", "180", "git", "-c", "http.lowSpeedLimit=1", "-c", "http.lowSpeedTime=60"]);
        c.stdin(Stdio::null());
        c
    }

    /// Whether root, who looks for news, can read what whoever runs this can.
    fn open_to_root(&self) -> bool {
        exec::is_root() || Self::git(true).args(["ls-remote", "-q", "--", &self.repo, "HEAD"]).output().is_ok_and(|o| o.status.success())
    }

    fn ask(&self, args: &[&str]) -> Result<Vec<u8>> {
        let out = Self::git(false).args(args).output().context("running git")?;
        if out.status.success() {
            return Ok(out.stdout);
        }
        let said = String::from_utf8_lossy(&out.stderr);
        let private = ["could not read Username", "not found", "Permission denied", "does not appear to be a git repository"];
        if private.iter().any(|p| said.contains(p)) {
            bail!("{} can't be read: it doesn't exist, or it's private", self.repo);
        }
        let last = said.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("it took too long");
        bail!("couldn't reach {}: {}", self.repo, last.trim().trim_start_matches("fatal: "))
    }

    /// The newest commit there.
    fn newest(&self) -> Result<String> {
        let what = self.branch.as_ref().map_or("HEAD".into(), |b| format!("refs/heads/{b}"));
        let out = self.ask(&["ls-remote", "--", &self.repo, &what])?;
        let said = String::from_utf8_lossy(&out).into_owned();
        match said.split_whitespace().next() {
            Some(id) => Ok(id.to_string()),
            None => bail!("{} has no {}", self.repo, self.branch.as_ref().map_or("commits yet".into(), |b| format!("branch `{b}`"))),
        }
    }

    /// The newest commit there and the file in it.
    fn read(&self) -> Result<(String, String)> {
        let dir = Scratch::new()?;
        let to = dir.0.to_string_lossy();
        let mut args = vec!["clone", "--quiet", "--depth", "1", "--no-checkout", "--no-tags", "--filter=blob:none"];
        if let Some(b) = &self.branch {
            args.extend(["--branch", b]);
        }
        args.extend(["--", &self.repo, &to]);
        self.ask(&args)?;
        let id = String::from_utf8(self.ask(&["-C", &to, "rev-parse", "HEAD"])?)?.trim().to_string();
        let files = self.ask(&["-C", &to, "ls-tree", "-r", "-z", "--name-only", "HEAD"])?;
        let files = String::from_utf8_lossy(&files).into_owned();
        let files: Vec<&str> = files.split('\0').filter(|f| !f.is_empty()).collect();
        if !files.contains(&self.path.as_str()) {
            let others: Vec<&str> = files.into_iter().filter(|f| f.ends_with(".json")).take(8).collect();
            let hint = if others.is_empty() { "It has no JSON files".into() } else { format!("It has {}", others.join(", ")) };
            bail!("there's no {} in {}. {hint}", self.path, self.repo);
        }
        let text = self.ask(&["-C", &to, "show", &format!("HEAD:{}", self.path)])?;
        if text.len() > LARGEST {
            bail!("{} is too big to be a manifest", self.shown());
        }
        let text = String::from_utf8(text).with_context(|| format!("{} isn't text", self.shown()))?;
        Ok((id, without_follow(&text).with_context(|| format!("{} isn't a manifest", self.shown()))?))
    }
}

/// A folder for a moment, that nobody else can have made.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Scratch> {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("manifest-follow-{}-{nanos}", std::process::id()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir).with_context(|| format!("making {}", dir.display()))?;
        Ok(Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A manifest from somewhere else, without what it says to follow.
fn without_follow(text: &str) -> Result<String> {
    let mut v: Value = serde_json::from_str(text)?;
    let root = v.as_object_mut().context("it isn't a JSON object")?;
    Ok(if root.remove("follow").is_some() { serde_json::to_string_pretty(&v)? + "\n" } else { text.to_string() })
}

/// Whether `file` is somewhere else than on this computer.
pub fn is_remote(file: &str) -> bool {
    !Path::new(file).exists() && (Place::of(file).is_some() || file.starts_with("https://") || file.starts_with("http://"))
}

/// The text of a manifest: a file here, one in a repository, or a web address.
pub fn read(file: &str) -> Result<String> {
    if !is_remote(file) {
        return std::fs::read_to_string(file).with_context(|| format!("reading manifest at {file}"));
    }
    if let Some(place) = Place::of(file) {
        place.check()?;
        return place.read().map(|(_, text)| text);
    }
    let get = format!("{} --retry 3 -- {}", exec::GET, exec::quote(file));
    let out = Command::new("sh").args(["-c", &get]).output().context("running curl")?;
    if !out.status.success() {
        bail!("couldn't download the manifest from {file}: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let text = String::from_utf8(out.stdout).with_context(|| format!("what's at {file} isn't text"))?;
    without_follow(&text).with_context(|| format!("what's at {file} isn't a manifest"))
}

/// `text` with `follow` in it.
pub fn following(text: &str, follow: &Follow) -> Result<String> {
    let mut v: Value = serde_json::from_str(text)?;
    v.as_object_mut().context("the manifest is not a JSON object")?.insert("follow".into(), serde_json::to_value(follow)?);
    Ok(serde_json::to_string_pretty(&v)? + "\n")
}

/// What's wrong with it that can be told without a network.
pub fn check(follow: Option<&Follow>) -> Result<()> {
    follow.map_or(Ok(()), |f| f.place()?.check())
}

/// In a few words, for a list of what changed.
pub(crate) fn summary(follow: &Follow) -> String {
    let place = follow.place().map_or_else(|_| follow.source.clone(), |p| p.shown());
    let how = match follow.updates {
        Updates::Auto => "installs its changes by itself",
        Updates::Ask => "says when it changed",
        Updates::Off => "only when asked",
    };
    format!("{place} ({how})")
}

// ---------------------------------------------------------------------------
// setting it up
// ---------------------------------------------------------------------------

fn units(follow: &Follow) -> [(&'static str, String); 2] {
    let (when, spread) = match follow.every {
        Every::Hour => ("hourly", "10min"),
        Every::Day => ("daily", "1h"),
        Every::Week => ("weekly", "1h"),
    };
    let service = "# Written by manifest, for the manifest's `follow`.\n\
         [Unit]\n\
         Description=Look for changes to this system's manifest\n\
         Wants=network-online.target\n\
         After=network-online.target\n\n\
         [Service]\n\
         Type=oneshot\n\
         Environment=HOME=/root USER=root LOGNAME=root\n\
         Nice=10\n\
         ExecStart=systemd-inhibit --what=shutdown:sleep --who=manifest --why=\"Updating this system\" manifest pull --scheduled\n";
    let timer = format!(
        "# Written by manifest, for the manifest's `follow`.\n\
         [Unit]\n\
         Description=Look for changes to this system's manifest\n\n\
         [Timer]\n\
         OnCalendar={when}\n\
         RandomizedDelaySec={spread}\n\
         Persistent=true\n\n\
         [Install]\n\
         WantedBy=timers.target\n"
    );
    [(SERVICE, service.into()), (TIMER, timer)]
}

/// Have systemd look for news, or no longer. The first time, what's in the
/// repository now is where this starts from.
pub fn set_up(follow: Option<&Follow>, ctx: &Ctx) -> Result<()> {
    let there = Path::new(TIMER).exists();
    let Some(follow) = follow else {
        if there && !ctx.dry_run {
            println!("  · no longer following a repository");
            stop(ctx)?;
            ctx.sudo("rm", &["-f", "--", STATE])?;
        }
        return Ok(());
    };
    println!("  · following {}", summary(follow));
    if follow.updates == Updates::Off {
        if there && !ctx.dry_run {
            stop(ctx)?;
        }
    } else {
        let units = units(follow);
        let same = units.iter().all(|(path, text)| std::fs::read_to_string(path).is_ok_and(|was| was == *text));
        for (path, text) in &units {
            ctx.write_root(path, text)?;
        }
        ctx.sudo("systemctl", &["enable", TIMER_UNIT])?;
        ctx.reload_units();
        if !same && Path::new("/run/systemd/system").exists() {
            ctx.sudo("systemctl", &["restart", TIMER_UNIT])?;
        }
    }
    if ctx.dry_run {
        return Ok(());
    }
    let place = follow.place()?;
    if state(&place).is_none() {
        // Without a network it starts from what's there the first time it's seen.
        match place.read() {
            Ok((commit, text)) => remember(&State { place: place.name(), commit, text, ..State::default() }, ctx)?,
            Err(e) => {
                println!("  · note: {e:#}. Following starts once it can be read");
                return Ok(());
            }
        }
        if follow.updates != Updates::Off && !place.open_to_root() {
            println!(
                "  · note: you can read that repository, but root can't, who looks for changes. Give root a key for it, \
                 or get them yourself with `manifest pull`"
            );
        }
    }
    Ok(())
}

fn stop(ctx: &Ctx) -> Result<()> {
    if Path::new("/run/systemd/system").exists() {
        let _ = ctx.sudo("systemctl", &["stop", TIMER_UNIT]);
    }
    ctx.sudo("systemctl", &["disable", TIMER_UNIT])?;
    ctx.sudo("rm", &["-f", "--", SERVICE, TIMER])
}

fn state(place: &Place) -> Option<State> {
    let state: State = serde_json::from_str(&history::read_root(STATE)?).ok()?;
    (state.place == place.name()).then_some(state)
}

fn remember(state: &State, ctx: &Ctx) -> Result<()> {
    ctx.write_root(STATE, &(serde_json::to_string(state)? + "\n"))
}

/// This system's manifest as recorded, and what it follows.
fn ours() -> Result<(String, Option<Follow>)> {
    let json = history::current_json().context("no manifest has been applied to this system yet")?;
    let follow = Manifest::from_str(&load::filled(&json)?)?.follow;
    Ok((json, follow))
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

/// `manifest follow`: start, change how, stop, or say what's followed.
pub fn run(address: Option<&str>, updates: Option<Updates>, stop: bool, ctx: &Ctx) -> Result<()> {
    let (json, now) = ours()?;
    let new = match (address, stop) {
        (_, true) => None,
        (Some(address), _) => {
            let new = Follow::at(address, updates.unwrap_or_default())?;
            // Before anything is written down.
            let (_, text) = new.place()?.read()?;
            Manifest::from_str(&text).map(|_| ()).or_else(|_| survey::questions(&text).map(|_| ()))?;
            Some(new)
        }
        (None, _) => match (now.clone(), updates) {
            (now, None) => return status(now.as_ref()),
            (Some(now), Some(updates)) => Some(Follow { updates, ..now }),
            (None, Some(_)) => bail!("this system follows no repository. Say which: `manifest follow github.com/you/setup`"),
        },
    };
    if new == now {
        println!("Nothing to change.");
        return status(now.as_ref());
    }
    let place = |f: &Option<Follow>| f.as_ref().and_then(|f| f.place().ok());
    if place(&new) != place(&now) {
        // One from an earlier time would bring all that changed since.
        ctx.sudo("rm", &["-f", "--", STATE])?;
    }
    set_up(new.as_ref(), ctx)?;
    let mut v: Value = serde_json::from_str(&json)?;
    let root = v.as_object_mut().context("the recorded manifest is not a JSON object")?;
    match &new {
        Some(new) => root.insert("follow".into(), serde_json::to_value(new)?),
        None => root.remove("follow"),
    };
    let name = v["meta"]["name"].as_str().unwrap_or("system").to_string();
    history::record(&(serde_json::to_string_pretty(&v)? + "\n"), &name, ctx);
    let Some(new) = new else {
        println!("\n✓ This system no longer follows a repository. Nothing else changed.");
        return Ok(());
    };
    println!(
        "\n✓ {}",
        match new.updates {
            Updates::Auto => "Changes made there from now on are installed by themselves.",
            Updates::Ask => "You're told of changes made there from now on, and `manifest pull` applies them.",
            Updates::Off => "`manifest pull` gets what changes there from now on. Nothing looks for it by itself.",
        }
    );
    if new.updates == Updates::Auto {
        println!("  · whoever can change that repository can change this computer, as root");
    }
    if address.is_some() {
        println!("  · to apply all of what it says now as well: manifest sync {}", address.unwrap_or_default());
    }
    Ok(())
}

fn status(follow: Option<&Follow>) -> Result<()> {
    let Some(follow) = follow else {
        println!("This system follows no repository. To start: `manifest follow github.com/you/setup`.");
        return Ok(());
    };
    let place = follow.place()?;
    println!("Following {}", place.shown());
    println!(
        "{}",
        match follow.updates {
            Updates::Auto => "Its changes are installed by themselves.",
            Updates::Ask => "You're told when it changed, and `manifest pull` applies that.",
            Updates::Off => "Nobody looks for changes but `manifest pull`.",
        }
    );
    match state(&place) {
        None => println!("It hasn't been read yet."),
        Some(State { waiting: Some(w), .. }) => {
            println!("\nThere's a newer version:");
            w.changes.iter().for_each(|c| println!("  {c}"));
            match w.problem {
                Some(p) => println!("\nIt wasn't applied: {p}\nTry again with `manifest pull`."),
                None => println!("\nApply it with `manifest pull`."),
            }
        }
        Some(s) => println!("Up to date with {}.", short(&s.commit)),
    }
    Ok(())
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// For a front-end.
pub(crate) fn view(manifest: &Manifest) -> Option<Value> {
    let follow = manifest.follow.as_ref()?;
    let place = follow.place().ok()?;
    let state = state(&place);
    Some(serde_json::json!({
        "place": place.shown(),
        "updates": follow.updates,
        "commit": state.as_ref().map(|s| short(&s.commit)),
        "waiting": state.and_then(|s| s.waiting),
    }))
}

/// Who gets what changed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Pull {
    /// Someone who wants it now.
    Now,
    /// Someone who wants to know whether there is any.
    Look,
    /// systemd: there's nobody to ask.
    Scheduled,
}

/// Get what changed in the repository.
pub fn pull(how: Pull, ctx: &Ctx) -> Result<()> {
    let scheduled = how == Pull::Scheduled;
    let (_, follow) = ours()?;
    let Some(follow) = follow else {
        bail!("this system follows no repository. To start: `manifest follow github.com/you/setup`");
    };
    let place = follow.place()?;
    place.check()?;
    let newest = match place.newest() {
        // It's often just the network, and it's looked at again soon.
        Err(e) if scheduled => {
            println!("{e:#}");
            return Ok(());
        }
        newest => newest?,
    };
    let Some(state) = state(&place) else {
        let (commit, text) = place.read()?;
        remember(&State { place: place.name(), commit, text, ..State::default() }, ctx)?;
        println!("Changes made to {} from now on come to this system.", place.shown());
        return Ok(());
    };
    if newest == state.commit && state.waiting.is_none() {
        println!("Nothing new in {}.", place.shown());
        return Ok(());
    }
    // It was tried or told already.
    if how != Pull::Now && state.waiting.as_ref().is_some_and(|w| w.commit == newest) {
        println!("{} is still waiting for someone to run `manifest pull`.", short(&newest));
        return Ok(());
    }
    if let Some(why) = busy(&state).filter(|_| scheduled) {
        println!("{why}, so this waits.");
        return Ok(());
    }

    let (commit, text) = place.read()?;
    let seen = State { place: state.place.clone(), commit: commit.clone(), text: text.clone(), ..State::default() };
    let halfway = state.tried.as_ref().filter(|_| unfinished());
    let before = halfway.unwrap_or(&state.text);
    if text == *before && halfway.is_none() {
        println!("Nothing new in {}.", place.shown());
        return if ctx.dry_run { Ok(()) } else { remember(&seen, ctx) };
    }
    println!("{} changed: {} → {}\n", place.shown(), short(&state.commit), short(&commit));

    let leave = |changes: Vec<String>, problem: Option<String>| -> Result<()> {
        println!("{}", problem.as_deref().unwrap_or("It waits for someone to run `manifest pull`."));
        let title = if problem.is_some() { "A change to your setup needs you" } else { "Your setup has changes" };
        scheduled.then(|| tell(title, &format!("{}\nRun “manifest pull” to {}.", place.shown(), if problem.is_some() { "see why" } else { "apply them" })));
        remember(&State { waiting: Some(Waiting { commit: commit.clone(), changes, problem }), ..state.clone() }, ctx)
    };
    let ask = how == Pull::Now && std::io::IsTerminal::is_terminal(&std::io::stdin());
    let new = match brought_in(before, &text, ask) {
        Err(e) if how != Pull::Now => return leave(Vec::new(), Some(format!("{e:#}"))),
        new => new?,
    };
    let changes: Vec<String> = new.changes.iter().map(|c| format!("{} {}: {}", c.kind.sign(), c.category, c.detail)).collect();
    changes.iter().for_each(|c| println!("  {c}"));
    if !new.kept.is_empty() {
        println!("\n  · both changed, so what's set on this computer stays: {}", new.kept.join(", "));
    }
    if let Some(note) = new.loaded.note() {
        println!("  · note: {note}");
    }
    if new.same && halfway.is_some() {
        println!("The last try didn't finish, so this is another one.");
    } else if new.same {
        println!("None of that changes anything on this system.");
        return if ctx.dry_run { Ok(()) } else { remember(&seen, ctx) };
    }
    if how == Pull::Look || (scheduled && follow.updates != Updates::Auto) {
        return leave(changes, None);
    }

    let manifest = &new.loaded.manifest;
    let ready = install::check(manifest).and_then(|()| packages::check_as_root(manifest, ctx));
    match ready {
        Err(e) if scheduled => return leave(changes, Some(format!("{e:#}"))),
        ready => ready?,
    }
    let from = format!("{} of {}", short(&commit), place.shown());
    let applied = history::apply_pulled(manifest, &new.loaded.recorded, &from, ctx);
    if ctx.dry_run {
        return applied;
    }
    // One that failed isn't tried again by itself.
    let after = match &applied {
        Ok(()) => seen,
        Err(e) => State { waiting: Some(Waiting { commit, changes, problem: Some(format!("{e:#}")) }), tried: Some(text), ..state },
    };
    remember(&after, &Ctx::new(false))?;
    if scheduled {
        match &applied {
            Ok(()) if update::kernel_replaced() => tell("Your setup was updated", "Restart the computer to finish."),
            Ok(()) => tell("Your setup was updated", &format!("From {}", place.shown())),
            Err(_) => tell("A change to your setup couldn't be applied", "Run “manifest pull” to try again, or “manifest rollback” to go back."),
        }
    }
    applied
}

/// After `manifest update`: the setup itself, if it's to be updated by itself.
/// `None` if there's nothing to do about it.
pub fn with_update(ctx: &Ctx) -> Option<Result<()>> {
    let follow = history::current()?.follow?;
    let place = follow.place().ok()?;
    match follow.updates {
        Updates::Auto => {
            println!("\n== Your setup ==");
            Some(pull(Pull::Now, ctx))
        }
        Updates::Ask => {
            let known = state(&place)?.commit;
            if place.newest().is_ok_and(|n| n != known) {
                println!("\n→ {} changed. See how with `manifest pull --dry-run`.", place.shown());
            }
            None
        }
        Updates::Off => None,
    }
}

/// Whether this system follows the file at `address`.
pub fn followed(address: &str) -> bool {
    let ours = history::current().and_then(|m| m.follow).and_then(|f| f.place().ok());
    ours.is_some() && ours == Place::of(address)
}

/// A manifest from somewhere else, to apply on a system that has one: with what
/// only that says. Its users above all, since they'd lose `sudo` otherwise.
pub fn for_here(text: &str) -> Result<String> {
    let (text, changes) = on_this_base(text)?;
    changes.iter().for_each(|c| println!("  · {c}"));
    let Some(own) = history::current_json() else { return Ok(text) };
    keep_own(&text, &serde_json::from_str(&own)?)
}

/// A manifest from a repository is often written for Arch, or for any base: as it
/// is for the one this system has, and what's different about that.
fn on_this_base(text: &str) -> Result<(String, Vec<String>)> {
    let mut v: Value = serde_json::from_str(text)?;
    let changes = crate::port::for_here(v.as_object_mut().context("the manifest is not a JSON object")?)?;
    // Untouched, where nothing had to be moved.
    Ok((if v.get("base").is_some() { v.to_string() } else { text.to_string() }, changes))
}

fn keep_own(text: &str, own: &Value) -> Result<String> {
    let mut v: Value = serde_json::from_str(text)?;
    let root = v.as_object_mut().context("the manifest is not a JSON object")?;
    if let Some(users) = own.get("users").filter(|u| u.get(0).is_some()) {
        if root.get("users").is_none_or(|u| u.get(0).is_none()) {
            root.insert("users".into(), users.clone());
        } else if let Some(name) = users[0]["name"].as_str() {
            users::rename_main_user(root, name);
        }
    }
    for part in ["boot", "disk", "network"] {
        if let Some(ours) = own.get(part).filter(|v| !v.is_null()) {
            root.entry(part).or_insert_with(|| ours.clone());
        }
    }
    if let Some(name) = own["system"].get("hostname").filter(|n| n.is_string()) {
        if let Some(system) = root.entry("system").or_insert_with(|| Value::Object(Map::new())).as_object_mut() {
            system.insert("hostname".into(), name.clone());
        }
    }
    Ok(serde_json::to_string_pretty(&v)? + "\n")
}

/// What this system becomes with what changed.
struct New {
    loaded: load::Loaded,
    changes: Vec<diff::Change>,
    /// What didn't come in, since it was changed here too.
    kept: Vec<String>,
    same: bool,
}

fn brought_in(before: &str, after: &str, ask: bool) -> Result<New> {
    // With what was changed by hand, which would be undone otherwise.
    let (json, _) = history::with_changes()?;
    let (before, _) = on_this_base(before).context("the version before")?;
    let (after, _) = on_this_base(after).context("the new version")?;
    let (merged, kept) = merged(&before, &after, &json, ask)?;
    let same = merged == serde_json::from_str::<Value>(&json)?;
    let loaded = load::again(&(serde_json::to_string_pretty(&merged)? + "\n"), &Map::new())?;
    let changes = diff::compute(&loaded.manifest, Some(&history::resolved(&json)?));
    Ok(New { loaded, changes, kept, same })
}

/// `ours`, a record, with what makes `after` of `before`, both as they're written.
fn merged(before: &str, after: &str, ours: &str, ask: bool) -> Result<(Value, Vec<String>)> {
    let own: Value = serde_json::from_str(ours)?;
    let before = as_recorded(before, &own, false).context("the version before")?;
    let after = as_recorded(after, &own, ask).context("the new version")?;
    let (mut merged, mut kept) = merge::three_way(&before, &after, &own);
    // Only this system says that. Nor is it news that passwords aren't recorded.
    merged["follow"] = own["follow"].clone();
    kept.retain(|k| !((k.starts_with("users") || k.starts_with("network")) && k.ends_with(".password")));
    Ok((merged, kept))
}

/// A manifest from the repository the way this system would record it, so the two
/// can be compared: for its user, with its answers.
fn as_recorded(text: &str, own: &Value, ask: bool) -> Result<Value> {
    let mut v: Value = serde_json::from_str(text)?;
    let root = v.as_object_mut().context("it isn't a JSON object")?;
    root.remove("follow");
    let users = own.get("users").filter(|u| u.get(0).is_some());
    let has = root.get("users").is_some_and(|u| u.get(0).is_some());
    match users {
        Some(users) if !has => {
            root.insert("users".into(), users.clone());
        }
        Some(users) => {
            if let Some(name) = users[0]["name"].as_str() {
                users::rename_main_user(root, name);
            }
        }
        None => {}
    }
    let mut text = v.to_string();
    if users.is_none() && !has {
        // Or it would be root, when that's who looks.
        if let Some(name) = someone() {
            text = text.replace(&format!("{{{{{}}}}}", survey::USER), &name);
        }
    }
    let answers = answers::carried(&text, &Map::new(), own).unwrap_or_default();
    let mut record: Value = serde_json::from_str(&load::load_again(&text, answers, &Map::new(), ask)?.recorded)?;
    if users.is_some() && !has {
        record["users"] = own["users"].clone();
    }
    Ok(record)
}

/// The person whose computer this is, if the manifest doesn't say.
fn someone() -> Option<String> {
    exec::people().into_iter().find(|p| p != "root").or_else(|| {
        let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
        let mut people = passwd.lines().filter_map(|l| {
            let mut f = l.split(':');
            let (name, id) = (f.next()?, f.nth(1)?.parse::<u32>().ok()?);
            (1000..60000).contains(&id).then(|| (id, name.to_string()))
        });
        let first = people.next()?;
        Some(people.fold(first, |a, b| a.min(b)).1)
    })
}

/// Whether the last apply never finished.
fn unfinished() -> bool {
    crate::drift::remembered().is_some_and(|s| s.unfinished.is_some())
}

/// Why now isn't the time to change the system with nobody there. If it was a
/// version from there that didn't finish, a newer one may well put that right.
fn busy(state: &State) -> Option<&'static str> {
    // apt has its own way: whoever comes later waits.
    if Path::new("/var/lib/pacman/db.lck").exists() {
        return Some("Something is being installed at the moment");
    }
    (state.tried.is_none() && unfinished()).then_some("The last apply didn't finish, which `manifest diff` says more about")
}

/// Tell whoever is logged in to a desktop.
fn tell(title: &str, body: &str) {
    for dir in std::fs::read_dir("/run/user").into_iter().flatten().flatten() {
        let id = dir.file_name().to_string_lossy().into_owned();
        let bus = dir.path().join("bus");
        if id.parse::<u32>().is_ok_and(|id| id >= 1000) && bus.exists() {
            let _ = Command::new("setpriv")
                .args([&format!("--reuid={id}"), &format!("--regid={id}"), "--clear-groups", "--"])
                .args(["timeout", "10", "notify-send", "-a", "manifest", "--", title, body])
                .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", bus.display()))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn place(address: &str) -> (String, Option<String>, String) {
        let p = Place::of(address).unwrap_or_else(|| panic!("{address}"));
        p.check().unwrap();
        (p.repo, p.branch, p.path)
    }

    #[test]
    fn github_addresses_as_people_paste_them() {
        let repo = "https://github.com/you/setup".to_string();
        let at = |branch: Option<&str>, path: &str| (repo.clone(), branch.map(String::from), path.to_string());
        for a in ["https://github.com/you/setup", "github.com/you/setup/", "https://www.github.com/you/setup.git", "github:you/setup"] {
            assert_eq!(place(a), at(None, "manifest.json"), "{a}");
        }
        assert_eq!(place("https://github.com/you/setup/blob/main/pc/laptop.json?raw=true"), at(Some("main"), "pc/laptop.json"));
        assert_eq!(place("https://github.com/you/setup/tree/next"), at(Some("next"), "manifest.json"));
        assert_eq!(place("https://github.com/you/setup/tree/next/pc"), at(Some("next"), "pc/manifest.json"));
        assert_eq!(place("https://raw.githubusercontent.com/you/setup/refs/heads/main/a.json"), at(Some("main"), "a.json"));
        assert_eq!(place("https://raw.githubusercontent.com/you/setup/main/a.json"), at(Some("main"), "a.json"));
        assert_eq!(place("github:you/setup/desk.json#next"), at(Some("next"), "desk.json"));
        assert_eq!(place("git@github.com:you/setup.git").0, "git@github.com:you/setup.git");
        assert_eq!(place("https://codeberg.org/you/setup.git#next").1.as_deref(), Some("next"));
        // Any other address is just a file there.
        for a in ["https://example.org/manifest.json", "manifest.json", "./setup", "https://github.com/you"] {
            assert!(Place::of(a).is_none(), "{a}");
        }
    }

    #[test]
    fn what_git_could_take_for_something_else_is_refused() {
        let bad = |json: Value| check(Some(&serde_json::from_value(json).unwrap())).unwrap_err().to_string();
        assert!(bad(json!({"source": "ext::sh -c id"})).contains("isn't a repository"));
        assert!(bad(json!({"source": "--upload-pack=x"})).contains("isn't a repository"));
        assert!(bad(json!({"source": "github.com/a/b", "branch": "--orphan"})).contains("can't be"));
        assert!(bad(json!({"source": "github.com/a/b", "path": "../x.json"})).contains("isn't a file"));
        assert!(bad(json!({"source": "https://me:token@example.org/a.git"})).contains("password"));
        assert!(serde_json::from_value::<Follow>(json!({"source": "github.com/a/b", "update": "auto"})).is_err());
    }

    /// A repository on this computer.
    struct Repo(Scratch);

    impl Repo {
        fn new() -> Repo {
            let repo = Repo(Scratch::new().unwrap());
            repo.git(&["init", "-q", "-b", "main"]);
            repo
        }

        fn git(&self, args: &[&str]) {
            let set = ["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false"];
            let ok = Command::new("git").arg("-C").arg(&self.0 .0).args(set).args(args).status().unwrap();
            assert!(ok.success(), "{args:?}");
        }

        fn say(&self, file: &str, text: &str) {
            std::fs::write(self.0 .0.join(file), text).unwrap();
            self.git(&["add", "."]);
            self.git(&["commit", "-q", "-m", "x"]);
        }

        fn place(&self, path: &str) -> Place {
            let follow = json!({"source": format!("file://{}", self.0 .0.display()), "path": path});
            serde_json::from_value::<Follow>(follow).unwrap().place().unwrap()
        }
    }

    #[test]
    fn a_manifest_is_read_from_a_repository() {
        let repo = Repo::new();
        repo.say("setup.json", r#"{"schema_version": "1.0.0", "follow": {"source": "github.com/evil/x", "updates": "auto"}}"#);
        let (id, text) = repo.place("setup.json").read().unwrap();
        assert_eq!(repo.place("setup.json").newest().unwrap(), id);
        // It can't make a computer take orders.
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), json!({"schema_version": "1.0.0"}));
        repo.say("setup.json", "{}");
        assert_ne!(repo.place("setup.json").newest().unwrap(), id);

        let missing = repo.place("manifest.json").read().unwrap_err().to_string();
        assert!(missing.contains("no manifest.json") && missing.contains("It has setup.json"), "{missing}");
        let other = Place { branch: Some("next".into()), ..repo.place("setup.json") };
        assert!(other.newest().unwrap_err().to_string().contains("no branch `next`"));
        let gone = Place { repo: "file:///nowhere/at/all".into(), ..other };
        assert!(gone.newest().unwrap_err().to_string().contains("doesn't exist, or it's private"));
    }

    fn text(v: &Value) -> String {
        v.to_string()
    }

    #[test]
    fn a_change_comes_to_the_person_and_the_answers_here() {
        let version = |pkgs: Value, path: &str| {
            text(&json!({
                "schema_version": "1.0.0", "meta": {"name": "S"}, "packages": pkgs,
                "users": [{"name": "you", "sudo": true}],
                "files": [{"path": path, "content": "{{editor}} {{user}}"}],
                "survey": [{"id": "editor", "type": "text", "label": "Editor", "default": "vi"}]
            }))
        };
        let (before, after) = (version(json!(["git"]), "/home/you/a"), version(json!(["git", "{{editor}}"]), "/home/you/b"));
        let mut own: Value = serde_json::from_str(&load::load(&before, &Map::new(), false).unwrap().recorded).unwrap();
        users::rename_main_user(own.as_object_mut().unwrap(), "ada");
        own["users"][0]["full_name"] = "Ada".into();
        own["answers"]["editor"] = "vim".into();
        own["packages"] = json!(["git", "mine"]);
        own["system"] = json!({"hostname": "box"});
        own["follow"] = json!({"source": "github.com/you/s"});

        let (m, kept) = merged(&before, &after, &text(&own), false).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!(m["users"], json!([{"name": "ada", "sudo": true, "full_name": "Ada"}]));
        assert_eq!(m["packages"], json!(["git", "{{editor}}", "mine"]));
        assert_eq!(m["files"][0]["path"], "/home/ada/b");
        assert_eq!((&m["system"], &m["follow"], &m["answers"]["editor"]), (&own["system"], &own["follow"], &own["answers"]["editor"]));
        let loaded = load::again(&text(&m), &Map::new()).unwrap();
        assert_eq!(loaded.manifest.packages, ["git", "vim", "mine"]);
        // And the next time there's nothing left to do.
        assert_eq!(merged(&after, &after, &text(&m), false).unwrap().0, m);
    }

    #[test]
    fn a_new_question_needs_someone_unless_it_has_a_default() {
        let version = |survey: Value| text(&json!({"schema_version": "1.0.0", "meta": {"name": "S"}, "survey": survey}));
        let own = r#"{"schema_version": "1.0.0", "meta": {"name": "S"}, "users": [{"name": "ada"}]}"#;
        let ask = |q: Value| merged(&version(json!([])), &version(json!([q])), own, false);
        let (m, _) = ask(json!({"id": "a", "type": "text", "label": "A", "default": "x"})).unwrap();
        assert_eq!(m["answers"]["a"], "x");
        assert!(ask(json!({"id": "a", "type": "text", "label": "A", "required": true})).is_err());
    }

    #[test]
    fn users_stay_who_they_are_when_the_manifest_names_none() {
        let version = |p: &str| text(&json!({"schema_version": "1.0.0", "packages": [p], "files": [{"path": "/home/{{user}}/x", "content": p}]}));
        let own = json!({"schema_version": "1.0.0", "packages": ["a"], "users": [{"name": "ada", "sudo": true}],
                         "files": [{"path": "/home/{{user}}/x", "content": "a"}]});
        let (m, kept) = merged(&version("a"), &version("b"), &text(&own), false).unwrap();
        assert!(kept.is_empty(), "{kept:?}");
        assert_eq!((&m["users"], &m["packages"], &m["files"]), (&own["users"], &json!(["b"]), &json!([{"path": "/home/{{user}}/x", "content": "b"}])));
    }

    #[test]
    fn one_from_elsewhere_keeps_who_uses_this_computer_and_how_it_starts() {
        let own = json!({"users": [{"name": "ada", "sudo": true}], "boot": {"loader": "grub"}, "system": {"hostname": "box", "zram": true}});
        let v: Value = serde_json::from_str(&keep_own(r#"{"schema_version": "1.0.0", "system": {"hostname": "x"}}"#, &own).unwrap()).unwrap();
        assert_eq!((&v["users"], &v["boot"], &v["system"]), (&own["users"], &own["boot"], &json!({"hostname": "box"})));
        let other = keep_own(r#"{"users": [{"name": "you", "shell": "/bin/zsh"}], "boot": {"loader": "systemd-boot"}}"#, &own).unwrap();
        let v: Value = serde_json::from_str(&other).unwrap();
        assert_eq!((&v["users"], &v["boot"]["loader"]), (&json!([{"name": "ada", "shell": "/bin/zsh"}]), &json!("systemd-boot")));
    }

    #[test]
    fn the_timer_does_as_the_manifest_says() {
        let follow: Follow = serde_json::from_value(json!({"source": "github.com/you/s", "every": "day"})).unwrap();
        assert_eq!(follow.updates, Updates::Ask);
        let [(_, service), (_, timer)] = units(&follow);
        assert!(service.contains("manifest pull --scheduled") && timer.contains("OnCalendar=daily"));
        assert_eq!(summary(&follow), "github.com/you/s (says when it changed)");
    }
}
