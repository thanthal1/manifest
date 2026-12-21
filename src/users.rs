//! Declarative user creation.
//!
//! Replaces `useradd` / `chpasswd` / sudoers-editing hooks — which are both
//! tedious and too security-sensitive to leave as raw shell. Idempotent: an
//! existing user is kept, and only gains the declared groups it lacks.

use crate::exec::Ctx;
use crate::manifest::UserSpec;
use anyhow::Result;

pub fn apply(users: &[UserSpec], ctx: &Ctx) -> Result<()> {
    for u in users {
        let existed = ctx.check("id", &["--", &u.name]);
        if existed {
            println!("  · user {} already exists", u.name);
            add_missing_groups(u, ctx)?;
        } else {
            create(u, ctx)?;
        }
        if u.sudo {
            grant_sudo(&u.name, ctx)?;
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
    args.push("--");
    args.push(&u.name);
    ctx.sudo("useradd", &args)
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
}
