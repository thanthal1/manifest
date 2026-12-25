//! The files the engine writes itself: its scripts, login drop-ins and units.
//!
//! What's in them is part of the engine, so a newer engine can have a better one,
//! and updating the package alone wouldn't bring it. So it's remembered what each
//! file had when it was written ([`Own`], kept with [`crate::drift`]'s state), and
//! after an update the ones that are still like that get the new text. One that
//! was changed by hand is left alone, and listed by `manifest diff`.
//!
//! What an engine writes is what its dry run says it would. That can differ from
//! what a real run does, so a file only counts once the two were seen to agree.
//! It also makes this cover a new file without anyone having to list it.

use crate::exec::{self, Ctx};
use crate::install::{self, Mode};
use crate::{drift, history};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::Stdio;

/// By path, the text the engine put there. `None` is a file it would write, but
/// where something else was found.
pub type Own = BTreeMap<String, Option<String>>;

/// Whether only the engine writes this file. Others, such as `/etc/hostname`, are
/// changed by all kinds of programs.
fn ours(path: &str) -> bool {
    // Neither takes effect by being written: one needs a new initramfs, the other
    // has to be checked first.
    let more_to_it = ["/etc/modprobe.d/", "/etc/sudoers.d/"].iter().any(|dir| path.starts_with(dir));
    let named = (path.starts_with("/etc/") || path.starts_with("/usr/")) && path.contains("manifest");
    // Written to be moved in place of another.
    let passing = path.ends_with(NEW);
    (named || path.starts_with("/usr/local/bin/")) && !more_to_it && !passing
}

/// Print the files that applying the manifest on standard input would write, as
/// one line of JSON after everything else a dry run says. This is what
/// [`planned`] runs: a process of its own, for all that to go nowhere.
pub fn print_plan() -> Result<()> {
    let mut json = String::new();
    std::io::stdin().read_to_string(&mut json)?;
    let ctx = Ctx::planning();
    install::apply(&history::resolved(&json)?, Mode::Sync, &[], &ctx)?;
    println!("\n{}", serde_json::to_string(&ctx.planned())?);
    Ok(())
}

/// The files of its own that this engine writes for a recorded manifest. As root,
/// whoever asks, so it's the same for all.
fn planned(json: &str) -> Result<BTreeMap<String, String>> {
    let exe = std::env::current_exe()?;
    if exe.file_name().is_none_or(|n| n.to_string_lossy().trim_end_matches(DELETED) != "manifest") {
        bail!("this isn't the engine's own program");
    }
    // Not by name: an update may have put another version there while this one ran.
    // The number is as `/proc` has it, which in a chroot can be from outside of it.
    let me = std::fs::read_link("/proc/self")?;
    let mut child = exec::as_root(&format!("/proc/{}/exe", me.display()))
        .arg("__files")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // One that ends without reading it says why.
    let _ = child.stdin.take().expect("piped stdin").write_all(json.as_bytes());
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!("finding out what it writes: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    let said = String::from_utf8_lossy(&out.stdout);
    let files: BTreeMap<String, String> =
        serde_json::from_str(said.trim_end().lines().last().unwrap_or_default()).context("what it would write")?;
    Ok(files.into_iter().filter(|(path, _)| ours(path)).collect())
}

/// What the kernel puts behind the name of a program that's no longer there.
const DELETED: &str = " (deleted)";

/// What to do about each file, given what the engine `wrote`, what it would write
/// now, and what's `there`.
#[derive(Debug, Default, PartialEq)]
struct Steps {
    write: Vec<String>,
    /// Changed by hand.
    leave: Vec<String>,
    /// Neither here nor written by the engine before.
    new: Vec<String>,
}

fn steps(wrote: &Own, plan: &BTreeMap<String, String>, there: &BTreeMap<String, String>) -> Steps {
    let mut steps = Steps::default();
    for (path, text) in plan {
        match (wrote.get(path), there.get(path)) {
            (None, None) => steps.new.push(path.clone()),
            (_, Some(is)) if is == text => {}
            (Some(Some(was)), Some(is)) if is == was => steps.write.push(path.clone()),
            (Some(Some(_)), Some(_)) => steps.leave.push(path.clone()),
            _ => {}
        }
    }
    steps
}

/// Now that `json` is what this system has, what's in each file. If it was just
/// `applied`, those that are as the engine `wrote` them first get what goes in
/// them now. That's also how one goes back that was changed by hand, as applying a
/// manifest saves that to the history before.
pub fn settle(json: &str, wrote: &Own, applied: Option<Mode>, ctx: &Ctx) -> Result<Own> {
    let plan = planned(json)?;
    let mut there = drift::read_paths(plan.keys());
    let steps = steps(wrote, &plan, &there);
    let all = matches!(applied, Some(Mode::Install | Mode::Sync));
    // As in `try_after_update`, but that doing everything has done that too.
    if all || (applied.is_some() && steps.new.is_empty()) {
        write_all(&steps.write, &plan, &mut there, ctx)?;
    }
    Ok(own(plan, &there, if all { None } else { Some((wrote, &steps.new)) }))
}

/// What to remember of the `plan`. Unless everything was just applied, what the
/// engine `wrote` before stays known, and what's `new` stays that.
fn own(plan: BTreeMap<String, String>, there: &BTreeMap<String, String>, before: Option<(&Own, &[String])>) -> Own {
    let mut own = Own::new();
    for (path, text) in plan {
        let known = match before {
            _ if there.get(&path) == Some(&text) => Some(text),
            Some((_, new)) if new.contains(&path) => continue,
            Some((wrote, _)) => wrote.get(&path).cloned().flatten(),
            None => None,
        };
        own.insert(path, known);
    }
    own
}

/// The files that aren't as the engine `wrote` them, with what's in them.
pub fn changed(wrote: &Own) -> BTreeMap<String, String> {
    let mut there = drift::read_paths(wrote.iter().filter(|(_, was)| was.is_some()).map(|(path, _)| path));
    there.retain(|path, is| wrote[path].as_ref() != Some(is));
    there
}

/// After the engine was updated: bring what it wrote up to date. For pacman's
/// hook, so it says what it can't do and never fails.
pub fn after_update(ctx: &Ctx) {
    if let Err(e) = try_after_update(ctx) {
        println!("  · note: couldn't renew the engine's own files ({e:#}). `manifest sync` does");
    }
}

fn try_after_update(ctx: &Ctx) -> Result<()> {
    let (Some(json), Some(mut state)) = (history::current_json(), drift::remembered()) else { return Ok(()) };
    // In the middle of an apply, which writes them itself.
    if state.unfinished.is_some() {
        return Ok(());
    }
    let plan = planned(&json)?;
    let mut there = drift::read_paths(plan.keys());
    let first = state.own.is_empty();
    let Steps { write, leave, new } = steps(&state.own, &plan, &there);
    if !first && !new.is_empty() {
        // What's there may need them, and they may need more than being written.
        println!("  · this version of the engine sets up more than before. Run `manifest sync` to get it: {}", new.join(", "));
        return Ok(());
    }
    write_all(&write, &plan, &mut there, ctx)?;
    for path in &leave {
        println!("  · {path} was changed by hand, so it stays as it is");
    }
    let old: Vec<&str> =
        plan.iter().filter(|(p, text)| there.get(*p).is_some_and(|is| is != *text)).map(|(p, _)| p.as_str()).collect();
    if first && !old.is_empty() {
        println!("  · from an older version, or changed by hand: {}. `manifest sync` renews them", old.join(", "));
    }
    // On the first time there's no telling which are new.
    state.own = own(plan, &there, Some((&state.own, &[])));
    drift::write(&state, ctx)
}

/// If the engine was updated while this one ran, have the new one do its part:
/// what this one wrote since is the old version's.
pub fn if_replaced() {
    let Ok(exe) = std::fs::read_link("/proc/self/exe") else { return };
    let Some(exe) = exe.to_str().and_then(|e| e.strip_suffix(DELETED)) else { return };
    if exe.ends_with("/manifest") && std::path::Path::new(exe).exists() {
        println!("\n[The engine was updated meanwhile]");
        let _ = exec::as_root(exe).arg("__refresh-integration").status();
    }
}

/// Give these files what the `plan` has for them.
fn write_all(paths: &[String], plan: &BTreeMap<String, String>, there: &mut BTreeMap<String, String>, ctx: &Ctx) -> Result<()> {
    for path in paths {
        replace(path, &plan[path], ctx)?;
        there.insert(path.clone(), plan[path].clone());
    }
    if paths.iter().any(|p| p.starts_with("/etc/systemd/system/")) {
        // Fails where systemd isn't running, which needs none.
        let _ = ctx.sudo("systemctl", &["daemon-reload"]);
    }
    Ok(())
}

/// Give a file other text at once, as it may be a script someone is running.
fn replace(path: &str, text: &str, ctx: &Ctx) -> Result<()> {
    ctx.check_cancelled()?;
    println!("  > renew {path} ({} bytes, root)", text.len());
    if ctx.dry_run {
        return Ok(());
    }
    let mut child = exec::as_root("sh").args(["-c", REPLACE, "sh", path]).stdin(Stdio::piped()).spawn()?;
    child.stdin.take().expect("piped stdin").write_all(text.as_bytes())?;
    if !child.wait()?.success() {
        bail!("couldn't write {path}");
    }
    Ok(())
}

/// How a file is called that's about to take another's place.
const NEW: &str = ".manifest-new";

const REPLACE: &str = r#"set -e
f=$(realpath -- "$1"); new=$f.manifest-new
trap 'rm -f -- "$new"' EXIT
cp --attributes-only --preserve=all -- "$f" "$new"
cat > "$new"
mv -f -- "$new" "$f""#;

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(of: &[(&str, &str)]) -> BTreeMap<String, String> {
        of.iter().map(|(p, t)| (p.to_string(), t.to_string())).collect()
    }

    fn wrote(of: &[(&str, Option<&str>)]) -> Own {
        of.iter().map(|(p, t)| (p.to_string(), t.map(String::from))).collect()
    }

    #[test]
    fn only_files_as_the_engine_wrote_them_are_renewed() {
        let wrote = wrote(&[("same", Some("1")), ("newer", Some("1")), ("edited", Some("1")), ("gone", Some("1")), ("other", None)]);
        let plan = texts(&[("same", "1"), ("newer", "2"), ("edited", "2"), ("gone", "2"), ("other", "2")]);
        let there = texts(&[("same", "1"), ("newer", "1"), ("edited", "mine"), ("other", "1")]);
        let found = steps(&wrote, &plan, &there);
        assert_eq!(found, Steps { write: vec!["newer".into()], leave: vec!["edited".into()], new: vec![] });
    }

    #[test]
    fn a_file_the_older_engine_did_not_have_is_new() {
        let plan = texts(&[("a", "1"), ("b", "1"), ("c", "1")]);
        // `b` was planned before and never came to be, and `c` is there already.
        let found = steps(&wrote(&[("a", Some("1")), ("b", None)]), &plan, &texts(&[("a", "1"), ("c", "x")]));
        assert_eq!(found, Steps::default());
        let found = steps(&wrote(&[("a", Some("1"))]), &plan, &texts(&[("a", "1"), ("c", "x")]));
        assert_eq!(found.new, ["b"]);
    }

    #[test]
    fn only_a_whole_apply_forgets_what_was_there() {
        let before = wrote(&[("same", Some("1")), ("newer", Some("1")), ("other", None)]);
        let plan = texts(&[("same", "1"), ("newer", "2"), ("other", "2"), ("new", "2")]);
        let there = texts(&[("same", "1"), ("newer", "1"), ("other", "1")]);
        // An update held back for `new` has to be held back the next time too.
        assert_eq!(own(plan.clone(), &there, Some((&before, &["new".to_string()]))), before);
        let forgotten = wrote(&[("same", Some("1")), ("newer", None), ("other", None), ("new", None)]);
        assert_eq!(own(plan, &there, None), forgotten);
    }

    #[test]
    fn files_other_programs_write_are_not_the_engines() {
        for path in ["/etc/profile.d/manifest-gpu-fallback.sh", "/usr/local/bin/windows-vm-run", "/etc/systemd/system/manifest-restore-point.service"] {
            assert!(ours(path), "{path}");
        }
        for path in ["/etc/hostname", "/etc/xdg/mimeapps.list", "/etc/greetd/config.toml", "/etc/modprobe.d/manifest-nvidia.conf", "/etc/sudoers.d/manifest-strata.staged", "/etc/os-release.manifest-new", "/var/lib/manifest-os/history/manifest.json", "/home/me/manifest"] {
            assert!(!ours(path), "{path}");
        }
    }

    #[test]
    fn a_dry_run_says_what_would_be_written() {
        let json = r#"{"schema_version":"1.0.0","desktop":"sway","files":[{"path":"/etc/profile.d/manifest-desktop.sh","content":"mine"}]}"#;
        let ctx = Ctx::planning();
        install::apply(&history::resolved(json).unwrap(), Mode::Sync, &[], &ctx).unwrap();
        let plan = ctx.planned();
        assert!(plan["/etc/profile.d/manifest-gpu-fallback.sh"].contains("Managed by Manifest OS"));
        // The manifest's own files have the last word.
        assert_eq!(plan["/etc/profile.d/manifest-desktop.sh"], "mine");
    }

    #[test]
    fn a_renewed_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let file = std::env::temp_dir().join(format!("manifest-renew-{}", std::process::id()));
        std::fs::write(&file, "old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut sh = std::process::Command::new("sh").args(["-c", REPLACE, "sh"]).arg(&file).stdin(Stdio::piped()).spawn().unwrap();
        sh.stdin.take().unwrap().write_all(b"new").unwrap();
        assert!(sh.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!file.with_extension("manifest-new").exists());
        std::fs::remove_file(&file).unwrap();
    }
}
