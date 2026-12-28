//! What an earlier manifest set up and the current one doesn't name.
//!
//! An apply takes away what gives access or runs by itself: a user's `sudo`,
//! services, printing, compressed swap, making restore points, and the boot
//! menu's settings. The rest stays, because removing it could lose someone's
//! work: accounts, apps, files, the values of settings. `manifest diff` lists
//! that until it's gone, or named again. The list is kept with what the engine
//! remembers of the system ([`crate::drift`]). What someone set up by hand, a service say, is listed the
//! same way and never taken away: no manifest put it there.
//!
//! Two things are never taken away, whatever the manifest says, since a setup
//! someone else wrote doesn't know who uses this computer or how it gets
//! online: `sudo` from the person applying it, or while nobody else could
//! administer the system, and the last service that brings up the network.

use crate::base::Base;
use crate::diff::{self, Dropped};
use crate::exec::{self, Ctx};
use crate::manifest::{Manifest, UserSpec};
use crate::printing::{self, Printing};
use crate::{desktop, export, placement, system, users};
use std::path::Path;
use std::process::{Command, Stdio};

/// The group polkit lets administer the system, as `sudo` does.
fn wheel() -> &'static str {
    users::group("wheel")
}

/// Whether a manifest means that group: by its usual name, or the base's.
fn is_wheel(group: &str) -> bool {
    users::group(group) == wheel()
}

/// Services that bring up the network.
const NETWORK: [&str; 7] =
    ["NetworkManager", "systemd-networkd", "systemd-networkd.socket", "iwd", "dhcpcd", "connman", "wpa_supplicant"];

/// Take away what can be of `dropped`, and return the rest.
pub fn take_away(manifest: &Manifest, dropped: &[Dropped], ctx: &Ctx) -> Vec<Dropped> {
    if dropped.is_empty() {
        return Vec::new();
    }
    println!("\n[Taking away what the manifest no longer has]");
    let mut left = Vec::new();
    for d in dropped {
        // `wheel` goes with sudo, or stays with it. Once is enough to say why.
        let with_sudo = |other: &Dropped| {
            other.category == diff::ADMINISTRATORS && d.category == diff::GROUPS && d.detail.strip_prefix(&other.detail).and_then(|r| r.strip_prefix(": ")).is_some_and(is_wheel)
        };
        if d.by_hand || dropped.iter().any(with_sudo) || !gone(manifest, d, ctx) {
            left.push(d.clone());
        }
    }
    let left = if ctx.dry_run { left } else { still_there(left) };
    for d in &left {
        println!("  · stays: {}: {}", d.category, d.detail);
    }
    left
}

/// Whether `d` is no longer there after this.
fn gone(manifest: &Manifest, d: &Dropped, ctx: &Ctx) -> bool {
    let unit = d.detail.as_str();
    match d.category.as_str() {
        diff::SERVICES if implied(manifest, unit) => true,
        diff::SERVICES if last_network(manifest, unit) => {
            println!("  · {unit} stays on: nothing else in the manifest brings up the network. Turn it off with `systemctl disable {unit}`");
            false
        }
        diff::SERVICES => {
            println!("  · {unit} is off from the next start");
            ctx.sudo("systemctl", &["disable", unit]).is_ok()
        }
        diff::USER_SERVICES => {
            println!("  · {unit} is off from the next login");
            // An install switches it on for everyone, a sync for whoever runs it.
            let everyone = ctx.sudo("systemctl", &["--global", "disable", unit]).is_ok();
            let me = ctx.run("systemctl", &["--user", "disable", unit]).is_ok();
            everyone || me
        }
        diff::ADMINISTRATORS => take_sudo(manifest, unit, ctx),
        diff::GROUPS => unit.split_once(": ").is_some_and(|(user, group)| is_wheel(group) && take_sudo(manifest, user, ctx)),
        diff::SWAP => system::set_zram(false, ctx).is_ok(),
        diff::RESTORE_POINTS => crate::restore::set_up(0, "", ctx).is_ok(),
        diff::ROLLING => true, // the same
        diff::FOLLOWS => true, // `follow::set_up` did
        diff::SNAPSHOT => true, // `snapshot::apply` did, as this takes a sync
        diff::PRINTING if manifest.services.system.iter().any(|s| s.starts_with("cups")) => true,
        diff::PRINTING => d.detail != "on" || printing::apply(Printing::Set(false), ctx).is_ok(),
        // `boot::apply` put these back to what they are without a manifest.
        diff::BOOT_WAIT | diff::KERNEL_OPTIONS | diff::OTHER_SYSTEMS | diff::SECURE_BOOT => manifest.boot.is_some(),
        _ => false,
    }
}

/// Whether something else in the manifest wants this service.
fn implied(manifest: &Manifest, unit: &str) -> bool {
    let is = |s: &str| s.trim_end_matches(".service") == unit;
    let desktop = desktop::resolve(manifest).ok().flatten();
    desktop.is_some_and(|d| d.services.iter().any(|s| is(s)) || d.dm.is_some_and(|dm| is(dm.service)))
        || (printing::wanted(manifest) && printing::UNITS.iter().any(|s| is(s)))
}

/// Whether the network would be gone with `unit`.
fn last_network(manifest: &Manifest, unit: &str) -> bool {
    let is_network = |s: &str| NETWORK.contains(&s.trim_end_matches(".service"));
    is_network(unit)
        && !manifest.services.system.iter().any(|s| is_network(s))
        && !NETWORK.iter().any(|n| implied(manifest, n))
}

/// Take `user`'s right to administer the system away, if that's safe.
fn take_sudo(manifest: &Manifest, user: &str, ctx: &Ctx) -> bool {
    let able = |u: &UserSpec| can_administer(u) && (ctx.dry_run || exec::people().contains(&u.name) || users::has_password(&u.name, ctx));
    let declared = manifest.users.iter().find(|u| u.name == user);
    let sudo = declared.is_some_and(|u| u.sudo);
    let in_wheel = !declared.is_some_and(|u| u.groups.iter().any(|g| is_wheel(g)))
        && (ctx.dry_run || groups(user).iter().any(|g| g == wheel()));
    let leave_wheel = || !in_wheel || ctx.sudo("gpasswd", &["-d", user, wheel()]).is_ok();
    if sudo {
        return leave_wheel();
    }
    if !ctx.dry_run && !administers(user) {
        return true;
    }
    if let Some(why) = keeps_sudo(user, &exec::people(), manifest.users.iter().any(able)) {
        println!("  · {user} can still use sudo: {why}");
        return false;
    }
    println!("  · {user} can't administer the system any more");
    ctx.sudo("rm", &["-f", &users::sudoers_file(user)]).is_ok() && leave_wheel()
}

fn can_administer(u: &UserSpec) -> bool {
    u.sudo && !u.locked && u.name != "root"
}

/// Why `user` has to keep sudo, if there's a reason.
fn keeps_sudo(user: &str, people: &[String], someone_else: bool) -> Option<&'static str> {
    if people.iter().any(|p| p == user) {
        Some("that's who is applying this manifest")
    } else if !someone_else {
        Some("nobody in the manifest could administer the system otherwise")
    } else {
        None
    }
}

/// Those that are still on this system, as far as that can be told. Read-only.
pub fn still_there(dropped: Vec<Dropped>) -> Vec<Dropped> {
    dropped.into_iter().filter(there).collect()
}

fn there(d: &Dropped) -> bool {
    let what = d.detail.as_str();
    match d.category.as_str() {
        diff::APPS => match what.split_once(':') {
            Some((place, _)) if place.trim() != placement::host() => true,
            _ => crate::packages::is_installed(what.rsplit(':').next().unwrap_or(what).trim()),
        },
        "Users" => what != "root" && ok("getent", &["passwd", what]),
        "Files" => ok("sudo", &["test", "-e", what]),
        "Strata" => ["/bedrock/strata", "/strata"].iter().any(|dir| Path::new(dir).join(what).is_dir()),
        "Flatpak apps" => Path::new("/var/lib/flatpak/app").join(what).exists(),
        "Repositories" if Base::here() != Base::Arch => crate::repos::capture().iter().any(|r| r.name == what),
        "Repositories" => export::pacman_conf_has(&format!("[{what}]")),
        diff::SERVICES => ok("systemctl", &["--root=/", "is-enabled", what]),
        diff::ADMINISTRATORS => administers(what),
        diff::SNAPSHOT => crate::snapshot::current().is_some(),
        diff::WIFI => crate::wifi::known(what),
        diff::GROUPS => what.split_once(": ").is_some_and(|(user, group)| groups(user).iter().any(|g| g == users::group(group))),
        _ => true,
    }
}

fn administers(user: &str) -> bool {
    ok("sudo", &["test", "-e", &users::sudoers_file(user)]) || groups(user).iter().any(|g| g == wheel())
}

fn ok(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn groups(user: &str) -> Vec<String> {
    let out = Command::new("id").args(["-nG", "--", user]).output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().map(String::from).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(rest: &str) -> Manifest {
        Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0"{}{rest}}}"#, if rest.is_empty() { "" } else { "," })).unwrap()
    }

    #[test]
    fn nobody_is_locked_out() {
        let me = ["ada".to_string()];
        assert!(keeps_sudo("ada", &me, true).is_some());
        assert!(keeps_sudo("bob", &me, false).is_some());
        assert!(keeps_sudo("bob", &me, true).is_none());
        let user = |rest: &str| m(&format!(r#""users":[{{"name":"ada"{rest}}}]"#)).users.remove(0);
        assert!(can_administer(&user(r#","sudo":true"#)));
        assert!(!can_administer(&user("")));
        assert!(!can_administer(&user(r#","sudo":true,"locked":true"#)));
    }

    #[test]
    fn the_network_stays_unless_something_else_brings_it_up() {
        assert!(last_network(&m(""), "NetworkManager"));
        assert!(last_network(&m(r#""services":{"system":["sshd"]}"#), "iwd"));
        assert!(!last_network(&m(r#""services":{"system":["systemd-networkd.service"]}"#), "NetworkManager"));
        assert!(!last_network(&m(""), "sshd"));
    }

    #[test]
    fn what_a_desktop_or_printing_needs_stays_on() {
        let sway = m(r#""desktop":"sway""#);
        assert!(implied(&sway, "greetd"));
        assert!(!implied(&sway, "sshd"));
        assert!(implied(&m(r#""system":{"printing":true}"#), "cups.socket"));
        assert!(!implied(&m(r#""system":{"printing":false}"#), "cups.socket"));
    }
}
