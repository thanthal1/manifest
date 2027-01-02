//! Desktop environment / window manager recipes.
//!
//! Setting up a desktop on Arch is far more than installing one package. Each
//! environment needs, in some combination:
//!
//!   * the core DE/WM packages
//!   * a **display manager** (login screen) — and they are not interchangeable
//!     without consequences; some want a specific one and several need a config
//!     file written before they work
//!   * **XDG desktop portals** (file pickers, screen sharing) with the right
//!     backend for the toolkit
//!   * a **polkit agent** so GUI apps can ask for privileges
//!   * for bare window managers: a **notification daemon**, **launcher**,
//!     **bar**, **wallpaper tool**, **terminal**, **lock/idle** and Xwayland
//!   * **session environment variables** (Wayland/Qt/Firefox hints)
//!   * **services** (NetworkManager, the DM itself)
//!
//! This module encodes that knowledge as data. The manifest only names the
//! environment; [`resolve`] expands it and [`apply`] performs the parts that
//! are not package installs (enabling the DM, writing greeter/session config).
//!
//! Package names are real Arch package names. AUR-only packages are flagged in
//! `aur` so the user (and a future auditor) knows what crosses into the AUR.

use crate::base::Base;
use crate::exec::Ctx;
use crate::manifest::Manifest;
use anyhow::{bail, Result};

/// Which display server a session targets.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Session {
    Wayland,
    #[default]
    X11,
    /// Ships both a Wayland and an Xorg session (GNOME, Plasma).
    Both,
}

/// A static description of how to stand up one environment.
#[derive(Default)]
pub struct Recipe {
    pub key: &'static str,
    pub display_name: &'static str,
    pub session: Session,
    /// The DE/WM itself plus anything mandatory for it to start at all.
    pub core: &'static [&'static str],
    /// Display manager key the recipe defaults to. Overridable per manifest.
    pub default_dm: Option<&'static str>,
    /// XDG portal backends to install alongside the base portal.
    pub portals: &'static [&'static str],
    /// Polkit agent package, if the environment doesn't bundle one.
    pub polkit: Option<&'static str>,
    /// Strongly-recommended companions (terminal, notifications, launcher,
    /// bar, wallpaper, applets). What turns a WM from "boots" into "usable".
    pub extras: &'static [&'static str],
    /// Extra system services beyond NetworkManager + the display manager.
    pub services: &'static [&'static str],
    /// Session environment variables written to a login env drop-in.
    pub env: &'static [(&'static str, &'static str)],
    /// The session command a greeter (greetd/tuigreet) should launch. Empty if
    /// the environment is normally started from a `.desktop` session file.
    pub session_exec: &'static str,
    /// Of all packages above, which live only in the AUR (informational).
    pub aur: &'static [&'static str],
    pub notes: &'static str,
}

/// Packages every graphical system needs regardless of environment: the portal
/// base, audio stack, networking, fonts and Xwayland-agnostic utilities.
const DESKTOP_BASE: &[&str] = &[
    "xdg-desktop-portal",
    "xdg-user-dirs",
    "xdg-utils",
    "pipewire",
    "pipewire-pulse",
    "pipewire-alsa",
    "wireplumber",
    "networkmanager",
    "bluez",
    "bluez-utils",
    "noto-fonts",
    "noto-fonts-emoji",
    "ttf-dejavu",
    // Graphics with a software-rendering safety net, so a machine with a weak,
    // missing, or half-broken GPU (a VM's virtual GPU, a headless server, a
    // laptop before its driver loads) still runs apps instead of crashing them.
    // `mesa` provides hardware GL *and* the llvmpipe software GL fallback;
    // `vulkan-swrast` (lavapipe) is a software Vulkan device, which is what lets
    // Vulkan-first toolkits like GTK4/libadwaita fall back to the CPU when no
    // usable GPU Vulkan exists. On real hardware the hardware driver is
    // preferred, but only if it is installed: Mesa's Vulkan drivers are
    // separate packages, added per GPU by `vulkan_drivers_for` in `resolve`.
    "mesa",
    "vulkan-icd-loader",
    "vulkan-swrast",
];

/// The hardware Vulkan driver for each GPU vendor present. DESKTOP_BASE ships
/// lavapipe as the safety net; without the real driver beside it, lavapipe is
/// the *only* Vulkan device, and GTK 4 (Vulkan by default since 4.16) draws
/// every window on the CPU: apps take seconds to open, worst on a laptop in
/// power-saver. NVIDIA's comes with the driver `system.nvidia` chooses (see
/// [`crate::graphics`]).
pub fn vulkan_drivers_for(vendors: &[&str]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for v in vendors {
        let pkg = match *v {
            "intel" => "vulkan-intel",
            "amd" => "vulkan-radeon",
            _ => continue,
        };
        if !out.contains(&pkg) {
            out.push(pkg);
        }
    }
    out
}

/// System services every graphical system wants enabled.
/// `bluetooth` starts nothing on a machine without an adapter.
const DESKTOP_BASE_SERVICES: &[&str] = &["NetworkManager", "bluetooth"];

/// The catalog keys that are **bare window managers** — a compositor/WM with
/// no panel, launcher, notification daemon or keybindings of its own, so it
/// needs a user-provided config (a Segment, or Designer/`files` edits) to be
/// usable. Everything else in the catalog is a **complete desktop
/// environment**. This is the single source of truth for the DE↔WM split
/// (the wallpaper daemon logic and the Snapshots app both consult it).
pub const WINDOW_MANAGERS: &[&str] = &[
    // Wayland
    "hyprland", "sway", "niri", "river", "labwc", "wayfire",
    // X11
    "i3", "bspwm", "awesome", "qtile", "openbox", "xmonad",
    "herbstluftwm", "fluxbox", "icewm",
];

/// Whether a desktop key names a bare window manager (vs. a complete DE).
/// Case-insensitive. Unknown keys are treated as not-a-WM.
pub fn is_window_manager(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    WINDOW_MANAGERS.contains(&k.as_str())
}

impl Recipe {
    /// Whether this recipe is a bare window manager (see [`is_window_manager`]).
    pub fn is_wm(&self) -> bool {
        is_window_manager(self.key)
    }
}

/// Look up a recipe by key (case-insensitive).
pub fn recipe(key: &str) -> Option<&'static Recipe> {
    let k = key.to_ascii_lowercase();
    CATALOG.iter().find(|r| r.key == k)
}

/// Every supported environment, for `manifest desktops`.
pub fn catalog() -> &'static [Recipe] {
    CATALOG
}

/// The package that gives each desktop away.
pub fn signatures() -> impl Iterator<Item = &'static str> {
    CATALOG.iter().filter_map(|r| r.core.first().copied())
}

/// Detect which catalog desktop is installed, given a predicate that answers
/// "is this package installed?". Matches on each recipe's signature package
/// (the first entry of its `core`, the defining one — `gnome-shell`,
/// `plasma-meta`, `hyprland`, `niri`, …). Returns the first catalog match, or
/// `None` if no known environment is present. Used by `manifest export`.
pub fn detect_installed(is_installed: impl Fn(&str) -> bool) -> Option<&'static str> {
    CATALOG
        .iter()
        .find(|r| r.core.first().is_some_and(|sig| is_installed(sig)))
        .map(|r| r.key)
}

/// The full package set a `desktop` recipe pulls in (base + core + portals +
/// polkit + extras + its display manager) — everything `resolve` would install.
/// Used by export to subtract desktop-implied packages from the user's list.
pub fn implied_packages(key: &str) -> Vec<String> {
    let base = Base::here();
    let json = format!(
        r#"{{"schema_version":"1.0.0","base":"{}","desktop":"{key}","repos":{{"multilib":{}}}}}"#,
        base.key(),
        base == Base::Arch
    );
    Manifest::from_str(&json)
        .ok()
        .and_then(|m| resolve(&m).ok().flatten())
        .map(|r| r.packages)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Display managers
// ---------------------------------------------------------------------------

/// A login manager: its package, its systemd unit, and (for some) the config
/// that must be written before it will launch the chosen session.
pub struct DisplayManager {
    pub key: &'static str,
    pub package: &'static str,
    pub service: &'static str,
}

pub fn display_manager(key: &str) -> Option<DisplayManager> {
    let dm = match key.to_ascii_lowercase().as_str() {
        "gdm" => ("gdm", "gdm", "gdm.service"),
        "sddm" => ("sddm", "sddm", "sddm.service"),
        "lightdm" => ("lightdm", "lightdm", "lightdm.service"),
        "greetd" => ("greetd", "greetd", "greetd.service"),
        // ly ships a per-tty template unit (`ly@.service`), enabled on tty2 by
        // Arch convention — there is no plain `ly.service`, and it does NOT
        // provide the `display-manager.service` alias the graphical DMs do
        // (it's a TUI greeter bound to a VT). So `switch_default` can't detect
        // a running ly by the alias symlink: switching *to* ly works (the old
        // alias DM is disabled, ly@tty2 enabled), but switching *away from* ly
        // to a graphical DM won't auto-disable ly — a documented edge case.
        "ly" => ("ly", "ly", "ly@tty2.service"),
        "cosmic-greeter" => ("cosmic-greeter", "cosmic-greeter", "cosmic-greeter.service"),
        _ => return None,
    };
    Some(DisplayManager { key: dm.0, package: dm.1, service: dm.2 })
}

// ---------------------------------------------------------------------------
// Resolution + application
// ---------------------------------------------------------------------------

/// A fully-expanded desktop setup ready to install and configure.
pub struct Resolved {
    pub key: &'static str,
    pub display_name: &'static str,
    pub packages: Vec<String>,
    pub dm: Option<DisplayManager>,
    pub session_exec: &'static str,
    pub services: Vec<String>,
    pub env: Vec<(&'static str, &'static str)>,
    pub window_manager: bool,
    pub aur: Vec<&'static str>,
    /// What it goes without: the base doesn't have these.
    pub without: Vec<&'static str>,
    /// The manifest's optional login-screen appearance settings.
    pub login: Option<crate::manifest::Login>,
}

/// Expand `manifest.desktop` (+ optional `display_manager` override) into a
/// concrete package/service/config plan. Returns `Ok(None)` when no desktop is
/// declared.
pub fn resolve(manifest: &Manifest) -> Result<Option<Resolved>> {
    let Some(key) = manifest.desktop.as_deref() else {
        return Ok(None);
    };
    let Some(r) = recipe(key) else {
        bail!(
            "unknown desktop `{key}`. Run `manifest desktops` to list supported \
             environments."
        );
    };

    // Choose the display manager: manifest override > recipe default > none.
    let dm_key = manifest.display_manager.as_deref().or(r.default_dm);
    let dm = match dm_key {
        Some(k) => Some(display_manager(k).ok_or_else(|| {
            anyhow::anyhow!("unknown display_manager `{k}` (gdm|sddm|lightdm|greetd|ly|cosmic-greeter)")
        })?),
        None => None,
    };

    // It's nothing without its own packages, or a way to log in. It can do
    // without any of the rest.
    let base = manifest.base.distro;
    let own = r.core.iter().copied().chain(dm.as_ref().map(|dm| dm.package));
    if let Some(p) = own.into_iter().find(|p| base.named(p).is_none()) {
        if let Some(why) = base.too_old(p) {
            bail!("{why}");
        }
        let why = if p == r.key { String::new() } else { format!(": `{p}` isn't there") };
        bail!("{} doesn't have {}{why}", base.name(), if why.is_empty() { r.display_name } else { "all it takes" });
    }
    // Assemble the package set, de-duplicated, order preserved.
    let mut packages: Vec<String> = Vec::new();
    let mut without: Vec<&'static str> = Vec::new();
    let mut push = |p: &'static str, packages: &mut Vec<String>| match base.named(p) {
        Some(names) => {
            for name in names {
                if !packages.iter().any(|x| x == name) {
                    packages.push(name.to_string());
                }
            }
        }
        None if without.contains(&p) => {}
        None => without.push(p),
    };
    for &p in DESKTOP_BASE {
        push(p, &mut packages);
    }
    let gpus = vulkan_drivers_for(&crate::conditions::gpu_vendors());
    for p in &gpus {
        push(p, &mut packages);
    }
    // The same for 32-bit programs. Steam needs some 32-bit Vulkan driver, and
    // pacman, left to choose, takes the first there is: an NVIDIA one, on any
    // computer.
    if manifest.repos.multilib {
        for p in ["mesa", "vulkan-swrast"].iter().chain(&gpus) {
            packages.push(format!("lib32-{p}"));
        }
    }
    // Command-line clipboard tools, matched to the session type. Without these,
    // copy/paste in GUI apps still works (the toolkit + compositor handle it),
    // but any keybind or script that pipes to/from the clipboard
    // (`wl-copy`/`xclip`) — and many WM rice configs do — would silently fail.
    // A "Both" DE ships both sessions, so give it both helpers.
    match r.session {
        Session::Wayland => push("wl-clipboard", &mut packages),
        Session::X11 => push("xclip", &mut packages),
        Session::Both => {
            push("wl-clipboard", &mut packages);
            push("xclip", &mut packages);
        }
    }
    for &p in r.core {
        push(p, &mut packages);
    }
    push("xdg-desktop-portal-gtk", &mut packages); // sensible universal fallback
    for &p in r.portals {
        push(p, &mut packages);
    }
    if let Some(p) = r.polkit {
        push(p, &mut packages);
    }
    for &p in r.extras {
        push(p, &mut packages);
    }
    if r.is_wm() {
        for p in crate::session::packages(r.session) {
            push(p, &mut packages);
        }
    }
    if let Some(dm) = &dm {
        push(dm.package, &mut packages);
        if dm.key == "lightdm" {
            push("lightdm-gtk-greeter", &mut packages);
        }
        if dm.key == "greetd" {
            push("greetd-tuigreet", &mut packages);
        }
    }

    let mut services: Vec<String> =
        DESKTOP_BASE_SERVICES.iter().map(|s| s.to_string()).collect();
    for &s in r.services {
        if !services.iter().any(|x| x == s) {
            services.push(s.to_string());
        }
    }

    Ok(Some(Resolved {
        key: r.key,
        display_name: r.display_name,
        packages,
        dm,
        session_exec: r.session_exec,
        services,
        env: r.env.to_vec(),
        window_manager: r.is_wm(),
        aur: if base == Base::Arch { r.aur.to_vec() } else { Vec::new() },
        without,
        login: manifest.login.clone(),
    }))
}

/// Perform the non-package setup: enable services, enable + configure the
/// display manager, and write session environment variables.
pub fn apply(d: &Resolved, ctx: &Ctx) -> Result<()> {
    if !d.without.is_empty() {
        println!("  · {} doesn't have {}, so it goes without", ctx.base.name(), d.without.join(", "));
    }
    // Extra system services (NetworkManager, etc.). The DM is handled below.
    let services = d.services.iter().map(String::as_str);
    ctx.sudo("systemctl", &std::iter::once("enable").chain(services).collect::<Vec<_>>())?;

    if let Some(dm) = &d.dm {
        println!("  · display manager: {}", dm.key);
        configure_display_manager(dm, d.session_exec, d.login.as_ref(), ctx)?;
        // `--force` so re-applying (or switching from another DE) overwrites
        // the existing `display-manager.service` alias instead of erroring on
        // the conflicting symlink. `switch_default` disables the old DM first
        // on sync, but --force also covers the case where that DM's package is
        // already gone.
        if ctx.base.apt() {
            chosen_in_debian(dm, ctx)?;
        }
        ctx.sudo("systemctl", &["enable", "--force", dm.service])?;
    }

    // Even when empty: another desktop's may be there, and say it's that one.
    ctx.write_root("/etc/profile.d/manifest-desktop.sh", &env_dropin(&d.env))?;
    if d.window_manager {
        crate::session::apply(d.key, &d.display_name.to_lowercase(), ctx)?;
    }
    match wallet(std::fs::read_to_string(WALLET_PATH).ok().as_deref(), &d.packages) {
        Some(true) => ctx.write_root(WALLET_PATH, WALLET)?,
        Some(false) => ctx.sudo("rm", &["-f", WALLET_PATH])?,
        None => {}
    }

    // Software-rendering fallback for virtual / 3D-less GPUs. DESKTOP_BASE
    // makes llvmpipe/lavapipe *available*, but availability isn't selection: a
    // VM's virtual GPU still advertises a real-looking GL driver that tops out
    // at GL 2.1 (VirtualBox VMSVGA) or has no 3D at all (QXL/bochs), so
    // GL-3.3+ clients — GTK4/libadwaita apps like System Snapshots, kitty —
    // try the hardware path and fail to start instead of falling back, while
    // CPU-rendered apps (foot, Firefox's own fallback) run fine. The drop-in
    // detects those GPUs at login and forces the software path; real GPUs are
    // untouched.
    ctx.write_root(GPU_FALLBACK_PATH, GPU_FALLBACK)?;

    // Let wheel members actually use a power/logout button. logind gates
    // poweroff/reboot/suspend behind polkit, and — this is the part that bites
    // ricers — only the *-multiple-sessions actions require authentication when
    // more than one session is registered (a second TTY, a lingering greeter
    // session, some resume states). With a single session it's silent and
    // works; with two it silently needs a prompt that may never appear (no
    // agent, or the agent doesn't grab focus) — so the exact same power button
    // "randomly" does nothing depending on session count. This is the standard
    // Arch Wiki fix (Polkit § Allow users in wheel group to run power actions).
    ctx.write_root(POLKIT_POWER_PATH, &power_rule(ctx.base))?;
    Ok(())
}

/// Debian's login managers start only if this file names them.
fn chosen_in_debian(dm: &DisplayManager, ctx: &Ctx) -> Result<()> {
    let program = match dm.key {
        "gdm" => "/usr/sbin/gdm3",
        "lightdm" => "/usr/sbin/lightdm",
        "sddm" => "/usr/bin/sddm",
        _ => return Ok(()),
    };
    ctx.write_root("/etc/X11/default-display-manager", &format!("{program}\n"))
}

const WALLET_PATH: &str = "/etc/xdg/kwalletrc";

/// KDE apps, such as Dolphin, save passwords in KDE's wallet, which comes with
/// them. Beside gnome-keyring it can't be opened: saving a password fails, and
/// nothing says so. Without its own store it uses the one that's running.
const WALLET: &str = "# Managed by Manifest OS: KDE apps save passwords in gnome-keyring, which logging\n\
                      # in unlocks.\n[KSecretD]\nEnabled=false\n";

/// Whether to write [`WALLET`] (`Some(true)`) or take it away, given what's there
/// now. Plasma keeps its own wallet, and someone's own file stays.
fn wallet(there: Option<&str>, packages: &[String]) -> Option<bool> {
    let ours = |text: &str| text.starts_with("# Managed by Manifest OS");
    match packages.iter().any(|p| p == "gnome-keyring") {
        true => there.is_none_or(ours).then_some(true),
        false => there.is_some_and(ours).then_some(false),
    }
}

const GPU_FALLBACK_PATH: &str = "/etc/profile.d/manifest-gpu-fallback.sh";

const POLKIT_POWER_PATH: &str = "/etc/polkit-1/rules.d/46-manifest-power.rules";

const POLKIT_POWER_RULE: &str = r#"// Managed by Manifest OS — let wheel members power off/reboot/suspend without
// a polkit prompt, even when more than one session is registered (the case
// that otherwise makes a desktop's power/logout button silently do nothing).
polkit.addRule(function(action, subject) {
    var powerActions = [
        "org.freedesktop.login1.power-off",
        "org.freedesktop.login1.power-off-multiple-sessions",
        "org.freedesktop.login1.reboot",
        "org.freedesktop.login1.reboot-multiple-sessions",
        "org.freedesktop.login1.suspend",
        "org.freedesktop.login1.suspend-multiple-sessions",
        "org.freedesktop.login1.hibernate",
        "org.freedesktop.login1.hibernate-multiple-sessions"
    ];
    if (powerActions.indexOf(action.id) !== -1 && subject.isInGroup("wheel")) {
        return polkit.Result.YES;
    }
});
"#;

fn power_rule(base: Base) -> String {
    POLKIT_POWER_RULE.replace("wheel", base.administrators())
}

const GPU_FALLBACK: &str = r#"# Managed by Manifest OS — software rendering on virtual / 3D-less GPUs.
# VirtualBox (vboxvideo/vmwgfx), VMware (vmwgfx) and QEMU (qxl/bochs/cirrus)
# expose GL drivers too old (or absent) for GTK4 apps and GL-3.3 terminals,
# which then fail to start instead of falling back. Force Mesa's llvmpipe
# (full OpenGL in software) there. Real GPUs — and virtio-gpu with virgl —
# are left alone.
manifest_gpu_needs_software() {
    # Every login waits for this, so it starts no other programs.
    for _drv in /sys/bus/*/drivers/vmwgfx /sys/bus/*/drivers/vboxvideo /sys/bus/*/drivers/qxl \
        /sys/bus/*/drivers/bochs /sys/bus/*/drivers/bochs-drm /sys/bus/*/drivers/cirrus; do
        [ -e "$_drv" ] || continue
        for _card in /sys/class/drm/card*/device/driver; do
            [ "$_card" -ef "$_drv" ] && return 0
        done
    done
    # A DRM card but no render node can't do hardware 3D either.
    for _card in /sys/class/drm/card*/device/driver; do
        [ -e "$_card" ] || continue
        for _node in /dev/dri/renderD*; do
            [ -e "$_node" ] && return 1
        done
    done
    return 0
}
if manifest_gpu_needs_software; then
    export LIBGL_ALWAYS_SOFTWARE=1   # Mesa llvmpipe: full GL, on the CPU
    export GSK_RENDERER=cairo        # GTK4: skip the GL/Vulkan probe entirely
    export WLR_NO_HARDWARE_CURSORS=1 # visible cursor on wlroots compositors
    export AQ_NO_HARDWARE_CURSORS=1  # ... and on Hyprland's aquamarine backend
fi
unset -f manifest_gpu_needs_software
unset _drv _card _node
"#;

/// The display-manager unit currently set to start at boot — the target of the
/// `/etc/systemd/system/display-manager.service` alias symlink, e.g.
/// `"gdm.service"`. `None` if no DM is configured (fresh WM-less system) or the
/// link is missing. Read-only (`read_link`), so it also works under `--dry-run`.
pub fn active_dm_unit() -> Option<String> {
    let target = std::fs::read_link("/etc/systemd/system/display-manager.service").ok()?;
    let unit = target.file_name()?.to_string_lossy().to_string();
    (!unit.is_empty()).then_some(unit)
}

/// On a sync, if the manifest's desktop uses a different login manager than the
/// one currently active, disable the old one so the subsequent [`apply`] (which
/// force-enables the target) makes the new desktop the boot default. Returns
/// `true` when it switched. Best-effort: a failed disable never aborts the sync
/// (`apply`'s `enable --force` still repoints the alias).
pub fn switch_default(d: &Resolved, ctx: &Ctx) -> bool {
    let Some(target) = &d.dm else { return false };
    let Some(current) = active_dm_unit() else { return false };
    if !needs_dm_switch(Some(&current), target.service) {
        return false;
    }
    println!("  · switching login manager: {current} → {}", target.service);
    let _ = ctx.sudo("systemctl", &["disable", &current]);
    true
}

/// Whether the currently-active login manager has to be disabled to make
/// `target` the boot default. Split out from [`switch_default`] so the decision
/// is testable: the rest of that function reads
/// `/etc/systemd/system/display-manager.service` off the live host, so a test
/// calling it directly asserts a fact about whatever machine happens to be
/// running it.
fn needs_dm_switch(current: Option<&str>, target: &str) -> bool {
    matches!(current, Some(c) if c != target)
}

/// tuigreet's `--theme` spec (component=named-ANSI-color pairs, semicolon
/// separated — see the tuigreet README; hex colors aren't supported, only
/// ratatui's named ANSI set). Plain black-and-white is the default with no
/// `--theme` at all, which is what made the greetd login screen look bare.
pub const TUIGREET_THEME: &str =
    "border=magenta;text=white;prompt=green;time=cyan;action=magenta;button=white;container=black;input=white";

/// greetd's `default_session` command: the manifest's own greeter when it
/// names one, otherwise tuigreet (themed, and pre-selecting the session when
/// it's known). Returned ready to sit inside a TOML basic string.
pub fn greetd_command(greeter_command: Option<&str>, tuigreet_theme: Option<&str>, session_exec: &str) -> String {
    let command = match greeter_command.map(str::trim).filter(|c| !c.is_empty()) {
        Some(custom) => custom.to_string(),
        None => {
            let theme = tuigreet_theme.unwrap_or(TUIGREET_THEME);
            let base = format!("tuigreet --time --remember --theme '{theme}'");
            if session_exec.is_empty() {
                base
            } else {
                format!("{base} --cmd {session_exec}")
            }
        }
    };
    command.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The program a greeter command runs.
fn greeter_program(command: &str) -> Option<&str> {
    command.split_whitespace().next()
}

/// Once every step that could install it has run: is the manifest's own greeter
/// there? greetd with nothing to run leaves a blank console and no way to log
/// in, so tuigreet, which is always installed with greetd, takes its place.
pub fn check_greeter(d: &Resolved, ctx: &Ctx) -> Result<()> {
    let login = d.login.as_ref();
    let Some(program) = login.and_then(|l| l.greeter_command.as_deref()).and_then(greeter_program) else {
        return Ok(());
    };
    if ctx.dry_run || d.dm.as_ref().is_none_or(|dm| dm.key != "greetd") {
        return Ok(());
    }
    if ctx.check("sh", &["-c", "command -v \"$1\"", "sh", program]) {
        return Ok(());
    }
    println!("  · warning: the login screen `{program}` isn't installed; using tuigreet instead");
    let theme = login.and_then(|l| l.tuigreet_theme.as_deref());
    ctx.write_root(GREETD_CONFIG, &greetd_config(&greetd_command(None, theme, d.session_exec), ctx.base))
}

/// `-` skips a line whose module isn't installed.
const GREETD_KEYRING: &str = "[ -e /etc/pam.d/greetd ] || cp /usr/lib/pam.d/greetd /etc/pam.d/greetd || exit 1; grep -q pam_gnome_keyring /etc/pam.d/greetd || printf '%s\\n' \
    '-auth      optional     pam_gnome_keyring.so' \
    '-session   optional     pam_gnome_keyring.so auto_start' >> /etc/pam.d/greetd";

const GREETD_CONFIG: &str = "/etc/greetd/config.toml";

fn greetd_config(command: &str, base: Base) -> String {
    // The account its package makes for the login screen.
    let user = match base {
        Base::Arch => "greeter",
        Base::Debian | Base::Ubuntu => "_greetd",
        Base::Fedora => "greetd",
        Base::OpenSuse => "greeter",
    };
    // The console its unit keeps the text login off. On another, both would read
    // what's typed.
    let vt = if base.apt() { 7 } else { 1 };
    format!("[terminal]\nvt = {vt}\n\n[default_session]\ncommand = \"{command}\"\nuser = \"{user}\"\n")
}

const SDDM_THEME_QML: &str = include_str!("../assets/sddm-theme/Main.qml");
const SDDM_THEME_METADATA: &str = include_str!("../assets/sddm-theme/metadata.desktop");

/// Write whatever config a display manager needs to actually launch the chosen
/// session, and apply the manifest's [`Login`](crate::manifest::Login) theming.
/// SDDM and GDM auto-detect sessions; SDDM additionally gets a theme.
fn configure_display_manager(
    dm: &DisplayManager,
    session_exec: &str,
    login: Option<&crate::manifest::Login>,
    ctx: &Ctx,
) -> Result<()> {
    match dm.key {
        // LightDM needs to be told which greeter to use.
        "lightdm" => ctx.write_root(
            "/etc/lightdm/lightdm.conf.d/50-manifest.conf",
            "[Seat:*]\ngreeter-session=lightdm-gtk-greeter\n",
        ),
        // SDDM's own default theme is plain black-and-white. Pick a theme by the
        // manifest's `login.theme`: unset / "manifest" ships the bundled theme
        // (styled from `login.accent`/`panel`/`background`/`font`); any other
        // name just *selects* that already-installed theme and skips ours
        // entirely — so it's a default, never a lock-in.
        "sddm" => configure_sddm(login, ctx),
        // greetd has no session picker of its own; tuigreet provides one, and
        // we can pre-select the environment via --cmd when we know it.
        "greetd" => {
            let command = greetd_command(
                login.and_then(|l| l.greeter_command.as_deref()),
                login.and_then(|l| l.tuigreet_theme.as_deref()),
                session_exec,
            );
            ctx.write_root(GREETD_CONFIG, &greetd_config(&command, ctx.base))?;
            // Unlock saved passwords with the login password. Arch's gdm, sddm
            // and lightdm do; its greetd doesn't, so every browser would ask
            // for the password again.
            ctx.shell(GREETD_KEYRING, true)
        }
        // gdm, sddm, ly: nothing to write.
        _ => Ok(()),
    }
}

/// Apply the SDDM login theme per the manifest's [`Login`](crate::manifest::Login).
/// A `login.theme` other than `"manifest"` just selects that installed theme and
/// leaves ours off the disk; otherwise ship the bundled theme and build its
/// `theme.conf` from the `login` colour fields (with sensible defaults).
fn configure_sddm(login: Option<&crate::manifest::Login>, ctx: &Ctx) -> Result<()> {
    let chosen = login.and_then(|l| l.theme.as_deref()).unwrap_or("manifest");
    if chosen != "manifest" {
        // Use a theme the manifest installed itself — don't ship or clobber it.
        ctx.sudo("rm", &["-f", "/etc/sddm.conf.d/99-manifest-keyboard.conf"])?;
        return sddm_theme(chosen, ctx);
    }
    let get = |f: fn(&crate::manifest::Login) -> Option<&str>, default: &'static str| {
        login.and_then(f).unwrap_or(default).to_string()
    };
    let theme_conf = format!(
        "[General]\nAccentColor={}\nPanelColor={}\nFontFamily={}\nBackground={}\n",
        get(|l| l.accent.as_deref(), "#7aa2f7"),
        get(|l| l.panel.as_deref(), "#141414"),
        get(|l| l.font.as_deref(), "Noto Sans"),
        get(|l| l.background.as_deref(), ""),
    );
    ctx.write_root("/usr/share/sddm/themes/manifest/Main.qml", SDDM_THEME_QML)?;
    ctx.write_root("/usr/share/sddm/themes/manifest/theme.conf", &theme_conf)?;
    ctx.write_root("/usr/share/sddm/themes/manifest/metadata.desktop", SDDM_THEME_METADATA)?;
    // SDDM shows an on-screen keyboard wherever Qt's is installed, and this theme
    // has no room for one: it would cover the password.
    ctx.write_root("/etc/sddm.conf.d/99-manifest-keyboard.conf", "[General]\nInputMethod=\n")?;
    sddm_theme("manifest", ctx)
}

/// Say which theme SDDM uses. The last file counts, and packages bring theirs.
fn sddm_theme(name: &str, ctx: &Ctx) -> Result<()> {
    ctx.write_root("/etc/sddm.conf.d/99-manifest-theme.conf", &format!("[Theme]\nCurrent={name}\n"))?;
    // Where it was until 2026-12-26.
    ctx.sudo("rm", &["-f", "/etc/sddm.conf.d/10-manifest-theme.conf"])
}

/// The drop-in with the desktop's environment variables, read at login.
fn env_dropin(env: &[(&str, &str)]) -> String {
    let mut body = String::from("# Managed by Manifest OS — desktop session environment\n");
    for (k, v) in env {
        body.push_str(&format!("export {k}={}\n", crate::exec::quote(v)));
    }
    body
}

// ---------------------------------------------------------------------------
// The catalog
// ---------------------------------------------------------------------------

const CATALOG: &[Recipe] = &[
    // ===================== Full desktop environments =====================
    Recipe {
        key: "gnome",
        display_name: "GNOME",
        session: Session::Both,
        core: &["gnome-shell", "gnome-control-center", "nautilus", "gnome-terminal", "gnome-tweaks"],
        default_dm: Some("gdm"),
        portals: &["xdg-desktop-portal-gnome"],
        polkit: None, // bundled with gnome-shell
        extras: &["gnome-keyring", "xdg-user-dirs-gtk", "gnome-screenshot"],
        services: &[],
        env: &[],
        session_exec: "gnome-session",
        aur: &[],
        notes: "GDM is tightly integrated; Wayland session is the default, Xorg also available.",
    },
    Recipe {
        key: "plasma",
        display_name: "KDE Plasma",
        session: Session::Both,
        core: &["plasma-meta", "konsole", "dolphin", "kate"],
        default_dm: Some("sddm"),
        portals: &["xdg-desktop-portal-kde"],
        polkit: None, // polkit-kde-agent is part of plasma-meta
        extras: &["ark", "spectacle", "plasma-systemmonitor"],
        services: &[],
        env: &[("QT_QPA_PLATFORMTHEME", "kde")],
        session_exec: "startplasma-wayland",
        aur: &[],
        notes: "Plasma 6 defaults to Wayland; SDDM is KDE's display manager and auto-detects sessions.",
    },
    Recipe {
        key: "xfce",
        display_name: "Xfce",
        session: Session::X11,
        core: &["xfce4", "xfce4-goodies"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["network-manager-applet", "xfce4-terminal"],
        services: &[],
        env: &[],
        session_exec: "startxfce4",
        aur: &[],
        notes: "X11 only. LightDM + GTK greeter is the conventional pairing.",
    },
    Recipe {
        key: "cinnamon",
        display_name: "Cinnamon",
        session: Session::X11,
        core: &["cinnamon", "cinnamon-translations", "gnome-terminal", "nemo"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["network-manager-applet", "gnome-keyring", "gnome-screenshot"],
        services: &[],
        env: &[],
        session_exec: "cinnamon-session",
        aur: &[],
        notes: "X11. Wayland session is experimental and not enabled by default.",
    },
    Recipe {
        key: "mate",
        display_name: "MATE",
        session: Session::X11,
        core: &["mate", "mate-extra"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("mate-polkit"),
        extras: &["network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "mate-session",
        aur: &[],
        notes: "Classic GTK desktop, X11 only.",
    },
    Recipe {
        key: "lxqt",
        display_name: "LXQt",
        session: Session::X11,
        core: &["lxqt", "openbox"],
        default_dm: Some("sddm"),
        portals: &["xdg-desktop-portal-lxqt"],
        polkit: Some("lxqt-policykit"),
        extras: &["breeze-icons", "network-manager-applet", "qterminal"],
        services: &[],
        env: &[],
        session_exec: "startlxqt",
        aur: &[],
        notes: "LXQt needs a window manager; Openbox is the recommended pairing.",
    },
    Recipe {
        key: "lxde",
        display_name: "LXDE",
        session: Session::X11,
        core: &["lxde"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "startlxde",
        aur: &[],
        notes: "Lightweight legacy GTK2 desktop.",
    },
    Recipe {
        key: "budgie",
        display_name: "Budgie",
        session: Session::X11,
        core: &["budgie-desktop", "budgie-desktop-view", "gnome-control-center"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["gnome-terminal", "network-manager-applet", "gnome-keyring"],
        services: &[],
        env: &[],
        session_exec: "budgie-desktop",
        aur: &[],
        notes: "Solus's desktop on Arch; X11 session.",
    },
    Recipe {
        key: "deepin",
        display_name: "Deepin",
        session: Session::X11,
        core: &["deepin", "deepin-extra"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "startdde",
        aur: &[],
        notes: "Uses LightDM with the Deepin greeter (lightdm-deepin-greeter) on a real install.",
    },
    Recipe {
        key: "cosmic",
        display_name: "COSMIC",
        session: Session::Wayland,
        core: &["cosmic-session", "cosmic-comp", "cosmic-applets", "cosmic-panel", "cosmic-settings", "cosmic-files", "cosmic-terminal", "cosmic-launcher"],
        default_dm: Some("cosmic-greeter"), // COSMIC's native greetd-based greeter
        portals: &["xdg-desktop-portal-cosmic"],
        polkit: Some("polkit-gnome"),
        extras: &[],
        services: &[],
        env: &[],
        session_exec: "cosmic-session",
        aur: &[],
        notes: "System76's Rust desktop, now in the official Arch repos. cosmic-greeter is the native login manager.",
    },
    // ===================== Wayland window managers =====================
    Recipe {
        key: "hyprland",
        display_name: "Hyprland",
        session: Session::Wayland,
        core: &["hyprland", "xorg-xwayland"],
        default_dm: Some("sddm"),
        portals: &["xdg-desktop-portal-hyprland"],
        polkit: Some("hyprpolkitagent"),
        extras: &["kitty", "waybar", "wofi", "mako", "hyprpaper", "hyprlock", "hypridle", "network-manager-applet", "qt5-wayland", "qt6-wayland", "grim", "slurp"],
        services: &[],
        env: &[("XDG_CURRENT_DESKTOP", "Hyprland"), ("QT_QPA_PLATFORM", "wayland;xcb"), ("MOZ_ENABLE_WAYLAND", "1")],
        session_exec: "start-hyprland",
        aur: &[],
        notes: "Dynamic Wayland compositor. SDDM auto-detects the hyprland session; greetd works too.",
    },
    Recipe {
        key: "sway",
        display_name: "Sway",
        session: Session::Wayland,
        core: &["sway", "xorg-xwayland"],
        default_dm: Some("greetd"),
        portals: &["xdg-desktop-portal-wlr"],
        polkit: Some("polkit-gnome"),
        extras: &["swaybg", "swaylock", "swayidle", "waybar", "foot", "wmenu", "mako", "network-manager-applet", "grim", "slurp"],
        services: &[],
        env: &[
            ("XDG_CURRENT_DESKTOP", "sway"),
            ("MOZ_ENABLE_WAYLAND", "1"),
            // Without it sway refuses to start on NVIDIA's driver.
            ("SWAY_UNSUPPORTED_GPU", "true"),
        ],
        session_exec: "sway",
        aur: &[],
        notes: "i3-compatible Wayland tiler. Commonly launched via greetd/tuigreet or from a TTY.",
    },
    Recipe {
        key: "niri",
        display_name: "Niri",
        session: Session::Wayland,
        core: &["niri", "xwayland-satellite"],
        default_dm: Some("gdm"),
        portals: &["xdg-desktop-portal-gnome", "xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["foot", "fuzzel", "waybar", "mako", "swaylock", "swayidle", "swaybg", "network-manager-applet", "nautilus"],
        services: &[],
        env: &[("XDG_CURRENT_DESKTOP", "niri")],
        session_exec: "niri-session",
        aur: &[],
        notes: "Scrollable-tiling Wayland compositor. The GNOME portal gives the best screencast support; xwayland-satellite provides X app support.",
    },
    Recipe {
        key: "river",
        display_name: "River",
        session: Session::Wayland,
        core: &["river", "xorg-xwayland"],
        default_dm: Some("greetd"),
        portals: &["xdg-desktop-portal-wlr"],
        polkit: Some("polkit-gnome"),
        extras: &["foot", "waybar", "fuzzel", "mako", "swaybg", "network-manager-applet"],
        services: &[],
        env: &[("XDG_CURRENT_DESKTOP", "river")],
        session_exec: "river",
        aur: &[],
        notes: "Dynamically-tiling Wayland compositor configured by an external script.",
    },
    Recipe {
        key: "labwc",
        display_name: "labwc",
        session: Session::Wayland,
        core: &["labwc", "xorg-xwayland"],
        default_dm: Some("greetd"),
        portals: &["xdg-desktop-portal-wlr"],
        polkit: Some("polkit-gnome"),
        extras: &["foot", "waybar", "fuzzel", "mako", "swaybg", "network-manager-applet"],
        services: &[],
        env: &[("XDG_CURRENT_DESKTOP", "labwc")],
        session_exec: "labwc",
        aur: &[],
        notes: "Openbox-like stacking Wayland compositor.",
    },
    Recipe {
        key: "wayfire",
        display_name: "Wayfire",
        session: Session::Wayland,
        core: &["wayfire", "xorg-xwayland"],
        default_dm: Some("greetd"),
        portals: &["xdg-desktop-portal-wlr"],
        polkit: Some("polkit-gnome"),
        extras: &["wf-shell", "foot", "fuzzel", "mako", "network-manager-applet"],
        services: &[],
        env: &[("XDG_CURRENT_DESKTOP", "wayfire")],
        session_exec: "wayfire",
        aur: &["wf-shell"],
        notes: "Compiz-style 3D Wayland compositor.",
    },
    // ===================== X11 window managers =====================
    Recipe {
        key: "i3",
        display_name: "i3",
        session: Session::X11,
        core: &["i3-wm", "i3status", "i3lock", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["dmenu", "rofi", "picom", "feh", "dunst", "alacritty", "network-manager-applet", "scrot", "dex"],
        services: &[],
        env: &[],
        session_exec: "i3",
        aur: &[],
        notes: "i3-gaps is merged into i3-wm. LightDM lists the i3 xsession automatically.",
    },
    Recipe {
        key: "bspwm",
        display_name: "bspwm",
        session: Session::X11,
        core: &["bspwm", "sxhkd", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["polybar", "rofi", "picom", "feh", "dunst", "alacritty", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "bspwm",
        aur: &[],
        notes: "sxhkd is mandatory — bspwm has no built-in keybindings.",
    },
    Recipe {
        key: "awesome",
        display_name: "awesome",
        session: Session::X11,
        core: &["awesome", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["rofi", "picom", "feh", "dunst", "alacritty", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "awesome",
        aur: &[],
        notes: "Lua-configured framework WM.",
    },
    Recipe {
        key: "qtile",
        display_name: "Qtile",
        session: Session::X11,
        core: &["qtile", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["rofi", "picom", "feh", "dunst", "alacritty", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "qtile start",
        aur: &[],
        notes: "Python-configured WM with an experimental Wayland backend.",
    },
    Recipe {
        key: "openbox",
        display_name: "Openbox",
        session: Session::X11,
        core: &["openbox", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["obconf-qt", "tint2", "rofi", "picom", "feh", "dunst", "lxappearance", "network-manager-applet", "python-pyxdg"],
        services: &[],
        env: &[],
        session_exec: "openbox-session",
        aur: &[],
        notes: "Minimal stacking WM, common as a base for other setups.",
    },
    Recipe {
        key: "xmonad",
        display_name: "xmonad",
        session: Session::X11,
        core: &["xmonad", "xmonad-contrib", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["xmobar", "dmenu", "picom", "feh", "dunst", "alacritty", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "xmonad",
        aur: &[],
        notes: "Haskell-configured tiler; recompiles config on the fly.",
    },
    Recipe {
        key: "herbstluftwm",
        display_name: "herbstluftwm",
        session: Session::X11,
        core: &["herbstluftwm", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["dmenu", "picom", "feh", "dunst", "alacritty", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "herbstluftwm",
        aur: &[],
        notes: "Manual tiling WM driven entirely by an IPC tool (herbstclient).",
    },
    Recipe {
        key: "fluxbox",
        display_name: "Fluxbox",
        session: Session::X11,
        core: &["fluxbox", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["feh", "picom", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "startfluxbox",
        aur: &[],
        notes: "Lightweight stacking WM with a classic taskbar.",
    },
    Recipe {
        key: "icewm",
        display_name: "IceWM",
        session: Session::X11,
        core: &["icewm", "xorg-server", "xorg-xinit"],
        default_dm: Some("lightdm"),
        portals: &["xdg-desktop-portal-gtk"],
        polkit: Some("polkit-gnome"),
        extras: &["feh", "network-manager-applet"],
        services: &[],
        env: &[],
        session_exec: "icewm-session",
        aur: &[],
        notes: "Very low-resource WM with a built-in taskbar and menu.",
    },
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::Manifest;

    fn manifest_with_desktop(desktop: &str) -> Manifest {
        let json = format!(r#"{{"schema_version":"1.0.0","desktop":"{desktop}"}}"#);
        Manifest::from_str(&json).unwrap()
    }

    #[test]
    fn a_greeter_command_is_checked_by_its_program() {
        assert_eq!(greeter_program("/usr/local/bin/aqua-greeter"), Some("/usr/local/bin/aqua-greeter"));
        assert_eq!(greeter_program(" cage -s -- regreet"), Some("cage"));
        assert_eq!(greeter_program("  "), None);
    }

    #[test]
    fn greetd_uses_tuigreet_unless_the_manifest_names_a_greeter() {
        // the default is exactly what was always written
        assert_eq!(
            greetd_command(None, None, "niri-session"),
            format!("tuigreet --time --remember --theme '{TUIGREET_THEME}' --cmd niri-session")
        );
        assert_eq!(greetd_command(None, Some("text=white"), ""), "tuigreet --time --remember --theme 'text=white'");
        // a greeter of the manifest's own replaces tuigreet entirely
        assert_eq!(greetd_command(Some("/usr/local/bin/aqua-greeter"), Some("text=white"), "niri-session"), "/usr/local/bin/aqua-greeter");
        // blank means "not set"
        assert!(greetd_command(Some("  "), None, "niri-session").starts_with("tuigreet "));
        // it sits inside a TOML basic string
        assert_eq!(greetd_command(Some(r#"sh -c "x\y""#), None, ""), r#"sh -c \"x\\y\""#);
    }

    #[test]
    fn kde_apps_use_the_keyring_that_login_unlocks() {
        for (desktop, theirs) in [("niri", true), ("sway", true), ("i3", true), ("gnome", true), ("cinnamon", true), ("plasma", false)] {
            let packages = resolve(&manifest_with_desktop(desktop)).unwrap().unwrap().packages;
            assert_eq!(wallet(None, &packages), theirs.then_some(true), "{desktop}");
            // Left by another desktop, it's renewed or taken away.
            assert_eq!(wallet(Some(WALLET), &packages), Some(theirs), "{desktop}");
            assert_eq!(wallet(Some("[Wallet]\nEnabled=false\n"), &packages), None, "{desktop}");
        }
    }

    #[test]
    fn resolve_maps_desktop_to_its_default_dm() {
        let gnome = resolve(&manifest_with_desktop("gnome")).unwrap().unwrap();
        assert_eq!(gnome.dm.as_ref().unwrap().service, "gdm.service");
        let plasma = resolve(&manifest_with_desktop("plasma")).unwrap().unwrap();
        assert_eq!(plasma.dm.as_ref().unwrap().service, "sddm.service");
        let niri = resolve(&manifest_with_desktop("niri")).unwrap().unwrap();
        assert_eq!(niri.dm.as_ref().unwrap().service, "gdm.service");
    }

    #[test]
    fn switch_default_no_ops_when_dm_matches_or_absent() {
        // The decision, not the wiring: switch_default reads the live
        // /etc/systemd/system/display-manager.service symlink, so asserting on
        // it directly asserts a fact about the dev machine. That held on the
        // old Windows + VirtualBox rig (no display manager to find) and stopped
        // holding the moment development moved onto a real Arch desktop, where
        // the symlink points at whatever greeter is actually running.
        let gnome = resolve(&manifest_with_desktop("gnome")).unwrap().unwrap();
        let target = gnome.dm.as_ref().unwrap().service;
        assert_eq!(target, "gdm.service");
        // Nothing active to disable, and already correct: both no-ops.
        assert!(!needs_dm_switch(None, target));
        assert!(!needs_dm_switch(Some("gdm.service"), target));
        // A different one is live — that is the case worth acting on.
        assert!(needs_dm_switch(Some("sddm.service"), target));
    }

    #[test]
    fn the_login_screen_has_its_console_to_itself() {
        assert!(greetd_config("x", Base::Arch).contains("vt = 1\n") && greetd_config("x", Base::Fedora).contains("vt = 1\n"));
        assert!(greetd_config("x", Base::Debian).contains("vt = 7\n") && greetd_config("x", Base::Ubuntu).contains("vt = 7\n"));
    }

    #[test]
    fn a_desktop_thats_too_old_is_refused() {
        let on = |base: &str| resolve(&Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0","desktop":"hyprland","base":"{base}"}}"#)).unwrap());
        assert!(on("ubuntu").err().unwrap().to_string().contains("too old"));
        assert!(on("opensuse").is_ok() && on("debian").err().unwrap().to_string().contains("doesn't have Hyprland"));
    }

    #[test]
    fn display_manager_override_wins_over_recipe_default() {
        let json = r#"{"schema_version":"1.0.0","desktop":"niri","display_manager":"greetd"}"#;
        let m = Manifest::from_str(json).unwrap();
        let r = resolve(&m).unwrap().unwrap();
        assert_eq!(r.dm.as_ref().unwrap().service, "greetd.service");
    }

    #[test]
    fn steam_finds_a_32_bit_vulkan_driver_there() {
        let packages = |json: &str| resolve(&Manifest::from_str(json).unwrap()).unwrap().unwrap().packages;
        let has = |list: Vec<String>, p: &str| list.iter().any(|x| x == p);
        let with = r#"{"schema_version":"1.0.0","desktop":"sway","repos":{"multilib":true}}"#;
        assert!(has(packages(with), "lib32-vulkan-swrast"));
        assert!(!has(packages(r#"{"schema_version":"1.0.0","desktop":"sway"}"#), "lib32-vulkan-swrast"));
    }

    #[test]
    fn every_desktops_environment_comes_through() {
        for r in CATALOG {
            for (k, v) in r.env {
                let script = format!("{}printf %s \"${k}\"", env_dropin(r.env));
                let out = std::process::Command::new("sh").args(["-c", &script]).output().unwrap();
                assert_eq!((String::from_utf8_lossy(&out.stdout).as_ref(), out.stderr.len()), (*v, 0), "{}: {k}", r.key);
            }
        }
    }

    #[test]
    fn gpu_fallback_dropin_covers_the_virtual_gpu_traps() {
        // The login-time fallback must handle every no-3D virtual driver and
        // force both the GL and GTK software paths (see the VM boot-test trap:
        // GTK4 apps + kitty fail on Hyprland while foot/Firefox run fine).
        for needle in [
            "vmwgfx",
            "vboxvideo",
            "qxl",
            "LIBGL_ALWAYS_SOFTWARE=1",
            "GSK_RENDERER=cairo",
            "WLR_NO_HARDWARE_CURSORS=1",
            "AQ_NO_HARDWARE_CURSORS=1",
        ] {
            assert!(GPU_FALLBACK.contains(needle), "gpu fallback missing: {needle}");
        }
        // virtio-gpu can do real 3D via virgl — it must NOT be in the driver
        // match list (the prose comment may mention it; the case arm may not).
    }

    /// The fallback in a pretend /sys and /dev: a card with this driver, and
    /// whether it can draw in 3D.
    fn software_on(driver: Option<&str>, render_node: bool) -> bool {
        use std::os::unix::fs::symlink;
        let name = format!("manifest-gpu-{}-{}-{render_node}", std::process::id(), driver.unwrap_or("none"));
        let root = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&root);
        for d in ["bus/pci/drivers/i915", "bus/pci/drivers/bochs-drm", "bus/virtio/drivers/virtio_gpu", "dri"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        if let Some(driver) = driver {
            let card = root.join("class/drm/card1/device");
            std::fs::create_dir_all(&card).unwrap();
            symlink(root.join("bus").join(driver), card.join("driver")).unwrap();
        }
        if render_node {
            std::fs::write(root.join("dri/renderD128"), "").unwrap();
        }
        let at = root.to_str().unwrap();
        let script = GPU_FALLBACK.replace("/sys/", &format!("{at}/")).replace("/dev/dri", &format!("{at}/dri"));
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("PATH=/nowhere\n{script}\necho \"${{GSK_RENDERER-}}\"")])
            .env_remove("GSK_RENDERER")
            .output()
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout == b"cairo\n"
    }

    #[test]
    fn only_gpus_without_3d_get_software_rendering() {
        assert!(!software_on(Some("pci/drivers/i915"), true));
        assert!(!software_on(Some("virtio/drivers/virtio_gpu"), true));
        assert!(software_on(Some("pci/drivers/bochs-drm"), true));
        assert!(software_on(Some("pci/drivers/i915"), false));
        assert!(software_on(None, false));
    }

    #[test]
    fn hardware_vulkan_driver_sits_beside_the_software_one() {
        // the bug this guards: lavapipe alone made GTK 4 render on the CPU
        assert_eq!(vulkan_drivers_for(&["intel"]), vec!["vulkan-intel"]);
        assert_eq!(vulkan_drivers_for(&["amd"]), vec!["vulkan-radeon"]);
        // hybrid laptops get their integrated GPU's driver; NVIDIA and virtual
        // GPUs are left alone
        assert_eq!(vulkan_drivers_for(&["intel", "nvidia"]), vec!["vulkan-intel"]);
        assert_eq!(vulkan_drivers_for(&["amd", "intel", "amd"]), vec!["vulkan-radeon", "vulkan-intel"]);
        assert!(vulkan_drivers_for(&["nvidia"]).is_empty());
        assert!(vulkan_drivers_for(&["virtio", "vbox", "vmware", "qemu"]).is_empty());
        assert!(DESKTOP_BASE.contains(&"vulkan-swrast"));
    }

    #[test]
    fn every_catalog_entry_is_classified_de_or_wm() {
        // The Snapshots app splits the picker into complete DEs vs. bare WMs;
        // a new catalog entry that no one classified would land in the wrong
        // bucket. Sanity-check the split covers the whole catalog.
        let wms = CATALOG.iter().filter(|r| r.is_wm()).count();
        let des = CATALOG.iter().filter(|r| !r.is_wm()).count();
        assert_eq!(wms, WINDOW_MANAGERS.len(), "a WINDOW_MANAGERS key isn't in the catalog (or vice-versa)");
        assert!(des >= 8, "expected the full DEs (gnome, plasma, xfce, …) to outnumber this");
        assert_eq!(wms + des, CATALOG.len());
        // Spot-check the split lands where humans expect.
        assert!(is_window_manager("hyprland") && is_window_manager("niri"));
        assert!(!is_window_manager("gnome") && !is_window_manager("plasma"));
        assert!(!is_window_manager("cosmic")); // a full DE, not a WM
        assert!(!is_window_manager("unknown-thing"));
    }

    #[test]
    fn ly_maps_to_its_per_tty_template_unit() {
        // Modern ly ships `ly@.service` (enabled on tty2), not `ly.service` —
        // the wrong name would fail at `systemctl enable`.
        let dm = display_manager("ly").unwrap();
        assert_eq!(dm.service, "ly@tty2.service");
    }
}
