//! Opens Windows apps through one connection that all of them share.
//!
//! A Windows for one user has room for one session, and every connection asks for one. A
//! connection for each app, and more for settings and for the list of apps, kept taking it
//! from each other: that's where the sign-in screens, desktops and terminals came from that
//! opened along with an app. So there's one, which always starts the same helper, unseen
//! (`winlink/agent.cs`, built inside Windows). It opens what's asked for, and FreeRDP shows
//! each window of that session as a window of its own.
//!
//! The two talk through files in the VM's folder, which Windows sees as `\\host.lan\Data`.
//! Not as `Z:`: that one is only there once Windows has shown a desktop.
use anyhow::{bail, Context, Result};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

const AGENT: &str = include_str!("winlink/agent.cs");
const START: &str = include_str!("winlink/start.ps1");
const APPS: &str = include_str!("winlink/apps.ps1");

/// [`dir`] as Windows sees it.
const GUEST_DIR: &str = r"\\host.lan\Data\.local\share\manifest-os\windows-vm\link";

/// What `manifest __winlink open` ends with when Windows didn't respond at all.
pub const NO_ANSWER: i32 = 3;

/// How an app went.
#[derive(Debug, PartialEq)]
pub enum Ending {
    Closed,
    /// Windows couldn't open it, and said this.
    Failed(String),
    NoAnswer,
}

fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

fn vm_dir() -> PathBuf {
    home().join(".local/share/manifest-os/windows-vm")
}

/// Where requests, answers and what Windows runs are.
pub fn dir() -> PathBuf {
    vm_dir().join("link")
}

fn log_file() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from);
    state.unwrap_or_else(|| home().join(".local/state")).join("windows-vm-freerdp.log")
}

/// A setting of `winapps.conf`, which is written as shell. Pure — unit-tested.
fn setting(conf: &str, name: &str) -> Option<String> {
    let line = conf.lines().find_map(|l| l.trim().strip_prefix(name)?.strip_prefix('='))?;
    let value = line.trim().trim_matches('"');
    (!value.is_empty()).then(|| value.to_string())
}

/// What FreeRDP is started with, a line for each. It reads them from its input: a command
/// line, with the password in it, is there for every program to see. Pure — unit-tested.
/// `scale` is in percent.
fn client_args(conf: &str, scale: u32) -> Option<String> {
    let user = setting(conf, "RDP_USER")?;
    let pass = setting(conf, "RDP_PASS")?;
    let address = setting(conf, "RDP_IP").unwrap_or_else(|| "127.0.0.1".into());
    // For Store apps there are only these three.
    let (scale, device) = match scale.clamp(100, 500) {
        s @ 100..=119 => (s, 100),
        s @ 120..=159 => (s, 140),
        s => (s, 180),
    };
    Some(format!(
        "/v:{address}:3389\n/u:{user}\n/p:{pass}\n/cert:ignore\n\
         /app:program:C:\\Windows\\System32\\conhost.exe,cmd:--headless powershell -NoProfile \
         -ExecutionPolicy Bypass -File {GUEST_DIR}\\start.ps1\n\
         /scale-desktop:{scale}\n/scale-device:{device}\n+auto-reconnect\n/dynamic-resolution\n+clipboard\n/sound\n/log-level:ERROR\n"
    ))
}

/// The scripts Windows runs, into the folder it reads them from.
fn write_scripts(dir: &Path) -> Result<()> {
    for sub in ["in", "out"] {
        fs::create_dir_all(dir.join(sub)).with_context(|| format!("could not write in {}", dir.display()))?;
    }
    let start = START
        .replace("#VERSION#", crate::winapps::GUEST_POLICY_VERSION)
        .replace("#POLICY#", &crate::winapps::guest_policy_ps1());
    for (name, text) in [("agent.cs", AGENT), ("start.ps1", &start), ("apps.ps1", APPS)] {
        write_if_changed(&dir.join(name), text)?;
    }
    // Windows grows C: to it, see start.ps1.
    let compose = fs::read_to_string(vm_dir().join("compose.yaml")).unwrap_or_default();
    let size = compose.lines().find_map(|l| l.trim().strip_prefix("DISK_SIZE:")).unwrap_or_default();
    write_if_changed(&dir.join("disk"), size.trim().trim_matches('"'))
}

fn write_if_changed(path: &Path, text: &str) -> Result<()> {
    if fs::read_to_string(path).is_ok_and(|old| old == text) {
        return Ok(());
    }
    fs::write(path, text).with_context(|| format!("could not write {}", path.display()))
}

/// The lock whoever holds the connection has for as long as it lasts, if it's free.
fn lock(dir: &Path) -> Result<Option<File>> {
    let path = dir.join("lock");
    let file = File::options().create(true).truncate(false).read(true).write(true).open(&path)
        .with_context(|| format!("could not write {}", path.display()))?;
    let got = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
    Ok(got.then_some(file))
}

fn connected(dir: &Path) -> bool {
    matches!(lock(dir), Ok(None))
}

/// Which connection there is, and which session of Windows. A new one has none of the
/// windows of the last, and can come so soon after it that there never seems to be none.
fn which(dir: &Path) -> (String, String) {
    let read = |name| fs::read_to_string(dir.join(name)).unwrap_or_default().trim().to_string();
    (read("lock"), read("alive"))
}

/// Whether `now` is another connection or session than `then`. Neither is known for a
/// moment when a connection begins. Pure.
fn replaced(then: &(String, String), now: &(String, String)) -> bool {
    let differs = |a: &str, b: &str| !a.is_empty() && !b.is_empty() && a != b;
    differs(&then.0, &now.0) || differs(&then.1, &now.1)
}

/// Ends a connection nothing comes through any more. Only one that still has the lock.
fn hang_up(dir: &Path) {
    if !connected(dir) {
        return;
    }
    if let Some(pid) = fs::read_to_string(dir.join("lock")).ok().and_then(|p| p.trim().parse::<i32>().ok()).filter(|p| *p > 1) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

fn age(path: &Path) -> Option<Duration> {
    SystemTime::now().duration_since(fs::metadata(path).ok()?.modified().ok()?).ok()
}

fn have(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

fn client() -> Option<&'static str> {
    ["xfreerdp3", "xfreerdp"].into_iter().find(|c| have(c))
}

/// Holds the connection: `manifest __winlink serve`. Lasts until Windows signs out, which
/// the helper does once no window has been open for a while.
pub fn serve() -> Result<()> {
    let dir = dir();
    fs::create_dir_all(&dir)?;
    // Someone who only looks whether it's taken has it for a moment.
    let begun = Instant::now();
    let mut held = loop {
        match lock(&dir)? {
            Some(file) => break file,
            None if begun.elapsed() > Duration::from_secs(1) => return Ok(()),
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    };
    held.set_len(0)?;
    write!(held, "{}", std::process::id())?;

    write_scripts(&dir)?;
    let _ = fs::create_dir_all(home().join("Windows Transfer"));
    let _ = fs::remove_file(dir.join("alive"));
    for old in fs::read_dir(dir.join("out"))?.flatten() {
        let _ = fs::remove_file(old.path());
    }
    // What was asked for just now is for this connection. The rest nobody waits for any more.
    for old in fs::read_dir(dir.join("in"))?.flatten() {
        let name = old.file_name().to_string_lossy().into_owned();
        if ["over-", "focus-", "size-"].iter().any(|n| name.starts_with(n)) || age(&old.path()).is_none_or(|a| a > Duration::from_secs(120)) {
            let _ = fs::remove_file(old.path());
        }
    }

    let conf = fs::read_to_string(home().join(".config/winapps/winapps.conf")).context("the Windows VM isn't set up")?;
    let args = client_args(&conf, crate::winfocus::scale().unwrap_or(100)).context("winapps.conf has no user or password for Windows")?;
    let program = client().context("FreeRDP isn't installed")?;
    let requests = dir.join("in");
    std::thread::spawn(move || crate::winfocus::follow(&requests));
    let changed = dir.join("menu");
    let _ = fs::remove_file(&changed);
    std::thread::spawn(move || follow_menu(&changed));

    // A client that crashed takes every window with it, but only here: connecting again
    // brings them back. Not when Windows ended it, or somebody signed in on its own screen.
    for _ in 0..4 {
        let begun = Instant::now();
        let status = connect(program, &args)?.wait()?;
        let ended = status.code().is_some_and(|c| c < 128) || !dir.join("alive").exists();
        if ended || begun.elapsed() < Duration::from_secs(10) {
            break;
        }
    }
    let _ = fs::remove_file(dir.join("alive"));
    Ok(())
}

/// Keeps the menu here up to date with the one in Windows, which the helper writes `changed`
/// for. An installer takes a moment to put all of it there.
fn follow_menu(changed: &Path) {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        if age(changed).is_some_and(|a| a > Duration::from_secs(3)) {
            let _ = fs::remove_file(changed);
            let _ = crate::winapps::refresh_app_launchers();
        }
    }
}

fn connect(program: &str, args: &str) -> Result<std::process::Child> {
    let log = open_log(&log_file())?;
    let mut command = Command::new(program);
    command.arg("/args-from:stdin").stdin(Stdio::piped()).stdout(log.try_clone()?).stderr(log);
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = command.spawn().with_context(|| format!("could not start {program}"))?;
    child.stdin.take().context("no way to talk to FreeRDP")?.write_all(args.as_bytes())?;
    Ok(child)
}

/// Opens the client's log, short enough and without the password older versions put in it.
fn open_log(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut old = Vec::new();
    if let Ok(mut file) = File::open(path) {
        file.read_to_end(&mut old)?;
    }
    let text = String::from_utf8_lossy(&old);
    if old.len() > 512 * 1024 || text.contains(" /p:") {
        fs::write(path, tidy(&text))?;
    }
    let mut file = File::options().create(true).append(true).open(path)?;
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_secs();
    writeln!(file, "--- {}", crate::exec::clock(now as i64, false, c"%F %T"))?;
    Ok(file)
}

/// The last quarter megabyte of a log, without passwords. Pure — unit-tested.
fn tidy(log: &str) -> String {
    let mut from = log.len().saturating_sub(256 * 1024);
    while !log.is_char_boundary(from) {
        from += 1;
    }
    let hidden = |line: &str| match line.split_once(" /p:") {
        Some((before, after)) => format!("{before} /p:...{}", after.find(" /").map_or("", |i| &after[i..])),
        None => line.to_string(),
    };
    log[from..].lines().map(|l| hidden(l) + "\n").collect()
}

/// Starts [`serve`] on its own, so the connection outlasts the app it was made for.
fn start_serving() -> Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["__winlink", "serve"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = command.spawn().context("could not start the connection to Windows")?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// How long to wait for what.
struct Patience {
    /// For Windows to take the request.
    answer: Duration,
    /// Without a sign of life, before the connection is made anew.
    silence: Duration,
    /// Before saying that it takes a while.
    window: Duration,
}

const PATIENCE: Patience =
    Patience { answer: Duration::from_secs(90), silence: Duration::from_secs(25), window: Duration::from_secs(3) };

/// Asks Windows for something and waits until that's over.
fn ask(dir: &Path, what: &str, patience: &Patience, connect: &dyn Fn() -> Result<()>, slow: &dyn Fn()) -> Result<Ending> {
    for sub in ["in", "out"] {
        fs::create_dir_all(dir.join(sub)).with_context(|| format!("could not write in {}", dir.display()))?;
    }
    // Never the same name twice: Windows can still have the old file in mind.
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let id = format!("{now}-{}", std::process::id());
    let (request, answer) = (dir.join("in").join(&id), dir.join("out").join(&id));
    let draft = dir.join("in").join(format!(".{id}"));
    fs::write(&draft, what)?;
    fs::rename(&draft, &request)?;

    let begun = Instant::now();
    let (mut tries, mut tried, mut taken, mut told) = (0, begun, false, false);
    let mut through = (String::new(), String::new());
    let end = loop {
        let said = fs::read_to_string(&answer).unwrap_or_default();
        let said = said.trim();
        if said == "closed" {
            break Ending::Closed;
        }
        if let Some(why) = said.strip_prefix("error ") {
            break Ending::Failed(why.to_string());
        }
        taken |= !said.is_empty();
        if !told && said != "shown" && begun.elapsed() > patience.window {
            told = true;
            slow();
        }
        let up = connected(dir);
        if taken {
            let now = which(dir);
            if replaced(&through, &now) {
                break Ending::Closed;
            }
            if through.0.is_empty() {
                through.0 = now.0;
            }
            if through.1.is_empty() {
                through.1 = now.1;
            }
        }
        if taken && !up {
            // Signed out, or Windows went away, and its windows with it.
            break Ending::Closed;
        }
        if !taken {
            if begun.elapsed() > patience.answer {
                break Ending::NoAnswer;
            }
            let quiet = age(&dir.join("alive")).is_none_or(|a| a > Duration::from_secs(15));
            if up && quiet && tried.elapsed() > patience.silence {
                hang_up(dir);
            } else if !up && (tries == 0 || tried.elapsed() > Duration::from_secs(3)) {
                if tries == 3 {
                    break Ending::NoAnswer;
                }
                tries += 1;
                tried = Instant::now();
                connect()?;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = fs::remove_file(request);
    let _ = fs::remove_file(answer);
    Ok(end)
}

/// Whether windows can be shown here at all. Restarting Windows wouldn't help with this.
fn check() -> Result<()> {
    if client().is_none() {
        bail!("FreeRDP isn't installed, and it's what shows the windows. Install it with your package manager.");
    }
    if x11rb::connect(None).is_err() {
        bail!(
            "Windows apps need an X display, and there's none here. On niri and other compositors \
             without one of their own, install xwayland-satellite and log in again."
        );
    }
    Ok(())
}

/// Says something in passing, in place of what the launcher said if that's still there.
pub fn notify(text: &str) {
    if have("notify-send") {
        let _ = Command::new("notify-send")
            .args(["-a", "Windows", "-t", "6000", "-h", "string:x-canonical-private-synchronous:manifest-windows"])
            .args(["--", "Windows", text])
            .stderr(Stdio::null())
            .status();
    }
}

/// Holds a lock by this name until it's dropped, after waiting for whoever has it.
pub fn turn(name: &str) -> Result<File> {
    let path = dir().join(name);
    fs::create_dir_all(dir())?;
    let file = File::options().create(true).truncate(false).write(true).open(&path)
        .with_context(|| format!("could not write {}", path.display()))?;
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    Ok(file)
}

/// Opens an app and waits until it's closed: `manifest __winlink open 'C:\...\App.exe'`.
pub fn open(path: &str) -> Result<Ending> {
    check()?;
    let name = path.rsplit('\\').next().unwrap_or(path);
    let slow = || {
        if unsafe { libc::isatty(0) } == 0 {
            notify(&format!("Opening {name}..."));
        }
    };
    ask(&dir(), path, &PATIENCE, &start_serving, &slow)
}

/// Runs a script from [`dir`] inside Windows, unseen, and waits for it.
pub fn run(script: &str) -> Result<()> {
    check()?;
    match ask(&dir(), &format!("!run {script}"), &PATIENCE, &start_serving, &|| ())? {
        Ending::Closed => Ok(()),
        Ending::Failed(why) => bail!("Windows couldn't run {script}: {why}"),
        Ending::NoAnswer => bail!("Windows doesn't answer"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUICK: Patience =
        Patience { answer: Duration::from_millis(1500), silence: Duration::from_millis(400), window: Duration::from_millis(200) };

    /// A stand-in for Windows: holds the lock, takes the first request it finds and says
    /// these things about it, then hangs up.
    fn windows(dir: &Path, says: &'static [&'static str]) -> std::thread::JoinHandle<String> {
        let (dir, held) = (dir.to_path_buf(), lock(dir).unwrap());
        std::thread::spawn(move || loop {
            let _held = &held;
            let found = fs::read_dir(dir.join("in")).unwrap().flatten().find(|f| !f.file_name().to_string_lossy().starts_with('.'));
            if let Some(f) = found {
                let asked = fs::read_to_string(f.path()).unwrap();
                fs::remove_file(f.path()).unwrap();
                for s in says {
                    fs::write(dir.join("out").join(f.file_name()), s).unwrap();
                    std::thread::sleep(Duration::from_millis(150));
                }
                return asked;
            }
            std::thread::sleep(Duration::from_millis(10));
        })
    }

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("manifest-winlink-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_app_goes_through_one_connection_and_ends_the_way_windows_says() {
        for (name, says, end) in [
            ("closes", &["started\n", "shown\n", "closed\r\n"][..], Ending::Closed),
            ("fails", &["error no such file\n"], Ending::Failed("no such file".into())),
            // Windows went away with the app open.
            ("gone", &["shown\n"], Ending::Closed),
        ] {
            let dir = folder(name);
            let windows_of = std::cell::RefCell::new(Vec::new());
            let connect = || {
                windows_of.borrow_mut().push(windows(&dir, says));
                Ok(())
            };
            assert_eq!(ask(&dir, r"C:\App.exe", &QUICK, &connect, &|| ()).unwrap(), end, "{name}");
            let all = windows_of.into_inner();
            assert_eq!(all.len(), 1, "{name}: connected once");
            assert_eq!(all.into_iter().next().unwrap().join().unwrap(), r"C:\App.exe", "{name}");
            assert_eq!(fs::read_dir(dir.join("in")).unwrap().count(), 0, "{name}: nothing left to open later");
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_connection_that_is_there_is_used() {
        let dir = folder("second");
        for sub in ["in", "out"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let one = windows(&dir, &["shown", "closed"]);
        let end = ask(&dir, "x", &QUICK, &|| panic!("a second connection takes Windows from the first"), &|| ());
        assert_eq!(end.unwrap(), Ending::Closed);
        one.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_app_is_over_when_another_connection_took_the_place_of_its_own() {
        let dir = folder("replaced");
        let held = lock(&dir).unwrap();
        fs::write(dir.join("lock"), "1").unwrap();
        let other = dir.clone();
        let windows = std::thread::spawn(move || {
            let _held = held;
            let request = loop {
                let found = fs::read_dir(other.join("in")).into_iter().flatten().flatten().find(|f| !f.file_name().to_string_lossy().starts_with('.'));
                if let Some(f) = found {
                    break f;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            fs::write(other.join("out").join(request.file_name()), "shown").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            fs::write(other.join("lock"), "2").unwrap();
            std::thread::sleep(Duration::from_millis(1200));
        });
        let begun = Instant::now();
        assert_eq!(ask(&dir, "x", &QUICK, &|| panic!("there is one"), &|| ()).unwrap(), Ending::Closed);
        assert!(begun.elapsed() < Duration::from_millis(1200), "without the lock ever having been free");
        windows.join().unwrap();
        fs::remove_dir_all(&dir).unwrap();

        let of = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert!(replaced(&of("1", "5"), &of("1", "6")) && !replaced(&of("1", "5"), &of("1", "")));
    }

    #[test]
    fn a_windows_that_never_answers_is_given_up_on() {
        let dir = folder("silent");
        let (tries, told) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
        let connect = || {
            tries.set(tries.get() + 1);
            Ok(())
        };
        assert_eq!(ask(&dir, "x", &QUICK, &connect, &|| told.set(told.get() + 1)).unwrap(), Ending::NoAnswer);
        assert_eq!((tries.get(), told.get()), (1, 1), "and it says once that it takes a while");
        assert_eq!(fs::read_dir(dir.join("in")).unwrap().count(), 0, "it doesn't open much later after all");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_client_gets_one_unseen_program_and_no_desktop() {
        let vm = crate::manifest::WindowsVm::default();
        let args = client_args(&crate::winapps::winapps_conf(&vm, "s3cret"), 175).unwrap();
        assert!(args.contains("\n/scale-desktop:175\n/scale-device:180\n"), "{args}");
        assert!(args.lines().any(|l| l == "/p:s3cret") && args.lines().any(|l| l == "/v:127.0.0.1:3389"), "{args}");
        let app = args.lines().find(|l| l.starts_with("/app:")).unwrap();
        assert!(app.contains("conhost.exe,cmd:--headless "), "no terminal: {app}");
        assert!(app.ends_with(r"\link\start.ps1") && !app.contains("Z:"), "{app}");
        assert_eq!(app.matches(',').count(), 1, "FreeRDP takes a comma for the next setting: {app}");
        assert!(!args.contains("/shell"), "{args}");
        assert_eq!(client_args("RDP_USER=\"a\"\nRDP_PASS=\"\"\n", 100), None);
    }

    #[test]
    fn a_password_doesnt_stay_in_the_log() {
        let log = "--- 1\n    args: /cert:ignore /u:manifest /p:a b\"c /v:127.0.0.1\nplain\n    args: /p:x\n";
        let tidied = tidy(log);
        assert_eq!(tidied, "--- 1\n    args: /cert:ignore /u:manifest /p:... /v:127.0.0.1\nplain\n    args: /p:...\n");
        assert!(tidy(&"é".repeat(300 * 1024)).len() <= 256 * 1024 + 1);
    }

    /// There's no Windows here to try these on, so at least they have to be whole.
    #[test]
    fn what_windows_runs_is_whole() {
        let dir = folder("scripts");
        write_scripts(&dir).unwrap();
        for name in ["agent.cs", "start.ps1", "apps.ps1"] {
            let text = fs::read_to_string(dir.join(name)).unwrap();
            assert!(!text.contains("#POLICY#") && !text.contains("#VERSION#"), "{name}");
            // Without comments, or one that takes the end of a line with it goes unnoticed.
            let mark = if name.ends_with(".cs") { " // " } else { " # " };
            let code: String = text.lines().map(|l| l.split(mark).next().unwrap_or_default().to_string() + "\n").collect();
            for (open, close) in [('{', '}'), ('(', ')')] {
                assert_eq!(code.matches(open).count(), code.matches(close).count(), "{name}: {open}{close}");
            }
            assert!(!text.contains("Z:\\"), "{name}: Z: isn't there without a desktop");
        }
        let start = fs::read_to_string(dir.join("start.ps1")).unwrap();
        assert!(start.contains("DisableLocalMachineRun") && start.contains("AutoAdminLogon"), "{start}");
        fs::remove_dir_all(&dir).unwrap();
    }
}
