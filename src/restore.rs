//! Restore points (`system.restore_points`): the whole system as it was before
//! something changed it, kept as a btrfs snapshot that the boot menu lists. The
//! way back from an update that doesn't start, where `manifest rollback` can't be
//! run.
//!
//! The system is in one btrfs subvolume, with `/home` in another, so a snapshot
//! of it has the packages, `/etc`, Bedrock Linux, the strata and the manifest's
//! own history, all from the same moment. What it doesn't have is the kernel,
//! which systemd-boot starts from the EFI partition. So that partition gets, in
//! `restore/`:
//!
//! * a copy of the kernel files each point goes with, named by their checksum,
//!   so points with the same kernel share it;
//! * `<id>.json`, everything known about the point ([`Point`]). It's here, and
//!   not in the system, as this is the one place every version of it shares.
//!
//! Each point has an entry in the boot menu. **The one picked there becomes the
//! system**: once it has started, a service makes it what starts by default, and
//! the one that was ([`Point::left`]) becomes a point itself. So the choice can
//! be undone the same way, and there's never a system running that the next
//! package change wouldn't know to be the real one.
//!
//! The boot entry says which subvolume is the system. Nothing is renamed.

use crate::base::Base;
use crate::exec::{self, as_root, quote, Ctx};
use crate::manifest::Manifest;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// What the package manager runs before it changes anything.
fn hook() -> &'static str {
    hook_for(Base::here())
}

fn hook_for(base: Base) -> &'static str {
    match base {
        Base::Arch => "/etc/pacman.d/hooks/05-manifest-restore-point.hook",
        Base::Debian | Base::Ubuntu => "/etc/apt/apt.conf.d/05manifest-restore-point",
        Base::Fedora => "/etc/dnf/libdnf5-plugins/actions.d/05-manifest-restore-point.actions",
        Base::OpenSuse => "/usr/lib/zypp/plugins/commit/05-manifest-restore-point",
    }
}

const SERVICE: &str = "/etc/systemd/system/manifest-restore-point.service";
const UNIT: &str = "manifest-restore-point.service";
/// The start of the hook's line that says how many are kept.
const KEEPS: &str = "Keeps: ";
/// Where the hook says the EFI partition is. The manifest does too, but to have
/// all of that read takes longer than the rest of what's looked up.
const BOOTS_FROM: &str = "EFI partition: ";
/// The process that's changing the system and has made its restore point.
const HOLDER: &str = "/run/manifest-restore-point";
/// Fedora's hook makes this when a package is replaced or goes, or a kernel comes.
const REPLACES: &str = "/run/manifest-packages-change";
/// The only filesystem they can be made on.
pub const FILESYSTEM: &str = "btrfs";
/// The folder on the EFI partition.
const STORE: &str = "restore";
/// The end of a subvolume's name while it's being made or deleted. Only these are
/// ever cleaned up without a point that says so.
const PARTIAL: &str = ".partial";
/// Where systemd-boot reads which entry to start just once.
const ONCE: &str = "/sys/firmware/efi/efivars/LoaderEntryOneShot-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
/// More would crowd the boot menu.
pub const MOST: u32 = 20;
/// With less than this part of the disk free, the oldest point makes way.
const TIGHT_PERCENT: u64 = 10;

/// A system that can be started from the boot menu, besides the one that starts
/// by default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Point {
    /// When it was made, which is also its name.
    pub id: String,
    /// What it's called after its date: "before updating".
    pub title: String,
    /// The day and time, for people.
    pub made: String,
    /// It was the system until another one was picked in the boot menu. It may
    /// hold what nothing else has, so the newest of these is never cleaned up.
    #[serde(default)]
    pub left: bool,
    subvolume: String,
    /// The kernel files that were on the EFI partition, and their copies' names.
    files: BTreeMap<String, String>,
    /// The boot entry that started it as the system: its file's name and text.
    entry: String,
    text: String,
    /// loader.conf.
    loader: String,
}

// ---------------------------------------------------------------------------
// Boot entries
// ---------------------------------------------------------------------------

/// The subvolume a boot entry starts.
fn subvolume_in(entry: &str) -> Option<&str> {
    let options = entry.lines().find_map(|l| l.trim().strip_prefix("options"))?;
    options.split_whitespace().find_map(|o| o.strip_prefix("rootflags=subvol=")?.split(',').next())
}

/// Whether an entry starts the copies of kernel files, and not the usual ones.
fn in_store(entry: &str) -> bool {
    entry.contains(&format!(" /{STORE}/"))
}

/// `entry`, starting `subvolume` instead, with the copies of its kernel files if
/// `files` are given.
fn retarget(entry: &str, subvolume: &str, files: Option<&BTreeMap<String, String>>) -> String {
    let mut out = String::new();
    for line in entry.lines() {
        let (key, value) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let value = value.trim();
        match (key, files) {
            ("options", _) => {
                let options: Vec<String> = value
                    .split_whitespace()
                    .map(|o| match o.strip_prefix("rootflags=subvol=") {
                        Some(now) => format!("rootflags=subvol={subvolume}{}", now.find(',').map_or("", |i| &now[i..])),
                        None => o.to_string(),
                    })
                    .collect();
                out.push_str(&format!("options {}\n", options.join(" ")));
            }
            ("linux" | "initrd", Some(files)) => {
                let path = match files.get(value.trim_start_matches('/')) {
                    Some(copy) => format!("/{STORE}/{copy}"),
                    None => value.to_string(),
                };
                out.push_str(&format!("{key} {path}\n"));
            }
            _ => out.push_str(&format!("{line}\n")),
        }
    }
    out
}

/// The name of a point's entry in the boot menu.
fn entry_of(id: &str) -> String {
    format!("restore-{id}.conf")
}

/// The point an EFI variable says to start: its attributes in four bytes, then
/// the entry's name in UTF-16, with a zero at the end.
fn point_in(variable: &[u8]) -> Option<String> {
    let units: Vec<u16> = variable.get(4..)?.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
    let name = String::from_utf16(&units).ok()?;
    Some(name.trim_end_matches('\0').strip_prefix("restore-")?.strip_suffix(".conf")?.to_string())
}

/// When a point was made, from its name: `2026-12-25-123110` is
/// `2026-12-25T12:31:10Z`.
fn date_of(id: &str) -> Option<String> {
    let (day, time) = (id.get(..10)?, id.get(11..17)?);
    time.bytes().all(|b| b.is_ascii_digit()).then(|| format!("{day}T{}:{}:{}Z", &time[..2], &time[2..4], &time[4..]))
}

/// The boot menu's entry for a point.
fn menu_entry(p: &Point) -> String {
    let name = p.text.lines().find_map(|l| l.strip_prefix("title")).unwrap_or("Linux").trim();
    let name = name.split(" (").next().unwrap_or(name);
    let mut out = format!("title {name}, {}, {}\nsort-key manifest-restore\nversion {}\n", p.made, p.title, p.id);
    for line in retarget(&p.text, &p.subvolume, Some(&p.files)).lines() {
        let key = line.split_whitespace().next().unwrap_or_default();
        if !matches!(key, "title" | "sort-key" | "version" | "") {
            out.push_str(&format!("{line}\n"));
        }
    }
    out
}

/// A file that belongs to the installed kernels. Not the fallback initramfs,
/// which is large, and only for a computer whose hardware changed.
fn is_kernel_file(name: &str) -> bool {
    name.starts_with("vmlinuz-")
        || (name.starts_with("initramfs-") && name.ends_with(".img") && !name.ends_with("-fallback.img"))
        || name.ends_with("-ucode.img")
}

/// Which points go when `keep` may stay: the oldest beyond that, and of the
/// systems that were left all but the newest.
fn too_many(points: &[Point], keep: usize) -> Vec<String> {
    let (left, made): (Vec<&Point>, Vec<&Point>) = points.iter().partition(|p| p.left);
    made.into_iter().skip(keep).chain(left.into_iter().skip(1)).map(|p| p.id.clone()).collect()
}

// ---------------------------------------------------------------------------
// This system
// ---------------------------------------------------------------------------

/// Where things are, and which subvolume is running.
struct Place {
    esp: PathBuf,
    /// The filesystem's device. `None` in tests, which have no btrfs.
    device: Option<String>,
    running: String,
}

/// The computer's parts, or why it can't have restore points.
fn here(esp: &str) -> Result<Place> {
    let root = crate::disk::mounted("/");
    if root.fstype != FILESYSTEM {
        bail!("they need btrfs, and this system is on {}", root.fstype);
    }
    let Some(running) = crate::boot::btrfs_subvolume(&root.options) else {
        bail!("the system isn't in a btrfs subvolume of its own");
    };
    let home = crate::disk::mounted("/home");
    if (&root.source, Some(running)) == (&home.source, crate::boot::btrfs_subvolume(&home.options)) {
        bail!("/home is in the system's subvolume, so everyone's files would go back too");
    }
    if fstab_names_root(&fs::read_to_string("/etc/fstab").unwrap_or_default()) {
        bail!("/etc/fstab says which subvolume `/` is, and only the boot entry may: take `subvol=` and `subvolid=` out of that line");
    }
    let place = Place { esp: PathBuf::from(esp), running: running.to_string(), device: Some(root.source) };
    // Only root sees into the EFI partition, and an apply is run by anyone who
    // has `sudo`.
    let loader = as_root("test").arg("-e").arg(place.esp.join("loader/loader.conf")).status();
    if !loader.is_ok_and(|s| s.success()) {
        bail!("they need systemd-boot, and {esp} doesn't have it");
    }
    Ok(place)
}

/// Whether fstab holds `/` to one subvolume, which a restore point isn't.
fn fstab_names_root(fstab: &str) -> bool {
    fstab.lines().any(|l| {
        let mut words = l.split_whitespace().filter(|_| !l.trim_start().starts_with('#')).skip(1);
        words.next() == Some("/") && words.nth(1).is_some_and(|o| o.split(',').any(|o| o.starts_with("subvol")))
    })
}

impl Place {
    fn store(&self) -> PathBuf {
        self.esp.join(STORE)
    }

    fn entry_path(&self, name: &str) -> PathBuf {
        self.esp.join("loader/entries").join(name)
    }

    /// Run a script with the whole filesystem in `$top`, where every subvolume
    /// is a folder. It's mounted for that script alone.
    fn btrfs(&self, script: &str) -> Result<()> {
        let Some(device) = &self.device else { return Ok(()) };
        let script = format!(
            "set -e\ntop=/run/manifest-btrfs\nmkdir -p \"$top\"\nmount -t btrfs -o subvolid=5 {} \"$top\"\n{script}",
            quote(device)
        );
        let out = Command::new("unshare").args(["--mount", "--propagation", "private", "sh", "-c", &script]).output()?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// The points, newest first. Not the one that's running.
    fn points(&self) -> Vec<Point> {
        let mut out: Vec<Point> = self.all_points().into_iter().filter(|p| p.subvolume != self.running).collect();
        out.sort_by(|a, b| b.id.cmp(&a.id));
        out
    }

    fn all_points(&self) -> Vec<Point> {
        let files = fs::read_dir(self.store()).into_iter().flatten().flatten();
        files
            .filter(|f| f.path().extension().is_some_and(|e| e == "json"))
            .filter_map(|f| serde_json::from_str(&fs::read_to_string(f.path()).ok()?).ok())
            .collect()
    }

    /// The boot entry that starts by default: its file's name and text, and
    /// loader.conf's.
    fn default_entry(&self) -> Result<(String, String, String)> {
        let loader = fs::read_to_string(self.esp.join("loader/loader.conf")).context("reading loader.conf")?;
        let name = loader
            .lines()
            .find_map(|l| l.strip_prefix("default"))
            .map(|n| n.trim().to_string())
            .context("loader.conf doesn't say which entry starts")?;
        let text = fs::read_to_string(self.entry_path(&name)).with_context(|| format!("reading the boot entry {name}"))?;
        Ok((name, text, loader))
    }

    /// Copy the kernel files as they are now, and say which is which.
    fn keep_kernels(&self) -> Result<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        let names = self.kernel_files();
        let sums = checksums(names.iter().map(|n| self.esp.join(n)).collect())?;
        for (name, sum) in names.into_iter().zip(sums) {
            let from = self.esp.join(&name);
            let copy = self.store().join(&sum);
            if !copy.exists() {
                replace(&copy, &fs::read(&from)?).with_context(|| format!("keeping {name}, for which the EFI partition may be too full"))?;
            }
            out.insert(name, sum);
        }
        if !out.keys().any(|n| n.starts_with("vmlinuz-")) {
            bail!("there's no kernel on {}", self.esp.display());
        }
        Ok(out)
    }

    fn kernel_files(&self) -> Vec<String> {
        let files = fs::read_dir(&self.esp).into_iter().flatten().flatten();
        files.filter_map(|f| f.file_name().into_string().ok()).filter(|n| is_kernel_file(n)).collect()
    }

    fn write_point(&self, p: &Point) -> Result<()> {
        replace(&self.store().join(format!("{}.json", p.id)), serde_json::to_string_pretty(p)?.as_bytes())?;
        replace(&self.entry_path(&entry_of(&p.id)), menu_entry(p).as_bytes())
    }

    /// Take a point out of the menu. Its subvolume stays.
    fn forget(&self, id: &str) {
        let _ = fs::remove_file(self.entry_path(&entry_of(id)));
        let _ = fs::remove_file(self.store().join(format!("{id}.json")));
    }

    fn delete(&self, p: &Point) -> Result<()> {
        if p.subvolume == self.running {
            bail!("that's the system that's running");
        }
        let rename = format!("cd \"$top\"\nif [ -d {0} ]; then mv -T {0} {0}{PARTIAL}; fi", quote(&p.subvolume));
        let gone = self.btrfs(&format!("{rename}\n{}", delete_partial()));
        if gone.is_err() {
            self.btrfs(&rename).with_context(|| format!("deleting the restore point of {}", p.made))?;
        }
        self.forget(&p.id);
        self.clean_kernels()?;
        gone.or_else(|_| self.btrfs(&delete_partial()))
    }

    /// Delete the copies of kernels no point uses, and what [`PARTIAL`] marks.
    fn clean(&self) -> Result<()> {
        self.clean_kernels()?;
        self.btrfs(&delete_partial())
    }

    fn clean_kernels(&self) -> Result<()> {
        let points = self.all_points();
        for f in fs::read_dir(self.store())?.flatten() {
            let Ok(name) = f.file_name().into_string() else { continue };
            let used = points.iter().any(|p| p.files.values().any(|v| *v == name));
            if !name.ends_with(".json") && !used {
                fs::remove_file(f.path())?;
            }
        }
        Ok(())
    }

    /// Make a restore point of the running system, and let go of the oldest.
    fn make(&self, title: &str, keep: u32, id: &str, made: &str) -> Result<()> {
        // Whoever changes the system it started from the boot menu means to
        // stay on it.
        self.started(id, made)?;
        fs::create_dir_all(self.store())?;
        if self.is_tight() {
            if let Some(oldest) = self.points().iter().rev().find(|p| !p.left) {
                println!("  · the disk is nearly full: letting go of the restore point of {}", oldest.made);
                self.delete(oldest)?;
            }
        }
        let (entry, text, loader) = self.default_entry()?;
        if subvolume_in(&text).is_none() {
            bail!("the boot entry {entry} doesn't say which subvolume the system is in");
        }
        let mut files = self.keep_kernels();
        // The EFI partition can be full of older ones' kernels.
        while files.is_err() {
            let Some(oldest) = self.points().into_iter().rev().find(|p| !p.left) else { break };
            self.delete(&oldest)?;
            files = self.keep_kernels();
        }
        let files = files?;
        let subvolume = format!("@{id}");
        // A snapshot leaves out the subvolumes inside, such as a container's, and
        // has a folder there that can't be written to. So each gets its own;
        // those of another program that makes snapshots don't.
        //
        // Without the packages pacman downloaded: they can be again, and would
        // stay on the disk for as long as the point does. And without the lock
        // pacman holds while its hook runs. A link would lead out of the
        // snapshot, to what's in use.
        self.btrfs(&format!(
            "sync -f /\nnew=\"$top\"/{subvolume}{PARTIAL}\n\
             [ ! -e \"$top\"/{subvolume} ]\n[ ! -e \"$new\" ]\nrun={}\n\
             btrfs subvolume snapshot \"$top/$run\" \"$new\"\n\
             btrfs subvolume list \"$top\" | cut -d' ' -f9- | sort | while IFS= read -r s; do\n\
             case \"$s\" in */.snapshots | */.snapshots/*) continue ;; \"$run\"/*) s=${{s#\"$run\"/}} ;; *) continue ;; esac\n\
             rmdir \"$new/$s\"\nbtrfs subvolume snapshot \"$top/$run/$s\" \"$new/$s\"\ndone\n\
             for p in \"$new\" \"$new\"/bedrock/strata/*; do\n\
             if [ -L \"$p\" ]; then continue; fi\n\
             if [ -d \"$p/var/lib/dpkg\" ] && [ \"$(realpath \"$p/var/cache/apt/archives\")\" = \"$p/var/cache/apt/archives\" ]; then find \"$p/var/cache/apt/archives\" -name '*.deb' -delete; fi\n\
             if [ ! -d \"$p/var/lib/pacman\" ]; then continue; fi\n\
             if [ -d \"$p/var/cache/pacman/pkg\" ] && [ \"$(realpath \"$p/var/cache/pacman/pkg\")\" = \"$p/var/cache/pacman/pkg\" ]; then find \"$p/var/cache/pacman/pkg\" -mindepth 1 -delete; fi\n\
             if [ \"$(realpath \"$p/var/lib/pacman\")\" = \"$p/var/lib/pacman\" ]; then rm -f \"$p/var/lib/pacman/db.lck\"; fi\ndone\n\
             mv -T \"$new\" \"$top\"/{subvolume}\nsync -f \"$top\"\n\
             # One that can't be deleted now can be next time.\n{} || true",
            quote(&self.running),
            delete_partial()
        ))
        .context("making the btrfs snapshot")?;
        let point = Point {
            id: id.into(),
            title: title.into(),
            made: made.into(),
            left: false,
            subvolume,
            files,
            entry,
            text,
            loader,
        };
        self.write_point(&point)?;
        let points = self.points();
        // Not this one, though a wrong clock may have made it the oldest.
        for old in too_many(&points, keep as usize).into_iter().filter(|old| old != id) {
            if let Some(p) = points.iter().find(|p| p.id == old) {
                self.delete(p)?;
            }
        }
        self.clean_kernels()
    }

    fn is_tight(&self) -> bool {
        self.device.is_some() && room_at(c"/").is_some_and(|(size, free)| free < size / 100 * TIGHT_PERCENT)
    }

    /// If the running system was picked in the boot menu, make it the one that
    /// starts by default. Returns the point it was.
    ///
    /// The computer can lose power anywhere in this. The entry that starts is
    /// changed in one step, to the copies of the kernel files, which exist; only
    /// then do the files with the usual names change. What wasn't finished is at
    /// the next start.
    fn started(&self, id: &str, made: &str) -> Result<Option<Point>> {
        let (old_entry, old_text, old_loader) = self.default_entry()?;
        let Some(old_subvolume) = subvolume_in(&old_text) else { return Ok(None) };
        let switched = old_subvolume == self.running;
        if switched && !in_store(&old_text) {
            return Ok(None);
        }
        let Some(point) = self.all_points().into_iter().find(|p| p.subvolume == self.running) else {
            // Started by hand, from an entry that isn't ours.
            return Ok(None);
        };

        if !switched {
            let known: Vec<Point> = self.all_points().into_iter().filter(|p| p.subvolume == old_subvolume).collect();
            // One that wasn't finished with is still the point it was, and the
            // files with the usual names may not be its own.
            if known.is_empty() || !in_store(&old_text) {
                let files = self.keep_kernels()?;
                self.write_point(&Point {
                    // A point may be made in the same second.
                    id: format!("{id}-left"),
                    title: "until you went back".into(),
                    made: made.into(),
                    left: true,
                    subvolume: old_subvolume.into(),
                    files,
                    entry: old_entry.clone(),
                    text: old_text.clone(),
                    loader: old_loader,
                })?;
                known.iter().for_each(|p| self.forget(&p.id));
            }
            replace(&self.entry_path(&point.entry), retarget(&point.text, &self.running, Some(&point.files)).as_bytes())?;
        }
        replace(&self.esp.join("loader/loader.conf"), point.loader.as_bytes())?;
        // Those the engine wrote for the system that was left would start that
        // one with this one's kernels.
        for f in fs::read_dir(self.esp.join("loader/entries"))?.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name.starts_with("manifest-") && name != point.entry {
                fs::remove_file(f.path())?;
            }
        }
        for (name, copy) in &point.files {
            replace(&self.esp.join(name), &fs::read(self.store().join(copy))?)?;
        }
        for name in self.kernel_files().iter().filter(|n| !point.files.contains_key(*n)) {
            fs::remove_file(self.esp.join(name))?;
        }
        replace(&self.entry_path(&point.entry), retarget(&point.text, &self.running, None).as_bytes())?;
        self.forget(&point.id);
        self.clean()?;
        Ok(Some(point))
    }
}

/// The size of the filesystem at `path`, and how much is free, as `df` has them.
#[cfg(unix)]
fn room_at(path: &std::ffi::CStr) -> Option<(u64, u64)> {
    // SAFETY: `stat` is only read if it was filled.
    let stat = unsafe {
        let mut stat = std::mem::zeroed::<libc::statvfs>();
        (libc::statvfs(path.as_ptr(), &mut stat) == 0).then_some(stat)?
    };
    Some((stat.f_blocks * stat.f_frsize, stat.f_bavail * stat.f_frsize))
}

#[cfg(not(unix))]
fn room_at(_path: &std::ffi::CStr) -> Option<(u64, u64)> {
    None
}

/// For [`Place::btrfs`]: what wasn't finished, or is no longer wanted.
fn delete_partial() -> String {
    format!("for s in \"$top\"/@*{PARTIAL}; do [ ! -d \"$s\" ] || btrfs subvolume delete --recursive \"$s\"; done")
}

/// The files' checksums, worked out at the same time: an initramfs is large.
fn checksums(files: Vec<PathBuf>) -> Result<Vec<String>> {
    let start = |f: &PathBuf| Command::new("sha256sum").arg("--").arg(f).stdout(Stdio::piped()).stderr(Stdio::null()).spawn();
    let running: Vec<_> = files.iter().map(start).collect();
    let mut sums = Vec::new();
    // All are waited for, also if one fails.
    for (file, sha) in files.iter().zip(running) {
        let out = sha.and_then(|s| s.wait_with_output());
        sums.push(out.map_err(anyhow::Error::from).and_then(|out| {
            let sum: String = String::from_utf8_lossy(&out.stdout).trim_start_matches('\\').chars().take(16).collect();
            if !out.status.success() || sum.len() != 16 {
                bail!("couldn't read {}", file.display());
            }
            Ok(sum)
        }));
    }
    sums.into_iter().collect()
}

/// Write a file so that it's either the old one or all of the new one, whenever
/// the power goes.
fn replace(path: &Path, content: &[u8]) -> Result<()> {
    let new = path.with_file_name(".manifest.new");
    let write = || -> std::io::Result<()> {
        let mut f = fs::File::create(&new)?;
        f.write_all(content)?;
        f.sync_all()?;
        fs::rename(&new, path)?;
        fs::File::open(path.parent().unwrap_or(Path::new("/")))?.sync_all()
    };
    write().map_err(|e| {
        let _ = fs::remove_file(&new);
        anyhow::anyhow!("writing {}: {e}", path.display())
    })
}

// ---------------------------------------------------------------------------
// The setting
// ---------------------------------------------------------------------------

/// Turn them on, keeping this many, or off with 0. Points that exist stay.
pub fn set_up(keep: u32, esp: &str, ctx: &Ctx) -> Result<()> {
    if keep == 0 {
        if ctx.dry_run || Path::new(hook()).exists() {
            println!("  · restore points: off. Those there are stay in the boot menu; `manifest restore-points` lists them");
            ctx.sudo("rm", &["-f", hook()])?;
        }
        // Someone who picks an old one can come back, so this system must
        // notice when it was picked.
        if !ctx.dry_run && Path::new(SERVICE).exists() && !any_left(ctx) {
            let _ = ctx.sudo("systemctl", &["disable", UNIT]);
            ctx.sudo("rm", &["-f", SERVICE])?;
        }
        return Ok(());
    }
    if !ctx.dry_run {
        if let Err(e) = here(esp) {
            println!("  · note: no restore points are made here: {e}");
            return Ok(());
        }
    }
    println!("  · restore points: the last {keep} are in the boot menu");
    let exe = crate::pkglock::hook_exe();
    ctx.write_root(hook_for(ctx.base), &hook_text(ctx.base, keep, esp, &exe))?;
    if ctx.base == Base::OpenSuse {
        ctx.sudo("chmod", &["755", hook_for(ctx.base)])?;
    }
    ctx.write_root(SERVICE, &service_text(esp, &exe))?;
    ctx.sudo("systemctl", &["enable", UNIT])
}

/// Whether there are points. The EFI partition is root's.
fn any_left(ctx: &Ctx) -> bool {
    ctx.sudo_check("sh", &["-c", &format!("ls {}/{STORE}/*.json", quote(&esp()))])
}

fn hook_text(base: Base, keep: u32, esp: &str, exe: &str) -> String {
    if base.apt() {
        // apt gives a program that asks for the second version what it's about to
        // do ([`changes`]). It's asked by the program's name.
        return format!(
            "// Managed by Manifest OS: a restore point before packages change.\n// {KEEPS}{keep}\n// {BOOTS_FROM}{esp}\n\
             DPkg::Pre-Install-Pkgs {{ \"{exe} restore-points before-packages || true\"; }};\n\
             DPkg::Tools::Options::{exe}::Version \"2\";\n"
        );
    }
    if base == Base::OpenSuse {
        return format!(
            "#!/bin/sh\n# Managed by Manifest OS: a restore point before packages change.\n# {KEEPS}{keep}\n# {BOOTS_FROM}{esp}\n{}",
            crate::zypp::plugin("restore-point", exe)
        );
    }
    if base == Base::Fedora {
        // The first line is once for each package that goes or is replaced, and
        // the same command isn't run twice. A new kernel goes beside the old one,
        // but it's the one that starts. The last is once, whatever changes.
        return format!(
            "# Managed by Manifest OS: a restore point before packages change.\n# {KEEPS}{keep}\n# {BOOTS_FROM}{esp}\n\
             pre_transaction:*:out:enabled=host-only:/usr/bin/touch {REPLACES}\n\
             pre_transaction:kernel-core:in:enabled=host-only:/usr/bin/touch {REPLACES}\n\
             pre_transaction:::enabled=host-only:/bin/sh -c {exe}\\ restore-points\\ before-packages\\ >&2\n"
        );
    }
    format!(
        "# Managed by Manifest OS: a restore point before packages change.\n# {KEEPS}{keep}\n# {BOOTS_FROM}{esp}\n\
         [Trigger]\nType = Package\nOperation = Upgrade\nOperation = Remove\nTarget = *\n\n\
         [Action]\nDescription = Making a restore point...\nWhen = PreTransaction\nExec = {exe} restore-points before-packages\n"
    )
}

fn service_text(esp: &str, exe: &str) -> String {
    format!(
        "# Managed by Manifest OS: what's picked in the boot menu becomes the system.\n\
         [Unit]\nDescription=Stay on the restore point picked in the boot menu\nRequiresMountsFor={esp}\nAfter=display-manager.service network.target\n\n\
         [Service]\nType=oneshot\nExecStart={exe} restore-points started\n\n\
         [Install]\nWantedBy=multi-user.target\n"
    )
}

/// How many this system keeps, if it makes any.
pub fn kept() -> Option<u32> {
    said(&fs::read_to_string(hook()).ok()?, KEEPS)?.parse().ok()
}

fn esp() -> String {
    if let Some(esp) = fs::read_to_string(hook()).ok().and_then(|h| said(&h, BOOTS_FROM)) {
        return esp;
    }
    crate::history::current().and_then(|m| m.boot).map_or_else(|| Base::here().esp().into(), |b| b.esp)
}

/// What a comment of the hook says after `what`. Hooks from before it was in
/// there don't.
fn said(hook: &str, what: &str) -> Option<String> {
    let comments = hook.lines().filter_map(|l| l.strip_prefix("# ").or_else(|| l.strip_prefix("// ")));
    comments.into_iter().find_map(|l| l.strip_prefix(what)).map(|v| v.trim().to_string())
}

/// Whether what apt is about to do changes or removes anything that's there.
/// Its answer has a line for each step, after a blank one:
/// `package old-version < new-version /its/file.deb`.
fn changes(apt: &str) -> bool {
    let Some((_, steps)) = apt.split_once("\n\n") else { return true };
    steps.lines().any(|l| {
        let words: Vec<&str> = l.split_whitespace().collect();
        matches!(words[..], [_, old, _, _, what] if old != "-" && what != "**CONFIGURE**")
    })
}

/// Before `what`: a restore point, if this system makes them. That it couldn't
/// be made is said, and doesn't stop what was asked for: a full disk may be just
/// what someone is putting right.
pub fn before(what: &str, ctx: &Ctx) {
    if kept().is_none() {
        return;
    }
    println!("→ Making a restore point");
    if ctx.dry_run {
        return;
    }
    let me = std::process::id().to_string();
    let exe = crate::pkglock::hook_exe();
    let made = as_root(&exe).args(["restore-points", "make", "--before", what, "--holder", &me]).status();
    if !made.is_ok_and(|s| s.success()) {
        println!("  · note: there's no restore point of the system as it is now; why is above");
    }
}

/// What's wrong with the setting itself.
pub fn check(manifest: &Manifest) -> Result<()> {
    match manifest.system.restore_points {
        Some(n) if n > MOST => bail!("`system.restore_points` can be at most {MOST}: each one is a line in the boot menu"),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// Commands. These run as root.
// ---------------------------------------------------------------------------

/// A name in UTC, so that a later one always sorts later, and the time on the
/// clock for people.
fn now() -> (String, String) {
    let at = exec::now();
    (exec::clock(at, true, c"%Y-%m-%d-%H%M%S"), exec::clock(at, false, c"%-d %b %H:%M"))
}

/// A title for a line in the boot menu. A manifest's name can be anything.
fn one_line(title: &str) -> String {
    title.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(60).collect()
}

/// Make one now. `holder` is the process it's for, which goes on to change
/// packages: pacman's hook needn't make another for each step.
pub fn make(before: Option<&str>, holder: Option<u32>) -> Result<()> {
    let keep = kept().context("this system doesn't make restore points. Set `system.restore_points` in its manifest")?;
    let title = one_line(&before.map_or_else(|| "made by hand".to_string(), |b| format!("before {b}")));
    let (id, made) = now();
    here(&esp())?.make(&title, keep, &id, &made)?;
    if let Some(pid) = holder {
        fs::write(HOLDER, pid.to_string())?;
    }
    println!("  · made the restore point of {made}, {title}");
    Ok(())
}

/// The package manager's hook.
pub fn before_packages() -> Result<()> {
    if Base::here().apt() {
        // All of it, or apt takes it for a failure.
        let mut steps = String::new();
        std::io::stdin().read_to_string(&mut steps)?;
        if !changes(&steps) {
            return Ok(());
        }
    }
    if Base::here() == Base::Fedora && fs::remove_file(REPLACES).is_err() {
        return Ok(()); // It only adds some.
    }
    let held = fs::read_to_string(HOLDER).ok().and_then(|pid| fs::read_to_string(format!("/proc/{}/comm", pid.trim())).ok());
    if held.is_some_and(|comm| comm.trim() == "manifest") {
        return Ok(());
    }
    make(Some("changing packages"), None)
}

/// At every start.
pub fn started() -> Result<()> {
    let (id, made) = now();
    if let Some(p) = here(&esp())?.started(&id, &made)? {
        println!("this is the system of {}, {}. It starts by default from now on, and the one before it is in the boot menu", p.made, p.title);
    }
    Ok(())
}

pub fn show() -> Result<()> {
    let points = here(&esp())?.points();
    if points.is_empty() {
        println!("There are no restore points.");
        return Ok(());
    }
    let next = next();
    for (n, p) in points.iter().enumerate() {
        let picked = if next.as_ref() == Some(&p.id) { "  (picked for the next start)" } else { "" };
        println!("  {:>2}  {}, {}{picked}", n + 1, p.made, p.title);
    }
    println!("\nGo back to one with `manifest restore-points use NUMBER`, or pick it in the boot menu.");
    if next.is_some() {
        println!("`manifest restore-points stay` forgets the one that's picked.");
    }
    Ok(())
}

/// For front-ends: the points, newest first.
pub fn list() -> Vec<Point> {
    here(&esp()).map(|h| h.points()).unwrap_or_default()
}

/// The one picked for the next start, if there is.
fn next() -> Option<String> {
    point_in(&fs::read(ONCE).ok()?)
}

/// [`list`] for a window: what someone has to know to pick one.
pub fn view() -> serde_json::Value {
    let next = next();
    let of = |p: Point| {
        serde_json::json!({
            "id": p.id, "title": p.title, "date": date_of(&p.id), "left": p.left, "next": next.as_ref() == Some(&p.id),
        })
    };
    list().into_iter().map(of).collect()
}

fn find(place: &Place, which: &str) -> Result<Point> {
    let points = place.points();
    let by_number = which.parse::<usize>().ok().and_then(|n| points.get(n.checked_sub(1)?).cloned());
    by_number
        .or_else(|| points.iter().find(|p| p.id == which).cloned())
        .with_context(|| format!("there's no restore point {which}. `manifest restore-points` lists them"))
}

/// Start `which` the next time, as if it was picked in the boot menu.
pub fn go_back_to(which: &str) -> Result<()> {
    let point = find(&here(&esp())?, which)?;
    if !start_once(&entry_of(&point.id)) {
        bail!("couldn't tell the boot menu. Restart, and pick it there");
    }
    println!("✓ The next start goes back to {}, {}. Restart the computer when you're ready.", point.made, point.title);
    Ok(())
}

/// Start this entry the next time, or with "" what always starts.
fn start_once(entry: &str) -> bool {
    Command::new("bootctl").args(["set-oneshot", entry]).status().is_ok_and(|s| s.success())
}

/// Forget which one was picked for the next start.
pub fn stay() -> Result<()> {
    if next().is_none() {
        println!("No restore point is picked for the next start.");
        return Ok(());
    }
    if !start_once("") {
        bail!("couldn't tell the boot menu. Pick this system there when the computer starts");
    }
    println!("✓ The next start is this system, as always.");
    Ok(())
}

pub fn delete(which: &str) -> Result<()> {
    let place = here(&esp())?;
    let point = find(&place, which)?;
    if next().as_ref() == Some(&point.id) {
        stay()?;
    }
    place.delete(&point)?;
    println!("✓ Deleted the restore point of {}, {}.", point.made, point.title);
    Ok(())
}

/// Run this same command as root, if that isn't who's running it. `None` if it is.
pub fn as_root_again() -> Option<Result<()>> {
    if exec::is_root() {
        return None;
    }
    let exe = std::env::current_exe().map_or_else(|_| "manifest".into(), |p| p.to_string_lossy().into_owned());
    Some(match as_root(&exe).args(std::env::args_os().skip(1)).status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => Err(e.into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hook_says_where_the_efi_partition_is() {
        for base in crate::base::ALL {
            let hook = hook_text(*base, 5, "/efi", "/usr/bin/manifest");
            assert_eq!(said(&hook, BOOTS_FROM).as_deref(), Some("/efi"));
            assert_eq!(said(&hook, KEEPS).as_deref(), Some("5"));
        }
        assert_eq!(said("# Keeps: 5\n[Trigger]\n", BOOTS_FROM), None);
    }

    #[test]
    fn apt_says_whether_anything_there_changes() {
        let step = |line: &str| changes(&format!("VERSION 2\nAPT::Architecture=amd64\n\n{line}\n"));
        assert!(step("bash 5.2-1 < 5.2-2 /var/cache/apt/archives/bash_5.2-2_amd64.deb"));
        assert!(step("bash 5.2-1 > - **REMOVE**"));
        assert!(!step("htop - < 3.4-1 /var/cache/apt/archives/htop_3.4-1_amd64.deb\nhtop 3.4-1 < 3.4-1 **CONFIGURE**"));
        // If it said nothing that can be read, there may be a reason to go back.
        assert!(changes(""));
    }

    #[test]
    fn checksums_are_in_the_order_asked_for() {
        let dir = std::env::temp_dir().join(format!("manifest-checksums-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, len: usize| {
            fs::write(dir.join(name), vec![b'a'; len]).unwrap();
            dir.join(name)
        };
        let files = vec![file("large", 9_000_000), file("a b", 1), file("empty", 0)];
        let sums = checksums(files.clone()).unwrap();
        assert_eq!(sums[1..], ["ca978112ca1bbdca".to_string(), "e3b0c44298fc1c14".to_string()]);
        assert!(checksums(vec![files[1].clone(), dir.join("none")]).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    const ENTRY: &str = "title   Manifest OS (Linux)\nsort-key manifest\nlinux   /vmlinuz-linux\ninitrd  /amd-ucode.img\ninitrd  /initramfs-linux.img\noptions root=PARTUUID=ab rw rootflags=subvol=@ quiet\n";

    fn place(name: &str) -> Place {
        let esp = std::env::temp_dir().join(format!("manifest-restore-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&esp);
        fs::create_dir_all(esp.join("loader/entries")).unwrap();
        fs::write(esp.join("loader/loader.conf"), "default manifest-linux.conf\ntimeout 3\n").unwrap();
        fs::write(esp.join("loader/entries/manifest-linux.conf"), ENTRY).unwrap();
        let p = Place { esp, device: None, running: "@".into() };
        kernel(&p, "linux", "1");
        p
    }

    /// What a kernel update does to the EFI partition.
    fn kernel(p: &Place, package: &str, version: &str) {
        for name in [format!("vmlinuz-{package}"), format!("initramfs-{package}.img")] {
            fs::write(p.esp.join(&name), format!("{name} {version}")).unwrap();
        }
        fs::write(p.esp.join("amd-ucode.img"), "ucode").unwrap();
    }

    fn read(p: &Place, file: &str) -> String {
        fs::read_to_string(p.esp.join(file)).unwrap_or_default()
    }

    fn day(n: u32) -> String {
        format!("2026-12-{n:02}-120000")
    }

    fn make(p: &Place, n: u32) {
        p.make("before updating", 3, &day(n), &format!("{n} Dec 12:00")).unwrap();
    }

    /// What an entry starts: each file's content, and the subvolume.
    fn starts(p: &Place, entry: &str) -> (Vec<String>, String) {
        let text = read(p, &format!("loader/entries/{entry}"));
        let files = text.lines().filter_map(|l| l.strip_prefix("linux").or(l.strip_prefix("initrd"))).map(|f| read(p, f.trim().trim_start_matches('/')));
        (files.collect(), subvolume_in(&text).unwrap_or_default().to_string())
    }

    #[test]
    fn whats_picked_for_the_next_start() {
        let variable = |name: &str| -> Vec<u8> {
            [7, 0, 0, 0].into_iter().chain(name.encode_utf16().chain([0]).flat_map(u16::to_le_bytes)).collect()
        };
        assert_eq!(point_in(&variable(&entry_of("2026-12-25-123110-left"))).as_deref(), Some("2026-12-25-123110-left"));
        assert_eq!(point_in(&variable("manifest-linux.conf")), None);
        assert_eq!(point_in(&[7, 0]), None);
        assert_eq!(date_of("2026-12-25-123110-left").as_deref(), Some("2026-12-25T12:31:10Z"));
        assert_eq!(date_of("yesterday"), None);
    }

    #[test]
    fn a_point_starts_the_kernel_it_was_made_with() {
        let p = place("kernel");
        make(&p, 1);
        kernel(&p, "linux", "2");
        make(&p, 2);
        let old = ["vmlinuz-linux 1", "ucode", "initramfs-linux.img 1"].map(String::from).to_vec();
        assert_eq!(starts(&p, "restore-2026-12-01-120000.conf"), (old, "@2026-12-01-120000".into()));
        assert_eq!(starts(&p, "restore-2026-12-02-120000.conf").0[0], "vmlinuz-linux 2");
        let menu = read(&p, "loader/entries/restore-2026-12-01-120000.conf");
        assert!(menu.starts_with("title Manifest OS, 1 Dec 12:00, before updating\n"), "{menu}");
        assert!(menu.contains("quiet") && menu.contains("PARTUUID=ab") && menu.matches("sort-key").count() == 1, "{menu}");
        // The microcode is there once: 2 kernels, 2 initramfs, 1 of it, 2 lists.
        assert_eq!(fs::read_dir(p.store()).unwrap().count(), 7);
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn other_mount_options_stay_when_the_subvolume_changes() {
        let entry = "linux /vmlinuz-linux\noptions root=PARTUUID=ab rw rootflags=subvol=@,noatime quiet\n";
        assert_eq!(subvolume_in(entry), Some("@"));
        let point = retarget(entry, "@2026-12-01-120000", None);
        assert_eq!(subvolume_in(&point), Some("@2026-12-01-120000"));
        assert_eq!(point, entry.replace("subvol=@", "subvol=@2026-12-01-120000"));
        assert_eq!(retarget(&point, "@", None), entry);
    }

    #[test]
    fn the_one_picked_becomes_the_system_and_back() {
        let mut p = place("picked");
        make(&p, 1);
        kernel(&p, "linux", "2");
        assert_eq!(p.started(&day(2), "2 Dec").unwrap(), None);

        p.running = "@2026-12-01-120000".into();
        assert_eq!(p.started(&day(3), "3 Dec").unwrap().unwrap().id, day(1));
        assert_eq!(starts(&p, "manifest-linux.conf").1, p.running);
        assert_eq!(read(&p, "vmlinuz-linux"), "vmlinuz-linux 1");
        assert!(read(&p, "loader/entries/manifest-linux.conf").contains("/vmlinuz-linux"));
        let points = p.points();
        assert_eq!(points.len(), 1);
        assert!(points[0].left);
        assert_eq!(starts(&p, "restore-2026-12-03-120000-left.conf"), (vec!["vmlinuz-linux 2".into(), "ucode".into(), "initramfs-linux.img 2".into()], "@".into()));
        assert_eq!(p.started(&day(4), "4 Dec").unwrap(), None);

        p.running = "@".into();
        assert!(p.started(&day(5), "5 Dec").unwrap().is_some());
        assert_eq!(read(&p, "vmlinuz-linux"), "vmlinuz-linux 2");
        assert_eq!(starts(&p, "manifest-linux.conf").1, "@");
        assert_eq!(p.points()[0].subvolume, "@2026-12-01-120000");
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn fstab_may_not_say_which_subvolume_the_system_is() {
        assert!(fstab_names_root("UUID=a / btrfs rw,subvol=/@ 0 0\n"));
        assert!(!fstab_names_root("# UUID=a / btrfs subvol=/@ 0 0\nUUID=a / btrfs rw 0 0\nUUID=a /home btrfs subvol=/@home 0 0\n"));
    }

    #[test]
    fn another_one_picked_after_power_was_lost_loses_neither() {
        let mut p = place("twice");
        make(&p, 1);
        kernel(&p, "linux", "2");
        make(&p, 2);
        kernel(&p, "linux", "3");
        let point = p.all_points().into_iter().find(|p| p.id == day(1)).unwrap();
        fs::write(p.entry_path("manifest-linux.conf"), retarget(&point.text, &point.subvolume, Some(&point.files))).unwrap();

        p.running = "@2026-12-02-120000".into();
        p.started(&day(3), "3 Dec").unwrap();
        assert_eq!(starts(&p, "manifest-linux.conf"), (vec!["vmlinuz-linux 2".into(), "ucode".into(), "initramfs-linux.img 2".into()], p.running.clone()));
        let (files, subvolume) = starts(&p, "restore-2026-12-01-120000.conf");
        assert_eq!((files[0].as_str(), subvolume.as_str()), ("vmlinuz-linux 1", "@2026-12-01-120000"));
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn a_new_point_stays_though_the_clock_went_back() {
        let p = place("clock");
        for n in [11, 12, 13, 2] {
            make(&p, n);
        }
        assert!(p.points().iter().any(|p| p.id == day(2)));
        assert_eq!(one_line("before applying a\ntitle b\u{1b}"), "before applying a title b");
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn another_kernel_package_goes_and_comes_with_its_system() {
        let mut p = place("package");
        make(&p, 1);
        fs::remove_file(p.esp.join("vmlinuz-linux")).unwrap();
        fs::remove_file(p.esp.join("initramfs-linux.img")).unwrap();
        fs::remove_file(p.entry_path("manifest-linux.conf")).unwrap();
        kernel(&p, "linux-zen", "9");
        fs::write(p.entry_path("manifest-linux-zen.conf"), ENTRY.replace("linux\n", "linux-zen\n").replace("linux.img", "linux-zen.img")).unwrap();
        fs::write(p.esp.join("loader/loader.conf"), "default manifest-linux-zen.conf\ntimeout 9\n").unwrap();

        p.running = "@2026-12-01-120000".into();
        p.started(&day(2), "2 Dec").unwrap();
        assert!(read(&p, "loader/loader.conf").contains("default manifest-linux.conf\ntimeout 3"));
        assert!(!p.esp.join("vmlinuz-linux-zen").exists() && !p.entry_path("manifest-linux-zen.conf").exists());
        assert_eq!(starts(&p, "manifest-linux.conf").0[0], "vmlinuz-linux 1");
        assert_eq!(starts(&p, "restore-2026-12-02-120000-left.conf").0[0], "vmlinuz-linux-zen 9");
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn power_lost_halfway_is_made_good_at_the_next_start() {
        let mut p = place("power");
        make(&p, 1);
        kernel(&p, "linux", "2");
        p.running = "@2026-12-01-120000".into();
        // As it is after the entry changed, and before the files did.
        let point = p.all_points().remove(0);
        fs::write(p.entry_path("manifest-linux.conf"), retarget(&point.text, &p.running, Some(&point.files))).unwrap();
        assert_eq!(starts(&p, "manifest-linux.conf").0[0], "vmlinuz-linux 1");

        assert!(p.started(&day(3), "3 Dec").unwrap().is_some());
        assert_eq!(read(&p, "vmlinuz-linux"), "vmlinuz-linux 1");
        assert!(read(&p, "loader/entries/manifest-linux.conf").contains("/vmlinuz-linux"));
        fs::remove_dir_all(&p.esp).unwrap();
    }

    #[test]
    fn the_oldest_go_but_not_the_system_that_was_left() {
        let mut p = place("prune");
        make(&p, 1);
        p.running = "@2026-12-01-120000".into();
        for n in 2..8 {
            kernel(&p, "linux", &n.to_string());
            make(&p, n);
        }
        let points = p.points();
        assert_eq!(points.iter().filter(|p| !p.left).map(|p| p.id.clone()).collect::<Vec<_>>(), [day(7), day(6), day(5)]);
        assert_eq!(points.iter().filter(|p| p.left).map(|p| p.subvolume.as_str()).collect::<Vec<_>>(), ["@"]);
        let entries = fs::read_dir(p.esp.join("loader/entries")).unwrap().count();
        assert_eq!(entries, 5);
        fs::remove_dir_all(&p.esp).unwrap();
    }
}
