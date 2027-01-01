//! The `manifest.json` schema (v1.0.0) and its deserialization.
//!
//! The manifest is the single source of truth: packages, kernel, repos,
//! services, dotfiles and pre/post hooks. Fields are deliberately permissive —
//! almost everything is optional so a minimal manifest (just a package list)
//! is valid and useful.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// A fully parsed manifest.
#[derive(Debug, Deserialize)]
pub struct Manifest {
    /// Semantic version of the schema this manifest targets, e.g. "1.0.0".
    /// The core CLI reads this to decide which parser/behavior applies.
    pub schema_version: String,

    #[serde(default)]
    pub meta: Meta,

    #[serde(default)]
    pub system: System,

    /// What kind of disk the system is on, or would like. An installer reads it;
    /// no apply changes a disk. See [`crate::disk`].
    pub disk: Option<crate::disk::Disk>,

    /// The distribution the system is built on: `"arch"`, which it is when left
    /// out, or `"debian"`. Chosen when it's installed. See [`crate::base`].
    #[serde(default)]
    pub base: crate::base::Spec,

    #[serde(default)]
    pub repos: Repos,

    /// Packages installed via paru (official repos + AUR, transparently), or
    /// from another distro with its name in front: `debian:htop`. See
    /// [`crate::placement`].
    #[serde(default)]
    pub packages: Vec<String>,

    #[serde(default)]
    pub services: Services,

    /// Dotfiles repo(s) to clone and place. Accepts a single object or a list —
    /// a list lets one manifest map several repo dirs (or several repos) to
    /// different targets (e.g. `config/`→`~/.config`, a wallpaper repo→
    /// `~/Pictures`). Each repo is cloned once even if listed twice.
    #[serde(default, deserialize_with = "de_dotfiles")]
    pub dotfiles: Vec<Dotfiles>,

    /// Optional desktop environment or window manager to set up automatically.
    /// One of the recipe keys in `desktop.rs` (e.g. "gnome", "plasma",
    /// "hyprland", "sway", "niri", "i3", "xfce"). The installer expands this
    /// into packages, a display manager, portals, a polkit agent, services and
    /// any required greeter/session config.
    pub desktop: Option<String>,

    /// Override the display manager the desktop recipe picks by default.
    /// One of: "gdm", "sddm", "lightdm", "greetd", "ly", "cosmic-greeter".
    pub display_manager: Option<String>,

    /// Bootloader installation + configuration. When present, the installer
    /// installs and configures the bootloader so a non-default kernel actually
    /// boots. Designed to run in the ISO's chroot context.
    pub boot: Option<Boot>,

    /// Author-defined constants injected wherever `{{id}}` appears — a fixed
    /// accent colour, a username, a repeated path. Unlike `survey`, they need
    /// no prompting; unlike a hardcoded literal, they're written once and reused
    /// everywhere. A survey answer with the same id overrides its variable. See
    /// [`crate::survey`].
    #[serde(default)]
    pub variables: std::collections::BTreeMap<String, serde_json::Value>,

    /// First-run questions a manifest author defines. Answers are injected
    /// wherever `{{id}}` appears and drive `conditional_packages`.
    #[serde(default)]
    pub survey: Vec<Question>,

    /// What the person answered to `survey` and `settings`, by id. An apply writes
    /// it, so it's in a system's own manifest, without the secrets. See
    /// [`crate::answers`].
    #[serde(default)]
    pub answers: serde_json::Map<String, serde_json::Value>,

    /// Files that need a secret nobody gave this time, so they stay as they are on
    /// the system. See [`crate::answers`].
    #[serde(skip)]
    pub unwritten: Vec<FileSpec>,

    /// Post-install **settings** the author exposes for later tweaking in the
    /// System Snapshots app — a curated subset of the manifest turned into a
    /// friendly control panel. Each entry's `id` is a [`variables`](Self::variables)
    /// key: the control shows that variable's current value, and an answer for it
    /// (`manifest answers`) goes before it wherever `{{id}}` is. Same typed/validated
    /// shape as `survey`. This is how a good manifest doubles as a settings app.
    #[serde(default)]
    pub settings: Vec<Question>,

    /// Package lists gated on survey answers (the original, string-condition
    /// form). Prefer `conditional` for anything beyond packages.
    #[serde(default)]
    pub conditional_packages: Vec<ConditionalPackages>,

    /// Conditional overlays — slices of manifest (packages, files, services,
    /// flatpaks, hooks, desktop, theme) each applied only when their `when`
    /// holds. This is the general `when` mechanism. See [`Conditional`] and
    /// [`crate::conditions`].
    #[serde(default)]
    pub conditional: Vec<Conditional>,

    /// Hardware-fact overrides for `when`/`{{}}`. Standard facts (`gpu`, `cpu`,
    /// `virt`, `is_vm`, `firmware`) are auto-detected with no config; an entry
    /// here pins one to a literal (anything but `"auto"`) — handy for testing a
    /// manifest as if on other hardware. `"auto"` just means "detect it".
    #[serde(default)]
    pub detect: std::collections::BTreeMap<String, String>,

    /// Users to create (declarative — no useradd/sudoers shell needed).
    #[serde(default)]
    pub users: Vec<UserSpec>,

    /// Config files to write (declarative — no mkdir/echo/cat shell needed).
    #[serde(default)]
    pub files: Vec<FileSpec>,

    /// Config *fragments* inserted into existing files without replacing them
    /// — e.g. drop a waybar launch bind into the `binds` section of someone's
    /// niri/Hyprland config. Each snippet is wrapped in comment markers so
    /// re-applying updates it in place. See [`crate::snippets`].
    #[serde(default)]
    pub snippets: Vec<Snippet>,

    /// How the computer gets online: the Wi-Fi networks it joins by itself. See
    /// [`crate::wifi`].
    #[serde(default)]
    pub network: crate::wifi::Network,

    /// Flatpak remotes and apps to install system-wide.
    pub flatpak: Option<Flatpak>,

    /// Android apps via **Waydroid** — a single Android container on the host
    /// kernel (never booted as init), its apps composited into the Wayland
    /// session and launchable from the menu (fuzzel/rofi). The "android stratum"
    /// of `docs/strata-design.md` §13: declare → install → expose. See
    /// [`crate::android`].
    pub android: Option<Android>,

    /// Windows applications (Phase 6, `docs/strata-design.md` §14). Tiered:
    /// `wine` runs an app directly with no VM (the cheap default), `proton` is for
    /// games, and `vm` for what neither can run. Each app is checked against the compatibility
    /// oracle first, so a Wine-hostile app is flagged rather than silently
    /// half-installed. See [`crate::windows`].
    pub windows: Option<Windows>,

    /// Foreign-distro **strata** — full rootfs installs of another distro under
    /// the Arch host (`/strata/<name>`), whose package managers and
    /// binaries are exposed on the host PATH via generated shims. Binary access,
    /// not a merged OS: never booted, PID 1 stays Arch's systemd. glibc distros
    /// (Debian/Ubuntu) are supported first; see `docs/strata-design.md`.
    #[serde(default)]
    pub strata: Vec<Stratum>,

    /// Default applications and MIME associations for the primary user.
    pub defaults: Option<Defaults>,

    /// Desktop wallpaper, applied across whatever environment the manifest sets
    /// up (GNOME, KDE, Xfce, a window manager, …). Either a bare string source
    /// (`"wallpaper": "https://…/bg.jpg"`) or an object with a fit mode
    /// (`{ "source": "/path/bg.png", "mode": "fill" }`).
    pub wallpaper: Option<Wallpaper>,

    /// Custom keyboard shortcuts, applied across whatever environment the
    /// manifest sets up via that environment's own first-party mechanism
    /// (niri/Hyprland/Sway/i3 config, KDE's Custom Shortcuts, LXQt's global
    /// shortcuts daemon, or GNOME/Cinnamon/MATE/Xfce's custom-keybinding
    /// settings). See [`crate::keybindings`].
    #[serde(default)]
    pub keybindings: Vec<Keybinding>,

    /// Touchpad gestures, applied the same cross-desktop way as `keybindings`:
    /// prefer the environment's native support (Hyprland `workspace_swipe`,
    /// niri's built-in swipes), and fall back to the `libinput-gestures` daemon
    /// — auto-installed and recorded into the manifest — where there's none.
    /// See [`crate::gestures`].
    #[serde(default)]
    pub gestures: Vec<Gesture>,

    /// Visual theme — GTK/widget theme, icons, cursor, fonts, dark preference —
    /// applied across whatever environment the manifest sets up. The theme
    /// packages themselves go in `packages`; this block only *selects* them.
    /// See [`crate::theming`].
    pub theme: Option<Theme>,

    /// Display settings — currently the UI `scale`. Applied across whatever
    /// environment the manifest sets up (GTK/Qt app scaling everywhere, plus
    /// each full DE's native setting). See [`crate::scaling`].
    pub display: Option<Display>,

    /// Login screen (display-manager greeter) appearance. Omit it and you get
    /// the bundled `manifest` SDDM theme / a sensible tuigreet colour scheme;
    /// tweak its colours here, or name another installed SDDM theme to skip
    /// ours entirely. See [`Login`] and [`crate::desktop`].
    pub login: Option<Login>,

    /// What the system calls itself: its name and logo. Omit it to leave the
    /// base distro's. See [`Branding`] and [`crate::branding`].
    pub branding: Option<Branding>,

    /// The repository this system's manifest comes from, and what to do when it
    /// changes there. See [`crate::follow`].
    pub follow: Option<crate::follow::Follow>,

    /// Bedrock Linux's settings: sections of keys, as in its `bedrock.conf`.
    /// Does nothing on a system that isn't Bedrock. See [`crate::bedrock`].
    #[serde(default)]
    pub bedrock: BedrockSettings,

    /// Shell commands run *before* package installation. Escape hatch only.
    #[serde(default)]
    pub pre_install: Vec<String>,

    /// Shell commands run *after* everything else. Escape hatch only.
    #[serde(default)]
    pub post_install: Vec<String>,

    /// Inline **plugin** definitions carried by the manifest itself, so a shared
    /// manifest that uses a custom block (`docker`, `tailscale`, `ollama`, …) is
    /// fully self-contained and reviewable — no out-of-band install. Each entry
    /// is a plugin descriptor (see [`crate::plugins::Plugin`]); it declares how
    /// its block expands into core primitives. Inline definitions override any
    /// same-named plugin found in a plugins directory. Applied and stripped by
    /// [`crate::plugins::expand`] before the rest of the pipeline ever runs, so
    /// the core engine never needs to know what these blocks mean.
    #[serde(default)]
    pub plugins: Vec<serde_json::Value>,

    /// Every top-level block the core schema doesn't recognize, captured here by
    /// serde rather than silently dropped. A **plugin** turns each of these into
    /// core primitives (see [`plugins`](Self::plugins)); after
    /// [`crate::plugins::expand`] runs, this is empty. Anything left with no
    /// plugin to claim it is an error (a typo or an unknown block), surfaced by
    /// `verify`/`install`.
    #[serde(flatten)]
    pub extensions: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A first-run survey question. Serializable too, so a front-end can be handed
/// the questions as JSON (`manifest describe`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Question {
    pub id: String,
    /// "text" | "secret" | "boolean" | "select" | "multiselect" | "number" |
    /// "path" | "color" | "scale"
    #[serde(rename = "type")]
    pub qtype: String,
    pub label: String,
    /// Optional one-line helper text (shown under the control in the survey /
    /// Settings UI).
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
    /// Default answer (any JSON scalar). Used when unattended.
    pub default: Option<serde_json::Value>,
    /// Choices for select / multiselect (also enforced as an enum: a select
    /// answer must be one of these).
    #[serde(default)]
    pub options: Vec<String>,

    // ---- validation (all optional) ------------------------------------
    /// A regex the answer must fully match (anchored). Applies to text/secret/
    /// path answers, e.g. `"^[a-z_][a-z0-9_-]*$"` for a username.
    pub pattern: Option<String>,
    /// Lower bound: a `number` answer's value, or a text answer's length.
    pub min: Option<f64>,
    /// Upper bound: a `number` answer's value, or a text answer's length.
    pub max: Option<f64>,

    // ---- layout (all optional) -----------------------------------------
    /// The heading the question is shown under. Consecutive questions with
    /// the same section share one heading ([`crate::survey::sections`]); a
    /// section can't be split across the survey.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Ask this question only when earlier answers match. It means what
    /// `when` means everywhere else (several keys must all match; an array
    /// value matches any of its items; a `multiselect` answer matches when
    /// the value is among those picked). It may only name
    /// earlier questions. A question that isn't asked takes its default (or
    /// nothing), isn't required, and ignores an answer given for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<Condition>,
}

/// A package list applied only when its condition holds.
#[derive(Debug, Deserialize)]
pub struct ConditionalPackages {
    /// e.g. "install_gaming == true" or "gpu == nvidia".
    #[serde(rename = "if")]
    pub condition: String,
    pub packages: Vec<String>,
}

/// A user account to create.
#[derive(Debug, Deserialize)]
pub struct UserSpec {
    pub name: String,
    /// Supplementary groups, e.g. ["wheel", "video", "input"].
    #[serde(default)]
    pub groups: Vec<String>,
    /// Login shell, e.g. "/bin/zsh". Defaults to the system default.
    pub shell: Option<String>,
    /// Grant passwordless-prompt sudo via a /etc/sudoers.d drop-in.
    #[serde(default)]
    pub sudo: bool,
    /// Initial password. Sensitive — never logged. Prefer a survey `secret`.
    pub password: Option<String>,
    /// The person's full name ("Ada Lovelace"), shown on the login screen.
    pub full_name: Option<String>,
    /// Lock the account's password so nobody logs in with one (`usermod -L`).
    /// For `root`, with a `sudo` user beside it: rescue and emergency mode
    /// then open a root shell without asking for the password, since there
    /// is none to give.
    #[serde(default)]
    pub locked: bool,
}

/// A file to write. The content is either inline (`content`) or pulled from a
/// hosted URL / local path (`source`) — the latter lets a manifest reference a
/// hosted config (e.g. a swaylock theme in a GitHub repo) instead of inlining
/// it, which pairs with a `settings` dropdown + `conditional` to offer a
/// picker of hosted styles.
#[derive(Debug, Clone, Deserialize)]
pub struct FileSpec {
    /// Destination. `~/...` is the first user's home (or, when the manifest
    /// declares no users, that of whoever runs it), and the file is theirs; an
    /// absolute path (e.g. /etc/...) is written as root.
    pub path: String,
    #[serde(default)]
    pub content: String,
    /// Fetch the content from here instead of `content`: an `http(s)://` URL
    /// (curl'd) or a local path (copied). Wins over `content` when set.
    pub source: Option<String>,
    /// Octal permission string, e.g. "644" or "0440".
    pub mode: Option<String>,
    /// chown target, e.g. "root:root" or "alice". Implies a root-owned write.
    pub owner: Option<String>,
    /// Only write this file when the condition holds — e.g. an nvidia Xorg
    /// snippet gated on `{ "gpu": "nvidia" }`. See [`Condition`].
    pub when: Option<Condition>,
}

/// A `when` condition, evaluated against the run's [facts](crate::conditions)
/// (survey answers, `variables`, and auto-detected hardware: `gpu`, `cpu`,
/// `virt`, `is_vm`, `firmware`). Two forms:
/// ```json
/// "when": { "gpu": "nvidia" }                 // object: every key must match
/// "when": { "gpu": ["nvidia", "amd"] }        // array value: match any
/// "when": "install_gaming == true"            // legacy string expression
/// ```
/// An object with several keys is an AND; an array value is an OR for that key.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub enum Condition {
    /// `{ "gpu": "nvidia", "is_vm": false }` — all keys must match.
    Match(std::collections::BTreeMap<String, serde_json::Value>),
    /// `"gpu == nvidia"` / `"gpu != nvidia"` — legacy expression form.
    Expr(String),
}

/// A conditional overlay: a slice of manifest applied only when `when` holds.
/// This is how `when` reaches list-shaped sections (packages, services,
/// flatpak apps, hooks) that can't carry a per-item condition, plus a place to
/// gate a whole bundle of related config at once.
#[derive(Debug, Deserialize)]
pub struct Conditional {
    pub when: Condition,
    #[serde(default)]
    pub packages: Vec<String>,
    #[serde(default)]
    pub files: Vec<FileSpec>,
    #[serde(default)]
    pub services: Services,
    #[serde(default)]
    pub snippets: Vec<Snippet>,
    #[serde(default)]
    pub keybindings: Vec<Keybinding>,
    #[serde(default)]
    pub pre_install: Vec<String>,
    #[serde(default)]
    pub post_install: Vec<String>,
    pub flatpak: Option<Flatpak>,
    /// Set the desktop only if the base manifest didn't already choose one.
    pub desktop: Option<String>,
    /// Set the theme only if the base manifest didn't already choose one.
    pub theme: Option<Theme>,
    /// Asks for what the base manifest doesn't say about the disk.
    pub disk: Option<crate::disk::Disk>,
}

/// A config fragment to insert into an existing file:
/// ```json
/// {
///   "id": "waybar-bind",
///   "path": "~/.config/niri/config.kdl",
///   "section": "binds",
///   "content": "Mod+W { spawn \"waybar\"; }"
/// }
/// ```
/// `id` names the managed block (re-applying replaces it in place); `section`
/// targets a brace block (`binds { … }`) or INI `[section]` — omitted, the
/// snippet is appended to the end of the file. See [`crate::snippets`].
#[derive(Debug, Deserialize)]
pub struct Snippet {
    /// Unique name for this fragment's managed block.
    pub id: String,
    /// Target file. `~/...` resolves to the primary user's home.
    pub path: String,
    /// Optional section to insert into (brace block or INI `[section]`).
    pub section: Option<String>,
    pub content: String,
}

/// Flatpak setup: add remotes, then install app ids.
#[derive(Debug, Deserialize)]
pub struct Flatpak {
    #[serde(default)]
    pub remotes: Vec<FlatpakRemote>,
    #[serde(default)]
    pub apps: Vec<String>,
}

impl Flatpak {
    pub fn is_empty(&self) -> bool {
        self.remotes.is_empty() && self.apps.is_empty()
    }
}

/// A Flatpak remote, e.g. Flathub.
#[derive(Debug, Deserialize)]
pub struct FlatpakRemote {
    pub name: String,
    pub url: String,
}

/// Android-app support via Waydroid. Architecturally the "android stratum"
/// (`docs/strata-design.md` §13): a container, not a chroot or VM. The engine is
/// a thin orchestrator of the standard `waydroid` tool — install it, init a
/// (pinned) image, start the container, install apps, and mirror each app's
/// launcher onto the host so it opens straight from fuzzel/rofi. See
/// [`crate::android`].
#[derive(Debug, Default, Deserialize)]
pub struct Android {
    /// Waydroid system image (`waydroid init -s`): `VANILLA` (default, no Google),
    /// `GAPPS` (Play services — many apps need it), or `FOSS` (microG). Omit for
    /// the Waydroid default.
    #[serde(default)]
    pub system: Option<String>,

    /// Window mode: `multi_windows` (default — each app is its own toplevel and
    /// feels native) or `fullscreen` (one Android desktop).
    #[serde(default)]
    pub mode: Option<String>,

    /// Apps to install after init: F-Droid package ids (`org.telegram.messenger`)
    /// or APK file paths (`files/foo.apk`). Installed with the `android-install`
    /// command the engine drops on the host PATH.
    #[serde(default)]
    pub apps: Vec<String>,

    /// Package ids to put on the host menu as launchers (fuzzel/rofi). Empty ⇒
    /// rely on Waydroid's own per-app launchers (it writes one per installed app
    /// into the user's applications dir, which fuzzel already reads).
    #[serde(default)]
    pub expose: Vec<String>,

    /// Lazy lifecycle: Android is **not** kept running in the background. It boots
    /// on the first app launch and auto-stops after this many minutes with no app
    /// in use. `None` ⇒ 45. `Some(0)` ⇒ never auto-stop (stay resident once up).
    #[serde(default)]
    pub idle_minutes: Option<u32>,

    /// Reproducibility pin for the Android images — the OTA channel `waydroid
    /// init` pulls the **system** image from (`-c`). Point it at a pinned/
    /// archived channel to reproduce a known image instead of "newest at install
    /// time". Omit for Waydroid's default channel.
    #[serde(default)]
    pub system_channel: Option<String>,

    /// Same, for the **vendor** image (`waydroid init -v`).
    #[serde(default)]
    pub vendor_channel: Option<String>,

    /// The image build stamps captured from a running system (`export`), so a
    /// snapshot records exactly which images were installed. Informational —
    /// Waydroid can't re-install an arbitrary stamp, so pin the channels above
    /// for true reproducibility. Written as `system`/`vendor` datetimes.
    #[serde(default)]
    pub image_stamps: Option<AndroidImageStamps>,
}

/// The Waydroid image build stamps recorded on a system (from `waydroid.cfg`).
#[derive(Debug, Default, Deserialize, Clone, PartialEq)]
pub struct AndroidImageStamps {
    #[serde(default)]
    pub system: Option<String>,
    #[serde(default)]
    pub vendor: Option<String>,
}

impl Android {
    /// Empty ⇒ nothing declared. Presence of the block at all still means "set up
    /// Waydroid" (install.rs gates on `Some`), so this only reports whether there
    /// is app/config work beyond the base container.
    pub fn is_empty(&self) -> bool {
        self.system.is_none()
            && self.mode.is_none()
            && self.apps.is_empty()
            && self.expose.is_empty()
            && self.idle_minutes.is_none()
            && self.system_channel.is_none()
            && self.vendor_channel.is_none()
    }
}

/// Windows-application support. Apps for `wine` and `proton` are installed. One for `vm`
/// is only named, since setting that up takes a whole Windows (`manifest windows-vm`).
#[derive(Debug, Default, Deserialize)]
pub struct Windows {
    /// Windows apps to install and expose.
    #[serde(default)]
    pub apps: Vec<WindowsApp>,

    /// Extra `winetricks` verbs applied to every app prefix (e.g. `corefonts`,
    /// `dotnet48`). Per-app `winetricks` are added on top.
    #[serde(default)]
    pub winetricks: Vec<String>,

    /// The **VM tier** (Phase 6b): a real Windows VM with individual apps painted
    /// onto the Linux desktop over RDP. For everything Wine can't run. Set up on
    /// demand (`manifest windows-vm`), never at install time — it's a multi-GB,
    /// multi-minute Windows installation. See [`crate::winapps`].
    pub vm: Option<WindowsVm>,
}

/// The Windows-VM tier's settings. Orchestrates **WinApps** (GPL, installed
/// separately — never vendored into this MIT tree) over a container-hosted
/// Windows, so individual apps appear as normal windows.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct WindowsVm {
    /// How the VM is hosted: `docker` (default — dockur/windows automates the
    /// Windows install), `podman`, or `libvirt` (you provide the VM).
    #[serde(default)]
    pub backend: Option<String>,

    /// Windows edition for the automated install: `11`, `10`, `11e`/`10e` (LTSC),
    /// `2022`/`2025` (Server). Defaults to `11`.
    #[serde(default)]
    pub version: Option<String>,

    /// RAM for the VM (`8G`). Defaults to `4G`.
    #[serde(default)]
    pub ram: Option<String>,

    /// vCPUs. Defaults to 4.
    #[serde(default)]
    pub cpus: Option<u32>,

    /// Virtual disk size (`64G`). Defaults to `64G`.
    #[serde(default)]
    pub disk: Option<String>,

    /// Windows account WinApps signs in with. Defaults to `manifest`.
    #[serde(default)]
    pub username: Option<String>,

    /// Its password. **Prefer leaving this out** — one is generated and stored
    /// with 0600 perms in the user's WinApps config. A password written into a
    /// shared manifest is a credential leak (the marketplace scanner flags it).
    #[serde(default)]
    pub password: Option<String>,

    /// Your Windows **product key**. Optional: Windows installs and runs without
    /// one, just with the "Activate Windows" watermark and personalisation
    /// locked. Supply a key you own to clear that. **Prefer leaving it out of a
    /// shared manifest** — it's a licence credential (the scanner flags it); the
    /// setup command asks for it interactively instead.
    #[serde(default)]
    pub product_key: Option<String>,

    /// Install language, e.g. `English`, `German`, `French`. Defaults to English.
    #[serde(default)]
    pub language: Option<String>,

    /// Lazy lifecycle, like Android's: the VM is **not** kept running. It starts
    /// when you launch a Windows app and stops after this many minutes with no
    /// app open. `None` ⇒ 30. `Some(0)` ⇒ never auto-stop.
    #[serde(default)]
    pub idle_minutes: Option<u32>,

    /// Strip the preinstalled junk during Windows setup — the Store bloat
    /// (Xbox, Bing, Solitaire, Clipchamp…), Cortana, consumer "suggestions",
    /// telemetry and web results in search. Defaults to **true**: this VM exists
    /// to run one application, so the extras are pure overhead. Set `false` to
    /// keep Windows exactly as Microsoft ships it. Removals are per-user/app
    /// only — no OS surgery, so Windows still updates normally.
    #[serde(default)]
    pub debloat: Option<bool>,
}

impl WindowsVm {
    pub fn backend(&self) -> &str { self.backend.as_deref().unwrap_or("docker") }
    pub fn version(&self) -> &str { self.version.as_deref().unwrap_or("11") }
    pub fn ram(&self) -> &str { self.ram.as_deref().unwrap_or("4G") }
    pub fn cpus(&self) -> u32 { self.cpus.unwrap_or(4) }
    /// The guest's disk. Sparse — dockur grows the image as it fills, so the
    /// host only ever gives up what Windows actually writes (measured: a 64G
    /// disk occupying 15G). 64G left ~41G free after Windows, which is not
    /// enough for the large applications this tier exists to run, and costs
    /// nothing to raise.
    pub fn disk(&self) -> &str { self.disk.as_deref().unwrap_or("128G") }
    pub fn username(&self) -> &str { self.username.as_deref().unwrap_or("manifest") }
}

impl Windows {
    pub fn is_empty(&self) -> bool {
        self.apps.is_empty() && self.winetricks.is_empty() && self.vm.is_none()
    }
}

/// One Windows application.
#[derive(Debug, Default, Deserialize, Clone)]
pub struct WindowsApp {
    /// Display name — also the menu entry and the default prefix name.
    pub name: String,

    /// The installer: an `.exe`/`.msi` URL or a local path. Omit for an app
    /// that's already installed into an existing prefix.
    #[serde(default)]
    pub installer: Option<String>,

    /// What runs it: `wine`, `proton` or `vm`. Omit for `auto`: Proton for what looks
    /// like a game, and Wine for the rest. `vm-rdp` and `vm-vfio` mean `vm` too.
    #[serde(default)]
    pub tier: Option<String>,

    /// The installed executable, relative to the prefix's C: drive
    /// (`Program Files/Foo/foo.exe`). Used for the launcher.
    #[serde(default)]
    pub exe: Option<String>,

    /// `winetricks` verbs this app needs (`dotnet48`, `vcrun2019`, …).
    #[serde(default)]
    pub winetricks: Vec<String>,

    /// Windows version the prefix reports (`win10`, `win7`, …).
    #[serde(default)]
    pub windows_version: Option<String>,

    /// Which Proton, such as `GE-Proton11-1`. Omit for the newest GE-Proton, which
    /// updates itself. Pin it for a setup that has to stay the same.
    #[serde(default)]
    pub proton_version: Option<String>,

    /// What umu's database calls this game (`umu-dauntless`), for the fixes it has.
    #[serde(default)]
    pub game_id: Option<String>,

    /// Skip the compatibility oracle's verdict and install anyway. For when you
    /// know better than the knowledge base — it still prints what it found.
    #[serde(default)]
    pub force: bool,
}

/// A foreign-distro stratum: a rootfs bootstrapped with that distro's own tool,
/// entered (never booted) via a private-mount-namespace chroot, and exposed on
/// the host PATH one binary at a time. See [`crate::strata`] and
/// `docs/strata-design.md`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Stratum {
    /// Stratum id → directory name (`/strata/<name>`) and shim namespace.
    /// Keep it a bare word (`debian`, `ubuntu-noble`); it names files.
    pub name: String,

    /// Which distro this is → selects the bootstrap backend: `debian`/`ubuntu`
    /// (debootstrap), `fedora` (dnf) or `alpine` (apk), and on Bedrock Linux also
    /// the ones [`crate::brl`] has `brl fetch` get.
    pub distro: String,

    /// Release/suite to bootstrap (`bookworm`, `noble`, …). Backend-specific;
    /// defaults per distro when omitted.
    #[serde(default)]
    pub suite: Option<String>,

    /// Package mirror. Defaults to the distro's canonical mirror. When
    /// [`snapshot`](Self::snapshot) is set this is overridden by the snapshot
    /// archive URL for reproducibility.
    #[serde(default)]
    pub mirror: Option<String>,

    /// Reproducibility pin — a snapshot timestamp (e.g. `"20260701T000000Z"`)
    /// routing the bootstrap through the distro's time-stamped archive so the
    /// rootfs is reproducible. Omit and the stratum is "latest at install time"
    /// (a loud warning is printed). See `docs/strata-design.md` §6.
    #[serde(default)]
    pub snapshot: Option<String>,

    /// Packages installed **inside** the stratum with **its own** package
    /// manager, right after bootstrap.
    #[serde(default)]
    pub packages: Vec<String>,

    /// Binaries to shim onto the host PATH (an explicit allowlist — never a
    /// blanket union). Bare names, resolved against the stratum's own PATH at
    /// run time (so `/usr/bin` vs `/bin` needn't be guessed).
    #[serde(default)]
    pub expose: Vec<String>,

    /// Which host↔stratum bind-shares to set up: any of `home`, `resolv`,
    /// `tmp`, `x11`, `wayland`. Empty ⇒ the sensible default set
    /// ([`crate::strata::DEFAULT_SHARES`]). `proc`/`sys`/`dev`/`run` are always
    /// shared and not listed here.
    #[serde(default)]
    pub share: Vec<String>,

    /// Those of `packages` that the manifest's own list asked for, with this
    /// stratum's name in front. Filled in by [`crate::placement`].
    #[serde(skip)]
    pub named: Vec<String>,
}

impl Stratum {
    /// A stratum of `distro` with everything at its default, named after it.
    pub fn of(distro: &str) -> Self {
        Self {
            name: distro.into(),
            distro: distro.into(),
            suite: None,
            mirror: None,
            snapshot: None,
            packages: Vec::new(),
            expose: Vec::new(),
            share: Vec::new(),
            named: Vec::new(),
        }
    }

    /// A stratum is "empty" (skippable) only if it has no name — every other
    /// field has a useful default. In practice the install gate is
    /// `!manifest.strata.is_empty()`, so this is mostly for symmetry.
    pub fn is_empty(&self) -> bool {
        self.name.trim().is_empty()
    }
}

/// User-level default app choices. `browser` expands to the standard browser
/// MIME handlers; `mime` maps arbitrary MIME types to desktop file ids.
#[derive(Debug, Default, Deserialize)]
pub struct Defaults {
    pub browser: Option<String>,
    /// File manager: folders.
    pub files: Option<String>,
    pub images: Option<String>,
    pub video: Option<String>,
    pub audio: Option<String>,
    pub pdf: Option<String>,
    pub text: Option<String>,
    pub archives: Option<String>,
    #[serde(default)]
    pub mime: std::collections::BTreeMap<String, String>,
}

impl Defaults {
    pub fn is_empty(&self) -> bool {
        self.kinds().iter().all(|(app, _)| app.is_none()) && self.mime.is_empty()
    }
}

/// A wallpaper source, accepted as either a bare string or an object with a
/// fit `mode`. See [`crate::wallpaper`].
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Wallpaper {
    /// `"wallpaper": "https://…/bg.jpg"`
    Simple(String),
    /// `"wallpaper": { "source": "/path/bg.png", "mode": "fill" }`
    Detailed {
        source: String,
        mode: Option<String>,
    },
}

/// The visual theme block:
/// ```json
/// "theme": {
///   "gtk": "Materia-dark",
///   "icons": "Papirus-Dark",
///   "cursor": "Adwaita",
///   "cursor_size": 24,
///   "font": "Noto Sans 11",
///   "monospace_font": "JetBrains Mono 11",
///   "dark": true
/// }
/// ```
/// Every field is optional — set only what the manifest cares about. Names are
/// the theme's installed directory name (what `ls /usr/share/themes`,
/// `/usr/share/icons` show); fonts are "Family Size" in GTK font syntax.
#[derive(Debug, Deserialize)]
pub struct Theme {
    /// KDE Plasma **global theme** (look-and-feel) — one bundle that sets the
    /// Plasma style, colours, icons, cursor and more at once, e.g.
    /// `"org.kde.breezedark.desktop"`. Applied with `plasma-apply-lookandfeel`
    /// *before* the individual fields below (so those still override pieces). The
    /// theme's package must be installed (declare it in `packages`). Plasma only;
    /// ignored on other desktops.
    pub global: Option<String>,
    /// Theme assets that aren't packaged (not in the repos or AUR) — a global
    /// theme, an icon set, cursors, … — given as git URLs. During install the
    /// engine clones each and runs its installer (system-wide), so the name
    /// fields (`global`, `icons`, `cursor`) can then select what they provide.
    /// A declarative stand-in for a `post_install` hook. Each entry is a URL
    /// string, or `{ "url": …, "run": … }` to override the install command
    /// (default `sudo sh ./install.sh`, the convention these theme repos use).
    #[serde(default)]
    pub sources: Vec<ThemeSource>,
    /// GTK / widget theme name, e.g. "Adwaita-dark", "Materia".
    pub gtk: Option<String>,
    /// Icon theme name, e.g. "Papirus-Dark".
    pub icons: Option<String>,
    /// Cursor theme name, e.g. "Adwaita", "Bibata-Modern-Classic".
    pub cursor: Option<String>,
    /// Cursor size in pixels (commonly 24, 32, 48).
    pub cursor_size: Option<u32>,
    /// Interface font, e.g. "Noto Sans 11".
    pub font: Option<String>,
    /// Monospace font, e.g. "JetBrains Mono 11".
    pub monospace_font: Option<String>,
    /// Prefer dark variants app-wide (GNOME color-scheme, GTK prefer-dark,
    /// KDE BreezeDark color scheme).
    pub dark: Option<bool>,
}

impl Theme {
    /// Whether the block sets anything at all.
    pub fn is_empty(&self) -> bool {
        self.global.is_none()
            && self.sources.is_empty()
            && self.gtk.is_none()
            && self.icons.is_none()
            && self.cursor.is_none()
            && self.cursor_size.is_none()
            && self.font.is_none()
            && self.monospace_font.is_none()
            && self.dark.is_none()
    }
}

/// An unpackaged theme asset to clone + install (see [`Theme::sources`]).
/// Accepted as a bare URL string, or an object with a custom install command.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum ThemeSource {
    /// Just a git URL — installed with the default `sudo sh ./install.sh`.
    Url(String),
    /// A URL plus an install command to run inside the clone (e.g. an installer
    /// with flags, or `make install`).
    Detailed {
        url: String,
        #[serde(default)]
        run: Option<String>,
    },
}

impl ThemeSource {
    /// The git URL to clone.
    pub fn url(&self) -> &str {
        match self {
            ThemeSource::Url(u) => u,
            ThemeSource::Detailed { url, .. } => url,
        }
    }
    /// The command to run inside the clone, if the manifest overrode it.
    pub fn run(&self) -> Option<&str> {
        match self {
            ThemeSource::Url(_) => None,
            ThemeSource::Detailed { run, .. } => run.as_deref(),
        }
    }
}

/// A single custom keyboard shortcut, in Manifest OS's universal
/// representation:
/// ```json
/// { "keys": "SUPER+Enter", "action": "terminal" }
/// { "keys": "SUPER+B", "command": "firefox" }
/// ```
/// `keys` is `+`-joined modifiers (SUPER/CTRL/ALT/SHIFT, case-insensitive,
/// with common aliases like WIN/META for SUPER) followed by a key name (a
/// single letter/digit, a common name like `Enter`/`Left`/`F5`, or a raw XF86
/// media-key name such as `XF86AudioRaiseVolume`).
///
/// Exactly one of `action` (a small built-in vocabulary resolved per
/// environment — see [`crate::keybindings`]) or `command` (a literal shell
/// command, used verbatim everywhere) should be set; `command` wins if both
/// are given.
#[derive(Debug, Deserialize)]
pub struct Keybinding {
    pub keys: String,
    pub action: Option<String>,
    pub command: Option<String>,
}

/// One touchpad gesture. Either the built-in `action` (currently `"workspace"`
/// — swipe to switch workspaces, native where supported) or a literal
/// `command` should be set; `command` wins and always goes through
/// libinput-gestures. See [`crate::gestures`].
#[derive(Debug, Clone, Deserialize)]
pub struct Gesture {
    /// Number of fingers (3 or 4). Defaults to 3.
    #[serde(default = "default_fingers")]
    pub fingers: u8,
    /// Swipe direction — `"left"`/`"right"`/`"up"`/`"down"`. Required for a
    /// `command` gesture; ignored for the `"workspace"` action (inherently a
    /// horizontal swipe both ways).
    #[serde(default)]
    pub direction: String,
    /// Built-in action. `"workspace"` = swipe horizontally to change workspace.
    #[serde(default)]
    pub action: String,
    /// A shell command run on the swipe (used verbatim). Overrides `action`.
    pub command: Option<String>,
}

fn default_fingers() -> u8 {
    3
}

impl Wallpaper {
    /// The image source — an `http(s)://` URL or a local path.
    pub fn source(&self) -> &str {
        match self {
            Wallpaper::Simple(s) => s,
            Wallpaper::Detailed { source, .. } => source,
        }
    }

    /// Fit mode: `fill` (default), `fit`, `stretch`, `center`, or `tile`.
    pub fn mode(&self) -> &str {
        match self {
            Wallpaper::Detailed { mode: Some(m), .. } if !m.trim().is_empty() => m,
            _ => "fill",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct Meta {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub version: String,
    /// "free" | "paid" — catalog metadata, ignored by the installer.
    #[serde(default)]
    pub license: String,
}

/// Login screen (display-manager greeter) appearance — see
/// [`crate::desktop::configure_login`].
///
/// For **SDDM** (GNOME/KDE/Hyprland/Sway when it's the DM): with no `theme`, or
/// `theme: "manifest"`, you get the bundled Manifest theme and can restyle it
/// with `accent`/`panel`/`background`/`font`. Set `theme` to any *other*
/// installed SDDM theme name (e.g. `"breeze"`, `"sugar-candy"` — install its
/// package in `packages`) and ours is not shipped or selected at all. For
/// **greetd/tuigreet** (Niri/Sway/i3 …), `tuigreet_theme` overrides the colour
/// spec, and `greeter_command` replaces tuigreet with another greeter (e.g. a
/// desktop shell's own login screen). Everything here is optional.
#[derive(Debug, Clone, Deserialize)]
pub struct Login {
    /// SDDM theme name. Unset / `"manifest"` = the bundled theme (styled by the
    /// fields below); anything else selects that installed theme instead.
    pub theme: Option<String>,
    /// Bundled-theme accent colour (hex), e.g. `"#ff9b54"`.
    pub accent: Option<String>,
    /// Bundled-theme panel/card colour (hex).
    pub panel: Option<String>,
    /// Bundled-theme background image path, e.g.
    /// `"/usr/share/backgrounds/manifest/current"` (where `wallpaper` lands).
    pub background: Option<String>,
    /// Bundled-theme font family, e.g. `"Inter"`.
    pub font: Option<String>,
    /// Override the greetd/tuigreet colour spec (see
    /// [`crate::desktop::TUIGREET_THEME`] for the syntax).
    pub tuigreet_theme: Option<String>,
    /// greetd only: the greeter to run instead of tuigreet, e.g.
    /// `"/usr/local/bin/aqua-greeter"`. The manifest has to install it, from a
    /// package or a hook; if it isn't there at the end, tuigreet is used.
    pub greeter_command: Option<String>,
}

/// `bedrock.conf`, as a manifest declares it: section → key → value.
pub type BedrockSettings =
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, serde_json::Value>>;

/// The system's name and logo, as `os-release`, "About" pages and fastfetch
/// show them. Only `name` is needed. Applied by [`crate::branding`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Branding {
    /// The name people see, e.g. `"Manifest OS"`.
    pub name: String,
    /// The name programs see (`ID`): a-z, 0-9, `.`, `_` and `-`. Defaults to
    /// `name` in lowercase with everything else dropped.
    pub id: Option<String>,
    /// The distros this one is built on (`ID_LIKE`), which is how programs
    /// that don't know it decide how to treat it. Defaults to its base.
    pub id_like: Option<String>,
    /// Leave unset for a rolling system.
    pub version: Option<String>,
    pub home_url: Option<String>,
    pub support_url: Option<String>,
    /// Text art for the terminal: fastfetch's logo.
    pub logo: Option<String>,
    /// An SVG icon: the SVG itself, or a path or URL to fetch it from.
    pub icon: Option<String>,
}

impl Branding {
    /// Its name, with the version if it has one.
    pub fn pretty_name(&self) -> String {
        match &self.version {
            Some(v) => format!("{} {v}", self.name),
            None => self.name.clone(),
        }
    }

    pub fn id(&self) -> String {
        self.id.clone().unwrap_or_else(|| {
            self.name.to_lowercase().chars().filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit()).collect()
        })
    }
}

/// Display / scaling settings.
#[derive(Debug, Default, Deserialize)]
pub struct Display {
    /// UI scale factor: `1.0` = 100%, `1.5` = 150%, `2.0` = 200% (HiDPI). When
    /// unset the installer auto-detects a default from the panel (see the
    /// `scale` fact). Applied cross-desktop by [`crate::scaling`]. Accepts a
    /// number or a numeric string, so `"scale": "{{scale}}"` works after
    /// token substitution.
    #[serde(default, deserialize_with = "de_scale")]
    pub scale: Option<f64>,
    /// Let the desktop own HiDPI scaling instead of the OS layers. When `true`,
    /// the installer skips [`crate::scaling`] entirely (no `GDK_SCALE`/
    /// `QT_SCALE_FACTOR` env drop-in, no first-login `kscreen`/`gsettings`
    /// script) and the running desktop scales itself. Set this for KDE Plasma,
    /// whose per-output auto-scaling *stacks* on top of ours and pushes panels
    /// off-screen. Defaults to `false` (the OS applies `scale`).
    #[serde(default)]
    pub native_scaling: bool,
}

/// Deserialize a scale as a number *or* a numeric string (empty → none), so a
/// substituted `{{scale}}` token — which lands as a JSON string — still parses.
fn de_scale<'de, D>(d: D) -> std::result::Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(n) => Ok(n.as_f64()),
        // A non-numeric string (empty, or an unresolved `{{token}}` when the raw
        // manifest is parsed before substitution — e.g. by `manifest verify`) is
        // treated as unset rather than an error.
        serde_json::Value::String(s) => Ok(s.trim().parse().ok()),
        _ => Err(serde::de::Error::custom("scale must be a number")),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct System {
    /// System hostname, written to /etc/hostname and /etc/hosts.
    pub hostname: Option<String>,
    /// LANG locale, e.g. "en_US.UTF-8". Generated and set as the system locale.
    pub locale: Option<String>,
    /// IANA timezone, e.g. "America/New_York". Symlinked into /etc/localtime.
    pub timezone: Option<String>,
    /// Console keymap for the TTY, e.g. "us", "uk". Written to /etc/vconsole.conf.
    pub keymap: Option<String>,
    /// The keyboard layout, as XKB names it ("us", "gb", "de"), for the
    /// desktop and, unless `keymap` is set, the console too. See
    /// [`crate::system`] for where it's written.
    pub keyboard: Option<String>,
    /// One of: "linux", "linux-lts", "linux-zen", "linux-hardened", "cachy".
    pub kernel: Option<String>,
    /// Swap into compressed memory (zram). `false` turns it off again; unset
    /// leaves it as it is.
    pub zram: Option<bool>,
    /// How many restore points to keep in the boot menu: the system as it was
    /// before each update or apply. 0 or unset makes none. They need btrfs and
    /// systemd-boot; on anything else this does nothing. See [`crate::restore`].
    pub restore_points: Option<u32>,
    /// NVIDIA's driver: "auto" for the one this machine's card takes (on a
    /// setup with a desktop, and nothing without a card), or "open", "580xx"
    /// or "nouveau". See [`crate::graphics`].
    pub nvidia: Option<String>,
    /// What the computer's own clock keeps: "utc", as Linux has it, or
    /// "local", as Windows does. Two systems that disagree each show the wrong
    /// time after the other ran. Unset leaves it as it is.
    pub hardware_clock: Option<String>,
    /// Printing: `true`, `false`, or "auto" for a setup with a desktop. See
    /// [`crate::printing`].
    pub printing: Option<crate::printing::Printing>,
}

impl System {
    /// Whether any setting in this block needs applying.
    pub fn is_empty(&self) -> bool {
        self.hostname.is_none()
            && self.locale.is_none()
            && self.timezone.is_none()
            && self.keymap.is_none()
            && self.keyboard.is_none()
            && self.zram.is_none()
            && self.hardware_clock.is_none()
    }
}

#[derive(Debug, Default, Clone, Deserialize)]
pub struct Repos {
    #[serde(default)]
    pub multilib: bool,
    #[serde(default)]
    pub cachyos: bool,
    #[serde(default)]
    pub cachy_optimized_packages: bool,
    /// Arch's packages as they were on this day (`"2026-12-22"`), instead of the
    /// newest. See [`crate::snapshot`].
    #[serde(default)]
    pub snapshot: Option<String>,
    /// Packages that stay at their newest although there's a `snapshot`.
    #[serde(default)]
    pub rolling: Vec<String>,
    /// Any other signed repository. See [`crate::repos`].
    #[serde(default)]
    pub custom: Vec<CustomRepo>,
}

/// A package repository, and the key its packages are signed with.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct CustomRepo {
    /// The base it's for. On any other it's passed over, so a manifest can have
    /// the same packages for each.
    #[serde(default, skip_serializing_if = "is_arch")]
    pub base: crate::base::Base,
    /// Its name: in pacman.conf, where it's also its database's file name.
    pub name: String,
    /// Where its files are. pacman fills in `$repo` and `$arch`.
    pub server: String,
    /// Debian's: which release of it. Left out, it's one folder with everything
    /// in it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    /// Debian's: which parts of that release. Left out, `main`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
    /// The public key, as `gpg --armor --export` prints it. Required: the
    /// packages of a repository run as root.
    #[serde(default)]
    pub key: String,
}

fn is_arch(base: &crate::base::Base) -> bool {
    *base == crate::base::Base::Arch
}

#[derive(Debug, Default, Deserialize)]
pub struct Services {
    /// systemd system units (`systemctl enable`).
    #[serde(default)]
    pub system: Vec<String>,
    /// systemd user units (`systemctl --user enable`).
    #[serde(default)]
    pub user: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct Dotfiles {
    pub source: String,
    #[serde(default = "default_branch")]
    pub branch: String,
    /// "symlink" | "copy" — how dotfiles are placed.
    #[serde(default)]
    pub method: String,
    /// Place only this subdirectory of the repo, not the whole root — for repos
    /// that keep configs under e.g. `config/` rather than mirroring `$HOME`.
    pub subdir: Option<String>,
    /// Target base directory (default `$HOME`). Pair with `subdir` to map a
    /// repo layout onto the right place, e.g. `subdir:"config", into:"~/.config"`.
    pub into: Option<String>,
}

fn default_branch() -> String {
    "main".to_string()
}

/// Accept `dotfiles` as either a single object or an array of them.
fn de_dotfiles<'de, D>(d: D) -> std::result::Result<Vec<Dotfiles>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        Many(Vec<Dotfiles>),
        One(Dotfiles),
    }
    Ok(match Option::<OneOrMany>::deserialize(d)? {
        None => Vec::new(),
        Some(OneOrMany::One(o)) => vec![o],
        Some(OneOrMany::Many(m)) => m,
    })
}

#[derive(Debug, Deserialize)]
pub struct Boot {
    /// "systemd-boot" (UEFI only) or "grub" (UEFI or BIOS).
    pub loader: String,
    /// Extra kernel command-line parameters, e.g. ["quiet", "nvidia_drm.modeset=1"].
    #[serde(default)]
    pub cmdline: Vec<String>,
    /// How many seconds the boot menu waits. Left out: 1, or longer with another
    /// system to pick (5 with GRUB, 3 with systemd-boot).
    pub timeout: Option<u32>,
    /// List the other systems on this computer (Windows, another Linux) in the
    /// boot menu. GRUB only: systemd-boot lists what shares its EFI partition,
    /// and has no way to start anything else.
    pub other_systems: Option<bool>,
    /// Start with Secure Boot on: through a loader Microsoft signed, with the
    /// boot loader and every kernel signed by a key made on this computer. The
    /// person approves that key once, at the next start. UEFI only.
    pub secure_boot: Option<bool>,
    /// Where the EFI partition is mounted. Left out, where the base wants it
    /// ([`crate::base::Base::esp`]): `/boot` on Arch.
    #[serde(default)]
    pub esp: String,
}

impl Manifest {
    /// Load and parse a manifest from a JSON file on disk.
    pub fn from_path(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading manifest at {}", path.display()))?;
        Self::from_str(&raw)
    }

    /// Parse a manifest from a JSON string.
    // Not the `FromStr` trait: that would force every caller to import the
    // trait, and our error handling is anyhow-based anyway.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Result<Self> {
        let mut manifest: Manifest =
            serde_json::from_str(raw).context("manifest is not valid JSON for schema v1.0.0")?;
        let esp = manifest.base.distro.esp();
        if let Some(boot) = manifest.boot.as_mut().filter(|b| b.esp.is_empty()) {
            boot.esp = esp.into();
        }
        manifest.validate()?;
        Ok(manifest)
    }

    /// Cheap structural checks beyond what serde guarantees.
    fn validate(&self) -> Result<()> {
        if self.schema_version.trim().is_empty() {
            anyhow::bail!("`schema_version` is required and must be non-empty");
        }
        // Validate the kernel name up front (defaults to `linux` when unset).
        crate::kernel::resolve(self.system.kernel.as_deref())?;
        if let Some(boot) = &self.boot {
            if !matches!(boot.loader.as_str(), "systemd-boot" | "grub") {
                anyhow::bail!(
                    "unknown bootloader `{}` (expected `systemd-boot` or `grub`)",
                    boot.loader
                );
            }
        }
        for app in self.windows.iter().flat_map(|w| &w.apps) {
            app.validate()?;
        }
        Ok(())
    }
}

impl WindowsApp {
    fn validate(&self) -> Result<()> {
        if let Some(tier) = self.tier.as_deref().filter(|t| *t != "auto" && crate::wincompat::Tier::named(t).is_none()) {
            anyhow::bail!("Windows app `{}`: unknown tier `{tier}` (expected `wine`, `proton`, `vm` or `auto`)", self.name);
        }
        for (field, value) in [("proton_version", &self.proton_version), ("game_id", &self.game_id)] {
            if let Some(value) = value.as_deref().filter(|v| !crate::proton::fine(v)) {
                anyhow::bail!("Windows app `{}`: `{field}` can't be `{value}`: it's a name of letters, digits, `-`, `_` and `.`", self.name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scale_of(json: &str) -> Option<f64> {
        Manifest::from_str(json).unwrap().display.and_then(|d| d.scale)
    }

    #[test]
    fn display_scale_accepts_number_or_numeric_string() {
        assert_eq!(scale_of(r#"{"schema_version":"1.0.0","display":{"scale":2}}"#), Some(2.0));
        assert_eq!(scale_of(r#"{"schema_version":"1.0.0","display":{"scale":"1.5"}}"#), Some(1.5));
        // Empty (e.g. an unresolved token that fell through) → none, not an error.
        assert_eq!(scale_of(r#"{"schema_version":"1.0.0","display":{"scale":""}}"#), None);
        assert_eq!(scale_of(r#"{"schema_version":"1.0.0"}"#), None);
    }

    #[test]
    fn a_windows_app_says_what_runs_it() {
        let read = |app: &str| Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0","windows":{{"apps":[{{"name":"Fun",{app}}}]}}}}"#));
        for good in ["wine", "proton", "vm", "vm-rdp", "vm-vfio", "auto"] {
            read(&format!(r#""tier":"{good}""#)).unwrap();
        }
        read(r#""tier":"proton","proton_version":"GE-Proton11-1","game_id":"umu-dauntless""#).unwrap();
        for bad in [r#""tier":"bottles""#, r#""proton_version":"$(id)""#, r#""game_id":"a b""#] {
            let e = read(bad).unwrap_err().to_string();
            assert!(e.contains("Fun"), "{e}");
        }
    }

    #[test]
    fn settings_block_reuses_the_question_shape() {
        let m = Manifest::from_str(
            r#"{"schema_version":"1.0.0","settings":[
                {"id":"scale","type":"number","label":"Scale","min":1,"max":3,
                 "description":"HiDPI"}]}"#,
        )
        .unwrap();
        assert_eq!(m.settings.len(), 1);
        assert_eq!(m.settings[0].id, "scale");
        assert_eq!(m.settings[0].description.as_deref(), Some("HiDPI"));
    }
}
