//! **Proton** for Windows apps: Valve's Wine, with what games need on top of it. Steam
//! isn't needed: [umu] starts Proton in the same container Steam would.
//!
//! umu comes from its own release, the same one everywhere: Debian, Ubuntu and Fedora
//! don't have it, and Arch only with multilib. One that's on the PATH already is used
//! instead. It downloads Proton and that container for each user, the first time.
//!
//! [umu]: https://github.com/Open-Wine-Components/umu-launcher

use crate::exec::{Ctx, GET};
use anyhow::Result;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Ours, out of the PATH's way.
pub(crate) const UMU_RUN: &str = "/usr/local/lib/manifest-os/umu-run";
const UMU: &str = "1.4.4";
/// Of the archive, and of the one file in it.
const ARCHIVE_SHA256: &str = "eb590691841f7fad3fc3ad8fd5db4ccb87849fe7948e62b28ece7a4ee48cc851";
const FILE_SHA256: &str = "d0005a58602041229cc467dab03dc0c0b9e8cce09a8145b16b7683244cf17804";

/// What `PROTONPATH` is when a manifest doesn't pin one: the newest GE-Proton.
pub const NEWEST: &str = "GE-Proton";
/// The game umu has no fixes for.
pub const NO_GAME: &str = "umu-default";

/// Whether this can be a `proton_version` or a `game_id`: they end up in a launcher.
pub fn fine(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
}

/// Puts umu there. Proton itself comes when an app is first opened.
pub fn ensure(ctx: &Ctx) -> Result<()> {
    if ctx.check("sh", &["-c", "command -v umu-run"]) {
        println!("  · Proton's launcher is already installed");
        return Ok(());
    }
    // umu is a Python program.
    crate::packages::ensure(&["python", "curl", "tar"], ctx)?;
    if ctx.check("sh", &["-c", &format!("echo '{FILE_SHA256}  {UMU_RUN}' | sha256sum -c --status")]) {
        return Ok(());
    }
    println!("  · installing umu {UMU}, which runs Proton without Steam");
    ctx.shell(&install_step(), true)
}

/// Pure — unit-tested.
fn install_step() -> String {
    let url = format!("https://github.com/Open-Wine-Components/umu-launcher/releases/download/{UMU}/umu-launcher-{UMU}-zipapp.tar");
    format!(
        "t=$(mktemp -d) && {GET} --retry 3 -o \"$t/umu.tar\" {url} && echo \"{ARCHIVE_SHA256}  $t/umu.tar\" | sha256sum -c --status && \
         tar -xf \"$t/umu.tar\" -C \"$t\" umu/umu-run && install -D -m 0755 \"$t/umu/umu-run\" {UMU_RUN}; rc=$?; rm -rf \"$t\"; exit $rc"
    )
}

/// The `umu-run` there is.
fn umu_run() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).map(|d| d.join("umu-run"));
    dirs.chain([PathBuf::from(UMU_RUN)]).find(|p| p.is_file())
}

pub fn there() -> bool {
    umu_run().is_some()
}

/// Where umu and Steam look for the Protons someone added.
const PROTONS: &str = ".local/share/Steam/compatibilitytools.d";

/// Whether a version is one that stays: `GE-Proton` alone is the newest.
fn pinned(version: Option<&str>) -> Option<&str> {
    version.filter(|v| *v != NEWEST)
}

/// Shell that sets `PROTONPATH` to `version`, and downloads that first if it's not there.
/// umu only does that for the newest one. Runs as whoever has the app. Pure — unit-tested.
pub(crate) fn choose_step(version: Option<&str>) -> String {
    let Some(v) = pinned(version) else { return format!("export PROTONPATH={NEWEST}; ") };
    let v = v.strip_suffix("-x86_64").unwrap_or(v);
    format!(
        "d=\"$HOME/{PROTONS}\" v='{v}' PROTONPATH=; \
         for p in \"$d/$v\" \"$d/$v-x86_64\"; do [ ! -e \"$p/proton\" ] || PROTONPATH=$p; done; \
         case \"$PROTONPATH$v\" in GE-Proton[0-9]*) \
         mkdir -p \"$d\" && t=$(mktemp -d \"$d/.manifest.XXXXXX\") || exit 1; \
         for n in \"$v-x86_64\" \"$v\"; do \
         u=https://github.com/GloriousEggroll/proton-ge-custom/releases/download/$v/$n; \
         {GET} -o \"$t/$n.sha512sum\" \"$u.sha512sum\" 2>/dev/null && {GET} --retry 3 -o \"$t/$n.tar.gz\" \"$u.tar.gz\" && \
         (cd \"$t\" && sha512sum -c --status \"$n.sha512sum\") && tar -xzf \"$t/$n.tar.gz\" -C \"$t\" && \
         [ -e \"$t/$n/proton\" ] && mv \"$t/$n\" \"$d/$n\" && PROTONPATH=$d/$n && break; \
         done; rm -rf \"$t\" ;; esac; \
         [ -n \"$PROTONPATH\" ] || {{ echo \"$v isn't a Proton that can be downloaded, and it isn't in $d.\" >&2; exit 1; }}; export PROTONPATH; "
    )
}

/// Has a pinned version there. Takes minutes when it isn't.
pub fn get(version: Option<&str>) -> Result<()> {
    if !wanted(version) {
        return Ok(());
    }
    let out = Command::new("sh").args(["-c", &choose_step(version)]).output()?;
    if !out.status.success() {
        anyhow::bail!("Proton could not be downloaded.\n\n{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Whether a version still has to be downloaded by [`get`].
pub fn wanted(version: Option<&str>) -> bool {
    pinned(version).is_some() && folder(version).is_none()
}

/// Whether the first thing that runs has to wait for the big download: there's no Proton
/// yet, or not the pinned one.
pub fn downloads(version: Option<&str>) -> bool {
    let Some(home) = std::env::var_os("HOME") else { return true };
    let any = || {
        let all = std::fs::read_dir(PathBuf::from(home).join(PROTONS)).into_iter().flatten().flatten();
        all.filter(|d| d.file_name().to_string_lossy().starts_with(NEWEST)).any(|d| d.path().join("proton").exists())
    };
    wanted(version) || (pinned(version).is_none() && !any())
}

/// What stopped umu itself, when something did. It ends with 0 then, as if all went well,
/// and the program was never started. Pure — unit-tested.
pub fn broke(log: &str) -> Option<String> {
    let (_, trace) = log.rsplit_once("Traceback (most recent call last):")?;
    if !trace.contains("umu_run.py\", line") {
        return None;
    }
    let said = trace.lines().rfind(|l| !l.trim().is_empty() && !l.starts_with(' '))?;
    Some(said.trim().to_string())
}

/// Where a pinned version is.
fn folder(version: Option<&str>) -> Option<PathBuf> {
    let v = pinned(version)?;
    let all = PathBuf::from(std::env::var_os("HOME")?).join(PROTONS);
    [v.to_string(), format!("{v}-x86_64")].iter().map(|n| all.join(n)).find(|p| p.join("proton").exists())
}

/// Which Proton a prefix had last: it notes where that one's fonts are.
pub fn used_in(prefix: &Path) -> Option<String> {
    let info = std::fs::read_to_string(prefix.join("config_info")).ok()?;
    let name = info.split("compatibilitytools.d/").nth(1)?.split('/').next()?;
    fine(name).then(|| name.to_string())
}

/// `umu-run`, for this prefix. `version` is a `proton_version`, `game` a `game_id`.
pub fn command(prefix: &Path, version: Option<&str>, game: Option<&str>) -> Command {
    let mut c = Command::new(umu_run().unwrap_or_else(|| UMU_RUN.into()));
    c.env("WINEPREFIX", prefix).env("PROTONPATH", folder(version).map_or_else(|| version.unwrap_or(NEWEST).into(), PathBuf::into_os_string)).env("GAMEID", game.unwrap_or(NO_GAME));
    // By default it first waits for everything in the prefix to end, and `run` does that
    // after the app. With another app of it open, that's for ever, and nobody would hear
    // that this one failed.
    if in_use(prefix) {
        c.env("PROTON_VERB", "runinprefix");
        // What the other two do by themselves when there's no Steam.
        let own = std::env::var("WINEDLLOVERRIDES").unwrap_or_default();
        c.env("WINEDLLOVERRIDES", if own.is_empty() { "lsteamclient=d".into() } else { format!("{own};lsteamclient=d") });
    }
    c
}

/// Whether something runs in this prefix.
pub fn in_use(prefix: &Path) -> bool {
    let Ok(processes) = std::fs::read_dir("/proc") else { return false };
    let ours = format!("WINEPREFIX={}", prefix.display());
    processes.flatten().any(|p| {
        let is = |file, what: &dyn Fn(&str) -> bool| std::fs::read(p.path().join(file)).is_ok_and(|text| what(&String::from_utf8_lossy(&text)));
        is("comm", &|name| name.trim() == "wineserver")
            && is("environ", &|all| all.split('\0').any(|v| v.strip_prefix(&ours).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn umu_is_checked_before_its_installed() {
        let s = install_step();
        let at = |what: &str| s.find(what).unwrap_or_else(|| panic!("{what}: {s}"));
        assert!(at("curl") < at("sha256sum -c") && at("sha256sum -c") < at("tar -xf") && at("tar -xf") < at("install -D"), "{s}");
        assert!(s.contains("&& install"), "not when the check fails: {s}");
        assert_eq!((ARCHIVE_SHA256.len(), FILE_SHA256.len()), (64, 64));
    }

    #[test]
    fn versions_and_games_are_plain_names() {
        assert!(fine("GE-Proton11-1") && fine("umu-starcitizen") && fine("0"));
        for bad in ["", "a b", "$(id)", "../x", "-x", "a\"b", &"a".repeat(65)] {
            assert!(!fine(bad), "{bad}");
        }
    }

    #[test]
    fn a_pinned_proton_is_checked_and_the_newest_is_umus_job() {
        assert_eq!(choose_step(None), "export PROTONPATH=GE-Proton; ");
        assert_eq!(choose_step(Some("GE-Proton")), choose_step(None));
        let s = choose_step(Some("GE-Proton11-19-x86_64"));
        assert!(s.contains("v='GE-Proton11-19'") && s.find("sha512sum -c") < s.find("tar -xzf"), "{s}");
        let home = std::env::temp_dir().join(format!("manifest-proton-{}", std::process::id()));
        let there = home.join(PROTONS).join("GE-Proton11-19-x86_64");
        std::fs::create_dir_all(&there).unwrap();
        std::fs::write(there.join("proton"), "").unwrap();
        // No curl on this PATH that works: nothing is downloaded for one that's there.
        let run = |version: &str| {
            let line = format!("curl() {{ echo asked >&2; return 1; }}; {}printf %s \"$PROTONPATH\"", choose_step(Some(version)));
            let out = Command::new("sh").args(["-c", &line]).env("HOME", &home).output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
        };
        assert_eq!(run("GE-Proton11-19"), (true, there.display().to_string(), String::new()));
        let (ok, _, said) = run("GE-Proton1-1");
        assert!(!ok && said.contains("GE-Proton1-1 isn't a Proton"), "{said}");
        // Someone's own is only looked for.
        assert_eq!(run("My-Proton").2.matches("asked").count(), 0);
        assert_eq!(std::fs::read_dir(home.join(PROTONS)).unwrap().count(), 1, "nothing is left behind");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn umus_own_failure_isnt_the_apps() {
        let umu = "ERROR: x\nTraceback (most recent call last):\n  File \"/usr/bin/umu-run/umu/umu_run.py\", line 806, in resolve_runtime\n    raise FileNotFoundError(err)\nFileNotFoundError: no network\n";
        assert_eq!(broke(umu).as_deref(), Some("FileNotFoundError: no network"));
        assert_eq!(broke("Traceback (most recent call last):\n  File \"C:\\\\game.py\", line 1\nValueError: x\n"), None);
        assert_eq!(broke("fsync: up and running."), None);
    }

    #[test]
    fn every_base_has_what_umu_needs() {
        for base in crate::base::ALL {
            base.need(&["python", "curl", "tar"]).unwrap();
        }
    }

    #[test]
    fn proton_is_told_which_version_and_game() {
        let env = |c: &Command, name: &str| c.get_envs().find(|(k, _)| *k == name).and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned());
        let c = command(Path::new("/p"), None, None);
        assert_eq!((env(&c, "PROTONPATH").as_deref(), env(&c, "GAMEID").as_deref()), (Some(NEWEST), Some(NO_GAME)));
        let c = command(Path::new("/p"), Some("GE-Proton11-1"), Some("umu-dauntless"));
        assert_eq!((env(&c, "PROTONPATH").as_deref(), env(&c, "GAMEID").as_deref()), (Some("GE-Proton11-1"), Some("umu-dauntless")));
        assert_eq!(env(&c, "WINEPREFIX").as_deref(), Some("/p"));
    }
}
