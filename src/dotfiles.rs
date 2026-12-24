//! Dotfiles installation: clone a repo and place its files into `$HOME`.
//!
//! The repo is treated as a **mirror of `$HOME`**: a file at
//! `.config/nvim/init.lua` in the repo lands at `~/.config/nvim/init.lua`.
//! Placement is **per file**, not per top-level
//! directory, so we never replace a whole directory like `~/.config` with a
//! single symlink — we create the directories and link/copy the leaves.
//!
//! `method`:
//!   * `symlink` (default) — symlink each file back to the clone, so editing
//!     the repo updates the live config. The clone therefore lives in a
//!     **persistent** location (never `/tmp`, which is wiped on reboot).
//!   * `copy` — copy each file into `$HOME`; the clone is then disposable.
//!
//! `$HOME` is the main user's, and everything here is done as them.

use crate::exec::{is_me, quote, Ctx};
use crate::manifest::Dotfiles;
use anyhow::{bail, Context, Result};
use std::collections::HashSet;

/// Apply every dotfiles entry: clone each unique repo once (so one repo mapped
/// to several targets isn't fetched repeatedly), then place each entry's
/// `subdir` → `into`.
pub fn install(entries: &[Dotfiles], primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    let home = match primary_user.filter(|u| !is_me(u)) {
        Some(user) => format!("/home/{user}"),
        None if ctx.dry_run => "$HOME".to_string(),
        None => std::env::var("HOME").context("HOME is not set")?,
    };
    let base = format!("{home}/.local/share/manifest/dotfiles");
    let mut cloned: HashSet<String> = HashSet::new();
    for df in entries {
        // The bundled examples ship a "point this at your own repo" placeholder;
        // installing one unedited must not kill the whole install at this stage.
        // A real (non-placeholder) URL that fails to clone is still fatal below —
        // dotfiles are load-bearing for a rice, silently skipping one would be worse.
        if df.source.contains("github.com/you/") {
            println!(
                "  · dotfiles source {} is a placeholder — edit the manifest to point at your own repo; skipping",
                df.source
            );
            continue;
        }
        // A persistent clone dir per source (so symlinks survive a reboot and two
        // entries can share one repo). Clone each source+branch only once per run.
        let dest = format!("{base}/{}", slug(&df.source));
        if cloned.insert(format!("{}#{}", df.source, df.branch)) {
            let clone = format!(
                "rm -rf {to} && mkdir -p {base} && git clone --branch {branch} --depth 1 -- {from} {to}",
                to = quote(&dest),
                base = quote(&base),
                branch = quote(&df.branch),
                from = quote(&df.source),
            );
            ctx.shell_as(primary_user, &clone).with_context(|| format!("couldn't fetch the dotfiles from {}", df.source))?;
        }
        ctx.shell_as(primary_user, &place(df, &dest, &home)?).with_context(|| format!("couldn't place the dotfiles from {}", df.source))?;
    }
    Ok(())
}

/// The script that puts an entry's files where they go, from the clone in
/// `dest`: per file, making folders as needed, without the repo's own files
/// (`.git`, README, LICENSE) at its root.
fn place(df: &Dotfiles, dest: &str, home: &str) -> Result<String> {
    let put = match df.method.as_str() {
        // -f overwrite, -n don't dereference an existing dir symlink at dst.
        "" | "symlink" => "ln -sfn",
        "copy" => "cp -f",
        other => bail!("unknown dotfiles method `{other}` (expected symlink|copy)"),
    };
    let given = |field: &Option<String>| field.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    // Where in the repo to read from, and where in the filesystem to write to.
    // `subdir` handles repos that keep configs under e.g. `config/` instead of
    // mirroring `$HOME`; `into` retargets the base (default `$HOME`), so
    // `subdir:"config", into:"~/.config"` maps `<repo>/config/*` → `~/.config/*`.
    let from = given(&df.subdir).map_or(dest.to_string(), |sub| format!("{dest}/{}", sub.trim_start_matches('/')));
    let to = given(&df.into).map_or(home.to_string(), |into| resolve_into(&into, home));
    let (from, to) = (quote(&from), quote(&to));
    Ok(format!(
        "set -e; [ -d {from} ] || {{ echo {from}': no such folder in the dotfiles repo' >&2; exit 1; }}; \
         mkdir -p {to}; cd {from}; \
         find . \\( -path ./.git -o -path ./.github -o -path ./.gitignore -o -path './README*' -o -path './LICENSE*' \\) -prune \
         -o ! -type d -exec sh -c 'from=$1 to=$2; shift 2; \
         for f; do f=${{f#./}}; mkdir -p \"$(dirname \"$to/$f\")\" && {put} \"$from/$f\" \"$to/$f\" || exit 1; done' sh {from} {to} {{}} +"
    ))
}

/// A filesystem-safe directory name for a repo source (so distinct repos get
/// distinct clone dirs).
fn slug(source: &str) -> String {
    source
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

/// Resolve an `into` target: `~/...` → the invoking user's home, else as-is.
fn resolve_into(into: &str, home: &str) -> String {
    match into.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None if into == "~" => home.to_string(),
        None => into.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repos_files_land_one_by_one() {
        let dir = std::env::temp_dir().join(format!("manifest-dot's {}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (repo, home) = (dir.join("repo"), dir.join("home"));
        for f in [".git/config", "README.md", "config/foot/foot.ini", "config/foot/README", "config/a b", ".zshrc"] {
            std::fs::create_dir_all(repo.join(f).parent().unwrap()).unwrap();
            std::fs::write(repo.join(f), f).unwrap();
        }
        std::fs::create_dir_all(home.join(".config/foot")).unwrap();
        std::fs::write(home.join(".config/foot/mine"), "kept").unwrap();
        let run = |json: &str| {
            let df: Dotfiles = serde_json::from_str(json).unwrap();
            let script = place(&df, repo.to_str().unwrap(), home.to_str().unwrap()).unwrap();
            std::process::Command::new("sh").args(["-c", &script]).stderr(std::process::Stdio::null()).status().unwrap().success()
        };
        assert!(run(r#"{"source":"x","subdir":"config","into":"~/.config"}"#));
        let foot = home.join(".config/foot/foot.ini");
        assert_eq!(std::fs::read_link(&foot).unwrap(), repo.join("config/foot/foot.ini"));
        assert!(home.join(".config/foot/README").exists() && home.join(".config/a b").exists());
        assert_eq!(std::fs::read_to_string(home.join(".config/foot/mine")).unwrap(), "kept");

        assert!(run(r#"{"source":"x","method":"copy"}"#));
        assert!(home.join(".zshrc").symlink_metadata().unwrap().is_file());
        assert!(!home.join("README.md").exists() && !home.join(".git").exists());

        assert!(!run(r#"{"source":"x","subdir":"nope"}"#));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
