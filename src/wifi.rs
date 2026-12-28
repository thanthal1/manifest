//! Wi-Fi networks: `network.wifi`.
//!
//! Each one is written where the program that manages the network keeps those it
//! knows, so the system joins it by itself, before anyone logs in. That's
//! NetworkManager, which every desktop brings, or iwd in a setup that starts it.
//! With neither, wanting Wi-Fi brings NetworkManager.
//!
//! A password isn't recorded ([`crate::history::scrub_secrets`]), so a manifest
//! that's applied again mostly comes without. Then the network stays as it is on
//! the system. That's why one without a password has to be called `open`: taken for
//! one, it would have the computer join whoever uses its name.

use crate::desktop;
use crate::exec::{quote, Ctx};
use crate::history::read_root;
use crate::manifest::Manifest;
use anyhow::{bail, Result};
use serde::Deserialize;
use std::path::Path;

/// `network`: how the computer gets online.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Network {
    #[serde(default)]
    pub wifi: Vec<Wifi>,
}

/// A network to join.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wifi {
    /// Its name.
    pub ssid: String,
    /// Sensitive: never logged, and not recorded. Without one, what the system
    /// knows of the network stays.
    pub password: Option<String>,
    /// It has no password.
    #[serde(default)]
    pub open: bool,
    /// It doesn't say its name, so it has to be asked for.
    #[serde(default)]
    pub hidden: bool,
}

impl Wifi {
    fn password(&self) -> Option<&str> {
        self.password.as_deref().filter(|p| !p.is_empty())
    }
}

/// Without the password, wherever it's printed.
impl std::fmt::Debug for Wifi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Wifi { ssid, password: _, open, hidden } = self;
        f.debug_struct("Wifi").field("ssid", ssid).field("open", open).field("hidden", hidden).finish()
    }
}

/// What keeps the networks a system knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Keeper {
    NetworkManager,
    Iwd,
}

const NM: &str = "NetworkManager";

pub fn wanted(manifest: &Manifest) -> bool {
    !manifest.network.wifi.is_empty()
}

/// What can be found wrong before anything changes.
pub fn check(network: &Network) -> Result<()> {
    for (i, w) in network.wifi.iter().enumerate() {
        let name = &w.ssid;
        if name.is_empty() || name.len() > 32 {
            bail!("`network.wifi`: a network's name (`ssid`) has 1 to 32 characters, and `{name}` doesn't");
        }
        if network.wifi[..i].iter().any(|o| o.ssid == *name) {
            bail!("`network.wifi` has `{name}` twice");
        }
        let Some(password) = w.password() else { continue };
        if w.open {
            bail!("`network.wifi`: `{name}` is `open` and has a password. It can't be both");
        }
        let plain = password.chars().all(|c| c == ' ' || c.is_ascii_graphic());
        if !is_key(password) && !(plain && (8..=63).contains(&password.len())) {
            bail!("`network.wifi`: the password for `{name}` can't be right. One has 8 to 63 characters, without accents");
        }
    }
    Ok(())
}

/// The key itself, as a password's 64 digits, and not a password.
fn is_key(password: &str) -> bool {
    password.len() == 64 && password.chars().all(|c| c.is_ascii_hexdigit())
}

/// Bring NetworkManager for a manifest that wants Wi-Fi and has nothing that brings
/// up a network, unless this system has something else that does.
pub fn settle(manifest: &mut Manifest) {
    settle_on(manifest, crate::advice::networked_otherwise);
}

fn settle_on(manifest: &mut Manifest, otherwise: impl Fn() -> bool) {
    if !wanted(manifest) || crate::advice::names_networking(manifest) || otherwise() {
        return;
    }
    // Debian's only recommends the second.
    manifest.packages.extend(manifest.base.distro.need(&["networkmanager", "wpa_supplicant"]).unwrap_or_default());
    manifest.services.system.push(NM.into());
}

/// Who gets the networks, or `None` if nobody here can take them.
fn keeper(manifest: &Manifest) -> Option<Keeper> {
    declared(manifest).or_else(|| {
        // A hook may have set it up, or someone by hand.
        let has = |unit: &str| ["/etc", "/usr/lib"].iter().any(|d| Path::new(&format!("{d}/systemd/system/{unit}.service")).exists());
        if has(NM) {
            Some(Keeper::NetworkManager)
        } else {
            has("iwd").then_some(Keeper::Iwd)
        }
    })
}

fn declared(manifest: &Manifest) -> Option<Keeper> {
    let starts = |unit: &str| manifest.services.system.iter().any(|s| s.trim_end_matches(".service") == unit);
    let desktop = || desktop::resolve(manifest).ok().flatten().is_some_and(|d| d.services.iter().any(|s| *s == NM));
    if starts(NM) || desktop() {
        // Which can have iwd do the work, and still keeps the networks itself.
        Some(Keeper::NetworkManager)
    } else {
        starts("iwd").then_some(Keeper::Iwd)
    }
}

/// Have the system know each network. One that it knows with the same password
/// already stays as it is, with whatever else was set for it.
pub fn apply(manifest: &Manifest, ctx: &Ctx) -> Result<()> {
    let Some(keeper) = keeper(manifest) else {
        println!("  · warning: these need NetworkManager or iwd, and this setup has neither: they aren't set up");
        return Ok(());
    };
    let mut written = Vec::new();
    for w in &manifest.network.wifi {
        let path = keeper.file(w);
        // A dry run doesn't ask for a password to look.
        let there = if ctx.dry_run { None } else { read_root(&path) };
        if w.password().is_none() && !w.open {
            match there {
                Some(_) => println!("  · {}: stays as it is", w.ssid),
                None if ctx.dry_run => println!("  · {}: stays as it is, since its password isn't given", w.ssid),
                None => println!("  · {}: not set up, since its password isn't given. Join it once, and it's remembered", w.ssid),
            }
            continue;
        }
        let content = keeper.content(w);
        if there.is_some_and(|t| says_the_same(&t, &content)) {
            println!("  · {}: known already", w.ssid);
            continue;
        }
        println!("  · {}: joined by itself when it's in range", w.ssid);
        ctx.write_private(&path, &content)?;
        written.push(path);
    }
    if keeper == Keeper::NetworkManager && !written.is_empty() && !ctx.before_bedrock {
        // One that's running only looks when it's told to. iwd sees it by itself.
        let files = written.iter().map(|p| quote(p)).collect::<Vec<_>>().join(" ");
        ctx.shell(&format!("if systemctl is-active --quiet {NM} 2>/dev/null; then nmcli connection load {files}; fi"), true)?;
    }
    Ok(())
}

/// Whether the system still knows a network by this name.
pub fn known(ssid: &str) -> bool {
    let w = |open| Wifi { ssid: ssid.into(), password: None, open, hidden: false };
    [Keeper::NetworkManager.file(&w(false)), Keeper::Iwd.file(&w(false)), Keeper::Iwd.file(&w(true))].iter().any(|f| read_root(f).is_some())
}

/// Whether a file has everything about the network that ours would, whatever else
/// is in it.
fn says_the_same(there: &str, ours: &str) -> bool {
    let secrets = ["psk=", "Passphrase=", "PreSharedKey="];
    let secret = |text: &str| text.lines().find(|l| secrets.iter().any(|s| l.starts_with(s))).map(str::to_string);
    // iwd puts the key it worked out beside the password.
    match secret(ours) {
        Some(ours) => there.lines().any(|l| l == ours),
        None => secret(there).is_none(),
    }
}

impl Keeper {
    fn file(self, w: &Wifi) -> String {
        let name = file_name(&w.ssid);
        match self {
            Keeper::NetworkManager => format!("/etc/NetworkManager/system-connections/{name}.nmconnection"),
            Keeper::Iwd => format!("/var/lib/iwd/{name}.{}", if w.open { "open" } else { "psk" }),
        }
    }

    fn content(self, w: &Wifi) -> String {
        match self {
            Keeper::NetworkManager => {
                // As numbers, a name can't be taken for anything else.
                let ssid: String = w.ssid.bytes().map(|b| format!("{b};")).collect();
                let hidden = if w.hidden { "hidden=true\n" } else { "" };
                let mut text = format!("[connection]\nid={}\ntype=wifi\n\n[wifi]\nmode=infrastructure\nssid={ssid}\n{hidden}", value(&w.ssid));
                if let Some(password) = w.password() {
                    // This is WPA3 as well, where the network has it.
                    text += &format!("\n[wifi-security]\nkey-mgmt=wpa-psk\npsk={}\n", value(password));
                }
                text + "\n[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n"
            }
            Keeper::Iwd => {
                let mut text = String::new();
                if let Some(password) = w.password() {
                    let key = if is_key(password) { "PreSharedKey" } else { "Passphrase" };
                    text += &format!("[Security]\n{key}={}\n\n", value(password));
                }
                text += "[Settings]\nAutoConnect=true\n";
                if w.hidden {
                    text += "Hidden=true\n";
                }
                text
            }
        }
    }
}

/// The file name iwd gives a network's settings: the network's own if it's only
/// letters, digits, spaces, `-` and `_`, and otherwise `=` and its bytes in hex.
/// NetworkManager takes any name, and gives such a network the same.
pub fn file_name(ssid: &str) -> String {
    if !ssid.is_empty() && ssid.chars().all(|c| c.is_ascii_alphanumeric() || " -_".contains(c)) {
        ssid.to_string()
    } else {
        format!("={}", ssid.bytes().map(|b| format!("{b:02x}")).collect::<String>())
    }
}

/// Text as a value in a settings file, which NetworkManager and iwd read alike: a
/// backslash starts something else, and spaces in front would be lost.
pub fn value(text: &str) -> String {
    let rest = text.trim_start_matches(' ');
    let mut out = "\\s".repeat(text.len() - rest.len());
    for c in rest.chars() {
        match c {
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c => out.push(c),
        }
    }
    out
}

/// The text that [`value`] made this of.
pub fn plain(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        out.push(match c {
            '\\' => match chars.next() {
                Some('s') => ' ',
                Some('n') => '\n',
                Some('r') => '\r',
                Some('t') => '\t',
                Some(c) => c,
                None => '\\',
            },
            c => c,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(rest: &str) -> Manifest {
        Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{rest}}}"#)).unwrap()
    }

    fn one(wifi: &str) -> Wifi {
        m(&format!(r#""network":{{"wifi":[{wifi}]}}"#)).network.wifi.remove(0)
    }

    #[test]
    fn networkmanager_gets_a_network_it_can_read() {
        let w = one(r#"{"ssid":"Caf\u00e9; 5","password":" a\\b;c=\"1\" ","hidden":true}"#);
        assert_eq!(Keeper::NetworkManager.file(&w), "/etc/NetworkManager/system-connections/=436166c3a93b2035.nmconnection");
        assert_eq!(
            Keeper::NetworkManager.content(&w),
            "[connection]\nid=Café; 5\ntype=wifi\n\n[wifi]\nmode=infrastructure\nssid=67;97;102;195;169;59;32;53;\nhidden=true\n\n\
             [wifi-security]\nkey-mgmt=wpa-psk\npsk=\\sa\\\\b;c=\"1\" \n\n[ipv4]\nmethod=auto\n\n[ipv6]\nmethod=auto\n"
        );
        let open = Keeper::NetworkManager.content(&one(r#"{"ssid":"Guests","open":true}"#));
        assert!(!open.contains("security") && !open.contains("hidden"), "{open}");
    }

    #[test]
    fn iwd_gets_a_network_it_can_read() {
        let w = one(r#"{"ssid":"Home 5-G","password":"correct horse"}"#);
        assert_eq!(Keeper::Iwd.file(&w), "/var/lib/iwd/Home 5-G.psk");
        assert_eq!(Keeper::Iwd.content(&w), "[Security]\nPassphrase=correct horse\n\n[Settings]\nAutoConnect=true\n");
        let key = format!(r#"{{"ssid":"H","password":"{}"}}"#, "0f".repeat(32));
        assert!(Keeper::Iwd.content(&one(&key)).contains("PreSharedKey=0f0f"));
        let open = one(r#"{"ssid":"Guests","open":true,"hidden":true}"#);
        assert_eq!(Keeper::Iwd.file(&open), "/var/lib/iwd/Guests.open");
        assert_eq!(Keeper::Iwd.content(&open), "[Settings]\nAutoConnect=true\nHidden=true\n");
    }

    #[test]
    fn a_name_cant_add_settings_of_its_own() {
        let w = one(r#"{"ssid":"x\n[proxy]\nmethod=1","password":"12345678"}"#);
        for keeper in [Keeper::NetworkManager, Keeper::Iwd] {
            assert!(!keeper.content(&w).contains("\n[proxy]"));
            assert!(!keeper.file(&w).contains('\n'));
        }
        assert!(!Keeper::Iwd.file(&one(r#"{"ssid":"../../etc/x"}"#)).contains(".."));
    }

    #[test]
    fn a_value_comes_back_as_it_was() {
        for text in ["plain", "  two in front", "back\\slash", "\\s", "tab\tand\nline", "ends ", ""] {
            assert_eq!(plain(&value(text)), text);
        }
    }

    #[test]
    fn what_cant_be_joined_is_refused() {
        let bad = [
            (r#"{"ssid":""}"#, "1 to 32"),
            (r#"{"ssid":"123456789012345678901234567890123"}"#, "1 to 32"),
            (r#"{"ssid":"a","password":"short"}"#, "8 to 63"),
            (r#"{"ssid":"a","password":"pässword"}"#, "8 to 63"),
            (r#"{"ssid":"a","password":"12345678","open":true}"#, "both"),
            (r#"{"ssid":"a"},{"ssid":"a"}"#, "twice"),
        ];
        for (wifi, why) in bad {
            let e = check(&m(&format!(r#""network":{{"wifi":[{wifi}]}}"#)).network).unwrap_err().to_string();
            assert!(e.contains(why) && !e.contains("short"), "{wifi}: {e}");
        }
        for good in [r#"{"ssid":"a"}"#, r#"{"ssid":"a","password":null}"#, r#"{"ssid":"a","password":""}"#, r#"{"ssid":"a","open":true}"#] {
            check(&m(&format!(r#""network":{{"wifi":[{good}]}}"#)).network).unwrap();
        }
        assert!(Manifest::from_str(r#"{"schema_version":"1.0.0","network":{"wfi":[]}}"#).is_err());
    }

    #[test]
    fn the_password_isnt_printed() {
        assert!(!format!("{:?}", one(r#"{"ssid":"a","password":"12345678"}"#)).contains("12345678"));
    }

    #[test]
    fn a_network_with_the_same_password_is_left_alone() {
        let w = one(r#"{"ssid":"a","password":"12345678"}"#);
        let theirs = "[connection]\nid=a\n[wifi-security]\npsk=12345678\n[ipv4]\nmethod=manual\naddress1=10.0.0.2/24\n";
        assert!(says_the_same(theirs, &Keeper::NetworkManager.content(&w)));
        assert!(!says_the_same(&theirs.replace("psk=1", "psk=9"), &Keeper::NetworkManager.content(&w)));
        assert!(says_the_same("[Security]\nPreSharedKey=ab\nPassphrase=12345678\n", &Keeper::Iwd.content(&w)));
        let open = Keeper::NetworkManager.content(&one(r#"{"ssid":"a","open":true}"#));
        assert!(says_the_same("[wifi]\nssid=a\n", &open) && !says_the_same(theirs, &open));
    }

    #[test]
    fn wifi_brings_what_it_takes() {
        let settled = |rest: &str, otherwise: bool| {
            let mut m = m(&format!(r#""network":{{"wifi":[{{"ssid":"a"}}]}}{rest}"#));
            settle_on(&mut m, || otherwise);
            m
        };
        let bare = settled("", false);
        assert_eq!((&bare.packages[..], declared(&bare)), (&["networkmanager".to_string(), "wpa_supplicant".into()][..], Some(Keeper::NetworkManager)));
        let debian = settled(r#","base":"debian""#, false);
        assert_eq!(debian.packages, ["network-manager", "wpasupplicant"]);
        let desktop = settled(r#","desktop":"sway""#, false);
        assert_eq!((desktop.packages.len(), declared(&desktop)), (0, Some(Keeper::NetworkManager)));
        let iwd = settled(r#","services":{"system":["iwd.service"]}"#, false);
        assert_eq!((iwd.packages.len(), declared(&iwd)), (0, Some(Keeper::Iwd)));
        // Two would fight over the card.
        assert!(settled("", true).packages.is_empty());
        let mut none = m(r#""packages":["vim"]"#);
        settle_on(&mut none, || false);
        assert_eq!(none.packages, ["vim"]);
    }
}
