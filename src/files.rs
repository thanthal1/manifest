//! Declarative file writing.
//!
//! Replaces the most common `post_install` hooks — `mkdir -p`, `echo >`,
//! `cat > file`. A `files` entry names a path and its content; the CLI creates
//! the parent directories and writes it, as the user for `~/...` paths or as
//! root for absolute system paths.

use crate::exec::{quote, Ctx, GET};
use crate::manifest::FileSpec;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// A [`FileSpec`] for a file under a home directory (`rel_path` like
/// `.config/gtk-3.0/settings.ini`). With a declared primary user this becomes
/// an absolute `/home/<user>/...` path owned by that user — required during a
/// disk install, where the installer runs as a throwaway bootstrap account,
/// so `~` would be the *wrong* home. Without one it falls back to `~/...`
/// (correct when `manifest install` is run directly on an existing system).
pub fn home_spec(primary_user: Option<&str>, rel_path: &str, content: String) -> FileSpec {
    let (path, owner) = match primary_user {
        Some(user) => (format!("/home/{user}/{rel_path}"), Some(format!("{user}:{user}"))),
        None => (format!("~/{rel_path}"), None),
    };
    FileSpec { path, content, source: None, mode: None, owner, when: None }
}

/// A file of root's.
pub(crate) fn root_spec(path: &str, content: String) -> FileSpec {
    FileSpec { path: path.into(), content, source: None, mode: None, owner: None, when: None }
}

/// `files` with `~/…` meaning the primary user's home, as it does everywhere
/// else in a manifest. The engine may be running as someone else: a disk
/// install runs as an account that's deleted afterwards.
pub fn in_home_of(primary_user: Option<&str>, files: &[FileSpec]) -> Vec<FileSpec> {
    files
        .iter()
        .map(|f| {
            let Some(rel) = f.path.strip_prefix("~/") else { return f.clone() };
            let home = home_spec(primary_user, rel, String::new());
            FileSpec { path: home.path, owner: f.owner.clone().or(home.owner), ..f.clone() }
        })
        .collect()
}

pub fn apply(files: &[FileSpec], ctx: &Ctx) -> Result<()> {
    for f in files {
        let (path, user_level) = resolve(&f.path, ctx);
        // A chown (explicit owner) needs root; `~/…` with no owner stays user.
        let root = !user_level || f.owner.is_some();

        // Capture the topmost dir `mkdir -p` will create, so an `owner` can
        // claim the whole new tree (e.g. /home/x/.config/…), not just the leaf.
        let created = if f.owner.is_some() && !ctx.dry_run {
            topmost_created(Path::new(&path))
        } else {
            None
        };

        // One that isn't for everyone's eyes never is, not even while it's
        // being written.
        if let Some(mode) = f.mode.as_deref().filter(|m| m.bytes().all(|b| b.is_ascii_digit())) {
            let p = quote(&path);
            let first = format!("[ -e {p} ] || install -D -m {mode} /dev/null {p}");
            if !ctx.dry_run {
                ctx.shell(&first, root)?;
            }
        }

        // Write the content: fetched from `source` if set, else inline.
        match &f.source {
            Some(src) => fetch_file(&path, src, root, ctx)?,
            None if root => ctx.write_root(&path, &f.content)?,
            None => ctx.write_user(&path, &f.content)?,
        }

        if let Some(mode) = &f.mode {
            if root {
                ctx.sudo("chmod", &[mode, &path])?;
            } else {
                ctx.run("chmod", &[mode, &path])?;
            }
        }
        if let Some(owner) = &f.owner {
            match &created {
                Some(top) => ctx.sudo("chown", &["-R", owner, &top.to_string_lossy()])?,
                None => ctx.sudo("chown", &[owner, &path])?,
            }
        }
    }
    Ok(())
}

/// Fetch a file's content from `source` — an `http(s)://` URL (curl) or a local
/// path (copy) — to `path`, creating parent dirs. `root` runs it via sudo.
fn fetch_file(path: &str, source: &str, root: bool, ctx: &Ctx) -> Result<()> {
    let (to, from) = (quote(path), quote(source));
    let get = if source.starts_with("http://") || source.starts_with("https://") {
        format!("{GET} --retry 3 -o {to} {from}")
    } else {
        format!("cp -f {from} {to}")
    };
    ctx.shell(&format!("mkdir -p \"$(dirname {to})\" && {get}"), root)
}

/// The highest ancestor directory that does not yet exist — i.e. the topmost
/// directory `mkdir -p` will create. Used to chown an entire freshly-created
/// path tree to the file's owner.
fn topmost_created(path: &Path) -> Option<PathBuf> {
    let mut topmost = None;
    let mut cur = path.parent();
    while let Some(p) = cur {
        if p.exists() {
            break;
        }
        topmost = Some(p.to_path_buf());
        cur = p.parent();
    }
    topmost
}

/// Resolve `~/...` to the invoking user's home (a user-level write); anything
/// else is treated as an absolute system path (a root write).
fn resolve(path: &str, ctx: &Ctx) -> (String, bool) {
    if let Some(rest) = path.strip_prefix("~/") {
        let home = if ctx.dry_run {
            "$HOME".to_string()
        } else {
            std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
        };
        (format!("{home}/{rest}"), true)
    } else {
        (path.to_string(), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_paths_belong_to_the_main_user() {
        let files: Vec<FileSpec> =
            serde_json::from_str(r#"[{"path":"~/.config/x","mode":"755"},{"path":"/etc/y"},{"path":"~/z","owner":"root"}]"#)
                .unwrap();
        let got = in_home_of(Some("ada"), &files);
        assert_eq!((got[0].path.as_str(), got[0].owner.as_deref()), ("/home/ada/.config/x", Some("ada:ada")));
        assert_eq!(got[0].mode.as_deref(), Some("755"));
        assert_eq!((got[1].path.as_str(), got[1].owner.as_deref()), ("/etc/y", None));
        assert_eq!(got[2].owner.as_deref(), Some("root"));
        assert_eq!(in_home_of(None, &files)[0].path, "~/.config/x");
    }
}
