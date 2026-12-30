//! Declarative user creation.
//!
//! Replaces `useradd` / `chpasswd` / sudoers-editing hooks — which are both
//! tedious and too security-sensitive to leave as raw shell. Idempotent: an
//! existing user is kept, and only gains the declared groups it lacks.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::UserSpec;
use anyhow::{bail, Result};
use serde_json::Value;
#[cfg(unix)]
use std::ffi::{CStr, CString};

/// What's wrong with these users, without touching anything.
pub fn check(users: &[UserSpec]) -> Result<()> {
    for u in users {
        if u.locked && u.password.is_some() {
            bail!("user {} is `locked` and has a `password`: choose one", u.name);
        }
        if u.name == "root" && u.locked && !users.iter().any(|o| o.name != "root" && o.sudo) {
            bail!("locking root needs a user with `sudo`, or nobody could administer the system");
        }
    }
    Ok(())
}

pub fn apply(users: &[UserSpec], ctx: &Ctx) -> Result<()> {
    check(users)?;
    for u in users {
        let existed = ctx.check("id", &["--", &u.name]);
        if existed {
            println!("  · user {} already exists", u.name);
            add_missing_groups(u, ctx)?;
            if let Some(full) = &u.full_name {
                ctx.sudo("usermod", &["-c", full, "--", &u.name])?;
            }
            if let Some(shell) = &u.shell {
                ctx.sudo("usermod", &["-s", shell, "--", &u.name])?;
            }
        } else {
            create(u, ctx)?;
        }
        if u.sudo {
            grant_sudo(&u.name, ctx)?;
        }
        if u.locked {
            println!("  · locking {}'s password", u.name);
            ctx.sudo("usermod", &["-L", "--", &u.name])?;
            if u.name == "root" {
                open_rescue_without_root_password(ctx)?;
            }
            continue;
        }
        if let Some(pw) = &u.password {
            // Only a first one: someone may have changed theirs since.
            if existed && has_password(&u.name, ctx) {
                println!("  · {} has a password already: leaving it. Change it with `passwd`", u.name);
            } else {
                ctx.set_password(&u.name, pw)?;
            }
        } else if !existed {
            // Created fresh with no password → the account can't log in until
            // one is set. The graphical installer sets it via its account page
            // (so `existed` is true there); this warns the CLI/TUI-direct path
            // instead of silently shipping a locked account.
            println!(
                "  · note: {0} has no password — set one with `passwd {0}` (the graphical installer does this for you)",
                u.name
            );
        }
    }
    Ok(())
}

/// Whether someone can log in as `user` with a password.
pub(crate) fn has_password(user: &str, ctx: &Ctx) -> bool {
    ctx.output(true, "passwd", &["-S", "--", user]).is_ok_and(|s| s.split_whitespace().nth(1) == Some("P"))
}

fn create(u: &UserSpec, ctx: &Ctx) -> Result<()> {
    println!("  · creating user {}", u.name);
    let groups = groups(u).join(",");
    make_groups(u, ctx)?;
    let mut args: Vec<&str> = vec!["-m"];
    if !u.groups.is_empty() {
        args.push("-G");
        args.push(&groups);
    }
    if let Some(shell) = &u.shell {
        args.push("-s");
        args.push(shell);
    }
    if let Some(full) = &u.full_name {
        args.push("-c");
        args.push(full);
    }
    args.push("--");
    args.push(&u.name);
    ctx.sudo("useradd", &args)
}

/// What the base calls a group. Manifests say `wheel` for those who administer
/// the system.
pub(crate) fn group(name: &str) -> &str {
    on(Base::here(), name)
}

fn on(base: Base, name: &str) -> &str {
    if name == "wheel" { base.administrators() } else { name }
}

fn groups(u: &UserSpec) -> Vec<String> {
    u.groups.iter().map(|g| group(g).to_string()).collect()
}

/// Debian lacks some that Arch always has (`storage`, `network`), and a manifest
/// written for one can say those.
fn make_groups(u: &UserSpec, ctx: &Ctx) -> Result<()> {
    if ctx.base == Base::Arch || ctx.dry_run {
        return Ok(());
    }
    for g in groups(u).iter().filter(|g| !ctx.check("getent", &["group", g])) {
        println!("  · {} has no group {g}: making it", ctx.base.name());
        ctx.sudo("groupadd", &["--system", "--", g])?;
    }
    Ok(())
}

/// With root locked, systemd's rescue and emergency modes would ask for a
/// root password nobody has, and refuse. Let them open a root shell instead
/// (`SYSTEMD_SULOGIN_FORCE`). Reaching them takes the boot menu or the
/// console, as with any rescue shell.
fn open_rescue_without_root_password(ctx: &Ctx) -> Result<()> {
    let dropin = "# Written by manifest: root is locked, so rescue mode can't ask for its password.\n[Service]\nEnvironment=SYSTEMD_SULOGIN_FORCE=1\n";
    for unit in ["rescue", "emergency"] {
        ctx.write_root(&format!("/etc/systemd/system/{unit}.service.d/manifest-locked-root.conf"), dropin)?;
    }
    Ok(())
}

/// Give an existing user the declared groups it isn't in yet, so a group added
/// to the manifest reaches them on `manifest sync`. Only ever adds (`usermod
/// -aG`): a group the manifest stops declaring is left in place, but for `wheel`
/// ([`crate::leftovers`]).
fn add_missing_groups(u: &UserSpec, ctx: &Ctx) -> Result<()> {
    if u.groups.is_empty() {
        return Ok(());
    }
    let current = if ctx.dry_run { None } else { groups_of(&u.name) };
    let missing = missing_groups(&groups(u), &current.unwrap_or_default());
    if missing.is_empty() {
        return Ok(());
    }
    make_groups(u, ctx)?;
    let list = missing.join(",");
    println!("  · adding {} to {list}", u.name);
    ctx.sudo("usermod", &["-aG", &list, "--", &u.name])
}

/// The groups an account is in, its own first, as `id -nG` lists them. `None` if
/// there's no such account.
#[cfg(unix)]
pub(crate) fn groups_of(user: &str) -> Option<Vec<String>> {
    let name = CString::new(user).ok()?;
    // None of these keep what they answer for longer than until they're asked again.
    static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE_AT_A_TIME.lock().ok()?;
    // SAFETY: each pointer is to something that lives longer than the call, `count`
    // is how many fit in `ids`, and what's answered is copied before the next call.
    unsafe {
        let account = libc::getpwnam(name.as_ptr()).as_ref()?;
        let mut ids: Vec<libc::gid_t> = vec![0; 64];
        loop {
            let mut count = ids.len() as libc::c_int;
            let fit = libc::getgrouplist(name.as_ptr(), account.pw_gid, ids.as_mut_ptr(), &mut count) >= 0;
            if fit {
                ids.truncate(count as usize);
                break;
            }
            if ids.len() > 65536 {
                return None;
            }
            ids.resize((count as usize).max(ids.len() * 2), 0);
        }
        let named = |id: &libc::gid_t| match libc::getgrgid(*id).as_ref() {
            Some(g) => CStr::from_ptr(g.gr_name).to_string_lossy().into_owned(),
            None => id.to_string(),
        };
        Some(ids.iter().map(named).collect())
    }
}

#[cfg(not(unix))]
pub(crate) fn groups_of(_user: &str) -> Option<Vec<String>> {
    None
}

/// The declared groups not in `current`, in declared order.
fn missing_groups(declared: &[String], current: &[String]) -> Vec<String> {
    declared.iter().filter(|g| !current.contains(g)).cloned().collect()
}

/// The file that gives `name` sudo. sudo skips files with a dot in their name, so
/// one for `ada.l` would do nothing.
pub(crate) fn sudoers_file(name: &str) -> String {
    format!("/etc/sudoers.d/10-{}", name.replace('.', "_"))
}

/// Drop a validated sudoers file granting the user sudo. Written to
/// /etc/sudoers.d (the safe, non-clobbering way) with the required 0440 mode.
fn grant_sudo(name: &str, ctx: &Ctx) -> Result<()> {
    println!("  · granting sudo to {name}");
    let path = sudoers_file(name);
    // Stage under a dot-suffixed name first — sudo ignores files whose name
    // contains a '.', so a file that fails validation never becomes live
    // sudoers config (a broken live drop-in disables sudo system-wide).
    let staged = format!("{path}.tmp");
    // openSUSE's sudo asks for the password of root, who has none here.
    let own = if ctx.base == Base::OpenSuse { format!("Defaults:{name} !targetpw\n") } else { String::new() };
    ctx.write_root(&staged, &format!("{own}{name} ALL=(ALL:ALL) ALL\n"))?;
    ctx.sudo("chmod", &["0440", &staged])?;
    if let Err(e) = ctx.sudo("visudo", &["-cf", &staged]) {
        let _ = ctx.sudo("rm", &["-f", &staged]);
        return Err(e);
    }
    ctx.sudo("mv", &[staged.as_str(), path.as_str()])
}

/// Give the manifest's first user another name, returning the old one, for an
/// installer whose person picks their own. `{{user}}` and `~/…` follow by
/// themselves; a manifest that spells the name out has it changed in the paths
/// and owners of its `files` and `snippets`, overlays' included. Hooks are
/// shell, so they're left as written.
pub fn rename_main_user(manifest: &mut serde_json::Map<String, Value>, new: &str) -> Option<String> {
    let name = manifest.get_mut("users")?.get_mut(0)?.as_object_mut()?.get_mut("name")?;
    let old = name.as_str()?.to_string();
    *name = new.into();
    if old == new {
        return None;
    }
    repoint(manifest, &old, new);
    for overlay in manifest.get_mut("conditional").and_then(Value::as_array_mut).into_iter().flatten() {
        if let Some(overlay) = overlay.as_object_mut() {
            repoint(overlay, &old, new);
        }
    }
    Some(old)
}

fn repoint(block: &mut serde_json::Map<String, Value>, old: &str, new: &str) {
    let old_home = format!("/home/{old}/");
    for list in ["files", "snippets"] {
        for f in block.get_mut(list).and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(path) = f.get_mut("path") {
                if let Some(rest) = path.as_str().and_then(|p| p.strip_prefix(&old_home)) {
                    *path = format!("/home/{new}/{rest}").into();
                }
            }
            if let Some(owner) = f.get_mut("owner") {
                let renamed = owner.as_str().map(|o| {
                    o.split(':').map(|part| if part == old { new } else { part }).collect::<Vec<_>>().join(":")
                });
                if let Some(renamed) = renamed {
                    *owner = renamed.into();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_those_id_says() {
        let id = |args: &[&str]| std::process::Command::new("id").args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let (Ok(me), Ok(root)) = (id(&["-nu"]), id(&["-nG", "root"])) else { return };
        assert_eq!(groups_of("root").unwrap().join(" "), root);
        if let Some(mine) = groups_of(&me) {
            assert_eq!(mine.join(" "), id(&["-nG", &me]).unwrap());
        }
        assert_eq!(groups_of("nobody-has-this-name"), None);
    }

    #[test]
    fn renaming_the_main_user_takes_their_files_along() {
        let mut m = serde_json::json!({
            "users": [{"name": "alice"}, {"name": "root"}],
            "files": [
                {"path": "/home/alice/.config/x", "owner": "alice:alice"},
                {"path": "/home/alicea/y", "owner": "root:alice"},
                {"path": "~/.z"}
            ],
            "conditional": [{"when": {}, "snippets": [{"id": "s", "path": "/home/alice/.s"}]}]
        });
        assert_eq!(rename_main_user(m.as_object_mut().unwrap(), "ada").as_deref(), Some("alice"));
        assert_eq!(m["users"][0]["name"], "ada");
        assert_eq!(m["files"][0], serde_json::json!({"path": "/home/ada/.config/x", "owner": "ada:ada"}));
        assert_eq!(m["files"][1], serde_json::json!({"path": "/home/alicea/y", "owner": "root:ada"}));
        assert_eq!(m["files"][2], serde_json::json!({"path": "~/.z"}));
        assert_eq!(m["conditional"][0]["snippets"][0]["path"], "/home/ada/.s");
        assert_eq!(rename_main_user(m.as_object_mut().unwrap(), "ada"), None);
    }

    #[test]
    fn only_groups_the_user_lacks_are_added() {
        let declared: Vec<String> = ["wheel", "docker", "libvirt", "kvm"].iter().map(|s| s.to_string()).collect();
        assert_eq!(missing_groups(&declared, &["thanthal", "wheel", "input", "video", "docker"].map(String::from)), vec!["libvirt", "kvm"]);
        assert!(missing_groups(&declared, &["thanthal", "wheel", "docker", "libvirt", "kvm"].map(String::from)).is_empty());
    }

    fn users(json: &str) -> Vec<UserSpec> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn root_is_locked_only_beside_an_administrator() {
        let ctx = Ctx::new(true);
        let alone = users(r#"[{"name":"root","locked":true}]"#);
        assert!(apply(&alone, &ctx).unwrap_err().to_string().contains("needs a user with `sudo`"));
        let both = users(r#"[{"name":"ada","sudo":true,"password":"x","full_name":"Ada Lovelace"},{"name":"root","locked":true}]"#);
        assert!(apply(&both, &ctx).is_ok());
        let muddled = users(r#"[{"name":"ada","locked":true,"password":"x"}]"#);
        assert!(apply(&muddled, &ctx).unwrap_err().to_string().contains("choose one"));
    }
}
