//! How Windows apps went, so that the next guess about one is better.
//!
//! It's kept on this computer (`~/.local/state/manifest-os/windows/`), and
//! [`crate::wincompat::recommend`] goes by it. Who wants to can also share it: that's off
//! until they say so, and `manifest compat share off` ends it.
//!
//! What's shared is [`Report`] and nothing else. There's no name of a file or a folder in
//! it, since those can say who someone is, and nothing that's the same from one report to
//! the next. An app that doesn't say what it's called isn't shared.

use crate::wincompat::{app_key, Seen, Tally, Tier};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const SITE: &str = "https://manifestengine.org";
/// Older ones are forgotten.
const KEPT: usize = 500;
/// Reports that wait for a connection.
const WAITING: usize = 100;

/// Why an app didn't work, as far as what it printed says.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Why {
    /// A library that isn't there.
    Missing(String),
    /// .NET isn't there.
    Dotnet,
    /// It wanted a Windows driver.
    Driver,
    Crashed,
    /// Someone said it didn't work.
    Said,
}

impl Why {
    /// For people.
    pub fn text(&self) -> String {
        match self {
            Why::Missing(dll) => format!("It needs {dll}, which isn't there."),
            Why::Dotnet => "It needs Microsoft's .NET, which isn't there.".into(),
            Why::Driver => "It needs a Windows driver, which neither Wine nor Proton can load.".into(),
            Why::Crashed => "It crashed.".into(),
            Why::Said => "You said it didn't work.".into(),
        }
    }

    /// What winetricks calls what's missing.
    pub fn fix(&self) -> Option<&'static str> {
        let Why::Missing(dll) = self else { return (*self == Why::Dotnet).then_some("dotnet48") };
        let dll = dll.to_lowercase();
        let known: &[(&[&str], &str)] = &[
            (&["vcruntime140", "msvcp140", "mfc140", "vcomp140", "concrt140"], "vcrun2022"),
            (&["msvcr120", "msvcp120", "mfc120"], "vcrun2013"),
            (&["msvcr110", "msvcp110", "mfc110"], "vcrun2012"),
            (&["msvcr100", "msvcp100", "mfc100"], "vcrun2010"),
            (&["msvcr90", "msvcp90", "mfc90"], "vcrun2008"),
            (&["msvcr80", "msvcp80", "mfc80"], "vcrun2005"),
            (&["mfc42"], "mfc42"),
            (&["d3dx9_"], "d3dx9"),
            (&["d3dx10_"], "d3dx10"),
            (&["d3dx11_"], "d3dx11_43"),
            (&["d3dcompiler_47"], "d3dcompiler_47"),
            (&["xinput1_"], "xinput"),
            (&["mscoree"], "dotnet48"),
        ];
        known.iter().find(|(names, _)| names.iter().any(|n| dll.starts_with(n))).map(|(_, verb)| *verb)
    }
}

/// How a program ended.
#[derive(Debug, PartialEq)]
pub enum Ending {
    Worked,
    Failed(Why),
    /// It could be either: someone has to say.
    Unclear,
    /// It's no program for Windows on a PC, so nothing here runs it.
    NotAProgram,
}

/// Shorter than this is no use of a program.
const A_WHILE: u64 = 15;

/// What to make of how a program ended, after how many seconds, and what Wine printed.
/// Wine prints a lot that means nothing, and programs that worked end with any code, so a
/// failure needs both: an end that looks wrong, and a line that says why. Pure.
pub fn ending(code: Option<i32>, secs: u64, log: &str) -> Ending {
    let has = |what: &[&str]| log.lines().any(|l| what.iter().any(|w| l.contains(w)));
    let fine = code == Some(0);
    if !fine && has(&["Bad EXE format", "could not load kernel32.dll, status c0000135"]) && secs < A_WHILE {
        return Ending::NotAProgram;
    }
    if fine && secs >= A_WHILE {
        return Ending::Worked;
    }
    // With the colon: "Unhandled exception in Xalia" is a helper of Proton's.
    let crashed = log.lines().any(|l| l.contains("wine: Unhandled ") || l.starts_with("Unhandled exception: "));
    if secs < A_WHILE || crashed {
        if log.lines().any(apps_driver) {
            return Ending::Failed(Why::Driver);
        }
        if has(&["Wine Mono is not installed", "wine-mono is not installed"]) {
            return Ending::Failed(Why::Dotnet);
        }
        if let Some(dll) = log.lines().find_map(missing) {
            return Ending::Failed(Why::Missing(dll));
        }
    }
    if crashed && !fine {
        return Ending::Failed(Why::Crashed);
    }
    Ending::Unclear
}

/// Whether a line says that a driver of the app's own didn't load. Wine has some that
/// often don't, and nothing misses them: `ZwLoadDriver failed to create driver
/// L"\\\\Registry\\\\Machine\\\\…\\\\Services\\\\winebth": c0000142`.
fn apps_driver(line: &str) -> bool {
    let Some((_, rest)) = line.split_once("failed to create driver ") else { return false };
    let Some(path) = rest.split('"').nth(1) else { return false };
    let name = path.rsplit('\\').next().unwrap_or_default().to_lowercase();
    let wines = ["mountmgr", "nsiproxy", "ndis", "netio", "http", "ksecdd", "tdi", "hidclass", "hidparse", "scsiport", "usbd", "cng", "fltmgr"];
    !name.is_empty() && !name.starts_with("wine") && !wines.contains(&name.as_str())
}

/// The library in a line like `err:module:import_dll Library FOO.dll (which is needed by
/// L"C:\\x.exe") not found`.
fn missing(line: &str) -> Option<String> {
    let rest = line.split_once("import_dll Library ")?.1;
    let name = rest.split_whitespace().next()?;
    let plain = name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.+".contains(c));
    (plain && rest.contains("not found")).then(|| name.to_lowercase())
}

/// An installer or a program: what it's called, and which one it is.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct App {
    /// What the one who made it calls it, if the file says.
    pub product: Option<String>,
    /// The file's name, without what comes after the dot. It stays on this computer.
    pub file: String,
    pub sha256: String,
}

impl App {
    pub fn name(&self) -> &str {
        self.product.as_deref().unwrap_or(&self.file)
    }

    fn key(&self) -> String {
        app_key(self.name())
    }
}

/// How an app went, once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Outcome {
    pub app: String,
    pub sha256: String,
    pub tier: Tier,
    /// Which Wine or Proton.
    pub runner: String,
    pub worked: bool,
    /// Someone said so.
    pub said: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Why>,
    pub day: String,
}

/// What's sent about one, to those who share it.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub app: String,
    pub sha256: String,
    pub tier: Tier,
    pub runner: String,
    pub worked: bool,
    pub said: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<Why>,
    /// `arch`, `debian`…
    pub base: String,
    pub day: String,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn folder(var: &str, otherwise: &str) -> PathBuf {
    let set = std::env::var_os(var).map(PathBuf::from).filter(|p| p.is_absolute());
    set.unwrap_or_else(|| home().join(otherwise)).join("manifest-os")
}

/// Where it's kept, and the log of each app.
pub fn dir() -> PathBuf {
    folder("XDG_STATE_HOME", ".local/state").join("windows")
}

fn list() -> PathBuf {
    dir().join("outcomes.jsonl")
}

fn queue() -> PathBuf {
    dir().join("to-share.jsonl")
}

fn answer() -> PathBuf {
    folder("XDG_CONFIG_HOME", ".config").join("share-windows-apps")
}

fn others_file() -> PathBuf {
    folder("XDG_CACHE_HOME", ".cache").join("compat.json")
}

/// A line for each. One that can't be read is left out.
fn lines<T: serde::de::DeserializeOwned>(path: PathBuf) -> Vec<T> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn write_lines<T: Serialize>(path: PathBuf, all: &[T]) -> Result<()> {
    let text = all.iter().map(|o| Ok(serde_json::to_string(o)? + "\n")).collect::<Result<String>>()?;
    let failed = || format!("could not write {}", path.display());
    fs::create_dir_all(path.parent().unwrap_or(&path)).with_context(failed)?;
    // All of it or nothing: two apps can end at once.
    let new = path.with_extension(format!("{}.new", std::process::id()));
    fs::write(&new, text).and_then(|()| fs::rename(&new, &path)).with_context(failed)
}

fn add<T: Serialize + serde::de::DeserializeOwned>(path: PathBuf, one: T, most: usize) -> Result<()> {
    let mut all: Vec<T> = lines(path.clone());
    all.push(one);
    let from = all.len().saturating_sub(most);
    write_lines(path, &all[from..])
}

pub fn all() -> Vec<Outcome> {
    lines(list())
}

/// How `app` went here before.
pub fn seen(app: &App) -> Vec<Seen> {
    seen_in(&all(), app)
}

/// Pure — unit-tested.
fn seen_in(all: &[Outcome], app: &App) -> Vec<Seen> {
    let key = app.key();
    let of = |o: &&Outcome| (!o.sha256.is_empty() && o.sha256 == app.sha256) || app_key(&o.app) == key;
    let seen = |o: &Outcome| Seen { tier: o.tier, worked: o.worked, said: o.said, same_file: !o.sha256.is_empty() && o.sha256 == app.sha256, driver: o.why == Some(Why::Driver) };
    all.iter().filter(of).map(seen).collect()
}

/// Notes how it went, and shares it if that's wanted.
pub fn note(app: &App, tier: Tier, runner: &str, worked: bool, said: bool, why: Option<Why>) -> Result<()> {
    let one = Outcome { app: app.name().into(), sha256: app.sha256.clone(), tier, runner: runner.into(), worked, said, why, day: today() };
    let report = report(app, &one, crate::base::Base::here().key());
    add(list(), one, KEPT)?;
    if let Some(report) = report.filter(|_| sharing() == Some(true)) {
        add(queue(), report, WAITING)?;
        send();
    }
    Ok(())
}

/// `None` for an app that doesn't say its name: all there is then is what the file is
/// called. Pure — unit-tested.
fn report(app: &App, o: &Outcome, base: &str) -> Option<Report> {
    Some(Report {
        app: app.product.clone()?,
        sha256: o.sha256.clone(),
        tier: o.tier,
        runner: released(&o.runner).unwrap_or(o.tier.id()).into(),
        worked: o.worked,
        said: o.said,
        // A library that isn't Microsoft's can have the name of who made it.
        why: o.why.clone().map(|w| if matches!(w, Why::Missing(_)) && w.fix().is_none() { Why::Missing("other".into()) } else { w }),
        base: base.into(),
        day: o.day.clone(),
    })
}

/// `runner`, if it's called as a release is. One that someone made themselves has a name
/// they gave it, and that's a folder's. Pure.
fn released(runner: &str) -> Option<&str> {
    let version = ["GE-Proton", "UMU-Proton-", "wine-"].iter().find_map(|name| runner.strip_prefix(name))?;
    let plain = version.trim_end_matches("-x86_64").replace("-rc", "-");
    (plain.starts_with(|c: char| c.is_ascii_digit()) && plain.chars().all(|c| c.is_ascii_digit() || "-.".contains(c))).then_some(runner)
}

/// Whether someone wants to share how apps go. `None` when they haven't been asked.
pub fn sharing() -> Option<bool> {
    fs::read_to_string(answer()).ok().map(|s| s.trim() == "on")
}

/// From now on: what happened before isn't sent, and what still waits isn't either once
/// it's off.
pub fn share(on: bool) -> Result<()> {
    let path = answer();
    fs::create_dir_all(path.parent().unwrap_or(&path))?;
    fs::write(&path, if on { "on\n" } else { "off\n" }).with_context(|| format!("could not write {}", path.display()))?;
    if on {
        refresh(Duration::ZERO);
    } else {
        for file in [queue(), others_file()] {
            let _ = fs::remove_file(file);
        }
    }
    Ok(())
}

/// Forgets how apps went here.
pub fn forget() -> Result<()> {
    for file in [list(), queue()] {
        match fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e).with_context(|| format!("could not delete {}", file.display())),
            _ => {}
        }
    }
    Ok(())
}

/// Where reports go. Another one can be named, to try things out.
fn site() -> String {
    std::env::var("MANIFEST_COMPAT_SITE").unwrap_or_else(|_| SITE.into())
}

fn curl() -> Command {
    let mut c = Command::new("curl");
    c.args(["-sS", "--connect-timeout", "4", "--max-time", "8", "-A", "manifest"]).stderr(Stdio::null());
    c
}

/// Sends what waits. Without a connection it waits on.
fn send() {
    let reports: Vec<Report> = lines(queue());
    if reports.is_empty() {
        return;
    }
    let body = serde_json::json!({ "v": 1, "reports": reports }).to_string();
    let sent = || {
        let mut child = curl()
            .args(["-H", "Content-Type: application/json", "--data-binary", "@-", "-o", "/dev/null", "-w", "%{http_code}"])
            .arg(site() + "/api/compat")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().ok()?;
        child.stdin.take()?.write_all(body.as_bytes()).ok()?;
        String::from_utf8(child.wait_with_output().ok()?.stdout).ok()
    };
    // What the server won't have now it won't have later either.
    if sent().is_some_and(|code| code.starts_with('2') || ["400", "413", "422"].contains(&code.as_str())) {
        let _ = fs::remove_file(queue());
    }
}

/// What others shared: for each app, how it went in each tier.
#[derive(Debug, Default, Deserialize)]
struct Others {
    v: u32,
    #[serde(default)]
    apps: BTreeMap<String, BTreeMap<Tier, Tally>>,
}

/// Gets the whole list, for all apps, if it's older than `age`: asking for one app would
/// say who has it.
fn refresh(age: Duration) {
    let path = others_file();
    let old = |p: &PathBuf| fs::metadata(p).and_then(|m| m.modified()).ok().and_then(|at| SystemTime::now().duration_since(at).ok()).is_none_or(|d| d >= age);
    if !old(&path) || fs::create_dir_all(path.parent().unwrap_or(&path)).is_err() {
        return;
    }
    let new = path.with_extension(format!("{}.new", std::process::id()));
    let got = curl().args(["-f", "--max-filesize", "4000000", "-o"]).arg(&new).arg(site() + "/compat.json").status();
    let fine = got.is_ok_and(|s| s.success()) && others_in(&fs::read_to_string(&new).unwrap_or_default()).is_some();
    let _ = if fine { fs::rename(&new, &path) } else { fs::remove_file(&new) };
}

fn others_in(text: &str) -> Option<Others> {
    serde_json::from_str(text).ok().filter(|o: &Others| o.v == 1)
}

/// How `app` went for others. Only those who share get this from the site.
pub fn others(app: &App) -> BTreeMap<Tier, Tally> {
    if sharing() != Some(true) {
        return BTreeMap::new();
    }
    refresh(Duration::from_secs(7 * 86400));
    let all = others_in(&fs::read_to_string(others_file()).unwrap_or_default()).unwrap_or_default();
    all.apps.get(&app.key()).cloned().unwrap_or_default()
}

/// The day it is, in UTC: `2026-12-31`.
fn today() -> String {
    day(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs() / 86400))
}

/// A day by how many there were since 1970. Pure — unit-tested.
fn day(since: u64) -> String {
    let leap = |y: u64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let (mut year, mut left) = (1970, since);
    while left >= 365 + u64::from(leap(year)) {
        left -= 365 + u64::from(leap(year));
        year += 1;
    }
    let mut month = 1;
    for days in [31, 28 + u64::from(leap(year)), 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if left < days {
            break;
        }
        left -= days;
        month += 1;
    }
    format!("{year}-{month:02}-{:02}", left + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MISSING: &str = "0024:err:module:import_dll Library VCRUNTIME140.dll (which is needed by L\"C:\\\\a.exe\") not found";
    const CRASH: &str = "wine: Unhandled page fault on read access to 0000000000000000 at address 0000000140001000 (thread 0024), starting debugger...";

    #[test]
    fn an_end_needs_a_reason_to_be_a_failure() {
        assert_eq!(ending(Some(0), 60, MISSING), Ending::Worked, "libraries it can do without are missing all the time");
        assert_eq!(ending(Some(53), 1, MISSING), Ending::Failed(Why::Missing("vcruntime140.dll".into())));
        assert_eq!(ending(Some(5), 90, CRASH), Ending::Failed(Why::Crashed));
        assert_eq!(ending(None, 2, CRASH), Ending::Failed(Why::Crashed));
        // Installers end like this when someone cancels them, or when it wants a restart.
        assert_eq!(ending(Some(194), 40, ""), Ending::Unclear);
        assert_eq!(ending(Some(0), 1, "fixme:whatever"), Ending::Unclear);
        assert_eq!(ending(Some(1), 1, "wine: Bad EXE format for C:\\a.exe."), Ending::NotAProgram);
        let driver = |name: &str| format!(r#"00a8:err:ntoskrnl:ZwLoadDriver failed to create driver L"\\Registry\\Machine\\System\\CurrentControlSet\\Services\\{name}": c0000142"#);
        assert_eq!(ending(Some(1), 1, &driver("vgk")), Ending::Failed(Why::Driver));
        // What GE-Proton 11 prints for every app without Bluetooth and with no screen.
        let always = driver("winebth") + "\nUnhandled exception in Xalia:\nSystem.ApplicationException: No displays available\n";
        assert_eq!(ending(Some(1), 1, &always), Ending::Unclear);
        assert_eq!(ending(Some(5), 1, &(always + CRASH)), Ending::Failed(Why::Crashed));
    }

    #[test]
    fn whats_missing_is_known_to_winetricks() {
        let fix = |dll: &str| Why::Missing(dll.into()).fix();
        assert_eq!((fix("vcruntime140_1.dll"), fix("MSVCP140.dll"), fix("d3dx9_43.dll")), (Some("vcrun2022"), Some("vcrun2022"), Some("d3dx9")));
        assert_eq!((fix("theirown.dll"), Why::Crashed.fix(), Why::Dotnet.fix()), (None, None, Some("dotnet48")));
        // Not a name, and it would end up in what's sent.
        assert_eq!(missing("import_dll Library C:\\Users\\ada\\x.dll (which is needed by x) not found"), None);
    }

    fn app(product: Option<&str>, file: &str, sha: &str) -> App {
        App { product: product.map(Into::into), file: file.into(), sha256: sha.into() }
    }

    fn outcome(app: &App) -> Outcome {
        Outcome { app: app.name().into(), sha256: app.sha256.clone(), tier: Tier::Wine, runner: "wine-10.0".into(), worked: false, said: true, why: Some(Why::Crashed), day: "2026-12-31".into() }
    }

    #[test]
    fn a_files_name_is_never_shared() {
        let named = app(Some("7-Zip"), "Ada Lovelace's copy", "ab");
        let sent = serde_json::to_string(&report(&named, &outcome(&named), "arch")).unwrap();
        assert!(sent.contains("7-Zip") && !sent.contains("Ada"), "{sent}");
        let unnamed = app(None, "Ada Lovelace's tool", "ab");
        assert_eq!(report(&unnamed, &outcome(&unnamed), "arch"), None);
        // Nor is a folder's, which is what a Proton of one's own is called by.
        let runner = |name: &str| report(&named, &Outcome { runner: name.into(), ..outcome(&named) }, "arch").unwrap().runner;
        for known in ["wine-10.0", "wine-11.0-rc2", "GE-Proton11-19", "GE-Proton11-19-x86_64", "UMU-Proton-9.0-3.2"] {
            assert_eq!(runner(known), known);
        }
        assert_eq!((runner("Adas-Own-Proton"), runner("GE-Proton11-19-ada"), runner("wine")), ("wine".into(), "wine".into(), "wine".into()));
        // All there is in one. A new one has to be in the question people are asked, and
        // in the site's privacy policy.
        let fields: Vec<String> = serde_json::to_value(report(&named, &outcome(&named), "arch")).unwrap().as_object().unwrap().keys().cloned().collect();
        assert_eq!(fields.iter().map(String::as_str).collect::<std::collections::BTreeSet<_>>(), ["app", "base", "day", "runner", "said", "sha256", "tier", "why", "worked"].into());
    }

    #[test]
    fn the_next_version_is_the_same_app_but_another_file() {
        let old = app(Some("7-Zip 23.01"), "7z2301", "aa");
        let new = app(Some("7-Zip 24.08"), "7z2408", "bb");
        let all = [outcome(&old), outcome(&app(None, "other", ""))];
        assert_eq!(seen_in(&all, &new).iter().map(|s| s.same_file).collect::<Vec<_>>(), [false]);
        assert_eq!(seen_in(&all, &old).iter().map(|s| s.same_file).collect::<Vec<_>>(), [true]);
        // Two that couldn't be read aren't the same file.
        assert!(seen_in(&all, &app(None, "third", "")).is_empty());
    }

    #[test]
    fn days_are_right() {
        assert_eq!((day(0), day(59), day(11016), day(20818)), ("1970-01-01".into(), "1970-03-01".into(), "2000-02-29".into(), "2026-12-31".into()));
    }

    #[test]
    fn what_others_shared_is_read() {
        let others = others_in(r#"{"v":1,"apps":{"7-zip":{"wine":{"worked":9,"failed":1}}}}"#).unwrap();
        assert_eq!(others.apps["7-zip"][&Tier::Wine], Tally { worked: 9, failed: 1 });
        assert!(others_in("<html>").is_none() && others_in(r#"{"v":2}"#).is_none());
    }
}
