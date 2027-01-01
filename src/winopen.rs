//! Opens a Windows program: `windows-install <file>`, for a file someone opened, and
//! `windows-app`, for the menu.
//!
//! A file is looked at first ([`crate::wincompat`]), and how it went before counts too
//! ([`crate::outcomes`]). Then there's one question, with the best answer first. If the
//! program fails, the next best is one click away, and if what's missing is known, so is
//! adding that. One that worked before opens the same way again, with no question.
//!
//! Wine and Proton each have their own prefix for an app. A prefix that one of them made
//! can break when the other one opens it.

use crate::exec::{quote, Ctx};
use crate::outcomes::{self, App, Ending, Why};
use crate::wincompat::{self, Tier};
use crate::{proton, windows};
use anyhow::{bail, Context, Result};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Instant;

/// How much of a file is searched for what's in it.
const HEAD: usize = 4 << 20;
/// How much of what a program printed is looked at: the end.
const LOG: u64 = 256 << 10;

/// What an app runs in.
#[derive(Debug, Clone)]
pub struct Place {
    /// Not [`Tier::Vm`]: that has a script of its own.
    pub tier: Tier,
    pub slug: String,
    pub proton: Option<String>,
    pub game: Option<String>,
}

impl Place {
    fn prefix(&self) -> PathBuf {
        home().join(".local/share/manifest-os").join(self.tier.id()).join(&self.slug)
    }

    fn log(&self) -> PathBuf {
        outcomes::dir().join(format!("{}-{}.log", self.slug, self.tier.id()))
    }

    fn command(&self) -> Command {
        let mut c = if self.tier == Tier::Proton {
            proton::command(&self.prefix(), self.proton.as_deref(), self.game.as_deref())
        } else {
            let mut c = Command::new("wine");
            c.env("WINEPREFIX", self.prefix());
            c
        };
        // Proton prints nothing by itself, and then nobody can say what went wrong.
        if std::env::var_os("WINEDEBUG").is_none() {
            c.env("WINEDEBUG", "fixme-all");
        }
        c
    }

    /// Runs it with all that's printed going to the log. Not through a pipe: Wine leaves
    /// programs behind that would hold one open.
    fn run(&self, args: &[&OsStr]) -> Result<Ended> {
        let path = self.log();
        fs::create_dir_all(outcomes::dir()).with_context(|| format!("could not write in {}", outcomes::dir().display()))?;
        let log = File::create(&path).with_context(|| format!("could not write {}", path.display()))?;
        let mut c = self.command();
        c.args(args).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        let since = Instant::now();
        let status = c.status().with_context(|| format!("could not start {}", self.tier.label()))?;
        let ended = Ended { code: status.code(), secs: since.elapsed().as_secs(), log: end_of(&path) };
        match proton::broke(&ended.log).filter(|_| self.tier == Tier::Proton) {
            Some(why) => bail!("Proton could not be started.\n\n{why}\n\nAll of it is in {}", path.display()),
            None => Ok(ended),
        }
    }

    /// Makes the prefix, if it isn't there. For Proton this is also when it's downloaded,
    /// so a failure here says nothing about the app.
    fn prepare(&self) -> Result<()> {
        let prefix = self.prefix();
        // Also for a prefix that's there: the version may be new in the manifest, or the
        // folder with all Protons was cleared.
        if self.tier == Tier::Proton {
            proton::get(self.proton.as_deref())?;
        }
        if prefix.join("system.reg").exists() {
            return Ok(());
        }
        fs::create_dir_all(&prefix).with_context(|| format!("could not write {}", prefix.display()))?;
        let ended = if self.tier == Tier::Proton {
            self.run(&[OsStr::new("")])?
        } else {
            self.run(&[OsStr::new("wineboot"), OsStr::new("-u")])?
        };
        if !prefix.join("system.reg").exists() {
            let last: Vec<&str> = ended.log.lines().rev().filter(|l| !l.trim().is_empty()).take(3).collect();
            bail!("{} could not be set up.\n\n{}\n\nAll of it is in {}", self.tier.label(), last.into_iter().rev().collect::<Vec<_>>().join("\n"), self.log().display());
        }
        Ok(())
    }

    /// Adds what winetricks calls `verb`.
    fn add(&self, verb: &str) -> Result<()> {
        let done = if self.tier == Tier::Proton {
            // It would wait for that with nothing to see.
            if proton::in_use(&self.prefix()) {
                bail!("Something of this app is still open. Close that first, and then try again: {verb} can only be added when nothing of it runs.");
            }
            self.run(&[OsStr::new("winetricks"), OsStr::new("-q"), OsStr::new(verb)])?.code == Some(0)
        } else {
            let line = format!("{} -q {} >/dev/null 2>&1", windows::WINETRICKS, quote(verb));
            Command::new("sh").args(["-c", &line]).env("WINEPREFIX", self.prefix()).status().is_ok_and(|s| s.success())
        };
        if !done {
            bail!("{verb} could not be added.");
        }
        Ok(())
    }

    /// Which Wine or Proton this is.
    fn runner(&self) -> String {
        if self.tier == Tier::Proton {
            return proton::used_in(&self.prefix()).or_else(|| self.proton.clone()).unwrap_or_else(|| "proton".into());
        }
        let out = Command::new("wine").arg("--version").stderr(Stdio::null()).output();
        let version = out.map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().next().unwrap_or_default().to_string()).unwrap_or_default();
        if proton::fine(&version) { version } else { "wine".into() }
    }
}

struct Ended {
    code: Option<i32>,
    secs: u64,
    log: String,
}

fn end_of(path: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(LOG)))?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        Ok(text)
    };
    String::from_utf8_lossy(&read().unwrap_or_default()).into_owned()
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

// ---- asking ----------------------------------------------------------------

/// Where someone can be asked something.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Screen {
    Window,
    Terminal,
    Nowhere,
}

fn screen() -> Screen {
    let on_path = |name: &str| std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|d| d.join(name).is_file());
    let display = ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|v| std::env::var_os(v).is_some_and(|d| !d.is_empty()));
    if display && on_path("zenity") {
        Screen::Window
    } else if std::io::stdin().is_terminal() {
        Screen::Terminal
    } else {
        Screen::Nowhere
    }
}

fn zenity(args: &[&str]) -> Command {
    let mut c = Command::new("zenity");
    c.args(args).arg("--title=Windows apps").stdin(Stdio::null()).stderr(Stdio::null());
    c
}

/// Which of these it is. `None` for neither, or when there's nobody to ask.
fn ask(text: &str, answers: &[&str]) -> Option<usize> {
    match screen() {
        Screen::Window => {
            let (first, more) = answers.split_first()?;
            let mut c = zenity(&["--question", "--no-markup", "--width=480", "--cancel-label=Close"]);
            c.arg(format!("--text={text}")).arg(format!("--ok-label={first}"));
            for one in more {
                c.arg(format!("--extra-button={one}"));
            }
            // An extra button says its name and ends like Close does.
            let out = c.output().ok()?;
            if out.status.success() {
                return Some(0);
            }
            let said = String::from_utf8_lossy(&out.stdout);
            answers.iter().position(|a| *a == said.trim())
        }
        Screen::Terminal => {
            println!("\n{text}\n");
            for (i, one) in answers.iter().enumerate() {
                println!("  {}) {one}", i + 1);
            }
            print!("\nWhich one? [1-{}, or Enter to close] ", answers.len());
            std::io::stdout().flush().ok()?;
            let mut line = String::new();
            std::io::stdin().lock().read_line(&mut line).ok()?;
            line.trim().parse::<usize>().ok()?.checked_sub(1).filter(|i| *i < answers.len())
        }
        Screen::Nowhere => None,
    }
}

fn tell(text: &str) {
    if screen() == Screen::Window {
        let _ = zenity(&["--error", "--no-markup", "--width=480"]).arg(format!("--text={text}")).status();
    } else {
        eprintln!("{text}");
    }
}

/// A window that's there for as long as something takes.
struct Busy(Option<Child>);

fn busy(text: &str) -> Busy {
    println!("{text}");
    let open = || {
        let mut c = zenity(&["--progress", "--pulsate", "--no-cancel", "--auto-close", "--width=460"]);
        c.arg(format!("--text={text}")).stdin(Stdio::piped()).stdout(Stdio::null()).spawn().ok()
    };
    Busy((screen() == Screen::Window).then(open).flatten())
}

impl Drop for Busy {
    fn drop(&mut self) {
        if let Some(window) = &mut self.0 {
            let _ = window.kill();
            let _ = window.wait();
        }
    }
}

// ---- a file someone opened -------------------------------------------------

/// What there is to know about a file, before it runs.
pub fn look(file: &Path) -> Result<(App, wincompat::Assessment)> {
    let stem = file.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let mut head = Vec::new();
    File::open(file).and_then(|f| f.take(HEAD as u64).read_to_end(&mut head)).with_context(|| format!("could not read {}", file.display()))?;
    let product = wincompat::product_name(&head);
    let sum = Command::new("sha256sum").arg("--").arg(file).stderr(Stdio::null()).output();
    // It starts with a backslash when the file's name has one in it.
    let sum = sum.map(|o| String::from_utf8_lossy(&o.stdout).trim_start_matches('\\').chars().take(64).collect::<String>()).unwrap_or_default();
    let sha256 = if sum.len() == 64 { sum } else { String::new() };
    let named = format!("{} {}", product.as_deref().unwrap_or_default(), file.file_name().unwrap_or_default().to_string_lossy());
    let a = wincompat::assess_bytes(&wincompat::assess(&named, None), &head);
    Ok((App { product, file: stem, sha256 }, a))
}

/// What to try a file in, and why.
pub fn advice(app: &App, a: &wincompat::Assessment) -> wincompat::Recommendation {
    let others = outcomes::others(app);
    wincompat::recommend(a, &outcomes::seen(app), &|tier| others.get(&tier).copied().unwrap_or_default())
}

/// `windows-install <file>`. What it returns is what to exit with.
pub fn open(file: &Path) -> Result<i32> {
    let file = &fs::canonicalize(file).with_context(|| format!("no such file: {}", file.display()))?;
    let (app, a) = look(file)?;
    let mut advice = advice(&app, &a);
    let mut tier = if advice.proven {
        println!("Opening it with {}, which worked before.", advice.tier().label());
        advice.tier()
    } else if screen() == Screen::Nowhere {
        // As good as it gets with nobody there. A VM is too much to start unasked.
        match advice.tier() {
            Tier::Vm => bail!("{} needs the Windows VM: {}", app.name(), a.reasons.join("; ")),
            tier => tier,
        }
    } else {
        match ask(&question(&app, &a, &advice), &advice.order.iter().map(|t| button(*t)).collect::<Vec<_>>()) {
            Some(i) => advice.order[i],
            None => return Ok(crate::android::SAID),
        }
    };
    let mut added = BTreeSet::new();
    loop {
        if tier == Tier::Vm {
            return in_vm(file);
        }
        let place = Place { tier, slug: windows::slug_of(&app.file), proton: None, game: None };
        if let Err(e) = set_up(&place) {
            tell(&format!("{e:#}"));
            return Ok(crate::android::SAID);
        }
        let shortcuts = shortcuts(&place);
        println!("Opening {} with {}...", app.name(), tier.label());
        let ended = match place.run(&arguments(file).iter().map(|s| s.as_os_str()).collect::<Vec<_>>()) {
            Ok(ended) => ended,
            Err(e) => {
                tell(&format!("{e:#}"));
                return Ok(crate::android::SAID);
            }
        };
        let why = match outcomes::ending(ended.code, ended.secs, &ended.log) {
            Ending::Worked => {
                note(&app, &place, true, false, None);
                return finish(&app, &place, &shortcuts);
            }
            Ending::NotAProgram => {
                tell(&format!("{} isn't a program for Windows on a PC, so it can't be opened here.", app.name()));
                return Ok(crate::android::SAID);
            }
            Ending::Failed(why) => {
                note(&app, &place, false, false, Some(why.clone()));
                why
            }
            Ending::Unclear => match ask(&format!("Did {} work?", app.name()), &["It worked", "It didn't"]) {
                Some(0) => {
                    note(&app, &place, true, true, None);
                    return finish(&app, &place, &shortcuts);
                }
                Some(_) => {
                    note(&app, &place, false, true, Some(Why::Said));
                    Why::Said
                }
                None if ended.code == Some(0) => return finish(&app, &place, &shortcuts),
                None => return Ok(if screen() == Screen::Nowhere { ended.code.unwrap_or(1) } else { crate::android::SAID }),
            },
        };
        offer_to_share();
        // The next best, by what's known now. What was tried just now isn't offered again.
        let this = tier;
        advice = self::advice(&app, &a);
        let next: Vec<Tier> = advice.order.iter().copied().filter(|t| *t != this).collect();
        let fix = why.fix().filter(|verb| !added.contains(*verb));
        let mut answers: Vec<&str> = next.iter().map(|t| button(*t)).collect();
        if fix.is_some() {
            answers.insert(0, "Add it and try again");
        }
        let text = format!("{} didn't work with {}.\n\n{}\n\nWhat it printed is in {}", app.name(), this.label(), why.text(), place.log().display());
        if screen() == Screen::Nowhere {
            bail!(text);
        }
        match (ask(&text, &answers), fix) {
            (None, _) => return Ok(crate::android::SAID),
            (Some(0), Some(verb)) => {
                added.insert(verb);
                let window = busy(&format!("Adding {verb}. This can take a few minutes."));
                let done = place.add(verb);
                drop(window);
                if let Err(e) = done {
                    tell(&format!("{e:#}"));
                }
            }
            (Some(i), fix) => tier = next[i - usize::from(fix.is_some())],
        }
    }
}

fn button(tier: Tier) -> &'static str {
    match tier {
        Tier::Wine => "Use Wine",
        Tier::Proton => "Use Proton",
        Tier::Vm => "Use the Windows VM",
    }
}

/// Pure — unit-tested.
fn question(app: &App, a: &wincompat::Assessment, advice: &wincompat::Recommendation) -> String {
    let best = advice.tier();
    let what = match best {
        Tier::Wine => "Wine runs it directly. That's the lightest, and enough for most tools.",
        Tier::Proton => "Proton is Wine with what games need. The first time, it downloads about 1 GB, and it takes 2.5 GB of disk.",
        Tier::Vm => "The VM is a real Windows. It takes several GB, and 20-40 minutes to set up once.",
    };
    let mut why = advice.why.clone();
    if !a.reasons.iter().any(|r| r.starts_with("no known blockers")) {
        why.splice(0..0, a.reasons.iter().cloned());
    }
    let why: String = why.iter().map(|w| format!("\n• {w}")).collect();
    let why = if why.is_empty() { why } else { format!("\n{why}") };
    format!("How do you want to open {}?\n\nRecommended: {}. {what}{why}\n\nWindows programs can read and change your files. Only open ones you trust.", app.name(), best.label())
}

/// What Wine is told to run. Pure — unit-tested.
fn arguments(file: &Path) -> Vec<std::ffi::OsString> {
    if file.extension().is_some_and(|e| e.eq_ignore_ascii_case("msi")) {
        // msiexec wants it as Windows would write it.
        let name = format!("Z:{}", file.display()).replace('/', "\\");
        return vec!["msiexec".into(), "/i".into(), name.into()];
    }
    vec![file.into()]
}

/// Installs what `place` needs, and makes its prefix.
fn set_up(place: &Place) -> Result<()> {
    let there = match place.tier {
        Tier::Proton => proton::there(),
        _ => Command::new("wine").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok(),
    };
    if !there {
        let _window = busy(&format!("Installing {}. This can take a few minutes.", place.tier.label()));
        windows::setup(place.tier == Tier::Proton, &Ctx::new(false))?;
    }
    let download = place.tier == Tier::Proton && proton::downloads(place.proton.as_deref());
    let _window = (download || !place.prefix().join("system.reg").exists()).then(|| {
        busy(match place.tier {
            Tier::Proton if download => "Getting Proton ready. The first time, it downloads about 1 GB, which can take a while.",
            Tier::Proton => "Getting Proton ready for this app...",
            _ => "Getting Wine ready for this app...",
        })
    });
    place.prepare()
}

fn in_vm(file: &Path) -> Result<i32> {
    let mut c = Command::new("sh");
    c.args(["-c", &crate::winapps::vm_run_script(), "windows-vm-run"]).arg(file);
    Ok(c.status().context("could not start the Windows VM")?.code().unwrap_or(1))
}

/// Not being able to note it is no reason to stop.
fn note(app: &App, place: &Place, worked: bool, said: bool, why: Option<Why>) {
    if let Err(e) = outcomes::note(app, place.tier, &place.runner(), worked, said, why) {
        eprintln!("  · {e:#}");
    }
}

/// Once, the first time something fails. Closing the window is a no.
fn offer_to_share() {
    if outcomes::sharing().is_some() || screen() == Screen::Nowhere {
        return;
    }
    let yes = ask(SHARE, &["Share", "Don't share"]) == Some(0);
    if let Err(e) = outcomes::share(yes) {
        eprintln!("  · {e:#}");
    }
}

pub const SHARE: &str = "Do you want to help others find out what works?\n\n\
From now on, this would send to manifestengine.org how each Windows app went: the app's name \
and version as its maker wrote it, the file's checksum, whether Wine or Proton ran it and which \
version, whether it worked or what was missing, your distro, and the day. In return you get \
what others found.\n\n\
Names of your files, your name and anything that identifies this computer aren't sent. As with \
any website, the server sees your internet address, and it doesn't keep that.\n\n\
You can change this at any time with: manifest compat share off";

fn finish(app: &App, place: &Place, before: &BTreeSet<PathBuf>) -> Result<i32> {
    if place.tier == Tier::Proton {
        // Wine puts what was installed in the menu by itself, and Proton doesn't.
        for name in add_to_menu(place, before)? {
            println!("Added to your apps: {name}");
        }
    }
    println!("{} has closed. It's installed in {}", app.name(), place.prefix().display());
    Ok(0)
}

// ---- the menu --------------------------------------------------------------

/// `windows-app`: opens an app that's installed. `program` is its path on C:.
pub fn launch(place: &Place, program: &str, args: &[String]) -> Result<i32> {
    let prefix = place.prefix();
    if !prefix.is_dir() {
        let text = format!("There's nothing installed for '{}'. Open its installer again, or install the manifest it's from again.", place.slug);
        tell(&text);
        bail!(text);
    }
    let file = prefix.join("drive_c").join(program);
    if let Err(e) = set_up(place) {
        tell(&format!("{e:#}"));
        return Ok(1);
    }
    let all: Vec<&OsStr> = std::iter::once(file.as_os_str()).chain(args.iter().map(OsStr::new)).collect();
    let ended = match place.run(&all) {
        Ok(ended) => ended,
        Err(e) => {
            tell(&format!("{e:#}"));
            return Ok(1);
        }
    };
    let ending = outcomes::ending(ended.code, ended.secs, &ended.log);
    // Whoever closed an app doesn't want to be asked how it was. Only what's clear counts.
    let (worked, why) = match ending {
        Ending::Worked => (true, None),
        Ending::Failed(why) => (false, Some(why)),
        Ending::Unclear | Ending::NotAProgram => return Ok(ended.code.unwrap_or(1)),
    };
    let Ok((app, _)) = look(&file) else { return Ok(ended.code.unwrap_or(1)) };
    note(&app, place, worked, false, why.clone());
    let Some(why) = why else { return Ok(0) };
    offer_to_share();
    let text = format!("{} didn't work with {}.\n\n{}\n\nTo try it another way, open its installer again. What it printed is in {}", app.name(), place.tier.label(), why.text(), place.log().display());
    match why.fix() {
        Some(verb) if ask(&text, &["Add it"]) == Some(0) => {
            let window = busy(&format!("Adding {verb}. This can take a few minutes."));
            let done = place.add(verb);
            drop(window);
            if let Err(e) = done {
                tell(&format!("{e:#}"));
            }
        }
        Some(_) => {}
        None => tell(&text),
    }
    Ok(ended.code.unwrap_or(1))
}

/// The shortcuts there are in a prefix's Start menu and on its desktop.
fn shortcuts(place: &Place) -> BTreeSet<PathBuf> {
    let c = place.prefix().join("drive_c");
    let mut from = vec![c.join("ProgramData/Microsoft/Windows/Start Menu")];
    for user in fs::read_dir(c.join("users")).into_iter().flatten().flatten() {
        // A link leads out of the prefix, to someone's own folders.
        if user.file_type().is_ok_and(|t| t.is_dir()) {
            from.push(user.path().join("AppData/Roaming/Microsoft/Windows/Start Menu"));
            let desktop = user.path().join("Desktop");
            if fs::symlink_metadata(&desktop).is_ok_and(|m| m.is_dir()) {
                from.push(desktop);
            }
        }
    }
    let mut found = BTreeSet::new();
    while let Some(dir) = from.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                from.push(path);
            } else if path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) {
                found.insert(path);
            }
        }
    }
    found
}

/// Menu entries for the shortcuts that weren't there `before`. The names of what was added.
fn add_to_menu(place: &Place, before: &BTreeSet<PathBuf>) -> Result<Vec<String>> {
    let menu = home().join(".local/share/applications");
    let mut added = Vec::new();
    for link in shortcuts(place).difference(before) {
        let name = link.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let Some(program) = fs::read(link).ok().and_then(|b| target(&b)) else { continue };
        if !belongs(&name, &program) || added.contains(&name) {
            continue;
        }
        fs::create_dir_all(&menu)?;
        let file = menu.join(format!("manifest-proton-{}-{}.desktop", place.slug, windows::slug_of(&name)));
        fs::write(&file, windows::desktop_entry(&name, place, &program)).with_context(|| format!("could not write {}", file.display()))?;
        added.push(name);
    }
    if !added.is_empty() {
        let _ = Command::new("update-desktop-database").arg(&menu).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    Ok(added)
}

/// Whether a shortcut is an app, and not its uninstaller or its manual. Pure.
fn belongs(name: &str, program: &str) -> bool {
    let name = name.to_lowercase();
    let program = program.to_lowercase();
    program.ends_with(".exe") && !program.contains("unins") && !["uninstall", "readme", "website", "help", "manual", "release notes"].iter().any(|w| name.contains(w))
}

/// Where a Windows shortcut leads, on C: and with `/`. Pure — unit-tested.
///
/// The format is [MS-SHLLINK]: a header of 76 bytes, a list of IDs, and then the path.
fn target(link: &[u8]) -> Option<String> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(link.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(link.get(at..at.checked_add(4)?)?.try_into().ok()?));
    let (has_ids, has_path) = (1, 2);
    if u32_at(0)? != 76 {
        return None;
    }
    let flags = u32_at(20)?;
    if flags & has_path == 0 {
        return None;
    }
    let mut at = 76;
    if flags & has_ids != 0 {
        at += 2 + usize::from(u16_at(at)?);
    }
    // On a disk of this computer, not on a network.
    if u32_at(at + 8)? & 1 == 0 {
        return None;
    }
    let path = if u32_at(at + 4)? >= 36 {
        let from = link.get(at.checked_add(u32_at(at + 28)? as usize)?..)?;
        let units: Vec<u16> = from.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|u| *u != 0).collect();
        String::from_utf16(&units).ok()?
    } else {
        let from = link.get(at.checked_add(u32_at(at + 16)? as usize)?..)?;
        String::from_utf8(from.split(|b| *b == 0).next()?.to_vec()).ok()?
    };
    let rest = path.strip_prefix("C:\\").or_else(|| path.strip_prefix("c:\\"))?;
    let inside = !rest.is_empty() && !rest.split('\\').any(|p| p == "..") && !rest.chars().any(char::is_control);
    inside.then(|| rest.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A shortcut as Wine writes it, or as Windows does with `wide`.
    fn link(path: &str, wide: bool) -> Vec<u8> {
        let mut b = vec![0u8; 76];
        b[0] = 76;
        b[20] = 3;
        b.extend([4, 0, 9, 9, 0, 0]);
        let header: u32 = if wide { 36 } else { 28 };
        let mut info = vec![0u8; header as usize];
        info[4..8].copy_from_slice(&header.to_le_bytes());
        info[8] = 1;
        info[16..20].copy_from_slice(&header.to_le_bytes());
        if wide {
            let at = header + 4;
            info[28..32].copy_from_slice(&at.to_le_bytes());
            info.extend(b"bad\0");
            info.extend(path.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
        } else {
            info.extend(path.bytes().chain([0]));
        }
        let length = (info.len() as u32).to_le_bytes();
        info[..4].copy_from_slice(&length);
        b.extend(info);
        b
    }

    #[test]
    fn shortcuts_lead_to_their_programs() {
        assert_eq!(target(&link("C:\\Program Files\\7-Zip\\7zFM.exe", false)).as_deref(), Some("Program Files/7-Zip/7zFM.exe"));
        assert_eq!(target(&link("C:\\Jeux\\Été.exe", true)).as_deref(), Some("Jeux/Été.exe"));
        for bad in ["D:\\x.exe", "C:\\..\\..\\x.exe", "C:\\a\nExec=x.exe", ""] {
            assert_eq!(target(&link(bad, false)), None, "{bad}");
        }
        // Cut off anywhere, it's no shortcut, and no crash either.
        let whole = link("C:\\a.exe", false);
        for n in 0..90 {
            assert_eq!(target(&whole[..n]), None);
        }
        assert_eq!(target(&[0xff; 200]), None);
    }

    #[test]
    fn only_apps_get_into_the_menu() {
        assert!(belongs("7-Zip File Manager", "Program Files/7-Zip/7zFM.exe"));
        assert!(!belongs("7-Zip Help", "Program Files/7-Zip/7-zip.chm"));
        assert!(!belongs("Uninstall Fun", "Fun/fun.exe") && !belongs("Fun", "Fun/unins000.exe"));
    }

    #[test]
    fn packages_are_opened_by_their_installer() {
        assert_eq!(arguments(Path::new("/home/a/My App.MSI")), ["msiexec", "/i", "Z:\\home\\a\\My App.MSI"]);
        assert_eq!(arguments(Path::new("/home/a/x.exe")), ["/home/a/x.exe"]);
    }

    #[test]
    fn the_question_says_what_and_why() {
        let app = App { product: Some("Fun & Games".into()), file: "setup".into(), sha256: String::new() };
        let a = wincompat::assess("Epic Games Launcher", None);
        let q = question(&app, &a, &wincompat::recommend(&a, &[], &|_| Default::default()));
        assert!(q.contains("open Fun & Games?") && q.contains("Recommended: Proton") && !q.contains("no known blockers"), "{q}");
    }

    #[test]
    fn whoever_is_asked_to_share_is_told_all_of_it() {
        for what in ["name", "checksum", "version", "worked", "missing", "distro", "day", "internet address", "manifestengine.org", "share off"] {
            assert!(SHARE.contains(what), "{what}");
        }
    }
}
