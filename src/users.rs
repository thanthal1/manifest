//! Declarative user creation.
//!
//! Replaces `useradd` / `chpasswd` / sudoers-editing hooks — which are both
//! tedious and too security-sensitive to leave as raw shell. Idempotent: an
//! existing user is kept, and only gains the declared groups it lacks.

use crate::exec::Ctx;
use crate::manifest::UserSpec;
use anyhow::{bail, Result};

pub fn apply(users: &[UserSpec], ctx: &Ctx) -> Result<()> {
    for u in users {
        if u.locked && u.password.is_some() {
            bail!("user {} is `locked` and has a `password`: choose one", u.name);
        }
        if u.name == "root" && u.locked && !users.iter().any(|o| o.name != "root" && o.sudo) {
            bail!("locking root needs a user with `sudo`, or nobody could administer the system");
        }
        let existed = ctx.check("id", &["--", &u.name]);
        if existed {
            println!("  · user {} already exists", u.name);
            add_missing_groups(u, ctx)?;
            if let Some(full) = &u.full_name {
                ctx.sudo("usermod", &["-c", full, "--", &u.name])?;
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
            ctx.set_password(&u.name, pw)?;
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

fn create(u: &UserSpec, ctx: &Ctx) -> Result<()> {
    println!("  · creating user {}", u.name);
    let groups = u.groups.join(",");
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
/// -aG`): a group the manifest stops declaring is left in place, the same way a
/// removed package is never uninstalled.
fn add_missing_groups(u: &UserSpec, ctx: &Ctx) -> Result<()> {
    if u.groups.is_empty() {
        return Ok(());
    }
    let current = ctx.output(false, "id", &["-nG", "--", &u.name]).unwrap_or_default();
    let missing = missing_groups(&u.groups, &current);
    if missing.is_empty() {
        return Ok(());
    }
    let list = missing.join(",");
    println!("  · adding {} to {list}", u.name);
    ctx.sudo("usermod", &["-aG", &list, "--", &u.name])
}

/// The declared groups not in `current` (`id -nG` output), in declared order.
fn missing_groups(declared: &[String], current: &str) -> Vec<String> {
    let have: Vec<&str> = current.split_whitespace().collect();
    declared.iter().filter(|g| !have.contains(&g.as_str())).cloned().collect()
}

/// Drop a validated sudoers file granting the user sudo. Written to
/// /etc/sudoers.d (the safe, non-clobbering way) with the required 0440 mode.
fn grant_sudo(name: &str, ctx: &Ctx) -> Result<()> {
    println!("  · granting sudo to {name}");
    let path = format!("/etc/sudoers.d/10-{name}");
    // Stage under a dot-suffixed name first — sudo ignores files whose name
    // contains a '.', so a file that fails validation never becomes live
    // sudoers config (a broken live drop-in disables sudo system-wide).
    let staged = format!("{path}.tmp");
    ctx.write_root(&staged, &format!("{name} ALL=(ALL:ALL) ALL\n"))?;
    ctx.sudo("chmod", &["0440", &staged])?;
    if let Err(e) = ctx.sudo("visudo", &["-cf", &staged]) {
        let _ = ctx.sudo("rm", &["-f", &staged]);
        return Err(e);
    }
    ctx.sudo("mv", &[staged.as_str(), path.as_str()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_groups_the_user_lacks_are_added() {
        let declared: Vec<String> = ["wheel", "docker", "libvirt", "kvm"].iter().map(|s| s.to_string()).collect();
        assert_eq!(missing_groups(&declared, "thanthal wheel input video docker\n"), vec!["libvirt", "kvm"]);
        assert!(missing_groups(&declared, "thanthal wheel docker libvirt kvm").is_empty());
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
