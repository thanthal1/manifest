//! Git-based manifest history and rollback.
//!
//! Every `install`/`sync` records the applied manifest into a small git repo
//! at `/var/lib/manifest-os/history` (one tracked file, `manifest.json`,
//! overwritten and committed each time). Because the manifest *is* the system's
//! declared state, that history is a full audit log — and reverting a commit
//! reverts the system: [`rollback`] loads a previous manifest and applies it
//! again, so undoing a bad edit is one command.
//!
//! The newest entry is *the* manifest of this system, and the only copy the
//! engine keeps or reads: `diff`, `rollback`, `manifest bedrock` and `manifest
//! strata` all start from it, and `manifest current` prints it. What
//! [`crate::export`] writes is a view of the machine, not a second one.
//!
//! An entry can also be saved without applying anything: [`snapshot`] records
//! the current manifest with what was changed by hand since ([`crate::drift`]).
//! Every apply that would write over such changes saves them that way first.
//!
//! An apply is recorded when it begins, as an unfinished entry, and that entry
//! gets its real name when it's done ([`apply`]). So one that fails or is cut off
//! halfway leaves a history that says so, and the way back from it is the entry
//! before.
//!
//! Secrets are scrubbed before committing (user passwords blanked — rollback
//! doesn't reset existing accounts anyway), and the repo lives in a root-only
//! `0700` directory. Manifests can still carry sensitive values elsewhere (a
//! password baked into a `files` entry, say), so the directory permissions are
//! the real protection, not the scrub.

use crate::exec::{self, as_root, Ctx};
use crate::install::{self, Mode};
use crate::manifest::Manifest;
use crate::renew::Own;
use crate::{diff, drift, export, leftovers, load, packages, placement, snapshot};
use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

const DIR: &str = "/var/lib/manifest-os/history";
const FILE: &str = "manifest.json";

/// The start of an entry's name while its manifest isn't applied all the way.
const UNFINISHED: &str = "unfinished ";

/// Apply a manifest and record it, as `json`: `install`, `sync`, and with no
/// `mode` `reconfigure`, which does as little as the edit needs.
pub fn apply(manifest: &Manifest, json: &str, mode: Option<Mode>, ctx: &Ctx) -> Result<()> {
    apply_as(manifest, json, mode, &apply_title(&manifest.meta.name, ctx), ctx)
}

/// Apply this system's manifest with other answers, to the questions `about`.
pub fn apply_answers(manifest: &Manifest, json: &str, about: &str, ctx: &Ctx) -> Result<()> {
    apply_as(manifest, json, None, &format!("answer {} — {}", tidy(about), stamp(ctx)), ctx)
}

/// Apply this system's manifest with what changed in the one it follows, `from`
/// there.
pub(crate) fn apply_pulled(manifest: &Manifest, json: &str, from: &str, ctx: &Ctx) -> Result<()> {
    let name = if manifest.meta.name.is_empty() { "(unnamed)" } else { &manifest.meta.name };
    apply_as(manifest, json, None, &format!("apply {name}, {from} — {}", stamp(ctx)), ctx)
}

fn apply_as(manifest: &Manifest, json: &str, mode: Option<Mode>, title: &str, ctx: &Ctx) -> Result<()> {
    install::check_here(manifest, ctx)?;
    let applied = current();
    keep_changes("applying a manifest", ctx)?;
    let mode = mode.unwrap_or_else(|| {
        // With nothing recorded there's no telling what's new, and this was asked
        // for to change settings.
        let mode = current().map_or(Mode::Config, |now| mode_from(manifest, &now));
        if mode == Mode::Sync {
            println!("→ this edit needs something installed, so this is a full sync\n");
        }
        mode
    });
    carry_out(manifest, json, mode, applied.as_ref(), title, false, ctx)
}

/// How much of `manifest` to apply on a system that has `now`.
fn mode_from(manifest: &Manifest, now: &Manifest) -> Mode {
    let need = diff::needs(manifest, now);
    let before = drift::remembered().and_then(|s| s.unfinished);
    let Some(before) = before else { return Mode::for_need(need) };
    // `now` got partway, so nothing can be skipped because it has it already.
    // What the one before it had is still installed.
    let had = Some(before).filter(|id| !id.is_empty()).and_then(|id| manifest_at(&id).ok()).and_then(|json| resolved(&json).ok());
    let need = need.max(had.map_or(diff::Need::Everything, |had| diff::needs(manifest, &had)));
    Mode::for_need(need.max(diff::Need::System))
}

/// Apply `manifest` and record it under `title`, if nothing changed only when
/// it's to be recorded `always`. `applied` is the newest one before the changes
/// made by hand were saved over it.
fn carry_out(
    manifest: &Manifest,
    json: &str,
    mode: Mode,
    applied: Option<&Manifest>,
    title: &str,
    always: bool,
    ctx: &Ctx,
) -> Result<()> {
    let state = drift::remembered().unwrap_or_default();
    // A system that never had a manifest has apps and services too. On one that's
    // being installed, what's there is what the installer put there.
    let now = current().or_else(|| (mode != Mode::Install).then(found));
    let mut dropped = all_dropped(manifest, applied, now.as_ref(), state.left);
    // The engine's own files that were changed by hand are its again after this.
    dropped.retain(|d| !(d.by_hand && d.category == diff::FILES && state.own.contains_key(&d.detail)));

    if ctx.dry_run {
        install::apply(manifest, mode, &dropped, ctx)?;
        println!("  · would record this manifest to the rollback history");
        return Ok(());
    }

    // An edit of config alone can't keep the system from starting, and
    // `rollback` undoes it in seconds.
    if matches!(mode, Mode::Sync | Mode::System) {
        let what = if always { "going back to an earlier manifest".into() } else { format!("applying {}", manifest.meta.name) };
        crate::restore::before(&what, ctx);
    }
    let before = state.unfinished.unwrap_or_else(|| head().unwrap_or_default());
    let begun = begin(json, title, always, &dropped, &before, ctx);
    if let Err(e) = &begun {
        println!("  · note: couldn't record that this began ({e:#})");
    }
    let result = install::apply(manifest, mode, &dropped, ctx);
    // Not `ctx`: if someone cancelled this, that's still to be recorded.
    let ctx = &Ctx::new(false);
    let recorded = match &result {
        Ok(left) => finish(json, title, begun.is_ok(), left.clone(), state.own, mode, ctx),
        Err(_) => scrub_secrets(json).and_then(|json| drift::remember(&json, None, dropped, Some(before), Own::new(), None, ctx)),
    };
    if let Err(e) = recorded {
        println!("  · note: couldn't record rollback history ({e:#})");
    }
    if result.is_err() {
        println!(
            "\n✗ This manifest is only partly applied, and recorded as unfinished. Apply it again with `manifest sync`, \
             or go back to the one before with `manifest rollback`."
        );
    }
    result.map(|_| crate::renew::if_replaced())
}

/// Everything `manifest` doesn't name of the one `applied` last, of what was
/// changed by hand since (`now` has both), and of what was `left` before.
fn all_dropped(
    manifest: &Manifest,
    applied: Option<&Manifest>,
    now: Option<&Manifest>,
    left: Vec<diff::Dropped>,
) -> Vec<diff::Dropped> {
    let of = |old: Option<&Manifest>| old.map(|old| diff::dropped(manifest, old)).unwrap_or_default();
    let mut all = of(applied);
    let by_hand = of(now).into_iter().map(|d| diff::Dropped { by_hand: true, ..d });
    for d in diff::still_dropped(left, manifest).into_iter().chain(by_hand) {
        // The first to say so knows best: what was applied, then what was left.
        if !all.iter().any(|a| (&a.category, &a.detail) == (&d.category, &d.detail)) {
            all.push(d);
        }
    }
    // Something it has brings these, or they're this program, so they aren't left over.
    let brought = install::packages(manifest).map(|(packages, _)| packages).unwrap_or_default();
    all.retain(|d| d.category != diff::APPS || !(brought.contains(&d.detail) || d.detail == export::ENGINE));
    all.sort();
    all
}

/// The apps and services of a system no manifest was applied to.
fn found() -> Manifest {
    let seen = export::capture_value();
    let mut services = seen["services"]["system"].as_array().cloned().unwrap_or_default();
    services.retain(|s| !s.as_str().is_some_and(drift::ours));
    let some = serde_json::json!({
        "schema_version": "1.0.0",
        "packages": seen["packages"].as_array().cloned().unwrap_or_default(),
        "services": { "system": services },
    });
    Manifest::from_str(&some.to_string()).expect("a list of names is a valid manifest")
}

/// Write the apps this system has and `manifest` doesn't name into it and into
/// `json`, the text of it that gets recorded: those of the last manifest, those
/// installed by hand, and what's left of earlier ones.
pub fn keep_apps(manifest: &mut Manifest, json: String) -> Result<String> {
    let now = resolved(&with_changes()?.0)?;
    let left = drift::remembered().unwrap_or_default().left;
    let places = placement::strata(manifest)?;
    let apps = all_dropped(manifest, None, Some(&now), left).into_iter().filter(|d| d.category == diff::APPS).collect();
    // A stratum it doesn't have would have to be made for one of its apps.
    let fits = |app: &str| match app.split_once(':') {
        Some((place, _)) => place == placement::host() || places.iter().any(|s| s.name == place),
        None => true,
    };
    let apps: Vec<String> = leftovers::still_there(apps).into_iter().map(|d| d.detail).filter(|app| fits(app)).collect();
    if apps.is_empty() {
        return Ok(json);
    }
    println!("Adding the apps this system has to the manifest: {}\n", apps.join(", "));
    let json = load::add_packages(&json, &apps)?;
    manifest.packages.extend(apps);
    Ok(json)
}

/// Record that `json` is being applied.
fn begin(json: &str, title: &str, always: bool, left: &[diff::Dropped], before: &str, ctx: &Ctx) -> Result<()> {
    write_entry(json, &format!("{UNFINISHED}{title}"), always, ctx)?;
    drift::remember_begun(left, before, ctx)
}

/// Record that it's done.
fn finish(json: &str, title: &str, begun: bool, left: Vec<diff::Dropped>, own: Own, mode: Mode, ctx: &Ctx) -> Result<()> {
    if !begun {
        write_entry(json, title, false, ctx)?;
    }
    if capture_git(&["log", "-1", "--format=%s"])?.starts_with(UNFINISHED) {
        ctx.sudo("git", &["-C", DIR, "commit", "-q", "--amend", "--allow-empty", "-m", title])?;
    }
    println!("  · recorded to manifest history (undo with `manifest rollback`)");
    remember(&scrub_secrets(json)?, None, left, None, own, Some(mode), ctx);
    Ok(())
}

fn apply_title(name: &str, ctx: &Ctx) -> String {
    let label = if name.is_empty() { "(unnamed)" } else { name };
    format!("apply {label} — {}", stamp(ctx))
}

fn stamp(ctx: &Ctx) -> String {
    if ctx.dry_run { String::new() } else { exec::clock(exec::now(), false, c"%Y-%m-%d %H:%M:%S") }
}

/// The id of the newest entry.
fn head() -> Option<String> {
    capture_git(&["rev-parse", "--verify", "--quiet", "HEAD"]).ok().map(|id| id.trim().to_string())
}

/// Record a manifest that was put in place some other way (`manifest strata`).
/// Best-effort: a failure (git missing, no sudo, …) warns but never fails what
/// was already done.
pub fn record(manifest_json: &str, name: &str, ctx: &Ctx) {
    if ctx.dry_run {
        println!("  · would record this manifest to the rollback history");
        return;
    }
    if let Err(e) = commit(manifest_json, &apply_title(name, ctx), false, None, ctx) {
        println!("  · note: couldn't record rollback history ({e:#})");
    }
}

/// The last-applied manifest (the committed `HEAD` of the history), if any, with
/// its conditions decided on this machine, as they are in one that's loaded to be
/// applied: the two can be compared. Returns `None` when there's no history yet
/// (fresh system) or it can't be read/parsed.
pub fn current() -> Option<Manifest> {
    resolved(&current_json()?).ok()
}

/// The same as the JSON that was recorded.
pub fn current_json() -> Option<String> {
    recorded().ok().flatten()
}

/// The same, but one that can't be read (no password for `sudo`, say) is an error.
/// `None` is only a system that has no history yet.
pub fn recorded() -> Result<Option<String>> {
    let mut newest = NEWEST.lock().expect("nothing panics with it");
    if newest.is_none() {
        *newest = recorded_in(Path::new(DIR), FILE, || as_root("git")).context("couldn't read the manifest history")?;
    }
    Ok(newest.clone())
}

/// The newest manifest, once it's read: an apply looks at it from half a dozen
/// places, and each time took a `sudo`. Forgotten when there's another.
static NEWEST: Mutex<Option<String>> = Mutex::new(None);

/// The newest `file` in the history in `dir`, also for the one of versions.
pub(crate) fn recorded_in(dir: &Path, file: &str, git: impl Fn() -> Command) -> Result<Option<String>> {
    // Anyone can see whether it's there, but not what's in it.
    if matches!(dir.try_exists(), Ok(false)) {
        return Ok(None);
    }
    let run = |args: &[&str]| git().arg("-C").arg(dir).args(args).output().context("failed to run git");
    let out = run(&["show", &format!("HEAD:{file}")])?;
    if out.status.success() {
        return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
    }
    // 128 is git's own, which it also ends with if nothing was committed yet.
    // `sudo` ends with 1, and asking it again would only prompt again.
    if out.status.code() == Some(128) {
        let entries = run(&["for-each-ref", "--count=1"])?;
        if entries.status.success() && entries.stdout.is_empty() {
            return Ok(None);
        }
    }
    bail!("{}", String::from_utf8_lossy(&out.stderr).trim())
}

/// Print the applied-manifest history, newest first.
pub fn show() -> Result<()> {
    if recorded()?.is_none() {
        println!("No manifest history yet — it starts on your first install or sync.");
        return Ok(());
    }
    let log = capture_git(&["log", "--format=%h  %ci  %s"])?;
    println!("Applied manifests (newest first):\n");
    println!("{}", log.trim_end());
    println!("\nRoll back with `manifest rollback [<ref>]` (default: the previous one).");
    Ok(())
}

/// Re-apply a previous manifest, undoing later edits. `reference` is a git ref:
/// a bare integer N means "N applies ago" (`HEAD~N`), anything else is passed
/// through (a short hash, `HEAD~2`, …). Defaults to the previous manifest.
/// The rolled-back manifest is re-synced and then itself recorded, so history
/// is append-only and you can always roll forward again.
pub fn rollback(reference: Option<&str>, dry_run: bool) -> Result<()> {
    let refspec = match reference {
        Some(_) => refspec(reference)?,
        None => format!("HEAD~{}", last_finished(&capture_git(&["log", "--format=%s"]).unwrap_or_default())),
    };
    // By its own name: saving what was changed by hand moves the others along.
    let id = capture_git(&["rev-parse", "--verify", "--quiet", &format!("{refspec}^{{commit}}")]).with_context(|| {
        format!("no recorded manifest at `{refspec}` — run `manifest history` to see what's available")
    })?;
    let json = manifest_at(id.trim())?;
    let loaded = load::again(&json, &Default::default())?;
    let note = loaded.note();
    let manifest = loaded.manifest;
    let label = if manifest.meta.name.is_empty() { "(unnamed)".into() } else { manifest.meta.name.clone() };
    let ctx = Ctx::new(dry_run);
    packages::check_as_root(&manifest, &ctx)?;

    println!("↩ Rolling back to {refspec}: \"{label}\"\n");
    if let Some(note) = note {
        println!("  · note: {note}\n");
    }
    let now = look()?;
    install::check_here(&manifest, &ctx)?;
    let applied = current();
    keep(&now, "going back", &ctx)?;
    // Only an older setup that has something this one lacks needs the network.
    let mode = mode_from(&manifest, &resolved(&now.json)?);
    let title = title_of(&capture_git(&["show", "--no-patch", "--format=%s", id.trim()]).unwrap_or_default()).1;
    let title = format!("rollback to {title} — {}", stamp(&ctx));
    carry_out(&manifest, &json, mode, applied.as_ref(), &title, true, &ctx)
}

/// Record the system as it is: its manifest, with whatever was changed by hand
/// since that was applied written into it. Nothing on the system changes.
pub fn snapshot(name: Option<&str>, ctx: &Ctx) -> Result<()> {
    let now = look()?;
    print_changes("Changed since the manifest was last applied, now in it", &now.changes);
    let name = tidy(name.unwrap_or_default());
    let name = if name.is_empty() { "Snapshot".to_string() } else { name };
    if ctx.dry_run {
        println!("(dry run) would save this as \"{name}\".");
        return Ok(());
    }
    commit(&now.json, &format!("save {name} — {}", stamp(ctx)), true, Some(&now.seen), ctx)?;
    println!("✓ Saved \"{name}\". Go back to it with `manifest rollback`.");
    Ok(())
}

/// Before something writes over changes made by hand, save them as an entry of
/// their own, so there's a way back to them.
pub fn keep_changes(before: &str, ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || current_json().is_none() {
        return Ok(());
    }
    keep(&look()?, before, ctx)
}

fn keep(now: &Now, before: &str, ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || now.changes.is_empty() {
        return Ok(());
    }
    print_changes("Changed by hand, and saved to the history first", &now.changes);
    commit(&now.json, &format!("keep Changes made by hand, before {before} — {}", stamp(ctx)), true, Some(&now.seen), ctx)
}

/// Of what was `left` of earlier manifests, what's still there and isn't in the
/// recorded one after all.
fn left_over(left: Vec<diff::Dropped>) -> Result<Vec<diff::Dropped>> {
    let left = leftovers::still_there(left);
    Ok(match current_json() {
        Some(json) if !left.is_empty() => diff::still_dropped(left, &resolved(&json)?),
        _ => left,
    })
}

/// Print what was changed by hand since the manifest was last applied.
pub fn show_changes() -> Result<()> {
    let (_, changes) = with_changes()?;
    let state = drift::remembered().unwrap_or_default();
    let left = left_over(state.left)?;
    if state.unfinished.is_some() {
        println!(
            "✗ The newest manifest is only partly applied. Apply it again with `manifest sync`, or go back to the one \
             before with `manifest rollback`.\n"
        );
    }
    if let Some(date) = snapshot::current() {
        println!("{}\n", snapshot::about(&date));
    }
    if !changes.is_empty() {
        print_changes("Changed since the manifest was last applied", &changes);
        println!("Save this with `manifest snapshot`. `manifest rollback 0` puts files and settings back; apps stay.");
    } else if left.is_empty() && state.unfinished.is_none() {
        println!("✓ Nothing was changed by hand: this system is what its manifest says.");
    } else {
        println!("Nothing was changed by hand.");
    }
    if !left.is_empty() {
        println!("\nOn this system, but not in its manifest:");
        for d in &left {
            println!("  - {}: {}", d.category, d.detail);
        }
        println!("\nThese can stay. Add what you use to the manifest, so it's part of your setup again.");
    }
    Ok(())
}

fn print_changes(title: &str, changes: &[diff::Change]) {
    if changes.is_empty() {
        return;
    }
    println!("{title}:");
    for c in changes {
        println!("  {} {}: {}", c.kind.sign(), c.category, c.detail);
    }
    println!();
}

/// A system as it is.
struct Now {
    /// Its manifest, with what was changed by hand written into it.
    json: String,
    changes: Vec<diff::Change>,
    /// It captured, which takes a few seconds.
    seen: Value,
}

/// This system's manifest with what was changed by hand written into it, and
/// what that was. One that never had a manifest is captured instead.
pub fn with_changes() -> Result<(String, Vec<diff::Change>)> {
    look().map(|now| (now.json, now.changes))
}

fn look() -> Result<Now> {
    let captured = export::capture_value();
    let (mut root, changes) = match recorded()? {
        Some(json) => {
            let written: Value = serde_json::from_str(&json).context("reading the recorded manifest")?;
            // The system has the answers in it.
            let filled: Value = serde_json::from_str(&load::filled(&json)?)?;
            let mut root = filled.clone();
            // First the strata someone added, so packages have a place to go.
            export::add_missing_strata(&mut root, &captured);
            let mut changes = drift::fold(&mut root, &captured);
            changes.extend(crate::disk::fold(&mut root, &captured));
            // And one whose last package was removed by hand is still there.
            export::add_missing_strata(&mut root, &captured);
            (crate::answers::write_back(&written, &filled, &root), changes)
        }
        None => (captured.clone(), Vec::new()),
    };
    if let Some(o) = root.as_object_mut() {
        o.retain(|_, v| !v.is_null());
    }
    Ok(Now { json: serde_json::to_string_pretty(&root)? + "\n", changes, seen: captured })
}

/// The manifest recorded in an entry.
fn manifest_at(id: &str) -> Result<String> {
    capture_git(&["show", &format!("{id}:{FILE}")])
}

/// A recorded manifest with its answers filled in, and its `when`s decided on
/// *this* machine.
pub fn resolved(json: &str) -> Result<Manifest> {
    Ok(load::again(json, &Default::default())?.manifest)
}

/// How many entries back the last manifest before this one is that was applied in
/// full: one that failed is no place to go back to, unless it's asked for.
fn last_finished(subjects: &str) -> usize {
    subjects.lines().skip(1).position(|s| !s.starts_with(UNFINISHED)).unwrap_or(0) + 1
}

/// A git revision from what someone typed: a short number N is "N ago". Refuses
/// anything git could take for an option.
pub(crate) fn refspec(reference: Option<&str>) -> Result<String> {
    let r = reference.unwrap_or("1").trim();
    if !r.is_empty() && r.len() <= 4 && r.chars().all(|c| c.is_ascii_digit()) {
        return Ok(format!("HEAD~{r}"));
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "~^_./-".contains(c);
    if r.is_empty() || r.starts_with('-') || !r.chars().all(plain) {
        bail!("`{r}` isn't an entry of the history — `manifest history` lists them");
    }
    Ok(r.to_string())
}

/// A name someone gave, as one short line.
fn tidy(name: &str) -> String {
    let line: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    line.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(100).collect()
}

// ---------------------------------------------------------------------------
// for front-ends
// ---------------------------------------------------------------------------

/// One entry, for a list.
#[derive(Debug, PartialEq, Serialize)]
pub struct Entry {
    pub id: String,
    /// ISO 8601.
    pub date: String,
    pub title: String,
    /// `applied`, `answered` when that was with other answers, `saved` by someone, `kept` before an apply, `returned` to, or
    /// `unfinished`: only partly applied.
    /// Package versions are `versions`.
    pub kind: &'static str,
}

/// What kind of entry a commit's subject says it is, and its title.
fn title_of(subject: &str) -> (&'static str, String) {
    let subject = subject.trim();
    if let Some(rest) = subject.strip_prefix(UNFINISHED) {
        return ("unfinished", title_of(rest).1);
    }
    let bare = subject.rsplit_once(" — ").map_or(subject, |(t, _)| t);
    let kinds = [("apply ", "applied"), ("answer ", "answered"), ("save ", "saved"), ("keep ", "kept"), ("rollback to ", "returned")];
    kinds
        .iter()
        .find_map(|(prefix, kind)| Some((*kind, bare.strip_prefix(prefix)?.to_string())))
        .unwrap_or(("applied", bare.to_string()))
}

/// Entries from `git log --format=%H%x09%cI%x09%s`.
pub(crate) fn entries(log: &str, title: impl Fn(&str) -> (&'static str, String)) -> Vec<Entry> {
    log.lines()
        .filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            let (id, date, subject) = (parts.next()?.to_string(), parts.next()?.to_string(), parts.next()?);
            let (kind, title) = title(subject);
            Some(Entry { id, date, title, kind })
        })
        .collect()
}

/// What System Snapshots shows, as JSON. It's all a user may see without a
/// password: names and paths, never what's in a file. With an entry's full id,
/// what going back to it would change instead.
pub fn view(id: Option<&str>) -> Result<Value> {
    let (json, by_hand) = with_changes()?;
    if let Some(id) = id {
        if id.len() != 40 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
            bail!("not the id of an entry");
        }
        return Ok(difference(&resolved(&manifest_at(id)?)?, &resolved(&json)?));
    }
    let log = capture_git(&["log", "--format=%H%x09%cI%x09%s"]).unwrap_or_default();
    let now = resolved(&json)?;
    let asked = crate::answers::of(json)?;
    let state = drift::remembered().unwrap_or_default();
    Ok(serde_json::json!({
        "name": now.meta.name,
        "desktop": now.desktop,
        "questions": asked.questions,
        "answers": asked.answers,
        "packages": now.packages.len(),
        "strata": crate::placement::strata(&now)?.iter().map(|s| &s.name).collect::<Vec<_>>(),
        "by_hand": by_hand,
        "left": left_over(state.left)?,
        "unfinished": state.unfinished.is_some(),
        "entries": entries(&log, title_of),
        "versions": crate::pkglock::entries(),
        "held": crate::pkglock::pin_status(),
        "snapshot": snapshot::current(),
        "follow": crate::follow::view(&now),
        "rolling": snapshot::rolling(),
        // How many are kept, and those there are.
        "restore_points": crate::restore::kept(),
        "points": crate::restore::view(),
    }))
}

/// What applying `new` over `now` would change, for a front-end to show.
fn difference(new: &Manifest, now: &Manifest) -> Value {
    let was = |f: &crate::manifest::FileSpec| now.unwritten.iter().find(|w| w.path == f.path).map(|w| &w.content);
    let waiting: Vec<&String> = new.unwritten.iter().filter(|f| was(f) != Some(&f.content)).map(|f| &f.path).collect();
    serde_json::json!({
        "changes": diff::compute(new, Some(now)),
        "downloads": mode_from(new, now) == Mode::Sync,
        // Files that would change, but need a secret that isn't kept.
        "waiting": waiting,
    })
}

/// What other answers would change: [`view`] for `manifest answers`. `new` is a
/// JSON object of answers by id. No secrets: anyone can see what a program was
/// called with.
pub fn view_answers(new: &str) -> Result<Value> {
    let new = serde_json::from_str(new).context("reading the answers")?;
    let (json, _) = with_changes()?;
    let now = resolved(&json)?;
    let changed = crate::answers::of(json)?.change(new)?;
    Ok(difference(changed.as_ref().map_or(&now, |c| &c.loaded.manifest), &now))
}

// ---------------------------------------------------------------------------
// internals
// ---------------------------------------------------------------------------

/// Record a manifest that's in place already, and what the system looks like with
/// it. Assumes a non-dry-run `ctx`.
fn commit(manifest_json: &str, message: &str, always: bool, seen: Option<&Value>, ctx: &Ctx) -> Result<()> {
    if write_entry(manifest_json, message, always, ctx)? {
        println!("  · recorded to manifest history (undo with `manifest rollback`)");
    } else {
        println!("  · manifest unchanged — nothing new to record");
    }
    // Neither is changed by writing something down.
    let state = drift::remembered().unwrap_or_default();
    remember(&scrub_secrets(manifest_json)?, seen, state.left, state.unfinished, state.own, None, ctx);
    Ok(())
}

/// Commit the scrubbed manifest, if it changed from the last recorded one or it's
/// to be recorded `always`. Returns whether it was.
fn write_entry(manifest_json: &str, message: &str, always: bool, ctx: &Ctx) -> Result<bool> {
    let _forget = Forget;
    ensure_repo(ctx)?;
    ctx.write_root(&format!("{DIR}/{FILE}"), &crate::disk::note(&scrub_secrets(manifest_json)?)?)?;
    ctx.sudo("git", &["-C", DIR, "add", FILE])?;
    // `diff --cached --quiet` exits 0 when nothing is staged-different.
    if !always && ctx.sudo_check("git", &["-C", DIR, "diff", "--cached", "--quiet"]) {
        return Ok(false);
    }
    ctx.sudo("git", &["-C", DIR, "commit", "-q", "--allow-empty", "-m", message])?;
    Ok(true)
}

/// Has the newest manifest read again once this is gone, whatever went wrong.
struct Forget;

impl Drop for Forget {
    fn drop(&mut self) {
        *NEWEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

/// Whatever is on the system now is what this manifest stands for.
fn remember(
    manifest_json: &str,
    seen: Option<&Value>,
    left: Vec<diff::Dropped>,
    unfinished: Option<String>,
    own: Own,
    mode: Option<Mode>,
    ctx: &Ctx,
) {
    if let Err(e) = drift::remember(manifest_json, seen, left, unfinished, own, mode, ctx) {
        println!("  · note: changes made by hand from here on can't be told apart ({e:#})");
    }
}

/// Create the history dir (root-only) and initialize the git repo + identity
/// if absent. Idempotent.
fn ensure_repo(ctx: &Ctx) -> Result<()> {
    exec::ensure_repo(DIR, "700", ctx)
}

/// Blank out the passwords, of users and Wi-Fi networks, in a manifest's JSON before it's committed. Also
/// the semantically-correct thing for rollback: re-applying a manifest to an
/// existing system shouldn't reset already-created accounts' passwords.
pub fn scrub_secrets(json: &str) -> Result<String> {
    let mut v: serde_json::Value = serde_json::from_str(json).context("parsing manifest to scrub")?;
    let questions = crate::survey::changeable(&v).unwrap_or_default();
    let asked: Vec<String> = questions.iter().filter(|q| q.qtype == "secret").map(|q| format!("{{{{{}}}}}", q.id)).collect();
    for at in ["/users", "/network/wifi"] {
        for u in v.pointer_mut(at).and_then(|u| u.as_array_mut()).into_iter().flatten() {
            if let Some(obj) = u.as_object_mut() {
                // Where a secret answer goes there's none to blank out.
                let asked = obj.get("password").and_then(|p| p.as_str()).is_some_and(|p| asked.iter().any(|a| a == p));
                if obj.contains_key("password") && !asked {
                    obj.insert("password".to_string(), serde_json::Value::Null);
                }
            }
        }
    }
    Ok(serde_json::to_string_pretty(&v)? + "\n")
}

/// A file only root can read, as text.
pub(crate) fn read_root(path: &str) -> Option<String> {
    if exec::is_root() {
        return std::fs::read_to_string(path).ok();
    }
    let out = as_root("cat").args(["--", path]).stderr(std::process::Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8(out.stdout).ok())?
}

/// Run `git -C DIR <args>` as root and capture stdout. Read-only helper, so it
/// runs regardless of dry-run (rollback --dry-run still needs to read the
/// target manifest to preview it).
fn capture_git(args: &[&str]) -> Result<String> {
    let out = as_root("git")
        .args(["-C", DIR])
        .args(args)
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_history_that_cant_be_read_isnt_an_empty_one() {
        let dir = std::env::temp_dir().join(format!("manifest-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let git = || Command::new("git");
        let run = |args: &[&str]| assert!(git().arg("-C").arg(&dir).args(args).output().unwrap().status.success(), "{args:?}");
        // No history, whoever asks.
        assert_eq!(recorded_in(&dir, FILE, || Command::new("false")).unwrap(), None);
        std::fs::create_dir_all(&dir).unwrap();
        run(&["init", "-q"]);
        assert_eq!(recorded_in(&dir, FILE, git).unwrap(), None);
        std::fs::write(dir.join(FILE), "{}\n").unwrap();
        run(&["add", FILE]);
        run(&["-c", "user.name=t", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "apply"]);
        assert_eq!(recorded_in(&dir, FILE, git).unwrap().as_deref(), Some("{}\n"));
        // `sudo` without a password ends with 1, as `false` does.
        assert!(recorded_in(&dir, FILE, || Command::new("false")).is_err());
        // A broken one says so too.
        std::fs::remove_file(dir.join(".git/HEAD")).unwrap();
        assert!(recorded_in(&dir, FILE, git).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_someone_did_by_hand_is_listed_and_not_undone() {
        let m = |on: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0","services":{{"system":[{on}]}}}}"#)).unwrap();
        let left = vec![
            diff::Dropped { category: "Services".into(), detail: "docker".into(), by_hand: true },
            diff::Dropped { category: "Users".into(), detail: "eve".into(), by_hand: false },
        ];
        let all = all_dropped(&m(r#""a""#), Some(&m(r#""a","b""#)), Some(&m(r#""a","b","sshd""#)), left);
        let told: Vec<_> = all.iter().map(|d| (d.detail.as_str(), d.by_hand)).collect();
        assert_eq!(told, [("b", false), ("docker", true), ("sshd", true), ("eve", false)]);
        assert!(all_dropped(&m(r#""a""#), None, None, vec![]).is_empty());
    }

    #[test]
    fn what_the_manifest_brings_itself_isnt_left_over() {
        let m = |rest: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{rest}}}"#)).unwrap();
        let old = m(r#""packages":["git","htop","manifest","libinput-gestures","waybar","zram-generator"]"#);
        let new = m(r#""desktop":"i3","system":{"zram":true},"gestures":[{"direction":"left","command":"x"}]"#);
        let left: Vec<_> = all_dropped(&new, Some(&old), None, vec![]).into_iter().map(|d| d.detail).collect();
        assert_eq!(left, ["htop", "waybar"]);
    }

    #[test]
    fn a_stratum_that_a_package_names_isnt_left_over() {
        let m = |rest: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{rest}}}"#)).unwrap();
        // As recorded before 2026-12-25, with the stratum written out.
        let old = m(r#""packages":["alpine:figlet"],"strata":[{"name":"alpine","distro":"alpine"}]"#);
        let new = m(r#""packages":["alpine:figlet"]"#);
        assert!(all_dropped(&new, Some(&old), Some(&old), vec![]).is_empty());
        for (new, now) in [(&new, &old), (&old, &new)] {
            let told = difference(new, now);
            assert_eq!((&told["changes"], &told["downloads"]), (&serde_json::json!([]), &serde_json::json!(false)));
        }
        let was = vec![diff::Dropped { category: "Strata".into(), detail: "alpine".into(), by_hand: false }];
        assert!(diff::still_dropped(was.clone(), &new).is_empty());
        // Another release of it is a change, and has to be downloaded.
        let sid = m(r#""packages":["alpine:figlet"],"strata":[{"name":"alpine","distro":"alpine","suite":"edge"}]"#);
        assert_eq!(difference(&sid, &new)["downloads"], true);
        // Without the package it is.
        let none = m(r#""packages":["htop"]"#);
        assert_eq!(diff::still_dropped(was, &none).len(), 1);
        let left: Vec<_> = all_dropped(&none, Some(&new), None, vec![]).into_iter().map(|d| d.detail).collect();
        assert_eq!(left, ["alpine:figlet", "alpine"]);
    }

    #[test]
    fn scrub_blanks_user_passwords_only() {
        let json = r#"{
            "schema_version": "1.0.0",
            "users": [
                {"name": "alice", "password": "hunter2", "sudo": true},
                {"name": "bob"}
            ],
            "network": {"wifi": [{"ssid": "Home", "password": "hunter22"}, {"ssid": "Guests", "open": true}]},
            "packages": ["git"]
        }"#;
        let out = scrub_secrets(json).unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["users"][0]["password"].is_null());
        assert_eq!(v["network"]["wifi"], serde_json::json!([{"ssid": "Home", "password": null}, {"ssid": "Guests", "open": true}]));
        assert_eq!(v["users"][0]["name"], "alice");
        assert_eq!(v["users"][0]["sudo"], true);
        // A user that never had a password stays as-is (no key injected).
        assert!(v["users"][1].get("password").is_none());
        // Non-secret fields untouched.
        assert_eq!(v["packages"][0], "git");
    }

    #[test]
    fn scrub_is_a_noop_without_users() {
        let json = r#"{"schema_version":"1.0.0","packages":["vim"]}"#;
        let v: serde_json::Value = serde_json::from_str(&scrub_secrets(json).unwrap()).unwrap();
        assert_eq!(v["packages"][0], "vim");
    }

    #[test]
    fn a_reference_is_a_count_or_a_revision_and_never_an_option() {
        assert_eq!(last_finished("apply b\napply a"), 1);
        assert_eq!(last_finished("apply c\nunfinished apply b\nunfinished apply b\napply a"), 3);
        assert_eq!((last_finished("apply a"), last_finished("unfinished apply b\nunfinished apply a")), (1, 1));
        let of = |r| refspec(r).unwrap();
        assert_eq!(of(None), "HEAD~1");
        assert_eq!(of(Some("3")), "HEAD~3");
        assert_eq!(of(Some("HEAD~2")), "HEAD~2");
        assert_eq!(of(Some("a1b2c3d")), "a1b2c3d");
        assert_eq!(of(Some("1234567")), "1234567"); // a short hash without letters
        for bad in ["", "--output=/etc/passwd", "HEAD:manifest.json", "a b"] {
            assert!(refspec(Some(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn entries_say_what_they_are() {
        let log = "aa\t2026-12-23T10:00:00+00:00\tsave Before — the change — 2026-12-23 10:00:00\n\
                   bb\t2026-12-22T10:00:00+00:00\tapply laptop — 2026-12-22 10:00:00\n\
                   cc\t2026-12-21T10:00:00+00:00\trollback to laptop — 2026-12-21 10:00:00\n\
                   dd\t2026-12-20T10:00:00+00:00\tunfinished apply laptop — 2026-12-20 10:00:00\n";
        let got: Vec<_> = entries(log, title_of).into_iter().map(|e| (e.id, e.kind, e.title)).collect();
        let want = [("aa", "saved", "Before — the change"), ("bb", "applied", "laptop"), ("cc", "returned", "laptop"), ("dd", "unfinished", "laptop")];
        assert_eq!(got, want.map(|(id, kind, title)| (id.to_string(), kind, title.to_string())));
        assert_eq!(tidy("  two\nlines\t here "), "two lines here");
    }
}
