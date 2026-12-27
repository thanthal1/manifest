//! What a person should know before installing a manifest that is valid but may
//! not do what they expect. None of it stops an install: a manifest says what a
//! system is, and that can be on purpose.

use crate::manifest::{Manifest, Services};
use std::process::Command;

/// The services that bring a network up, as systemd names them.
const NETWORKING: &[&str] = &["NetworkManager", "systemd-networkd", "dhcpcd", "iwd", "connman", "netctl", "netctl-auto", "wicked"];

/// Everything to say about a manifest, each a sentence or two for a person.
/// While its conditions aren't settled, what they might bring counts as there.
pub fn warnings(manifest: &Manifest) -> Vec<String> {
    let mut out = Vec::new();
    if !turns_networking_on(manifest) {
        out.push(
            "Nothing in this setup turns networking on, so the installed system will be offline. \
             A desktop would bring it; without one, add networkmanager to its packages and \
             NetworkManager to its system services."
                .into(),
        );
    }
    out
}

/// [`warnings`], for a system that exists already and may have what the
/// manifest leaves out, and with its conditions settled for this machine.
pub fn warnings_here(manifest: &Manifest) -> Vec<String> {
    let mut out = if already_networked() { Vec::new() } else { warnings(manifest) };
    out.extend(crate::graphics::mismatch(manifest));
    out
}

fn turns_networking_on(m: &Manifest) -> bool {
    let hooks = |lines: &[String]| lines.iter().any(|l| NETWORKING.iter().any(|n| l.contains(n)));
    m.desktop.is_some()
        || enables(&m.services)
        || hooks(&m.pre_install)
        || hooks(&m.post_install)
        || m.conditional
            .iter()
            .any(|c| c.desktop.is_some() || enables(&c.services) || hooks(&c.pre_install) || hooks(&c.post_install))
}

fn enables(services: &Services) -> bool {
    services.system.iter().any(|unit| {
        // `dhcpcd@eth0.service` is dhcpcd.
        let name = unit.split(['@', '.']).next().unwrap_or(unit);
        NETWORKING.contains(&name)
    })
}

fn already_networked() -> bool {
    let sure = |name: &&str| crate::export::surely_enabled(std::path::Path::new("/"), &format!("{name}.service"));
    if NETWORKING.iter().any(sure) {
        return true;
    }
    Command::new("systemctl")
        .args(["--root=/", "is-enabled", "--quiet"]) // not of a system outside a chroot
        .args(NETWORKING)
        .output()
        .is_ok_and(|o| o.status.success()) // when at least one is
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offline(rest: &str) -> bool {
        let m = Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0"{rest}}}"#)).unwrap();
        warnings(&m).iter().any(|w| w.contains("offline"))
    }

    #[test]
    fn a_setup_without_networking_is_pointed_out() {
        assert!(offline(""));
        // Installing it isn't turning it on.
        assert!(offline(r#","packages":["networkmanager"]"#));
        assert!(offline(r#","services":{"system":["sshd"]}"#));
    }

    #[test]
    fn whatever_may_bring_networking_is_believed() {
        for quiet in [
            r#","desktop":"sway""#,
            r#","services":{"system":["NetworkManager"]}"#,
            r#","services":{"system":["dhcpcd@eth0.service"]}"#,
            r#","post_install":["sudo systemctl enable NetworkManager"]"#,
            r#","conditional":[{"when":{"laptop":true},"services":{"system":["iwd.service"]}}]"#,
            r#","conditional":[{"when":{"laptop":true},"desktop":"gnome"}]"#,
        ] {
            assert!(!offline(quiet), "{quiet}");
        }
    }
}
