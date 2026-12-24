//! What a full desktop environment starts for you, for bare window managers.
//!
//! GNOME and Plasma quietly run a dozen small services that people take for
//! granted until one is missing: what you copied survives closing the window it
//! came from, password prompts appear, USB sticks mount, apps follow the dark
//! theme, screen sharing and file pickers work. A bare window manager starts
//! none of them, and a config that forgets one looks finished until somebody
//! tries it.
//!
//! So the engine installs them for every window manager (see
//! [`packages`]), and writes one script, `manifest-session`, that the window
//! manager's config starts once: `exec manifest-session`. Like
//! `manifest-wallpaper`, nothing calls it unasked, so a setup with its own
//! shell keeps doing things its own way.

use crate::desktop::Session;
use crate::exec::Ctx;
use anyhow::Result;

pub const SCRIPT_PATH: &str = "/usr/local/bin/manifest-session";

/// What the script runs. Beside these, the desktop's recipe names its polkit
/// agent.
pub fn packages(session: Session) -> Vec<&'static str> {
    let mut out = vec![
        "gnome-keyring", // saved passwords: browsers, mail, git, Wi-Fi
        "gvfs",          // trash, network folders and phones in file managers
        "udiskie",       // USB sticks and other disks mount when plugged in
        "blueman",       // pairing Bluetooth devices
        "libnotify",     // notify-send
        "gsettings-desktop-schemas",
    ];
    if session != Session::X11 {
        // Wayland leaves the clipboard with the window it was copied from.
        out.extend(["wl-clip-persist", "cliphist"]);
    }
    out
}

/// Sorted last, so it sees a proxy that another file there sets.
const KEYRING_ENV_PATH: &str = "/etc/profile.d/zz-manifest-keyring.sh";

/// Electron apps (Discord, VS Code, Slack) choose where to save logins by the
/// desktop's name. They know none of the window managers, so they'd save them
/// unencrypted or not at all, beside an unlocked gnome-keyring. When the name
/// says nothing to them they look at `GNOME_DESKTOP_SESSION_ID`, which GNOME
/// itself no longer needs. Setting that reaches an app however it's started,
/// while a real desktop's name still goes first, as does `--password-store`.
///
/// `XDG_CURRENT_DESKTOP=niri:GNOME` would work too, but portals, autostart and
/// Qt read that one and would take the window manager for GNOME. Qt and
/// xdg-utils do look at the older variable when there is no name at all, so a
/// window manager whose login screen gives none gets its own.
fn keyring_env(window_manager: &str) -> String {
    format!(
        r#"# Managed by Manifest OS: Electron apps don't know window managers, and without
# this they don't save logins in the keyring.
if [ -z "${{XDG_CURRENT_DESKTOP-}}" ]; then
    export XDG_CURRENT_DESKTOP={window_manager}
fi
# With it, Chromium and Electron also take the proxy from GNOME's settings and
# ignore these, so whoever has a proxy here keeps that instead.
if [ -z "${{http_proxy-}}${{https_proxy-}}${{all_proxy-}}${{HTTP_PROXY-}}${{HTTPS_PROXY-}}${{ALL_PROXY-}}${{auto_proxy-}}" ]; then
    export GNOME_DESKTOP_SESSION_ID=this-is-deprecated
fi
"#
    )
}

/// `window_manager` is the name it goes by in `XDG_CURRENT_DESKTOP`.
pub fn apply(window_manager: &str, ctx: &Ctx) -> Result<()> {
    ctx.write_root(KEYRING_ENV_PATH, &keyring_env(window_manager))?;
    ctx.write_root(SCRIPT_PATH, SCRIPT)?;
    ctx.sudo("chmod", &["755", SCRIPT_PATH])?;
    println!("  · session services: a window manager's config starts them with `manifest-session`");
    Ok(())
}

const SCRIPT: &str = r#"#!/bin/sh
# Managed by Manifest OS: the services a full desktop starts for you, for
# window managers. Start it once from the window manager's config. Running it
# again only starts what isn't running. A desktop shell that does some of this
# itself says so, and that part is left to it:
#   --no-passwords   prompts for administrator actions
#   --no-clipboard   the clipboard, all of it
#   --no-history     only the clipboard's history
#   --no-usb         mounting USB sticks and other disks
#   --no-bluetooth   pairing Bluetooth devices

asked=" $* "
wants() { case "$asked" in *" --no-$1 "*) return 1 ;; esac; }
uid=$(id -u)
have() { command -v "$1" >/dev/null 2>&1; }
# The kernel keeps 15 characters of a process's name, so compare the program.
running() { pgrep -u "$uid" -f "^([^ ]*/)?(python[0-9.]* )?([^ ]*/)?$1( |\$)" >/dev/null 2>&1; }
start() {
    have "$1" || return 0
    running "$(basename "$1")" && return 0
    "$@" >/dev/null 2>&1 &
}

# Portals (file pickers, screen sharing, the dark theme) are started by
# systemd and D-Bus, which don't know about this session until they're told.
vars="DISPLAY XAUTHORITY WAYLAND_DISPLAY XDG_CURRENT_DESKTOP XDG_SESSION_TYPE GNOME_DESKTOP_SESSION_ID
SWAYSOCK HYPRLAND_INSTANCE_SIGNATURE NIRI_SOCKET XCURSOR_THEME XCURSOR_SIZE
QT_QPA_PLATFORMTHEME PATH"
set --
for v in $vars; do
    eval "[ -n \"\${$v+set}\" ]" && set -- "$@" "$v"
done
have dbus-update-activation-environment && dbus-update-activation-environment --systemd "$@" 2>/dev/null

# Documents, Downloads, Pictures and the rest.
have xdg-user-dirs-update && xdg-user-dirs-update

# The theme, for apps that ask the desktop rather than read a file.
have manifest-theme && manifest-theme
have manifest-wallpaper && manifest-wallpaper

# Password prompts for administrator actions.
wants passwords && for agent in /usr/lib/hyprpolkitagent/hyprpolkitagent /usr/lib/hyprpolkitagent \
    /usr/lib/polkit-gnome/polkit-gnome-authentication-agent-1; do
    if [ -f "$agent" ] && [ -x "$agent" ]; then
        start "$agent"
        break
    fi
done

if wants clipboard && [ -n "$WAYLAND_DISPLAY" ]; then
    # Keep what was copied after its window closes, and a history of it.
    start wl-clip-persist --clipboard regular
    if wants history && have cliphist && have wl-paste && ! running "wl-paste --watch"; then
        wl-paste --watch cliphist store >/dev/null 2>&1 &
    fi
fi

# USB sticks and other disks mount themselves.
wants usb && start udiskie --no-tray
# Bluetooth pairing, where there is an adapter.
wants bluetooth && [ -d /sys/class/bluetooth ] && [ -n "$(ls /sys/class/bluetooth 2>/dev/null)" ] && start blueman-applet
exit 0
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_wayland_needs_clipboard_helpers() {
        assert!(packages(Session::Wayland).contains(&"wl-clip-persist"));
        assert!(!packages(Session::X11).contains(&"wl-clip-persist"));
        assert!(packages(Session::X11).contains(&"udiskie"));
    }

    #[test]
    fn a_shell_can_keep_parts_for_itself() {
        for part in ["passwords", "clipboard", "history", "usb", "bluetooth"] {
            assert!(SCRIPT.contains(&format!("#   --no-{part} ")), "{part} isn't documented");
            assert!(SCRIPT.contains(&format!("wants {part} ")), "{part} is never asked about");
        }
    }

    #[test]
    fn electron_is_led_to_the_keyring_unless_there_is_a_proxy() {
        let login = |env: &[(&str, &str)]| {
            let script = keyring_env("i3") + "echo \"$XDG_CURRENT_DESKTOP ${GNOME_DESKTOP_SESSION_ID-unset}\"";
            let out = std::process::Command::new("sh").args(["-euc", &script]).env_clear().envs(env.iter().copied()).output().unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        assert_eq!(login(&[]), "i3 this-is-deprecated");
        assert_eq!(login(&[("XDG_CURRENT_DESKTOP", "niri")]), "niri this-is-deprecated");
        for proxy in ["http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "auto_proxy"] {
            assert_eq!(login(&[(proxy, "http://127.0.0.1:3128")]), "i3 unset", "{proxy}");
        }
        // Apps that systemd or D-Bus start get it too.
        assert!(SCRIPT.contains(" GNOME_DESKTOP_SESSION_ID\n"));
    }

    #[test]
    fn the_script_is_valid_shell() {
        let ok = std::process::Command::new("sh").args(["-n", "-c", SCRIPT]).status().unwrap().success();
        assert!(ok);
    }
}
