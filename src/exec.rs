//! Thin wrapper around running external commands, with a `--dry-run` mode.
//!
//! In dry-run, every command is printed but nothing executes — this is how you
//! safely preview an install on any machine (including non-Arch dev boxes).
//!
//! Privilege model: the install is run by a normal user who has `sudo`.
//!   - `run`   — user-level (git clone, makepkg, paru)
//!   - `sudo`  — root (pacman, editing /etc/pacman.conf)
//!   - paru and makepkg must NEVER run as root, so they go through `run`.

use crate::base::Base;
use anyhow::{bail, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// `sudo`, plus `-A` when there is no terminal to type a password into.
///
/// Everything launched from a file manager or a .desktop entry (opening an .apk
/// offers to run `manifest android`, for one) runs with no controlling terminal.
/// A plain `sudo` there cannot prompt at all — it exits immediately with
/// "sudo: a password is required", which reads like the password was wrong when
/// nothing ever asked for it. With `SUDO_ASKPASS` set (the GUI wrapper points it
/// at `manifest-askpass`), `-A` puts that prompt in a dialog instead.
///
/// The gate is `/dev/tty`, not `isatty(stdin)`: a terminal run with its output
/// redirected still has a tty for sudo to prompt on, and must keep doing so.
fn sudo_command() -> Command {
    let mut c = Command::new("sudo");
    if std::env::var_os("SUDO_ASKPASS").is_some() && std::fs::File::open("/dev/tty").is_err() {
        c.arg("-A");
    }
    c
}

pub(crate) fn is_root() -> bool {
    static ROOT: OnceLock<bool> = OnceLock::new();
    *ROOT.get_or_init(|| std::fs::metadata("/proc/self").is_ok_and(|m| owner(&m) == Some(0)))
}

/// Who a file belongs to, where files have that. Windows, where only a dry run is
/// of use, has none of this and the next.
#[cfg(unix)]
fn owner(file: &std::fs::Metadata) -> Option<u32> {
    Some(std::os::unix::fs::MetadataExt::uid(file))
}

#[cfg(not(unix))]
fn owner(_file: &std::fs::Metadata) -> Option<u32> {
    None
}

/// What a file's mode lets whom do, without what kind of file it is.
#[cfg(unix)]
pub(crate) fn mode(file: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::MetadataExt::mode(file) & 0o7777
}

#[cfg(not(unix))]
pub(crate) fn mode(_file: &std::fs::Metadata) -> u32 {
    0
}

/// Make a folder that only this user can look into.
pub(crate) fn private_dir(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(path)
}

/// `program` as root. Someone who is root already doesn't go through `sudo`, which
/// takes longer to start than most of what it runs.
pub(crate) fn as_root(program: &str) -> Command {
    if is_root() {
        return Command::new(program);
    }
    let mut c = sudo_command();
    c.arg(program);
    c
}

/// This program, for it to run again, if it's `manifest` and not another one that
/// has the engine in it. The file it was started from may have been replaced by an
/// update since, which this still reaches.
pub(crate) fn itself() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let name = exe.file_name()?.to_str()?;
    if name.trim_end_matches(" (deleted)") != "manifest" {
        return None;
    }
    // Not [`std::process::id`]: in an installer's chroot, /proc can be the live
    // system's, where this process has another number.
    let me = std::fs::read_link("/proc/self").ok()?;
    Some(format!("/proc/{}/exe", me.display()))
}

/// curl, giving up on a connection that has died. By itself it waits for ever
/// when nothing more arrives, and so does whatever would have tried again. A
/// slow download is left alone.
pub const GET: &str = "curl -fsSL --connect-timeout 20 --speed-limit 1 --speed-time 60";

/// `s` as one word of a shell command, whatever is in it.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The start of a script that sets a desktop up at login: once per account, so
/// what someone changes afterwards stays, and again when a manifest changed the
/// script. `$marker` keeps the checksum of the one that ran. [`ONCE_DONE`] ends it.
pub fn once_per_account(name: &str) -> String {
    format!(
        "marker=\"${{XDG_CONFIG_HOME:-$HOME/.config}}/manifest-{name}.set\"\n\
         this=$(cksum < \"$0\")\n\
         [ \"$(cat \"$marker\" 2>/dev/null)\" = \"$this\" ] && exit 0\n"
    )
}

pub const ONCE_DONE: &str = "mkdir -p \"$(dirname \"$marker\")\"\nprintf '%s\\n' \"$this\" > \"$marker\"\n";

/// Whether `user` is who's running this.
pub fn is_me(user: &str) -> bool {
    std::env::var("USER").is_ok_and(|me| me == user)
}

/// The people behind this process: who runs it, and who asked root to.
pub fn people() -> Vec<String> {
    let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
    let by_id = |id: String| {
        let out = Command::new("id").args(["-nu", "--", &id]).output().ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    [var("USER"), var("SUDO_USER"), var("PKEXEC_UID").and_then(by_id)].into_iter().flatten().collect()
}

/// Shared execution context threaded through the install pipeline.
pub struct Ctx {
    /// When true, commands are printed but never run.
    pub dry_run: bool,
    /// Cooperative cancellation: checked before every command/write. Set by
    /// the GUI's Cancel button (via a shared `Arc`). We never kill a running
    /// command mid-write (that risks corrupting a partition/package
    /// transaction) — cancelling only takes effect *between* steps.
    cancelled: Arc<AtomicBool>,
    /// An installer will convert this system to Bedrock Linux once the
    /// manifest is applied, so strata are built for it (see [`crate::brl`]).
    pub before_bedrock: bool,
    /// What the system is built on. In a dry run that can be another than this
    /// one's ([`Ctx::as_on`]).
    pub base: Base,
    /// Files [`Ctx::write_root`] leaves alone: someone changed them.
    pub keep: BTreeSet<String>,
    /// In a dry run that's to find them out: what `write_root` would write.
    planned: Option<Mutex<BTreeMap<String, String>>>,
    /// systemd hasn't heard of units that were enabled ([`Ctx::reload_units`]).
    reload_due: AtomicBool,
}

/// Whatever happened, systemd hears of what was enabled.
impl Drop for Ctx {
    fn drop(&mut self) {
        self.reload_units();
    }
}

/// `systemctl enable` and `disable` have systemd read all units again after each
/// one. These arguments leave that out, for one time at the end. `None` if it's
/// another command, or a user's units, which another systemd has.
fn without_reload<'a>(program: &str, args: &[&'a str]) -> Option<Vec<&'a str>> {
    let (verb, rest) = args.split_first()?;
    let plain = program == "systemctl" && ["enable", "disable"].contains(verb) && !rest.contains(&"--now");
    plain.then(|| [&[*verb, "--no-reload"], rest].concat())
}

impl Ctx {
    pub fn new(dry_run: bool) -> Self {
        Self::with_cancel_flag(dry_run, Arc::new(AtomicBool::new(false)))
    }

    /// A Ctx sharing an existing cancellation flag, so something outside the
    /// worker thread running an install (e.g. Manifest OS's GUI Cancel
    /// button, in the main thread) can signal it.
    pub fn with_cancel_flag(dry_run: bool, cancelled: Arc<AtomicBool>) -> Self {
        Self { dry_run, cancelled, before_bedrock: false, base: Base::here(), keep: BTreeSet::new(), planned: None, reload_due: AtomicBool::new(false) }
    }

    /// A dry run that takes note of what root's files would get ([`Ctx::planned`]).
    pub(crate) fn planning() -> Self {
        let mut ctx = Self::new(true);
        ctx.planned = Some(Mutex::default());
        ctx
    }

    /// This context, for a dry run of what's for a system built on `base`.
    pub(crate) fn as_on(&self, base: Base) -> Self {
        let mut ctx = Self::with_cancel_flag(true, self.cancelled.clone());
        ctx.before_bedrock = self.before_bedrock;
        ctx.base = base;
        ctx
    }

    /// The files [`Ctx::write_root`] would have written, each as it would be in
    /// the end.
    pub(crate) fn planned(&self) -> BTreeMap<String, String> {
        self.planned.as_ref().map(|p| p.lock().expect("nothing panics with it").clone()).unwrap_or_default()
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            bail!("Cancelled by user");
        }
        Ok(())
    }

    /// Run a program as the current user. Streams output to the terminal.
    pub fn run(&self, program: &str, args: &[&str]) -> Result<()> {
        self.exec(program, args, false)
    }

    /// Run a program as root via `sudo`.
    pub fn sudo(&self, program: &str, args: &[&str]) -> Result<()> {
        self.exec(program, args, true)
    }

    /// Have systemd read its units again if some were enabled or disabled since
    /// it last did. Comes before anything that may start one.
    pub fn reload_units(&self) {
        // Without systemd running, as in an installer's chroot, there's none to tell.
        if self.reload_due.swap(false, Ordering::Relaxed) && std::path::Path::new("/run/systemd/system").exists() {
            println!("  $ sudo systemctl daemon-reload");
            let _ = as_root("systemctl").arg("daemon-reload").status();
        }
    }

    fn exec(&self, program: &str, args: &[&str], root: bool) -> Result<()> {
        self.check_cancelled()?;
        let later = without_reload(program, args).filter(|_| root);
        let args = later.as_deref().unwrap_or(args);
        if !self.dry_run {
            if later.is_some() {
                self.reload_due.store(true, Ordering::Relaxed);
            } else if program == "systemctl" {
                self.reload_units();
            }
        }
        let prefix = if root { "sudo " } else { "" };
        println!("  $ {prefix}{program} {}", args.join(" "));
        if self.dry_run {
            return Ok(());
        }
        let mut cmd = if root {
            as_root(program)
        } else {
            Command::new(program)
        };
        match cmd.args(args).status() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("`{program}` exited with status {s}"),
            Err(e) => bail!("failed to launch `{program}`: {e} (is it installed?)"),
        }
    }

    /// Run a raw shell command line via `sh -c`. Used for pre/post hooks and
    /// multi-step bootstraps. Set `root` to wrap the whole line in `sudo sh -c`.
    pub fn shell(&self, line: &str, root: bool) -> Result<()> {
        self.shell_with(line, root, false)
    }

    /// [`Ctx::shell`] as root, for what changes packages. On a system that isn't
    /// finished it doesn't wait for the disk ([`crate::unsynced`]).
    pub fn shell_packages(&self, line: &str) -> Result<()> {
        self.shell_with(line, true, self.before_bedrock)
    }

    /// The same for a system that's only being made: one in a folder of its own.
    /// [`Ctx::write_out`] goes after the last of these.
    pub fn shell_unsynced(&self, line: &str) -> Result<()> {
        self.shell_with(line, true, true)
    }

    /// Have the disk that has `path` keep all that was written so far.
    pub fn write_out(&self, path: &str) -> Result<()> {
        self.sudo("sync", &["-f", path])
    }

    fn shell_with(&self, line: &str, root: bool, unsynced: bool) -> Result<()> {
        self.check_cancelled()?;
        if line.contains("systemctl") {
            self.reload_units();
        }
        let prefix = if root { "sudo " } else { "" };
        println!("  $ {prefix}{line}");
        if self.dry_run {
            return Ok(());
        }
        let mut cmd = match itself().filter(|_| root && unsynced && !is_root()) {
            Some(exe) => {
                let mut c = as_root(&exe);
                c.arg("__unsynced");
                c
            }
            None => {
                let mut c = if root { as_root("sh") } else { Command::new("sh") };
                if root && unsynced && is_root() {
                    crate::unsynced::unsynced(&mut c);
                }
                c.arg("-c");
                c
            }
        };
        match cmd.arg(line).status() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("command exited with status {s}: {line}"),
            Err(e) => bail!("failed to run via sh: {e}"),
        }
    }

    /// Run a shell command line as `user`, in their home, or as whoever is
    /// running this if that's them or `None`. A disk install runs as an account
    /// that's deleted afterwards, and System Snapshots as root.
    pub fn shell_as(&self, user: Option<&str>, line: &str) -> Result<()> {
        match user.filter(|u| !is_me(u)) {
            Some(user) => self.exec("sudo", &["-H", "-u", user, "--", "sh", "-c", line], false),
            None => self.shell(line, false),
        }
    }

    /// Write a file as root, creating parent directories first. Used for
    /// greeter configs, env drop-ins and other desktop setup that isn't a
    /// package install.
    pub fn write_root(&self, path: &str, content: &str) -> Result<()> {
        self.check_cancelled()?;
        if self.keep.contains(path) {
            return Ok(());
        }
        println!("  > write {path} ({} bytes, root)", content.len());
        if self.dry_run {
            if let Some(planned) = &self.planned {
                planned.lock().expect("nothing panics with it").insert(path.into(), content.into());
            }
            return Ok(());
        }
        if is_root() {
            // What the programs below do, without starting two for each file.
            let path = std::path::Path::new(path);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|e| anyhow::anyhow!("failed to create directory {}: {e}", parent.display()))?;
            }
            return std::fs::write(path, content).map_err(|e| anyhow::anyhow!("failed writing {}: {e}", path.display()));
        }
        if let Some(parent) = std::path::Path::new(path).parent().filter(|p| !p.is_dir()) {
            let parent = parent.to_string_lossy();
            let status = as_root("mkdir").args(["-p", &parent]).status();
            if !matches!(status, Ok(s) if s.success()) {
                bail!("failed to create directory {parent}");
            }
        }
        let mut child = as_root("tee")
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to launch `tee`: {e}"))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(content.as_bytes())?;
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("writing {path} exited with status {s}"),
            Err(e) => bail!("failed writing {path}: {e}"),
        }
    }

    /// Write a file as root that nobody else may read, whole or not at all.
    pub fn write_private(&self, path: &str, content: &str) -> Result<()> {
        self.check_cancelled()?;
        println!("  > write {path} (root only)");
        if self.dry_run {
            return Ok(());
        }
        let dir = std::path::Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        // The settings of a program that's running may be read at any time.
        let script = r#"umask 077; mkdir -p "$2" && t="$(mktemp "$2/.manifest.XXXXXX")" && cat > "$t" && mv -f "$t" "$1" || { rm -f "$t"; exit 1; }"#;
        let mut child = as_root("sh")
            .args(["-c", script, "sh", path, &dir])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed writing {path}: {e}"))?;
        child.stdin.take().expect("piped stdin").write_all(content.as_bytes())?;
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            _ => bail!("failed writing {path}"),
        }
    }

    /// Run a command and capture its trimmed stdout. `root` runs it via sudo.
    /// In dry-run nothing executes and an empty string is returned, so callers
    /// must substitute a placeholder for preview output.
    pub fn output(&self, root: bool, program: &str, args: &[&str]) -> Result<String> {
        self.check_cancelled()?;
        if self.dry_run {
            return Ok(String::new());
        }
        let mut cmd = if root {
            as_root(program)
        } else {
            Command::new(program)
        };
        let out = cmd
            .args(args)
            .output()
            .map_err(|e| anyhow::anyhow!("failed to launch `{program}`: {e}"))?;
        if !out.status.success() {
            bail!(
                "`{program}` failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Write a file as the current user (no sudo), creating parent dirs.
    pub fn write_user(&self, path: &str, content: &str) -> Result<()> {
        self.check_cancelled()?;
        println!("  > write {path} ({} bytes)", content.len());
        if self.dry_run {
            return Ok(());
        }
        if let Some(parent) = std::path::Path::new(path).parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Set a user's password via `chpasswd`, feeding it over stdin so the
    /// password is NEVER printed to the log.
    pub fn set_password(&self, user: &str, password: &str) -> Result<()> {
        self.check_cancelled()?;
        println!("  · setting password for {user}");
        if self.dry_run {
            return Ok(());
        }
        let mut child = as_root("chpasswd")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to launch chpasswd: {e}"))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(format!("{user}:{password}\n").as_bytes())?;
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("chpasswd exited with status {s}"),
            Err(e) => bail!("chpasswd failed: {e}"),
        }
    }

    /// Set a user's password *inside a chroot* (`root`, e.g. `/mnt`), feeding
    /// `chpasswd` over stdin so the password is never printed or written to disk.
    /// Used by the installer to set the friendly account's password in the new
    /// system.
    pub fn set_password_chroot(&self, root: &str, user: &str, password: &str) -> Result<()> {
        self.check_cancelled()?;
        println!("  · setting password for {user}");
        if self.dry_run {
            return Ok(());
        }
        let mut child = as_root("arch-chroot")
            .args([root, "chpasswd"])
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to launch chpasswd: {e}"))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(format!("{user}:{password}\n").as_bytes())?;
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("chpasswd exited with status {s}"),
            Err(e) => bail!("chpasswd failed: {e}"),
        }
    }

    /// Run `cryptsetup <args>` as root, feeding the passphrase on stdin so it is
    /// NEVER printed to the log or visible in the process list. Used for LUKS
    /// format/open during an encrypted install.
    pub fn cryptsetup(&self, args: &[&str], passphrase: &str) -> Result<()> {
        self.check_cancelled()?;
        println!("  $ sudo cryptsetup {} (passphrase on stdin)", args.join(" "));
        if self.dry_run {
            return Ok(());
        }
        let mut child = as_root("cryptsetup")
            .args(args)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("failed to launch cryptsetup: {e}"))?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(passphrase.as_bytes())?;
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => bail!("cryptsetup {} exited with status {s}", args.join(" ")),
            Err(e) => bail!("cryptsetup failed: {e}"),
        }
    }

    /// Run a detection command quietly and report whether it succeeded.
    ///
    /// In dry-run this does NOT execute and returns `false`, so the pipeline
    /// prints the full "would do X" path rather than silently skipping it.
    pub fn check(&self, program: &str, args: &[&str]) -> bool {
        if self.dry_run {
            return false;
        }
        Command::new(program)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// [`Ctx::check`], as root: for checks that must read root-only files,
    /// such as `visudo -cf` on a staged sudoers drop-in (mode 0440). Run
    /// unprivileged, that check can't open the file and always fails, which
    /// is what broke `manifest sync` as a user while installs (as root) passed.
    pub fn sudo_check(&self, program: &str, args: &[&str]) -> bool {
        if self.dry_run {
            return false;
        }
        as_root(program)
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// What time it was at `at`, in seconds since 1970, as `date` writes it in English:
/// where this computer is, or in UTC.
#[cfg(unix)]
pub(crate) fn clock(at: i64, utc: bool, format: &std::ffi::CStr) -> String {
    let at = at as libc::time_t;
    let mut text = [0u8; 64];
    // SAFETY: all of them live longer than the calls, which are told how much fits.
    let length = unsafe {
        let mut parts: libc::tm = std::mem::zeroed();
        let known = if utc { libc::gmtime_r(&at, &mut parts) } else { libc::localtime_r(&at, &mut parts) };
        if known.is_null() {
            return String::new();
        }
        libc::strftime(text.as_mut_ptr().cast(), text.len(), format.as_ptr(), &parts)
    };
    String::from_utf8_lossy(&text[..length]).into_owned()
}

/// It's only for what an apply or a restore point is called, and Windows has neither.
#[cfg(not(unix))]
pub(crate) fn clock(_at: i64, _utc: bool, _format: &std::ffi::CStr) -> String {
    String::new()
}

/// Now, in seconds since 1970.
pub(crate) fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Make `dir`, that `mode` lets others into or not, a git repository of the
/// engine's. Nearly always it's one already, which takes no program to see.
pub(crate) fn ensure_repo(dir: &str, mode: &str, ctx: &Ctx) -> Result<()> {
    let there = std::fs::metadata(dir).is_ok_and(|m| format!("{:o}", self::mode(&m)) == mode);
    if !ctx.dry_run && there && std::path::Path::new(dir).join(".git").is_dir() {
        return Ok(());
    }
    // In one go, as every sudo takes a while.
    ctx.shell(
        &format!(
            "mkdir -p {dir} && chmod {mode} {dir} && {{ [ -d {dir}/.git ] || {{ git -C {dir} init -q && \
             git -C {dir} config user.name 'Manifest OS' && git -C {dir} config user.email manifest-os@localhost; }}; }}"
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_is_as_date_says_it() {
        for (utc, format, c) in [(false, "+%-d %b %H:%M", c"%-d %b %H:%M"), (true, "+%Y-%m-%d-%H%M%S", c"%Y-%m-%d-%H%M%S")] {
            let mut date = Command::new("date");
            let said = date.env("LC_ALL", "C").args(utc.then_some("-u")).args(["-d", "@1798397345", format]).output().unwrap();
            assert_eq!(clock(1798397345, utc, c), String::from_utf8_lossy(&said.stdout).trim());
        }
        assert_eq!(clock(0, true, c"%Y-%m-%d %H:%M:%S"), "1970-01-01 00:00:00");
    }

    #[test]
    fn units_are_enabled_without_a_reload_each() {
        assert_eq!(without_reload("systemctl", &["enable", "--force", "sddm.service"]).unwrap(), ["enable", "--no-reload", "--force", "sddm.service"]);
        assert_eq!(without_reload("systemctl", &["disable", "a", "b"]).unwrap(), ["disable", "--no-reload", "a", "b"]);
        for other in [&["enable", "--now", "a"][..], &["start", "a"], &["--global", "enable", "a"], &["--user", "enable", "a"], &[]] {
            assert_eq!(without_reload("systemctl", other), None);
        }
        assert_eq!(without_reload("sddm", &["enable"]), None);
    }

    #[test]
    fn a_login_script_runs_again_when_it_changed() {
        let dir = std::env::temp_dir().join(format!("manifest-once-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (script, runs) = (dir.join("script"), dir.join("runs"));
        let login = |line: &str| {
            let text = format!("{}{line}\necho x >> \"$HOME/runs\"\n{ONCE_DONE}", once_per_account("test"));
            std::fs::write(&script, text).unwrap();
            let mut sh = std::process::Command::new("sh");
            assert!(sh.arg(&script).env("HOME", &dir).env_remove("XDG_CONFIG_HOME").status().unwrap().success());
            std::fs::read_to_string(&runs).unwrap().lines().count()
        };
        assert_eq!([login("a=1"), login("a=1"), login("a=2"), login("a=2")], [1, 1, 2, 2]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
