//! The disk, as far as a manifest speaks of it: what kind, never which one.
//!
//! Making a filesystem erases it, so this is the one block no apply carries out.
//! It's read twice:
//!
//! * **Before an install** it's what the setup would like ([`wanted`]). An
//!   installer starts from it, the person has the last word, and what they chose
//!   is written back. A question of the survey can decide it, with a
//!   `conditional` that brings a `disk`, and so can something else the setup
//!   wants, which not every disk can do ([`Wanted::filesystem`]).
//! * **On a system that exists** it's a record. Whatever gets recorded says what
//!   the disk is ([`note`]), and one that was changed since (encrypted in place,
//!   converted) shows up as a change made by hand ([`fold`]). So the system's own
//!   manifest always installs the same disk again.
//!
//! No device names, since a manifest is shared, and no passphrase.

use crate::diff::{Change, ChangeKind, DISK};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::process::Command;

/// The filesystems an installer can be asked for.
pub const FILESYSTEMS: [&str; 3] = ["ext4", "btrfs", "xfs"];

/// The `disk` block. What it doesn't say is left to the installer.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    /// What the system and `/home` are on: one of [`FILESYSTEMS`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filesystem: Option<String>,
    /// Whether it takes a passphrase to read it. The passphrase is asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encrypted: Option<bool>,
    /// Whether `/home` has a partition of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub separate_home: Option<bool>,
    /// The size of the swap partition in GB (powers of 1000); 0 is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap_gb: Option<u32>,
}

impl Disk {
    /// Take what `other` says about anything this doesn't.
    pub fn fill(&mut self, other: Disk) {
        self.filesystem = self.filesystem.take().or(other.filesystem);
        self.encrypted = self.encrypted.or(other.encrypted);
        self.separate_home = self.separate_home.or(other.separate_home);
        self.swap_gb = self.swap_gb.or(other.swap_gb);
    }

    /// What it asks for beyond a plain disk, in a person's words.
    pub fn asks(&self) -> Vec<String> {
        let name = |f: &String| if f == "xfs" { "XFS".into() } else { f.clone() };
        let mut out: Vec<String> = self.filesystem.iter().map(name).collect();
        if self.encrypted == Some(true) {
            out.push("encryption".into());
        }
        if self.separate_home == Some(true) {
            out.push("a separate /home".into());
        }
        if let Some(gb) = self.swap_gb.filter(|gb| *gb > 0) {
            out.push(format!("a {gb} GB swap partition"));
        }
        out
    }
}

/// What a setup would like of a disk.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Wanted {
    /// What it says about the disk itself.
    pub disk: Disk,
    /// It wants [`crate::restore`] points in the boot menu.
    pub restore_points: bool,
}

impl Wanted {
    /// The filesystem it takes to give the setup what it wants: the one it names,
    /// or else btrfs for restore points. `None` if any will do.
    pub fn filesystem(&self) -> Option<&str> {
        self.disk.filesystem.as_deref().or(self.restore_points.then_some(crate::restore::FILESYSTEM))
    }
}

/// What the manifest `raw` would like of a disk, once these answers are in and
/// its conditions are settled for this computer.
pub fn wanted(raw: &str, answers: &serde_json::Map<String, Value>) -> Result<Wanted> {
    let manifest = crate::load::load(raw, answers, false)?.manifest;
    Ok(Wanted { restore_points: manifest.system.restore_points > Some(0), disk: manifest.disk.unwrap_or_default() })
}

pub(crate) fn check(disk: Option<&Disk>) -> Result<()> {
    match disk.and_then(|d| d.filesystem.as_deref()) {
        Some(f) if !FILESYSTEMS.contains(&f) => {
            bail!("unknown `disk.filesystem` `{f}` (one of: {})", FILESYSTEMS.join(", "))
        }
        _ => Ok(()),
    }
}

/// What changes from `old` to `new`, of what both have a say on. `new` leaving
/// something out changes nothing about a disk.
pub(crate) fn changes(old: &Disk, new: &Disk) -> Vec<String> {
    let mut out = Vec::new();
    let mut say = |old: Option<String>, new: Option<String>| {
        if let (Some(old), Some(new)) = (old, new) {
            if old != new {
                out.push(format!("{old} → {new}"));
            }
        }
    };
    let words = |is: Option<bool>, yes: &str, no: &str| is.map(|is| if is { yes } else { no }.to_string());
    let encrypted = |d: &Disk| words(d.encrypted, "encrypted", "not encrypted");
    let home = |d: &Disk| words(d.separate_home, "/home has its own partition", "/home is with the system");
    let swap = |d: &Disk| d.swap_gb.map(|gb| if gb > 0 { format!("{gb} GB swap partition") } else { "no swap partition".into() });
    say(old.filesystem.clone(), new.filesystem.clone());
    say(encrypted(old), encrypted(new));
    say(home(old), home(new));
    say(swap(old), swap(new));
    out
}

// ---------------------------------------------------------------------------
// this computer
// ---------------------------------------------------------------------------

/// The filesystem something is on.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Mounted {
    pub source: String,
    pub fstype: String,
    pub options: String,
}

/// The filesystem `path` is on, or nothing in each if there's no telling.
pub(crate) fn mounted(path: &str) -> Mounted {
    let out = Command::new("findmnt").args(["-nvro", "SOURCE,FSTYPE,OPTIONS", "-T", path]).output();
    out.map(|o| mounted_in(&String::from_utf8_lossy(&o.stdout))).unwrap_or_default()
}

/// findmnt's raw line: three words, in which a space is `\x20`.
fn mounted_in(line: &str) -> Mounted {
    let mut words = line.split_whitespace().map(|w| w.replace("\\x20", " "));
    let mut next = || words.next().unwrap_or_default();
    Mounted { source: next(), fstype: next(), options: next() }
}

/// The disk this system is on, or `None` if it's on something no installer
/// makes: a live system, a container, another filesystem.
pub(crate) fn capture() -> Option<Disk> {
    let Mounted { source: device, fstype: filesystem, .. } = mounted("/");
    if !FILESYSTEMS.contains(&filesystem.as_str()) {
        return None;
    }
    let below = Command::new("lsblk").args(["-nslo", "TYPE", &device]).output().ok().filter(|o| o.status.success())?;
    Some(Disk {
        filesystem: Some(filesystem),
        encrypted: Some(String::from_utf8_lossy(&below.stdout).lines().any(|t| t.trim() == "crypt")),
        separate_home: Some(mounted("/home").source != device),
        // Said even if there's none, or a condition's wish would fill it in.
        swap_gb: Some(swap_gb(&std::fs::read_to_string("/proc/swaps").unwrap_or_default())),
    })
}

/// The swap partitions in `/proc/swaps`, together. zram is listed as one too.
fn swap_gb(swaps: &str) -> u32 {
    let kib: u64 = swaps
        .lines()
        .skip(1)
        .filter_map(|l| {
            let words: Vec<&str> = l.split_whitespace().collect();
            let [name, "partition", size, ..] = words[..] else { return None };
            if name.starts_with("/dev/zram") { None } else { size.parse::<u64>().ok() }
        })
        .sum();
    u32::try_from((kib * 1024 + 500_000_000) / 1_000_000_000).unwrap_or(u32::MAX)
}

/// A manifest that's about to be recorded, with what the disk is in it.
pub(crate) fn note(json: &str) -> Result<String> {
    match capture() {
        Some(is) => written(json, &is),
        None => Ok(json.to_string()),
    }
}

fn written(json: &str, is: &Disk) -> Result<String> {
    let mut root: Value = serde_json::from_str(json).context("reading the manifest")?;
    let is = serde_json::to_value(is)?;
    if root["disk"] == is {
        return Ok(json.to_string());
    }
    root["disk"] = is;
    Ok(serde_json::to_string_pretty(&root)? + "\n")
}

/// Write what the disk is, as `seen` by a capture, into `root`, the system's
/// manifest. Returns what changed since it was recorded: nothing, if it never was.
pub(crate) fn fold(root: &mut Value, seen: &Value) -> Vec<Change> {
    let read = |v: &Value| serde_json::from_value::<Disk>(v["disk"].clone()).ok();
    let Some(is) = read(seen) else { return Vec::new() };
    let changed = read(root).map(|was| changes(&was, &is)).unwrap_or_default();
    root["disk"] = seen["disk"].clone();
    changed.into_iter().map(|detail| Change { kind: ChangeKind::Changed, category: DISK.into(), detail }).collect()
}

/// What to say when a manifest to be applied describes another disk than this.
pub(crate) fn mismatch(wants: Option<&Disk>) -> Option<String> {
    let wants = wants?;
    let differs = changes(&capture()?, wants);
    (!differs.is_empty()).then(|| {
        format!(
            "this manifest describes another disk ({}). Only a new install lays out a disk, so this one stays as it is, \
             and that's what gets recorded",
            differs.join(", ")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mount_is_read_from_one_line() {
        let m = mounted_in("/dev/mapper/root btrfs rw,relatime,subvolid=256,subvol=/@my\\x20system\n");
        assert_eq!((m.source.as_str(), m.fstype.as_str()), ("/dev/mapper/root", "btrfs"));
        assert_eq!(crate::boot::btrfs_subvolume(&m.options), Some("@my system"));
        assert_eq!(mounted_in(""), Mounted::default());
    }
    use serde_json::json;

    fn disk(v: Value) -> Disk {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn an_answer_can_decide_the_disk() {
        let raw = r#"{"schema_version":"1.0.0",
            "survey":[{"id":"work","type":"boolean","label":"Is this for work?","default":false}],
            "disk":{"filesystem":"btrfs"},
            "conditional":[{"when":{"work":true},"disk":{"filesystem":"xfs","encrypted":true}}]}"#;
        let asked = |work: bool| wanted(raw, json!({"work": work}).as_object().unwrap()).unwrap().disk;
        assert_eq!(asked(false), disk(json!({"filesystem": "btrfs"})));
        // The manifest's own comes before a condition's.
        assert_eq!(asked(true), disk(json!({"filesystem": "btrfs", "encrypted": true})));
        assert_eq!(asked(true).asks(), ["btrfs", "encryption"]);
    }

    #[test]
    fn restore_points_ask_for_btrfs() {
        let asked = |rest: Value| {
            let mut m = json!({"schema_version": "1.0.0"});
            m.as_object_mut().unwrap().extend(rest.as_object().unwrap().clone());
            wanted(&m.to_string(), &Default::default()).unwrap()
        };
        let filesystem = |rest: Value| asked(rest).filesystem().map(String::from);
        let points = json!({"system": {"restore_points": 5}});
        assert_eq!(filesystem(points.clone()).as_deref(), Some("btrfs"));
        assert_eq!(asked(points).disk, Disk::default(), "it didn't name one");
        assert_eq!(filesystem(json!({"system": {"restore_points": 0}})), None);
        assert_eq!(filesystem(json!({})), None);
        // One it names comes first.
        assert_eq!(filesystem(json!({"system": {"restore_points": 5}, "disk": {"filesystem": "xfs"}})).as_deref(), Some("xfs"));
    }

    #[test]
    fn what_a_disk_block_may_say() {
        assert!(check(Some(&disk(json!({"filesystem": "xfs"})))).is_ok());
        assert!(check(Some(&disk(json!({"filesystem": "zfs"})))).unwrap_err().to_string().contains("zfs"));
        // Which disk isn't a manifest's to say, and nor is the passphrase.
        for no in [json!({"device": "/dev/sda"}), json!({"passphrase": "x"})] {
            let m = json!({"schema_version": "1.0.0", "disk": no}).to_string();
            assert!(crate::manifest::Manifest::from_str(&m).is_err());
        }
    }

    #[test]
    fn the_manifest_follows_the_disk() {
        let seen = json!({"disk": {"filesystem": "btrfs", "encrypted": true, "separate_home": false, "swap_gb": 0}});
        let mut root = json!({"disk": {"filesystem": "ext4", "encrypted": false, "separate_home": false, "swap_gb": 8}});
        let told: Vec<String> = fold(&mut root, &seen).into_iter().map(|c| c.detail).collect();
        assert_eq!(told, ["ext4 → btrfs", "not encrypted → encrypted", "8 GB swap partition → no swap partition"]);
        assert_eq!(root, seen);
        assert!(fold(&mut root, &seen).is_empty());
        // And the answer that once asked for swap doesn't bring it back.
        root["schema_version"] = json!("1.0.0");
        root["conditional"] = json!([{"when": {}, "disk": {"swap_gb": 8}}]);
        assert_eq!(wanted(&root.to_string(), &Default::default()).unwrap().disk.swap_gb, Some(0));
        // One that never said is filled in, and nobody changed anything.
        let mut silent = json!({});
        assert!(fold(&mut silent, &seen).is_empty());
        assert_eq!(silent, seen);
        // Nor is it said of a system on something else, as a live one is.
        let mut live = json!({"disk": {"filesystem": "ext4"}});
        assert!(fold(&mut live, &json!({})).is_empty());
        assert_eq!(live, json!({"disk": {"filesystem": "ext4"}}));
    }

    #[test]
    fn whats_recorded_is_the_disk_there_is() {
        let is = disk(json!({"filesystem": "ext4", "encrypted": false, "separate_home": false}));
        let new = written(r#"{"packages":["git"],"disk":{"filesystem":"btrfs"}}"#, &is).unwrap();
        let v: Value = serde_json::from_str(&new).unwrap();
        assert_eq!(v, json!({"packages": ["git"], "disk": {"filesystem": "ext4", "encrypted": false, "separate_home": false}}));
        assert_eq!(written(&new, &is).unwrap(), new);
    }

    #[test]
    fn only_what_both_say_can_differ() {
        let is = disk(json!({"filesystem": "ext4", "encrypted": false, "separate_home": false, "swap_gb": 0}));
        assert!(changes(&is, &Disk::default()).is_empty());
        assert_eq!(changes(&is, &disk(json!({"swap_gb": 8}))), ["no swap partition → 8 GB swap partition"]);
        assert!(changes(&is, &disk(json!({"filesystem": "ext4", "swap_gb": 0}))).is_empty());
    }

    #[test]
    fn swap_in_memory_is_no_partition() {
        let head = "Filename\tType\tSize\tUsed\tPriority\n";
        assert_eq!(swap_gb(&format!("{head}/dev/zram0 partition 8388604 0 100\n/swapfile file 4194300 0 -2\n")), 0);
        // 8 GB, rounded down to whole MiB, as the installer makes it.
        assert_eq!(swap_gb(&format!("{head}/dev/dm-1 partition 7811068 0 -2\n")), 8);
    }
}
