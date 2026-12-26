//! Printing: `system.printing`.
//!
//! CUPS, set up to find printers by itself. Nearly every printer sold since
//! about 2010 speaks IPP Everywhere or AirPrint, which needs no driver: one on
//! the network announces itself (Avahi hears it, nss-mdns looks up its
//! `.local` name), and ipp-usb makes one on a cable look the same. An older
//! printer needs its maker's driver, which is a package like any other
//! (`gutenprint`, `hplip`, `brlaser`).
//!
//! CUPS starts when something first prints and only this computer can reach it.
//! Whoever is in `wheel` may add and change printers.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::Manifest;
use anyhow::Result;
use serde::Deserialize;

/// What `system.printing` says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "`printing` is true, false or \"auto\"")]
pub enum Printing {
    Set(bool),
    Auto(Auto),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auto {
    Auto,
}

pub const UNITS: [&str; 2] = ["cups.socket", "avahi-daemon.service"];
const PACKAGES: [&str; 3] = ["cups", "nss-mdns", "ipp-usb"];
const NSSWITCH: &str = "/etc/nsswitch.conf";

/// Turn `auto` into on with a desktop, and into nothing without one: a server
/// has no use for printers, or for telling the network its name.
pub fn settle(manifest: &mut Manifest) {
    if let Some(Printing::Auto(_)) = manifest.system.printing {
        let desktop = manifest.desktop.as_deref().is_some_and(|d| !d.is_empty());
        manifest.system.printing = desktop.then_some(Printing::Set(true));
    }
}

pub fn wanted(manifest: &Manifest) -> bool {
    manifest.system.printing == Some(Printing::Set(true))
}

/// CUPS and what finds printers, with somewhere to see and add them: Plasma's
/// settings page, or an app where the desktop hasn't one. GNOME's own needs
/// nothing more.
pub fn packages(manifest: &Manifest) -> Vec<&'static str> {
    if !wanted(manifest) {
        return Vec::new();
    }
    let window: &[&str] = match manifest.desktop.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("" | "gnome") => &[],
        Some("plasma") => &["print-manager"],
        // With the helper it asks for the person's own password. Without, it
        // asks for root's, which there may not be.
        Some(_) => &["system-config-printer", "cups-pk-helper"],
    };
    PACKAGES.iter().chain(window).copied().collect()
}

/// Let `.local` names be found, or stop CUPS from starting. Its units are
/// switched on with the manifest's own services. Turning it off leaves Avahi,
/// which other things use too.
pub fn apply(printing: Printing, ctx: &Ctx) -> Result<()> {
    match printing {
        Printing::Set(true) => {
            println!("  · printing: on");
            if ctx.base.apt() {
                // Its CUPS asks for this group where Arch's asks for `wheel`.
                ctx.shell("for u in $(getent group sudo | cut -d: -f4 | tr , ' '); do usermod -aG lpadmin \"$u\"; done", true)?;
            }
            // openSUSE's own is elsewhere, until there's one here.
            let now = std::fs::read_to_string(NSSWITCH).or_else(|_| std::fs::read_to_string("/usr/etc/nsswitch.conf")).unwrap_or_default();
            match with_mdns(&now) {
                Some(new) => ctx.write_root(NSSWITCH, &new),
                None => Ok(()),
            }
        }
        Printing::Set(false) => {
            println!("  · printing: off");
            ctx.shell("for u in cups.socket cups.path cups.service; do if systemctl cat $u >/dev/null 2>&1; then systemctl disable $u; fi; done", true)
        }
        Printing::Auto(_) => Ok(()),
    }
}

/// `/etc/nsswitch.conf` with `.local` names asked of Avahi before DNS, or
/// `None` if it already is, or has no line of hosts to change.
fn with_mdns(conf: &str) -> Option<String> {
    let mut changed = false;
    let lines: Vec<String> = conf
        .lines()
        .map(|line| {
            let Some(sources) = line.strip_prefix("hosts:") else {
                return line.to_string();
            };
            let mut words: Vec<&str> = sources.split_whitespace().collect();
            if changed || words.iter().any(|w| w.starts_with("mdns")) {
                return line.to_string();
            }
            let Some(at) = words.iter().position(|w| matches!(*w, "resolve" | "dns")) else {
                return line.to_string();
            };
            words.splice(at..at, ["mdns_minimal", "[NOTFOUND=return]"]);
            changed = true;
            format!("hosts: {}", words.join(" "))
        })
        .collect();
    changed.then(|| lines.join("\n") + "\n")
}

/// Whether a system with these packages has printing set up, and which of them
/// came with it: for writing a system down as a manifest.
pub fn capture(installed: &[String]) -> Option<Vec<String>> {
    let on = std::path::Path::new("/etc/systemd/system/sockets.target.wants/cups.socket");
    capture_on(installed, on.symlink_metadata().is_ok())
}

fn capture_on(installed: &[String], enabled: bool) -> Option<Vec<String>> {
    let ours = Base::here().need(&PACKAGES).unwrap_or_default();
    if !enabled || !ours.iter().all(|p| installed.iter().any(|i| i == p)) {
        return None;
    }
    let ours = |p: &String| {
        PACKAGES.contains(&p.as_str()) || matches!(p.as_str(), "print-manager" | "system-config-printer" | "cups-pk-helper")
    };
    Some(installed.iter().filter(|p| ours(p)).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(printing: &str, desktop: &str) -> Manifest {
        let desktop = if desktop.is_empty() { String::new() } else { format!(r#","desktop":"{desktop}""#) };
        let mut m = Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0","system":{{"printing":{printing}}}{desktop}}}"#)).unwrap();
        settle(&mut m);
        m
    }

    #[test]
    fn auto_is_for_a_desktop() {
        assert_eq!(manifest("\"auto\"", "").system.printing, None);
        assert!(packages(&manifest("\"auto\"", "")).is_empty());
        assert_eq!(packages(&manifest("\"auto\"", "gnome")), PACKAGES);
        assert!(packages(&manifest("\"auto\"", "plasma")).contains(&"print-manager"));
        assert!(packages(&manifest("\"auto\"", "Sway")).contains(&"system-config-printer"));
        assert_eq!(packages(&manifest("true", "")), PACKAGES);
        assert!(packages(&manifest("false", "sway")).is_empty());
    }

    #[test]
    fn a_wrong_value_says_what_it_can_be() {
        let e = Manifest::from_str(r#"{"schema_version":"1.0.0","system":{"printing":"yes"}}"#).unwrap_err();
        assert!(format!("{e:#}").contains("true, false or \"auto\""), "{e:#}");
    }

    #[test]
    fn local_names_are_asked_of_avahi_once() {
        let arch = "# comment\npasswd: files systemd\nhosts: mymachines resolve [!UNAVAIL=return] files myhostname dns\nnetworks: files\n";
        let new = with_mdns(arch).unwrap();
        assert!(new.contains("\nhosts: mymachines mdns_minimal [NOTFOUND=return] resolve [!UNAVAIL=return] files myhostname dns\n"));
        assert!(new.starts_with("# comment\npasswd: files systemd\n") && new.ends_with("networks: files\n"));
        assert_eq!(with_mdns(&new), None);
        assert_eq!(with_mdns("hosts: files mdns4_minimal dns\n"), None);
        assert_eq!(with_mdns(""), None);
    }

    #[test]
    fn a_system_that_prints_is_written_down_as_such() {
        let has = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let all = has(&["cups", "htop", "ipp-usb", "nss-mdns", "print-manager"]);
        assert_eq!(capture_on(&all, true), Some(has(&["cups", "ipp-usb", "nss-mdns", "print-manager"])));
        assert_eq!(capture_on(&all, false), None);
        assert_eq!(capture_on(&has(&["cups"]), true), None);
    }
}
