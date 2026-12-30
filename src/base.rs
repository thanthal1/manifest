//! The distribution a system is built on (`base`): where its kernel, its init
//! system and the packages without a prefix come from. Arch when a manifest
//! doesn't say.
//!
//! A system keeps the base it was installed with. Every other distro can be
//! beside it as a stratum, whichever this one is.
//!
//! The manifest's own packages have the names the base gives them: `packages`
//! on Debian is what `apt install` takes. What the *engine* needs for a job, it
//! asks for by one name, Arch's, and [`Base::named`] has what another distro
//! calls it. So a recipe or a driver is written once.

use crate::manifest::Manifest;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;

/// A distribution the engine can build a system on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Base {
    #[default]
    Arch,
    Debian,
    Ubuntu,
    Fedora,
    OpenSuse,
}

pub const ALL: &[Base] = &[Base::Arch, Base::Debian, Base::Ubuntu, Base::Fedora, Base::OpenSuse];

/// What `base` says: `"debian"`, or with the release and the mirror too.
#[derive(Debug, Clone, PartialEq, Default, Deserialize, Serialize)]
#[serde(try_from = "Written")]
pub struct Spec {
    pub distro: Base,
    /// The release: Debian's by its code name, Fedora's by its number. Left out, a
    /// system stays on the one it has, and a new one gets the engine's choice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suite: Option<String>,
    /// Where its packages come from. Left out, wherever the distro says. Not for
    /// Arch: its mirrors are the installer's to choose, by speed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged, expecting = "`base` is a distribution's name, or an object with its `distro`, `suite` and `mirror`")]
enum Written {
    Name(String),
    Full(Full),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Full {
    distro: String,
    suite: Option<String>,
    mirror: Option<String>,
}

impl TryFrom<Written> for Spec {
    type Error = String;

    fn try_from(w: Written) -> Result<Self, String> {
        let full = match w {
            Written::Name(distro) => Full { distro, suite: None, mirror: None },
            Written::Full(f) => f,
        };
        let wanted = full.distro.trim().to_ascii_lowercase();
        let distro = ALL.iter().copied().find(|b| b.key() == wanted).ok_or_else(|| {
            let known: Vec<&str> = ALL.iter().map(|b| b.key()).collect();
            format!("`base`: a system can't be built on `{}` yet, only on {}", full.distro, known.join(", "))
        })?;
        Ok(Spec { distro, suite: full.suite, mirror: full.mirror })
    }
}

impl Spec {
    /// As someone would write it: just the name, if that's all there is.
    pub fn value(&self) -> serde_json::Value {
        match (&self.suite, &self.mirror) {
            (None, None) => self.distro.key().into(),
            _ => serde_json::to_value(self).expect("names and addresses are JSON"),
        }
    }

    /// Its name for people, with the release.
    pub fn title(&self) -> String {
        match &self.suite {
            Some(suite) if suite != self.distro.release() => format!("{} {suite}", self.distro.name()),
            _ => self.distro.title(),
        }
    }
}

impl Base {
    /// Its name in a manifest, and of its stratum on Bedrock Linux.
    pub fn key(self) -> &'static str {
        match self {
            Base::Arch => "arch",
            Base::Debian => "debian",
            Base::Ubuntu => "ubuntu",
            Base::Fedora => "fedora",
            Base::OpenSuse => "opensuse",
        }
    }

    /// What it says it's like, for programs that look for a distro they know.
    pub fn family(self) -> &'static str {
        match self {
            Base::Ubuntu => "ubuntu debian",
            Base::OpenSuse => "opensuse suse",
            base => base.key(),
        }
    }

    /// Its name for people.
    pub fn name(self) -> &'static str {
        match self {
            Base::Arch => "Arch",
            Base::Debian => "Debian",
            Base::Ubuntu => "Ubuntu",
            Base::Fedora => "Fedora",
            Base::OpenSuse => "openSUSE",
        }
    }

    /// Its name with the release a new system gets, as its users say it.
    pub fn title(self) -> String {
        match self {
            Base::Arch => "Arch".into(),
            Base::Debian => "Debian 13".into(),
            Base::Ubuntu => "Ubuntu 26.04 LTS".into(),
            Base::Fedora => format!("Fedora {}", crate::dnf::RELEASE),
            Base::OpenSuse => "openSUSE Tumbleweed".into(),
        }
    }

    /// What it's like to have as a base, for someone choosing one.
    pub fn about(self) -> &'static str {
        match self {
            Base::Arch => "New versions as soon as they're out, and the most software. What setups are written for",
            Base::Debian => "Changes little for years, apart from fixes",
            Base::Ubuntu => "Debian's software in newer versions, looked after for years",
            Base::Fedora => "New versions every half year, and a new release to move to",
            Base::OpenSuse => "New versions all the time, tested together before they come out",
        }
    }

    /// This system's.
    pub fn here() -> Base {
        static HERE: OnceLock<Base> = OnceLock::new();
        *HERE.get_or_init(|| Base::at(Path::new("/")))
    }

    /// That of the system in `root`. By what only the distro itself has: on
    /// Bedrock Linux every distro's programs are on the path, and Arch has a
    /// `dpkg` package with a folder of its own. Fedora isn't known by its
    /// repository files: they moved in 45, and any system with dnf can have them.
    pub fn at(root: &Path) -> Base {
        if root.join("var/lib/dpkg/info/base-files.list").exists() {
            // Not os-release, which `branding` writes.
            if root.join("etc/dpkg/origins/ubuntu").exists() { Base::Ubuntu } else { Base::Debian }
        } else if root.join("usr/lib/fedora-release").exists() {
            Base::Fedora
        } else if root.join("usr/lib/zypp").is_dir() && root.join("etc/zypp/repos.d").is_dir() {
            Base::OpenSuse
        } else {
            Base::Arch
        }
    }

    /// The group whose members administer the system. Manifests say `wheel`, as
    /// most distros do.
    pub fn administrators(self) -> &'static str {
        match self {
            Base::Arch | Base::Fedora | Base::OpenSuse => "wheel",
            Base::Debian | Base::Ubuntu => "sudo",
        }
    }

    /// Where the EFI partition is mounted. Arch's packages put kernels straight
    /// on it. dpkg keeps the old file while it writes the new one, by a link,
    /// which the EFI partition's filesystem can't have. Fedora's go beside it too.
    pub fn esp(self) -> &'static str {
        match self {
            Base::Arch => "/boot",
            Base::Debian | Base::Ubuntu | Base::Fedora | Base::OpenSuse => "/boot/efi",
        }
    }

    /// What this base calls a package the engine asks for: one name, several, or
    /// none if it's part of something every system has. `None` if this base
    /// doesn't have it.
    pub fn named(self, package: &str) -> Option<Vec<&str>> {
        match self.names().find(|(arch, _)| *arch == package) {
            Some((_, here)) => (*here != NOT_THERE).then(|| here.split_whitespace().collect()),
            None => Some(vec![package]),
        }
    }

    /// Why this base doesn't have a desktop that its distro does have.
    pub(crate) fn too_old(self, package: &str) -> Option<&'static str> {
        (self == Base::Ubuntu && package == "hyprland").then_some("Ubuntu's Hyprland is too old: it can't read settings in Lua, like this setup's")
    }

    /// The release a new system gets when the manifest doesn't say.
    fn release(self) -> &'static str {
        match self {
            Base::Arch => "",
            Base::Debian | Base::Ubuntu => crate::apt::archive(self).suite,
            Base::Fedora => crate::dnf::RELEASE,
            Base::OpenSuse => crate::zypp::EDITION,
        }
    }

    /// This system as a manifest's `base`: with its release, if a new system
    /// would get another.
    pub(crate) fn written(self) -> serde_json::Value {
        let spec = Spec { distro: self, ..Spec::default() };
        let has = match self {
            Base::Arch | Base::OpenSuse => self.release().into(),
            Base::Debian | Base::Ubuntu => crate::apt::suite(&spec),
            Base::Fedora => crate::dnf::release(&spec),
        };
        self.as_written(&has)
    }

    fn as_written(self, suite: &str) -> serde_json::Value {
        if suite == self.release() {
            return self.key().into();
        }
        serde_json::json!({ "distro": self.key(), "suite": suite })
    }

    /// Whether its packages are Debian's kind, which [`crate::apt`] handles.
    pub fn apt(self) -> bool {
        matches!(self, Base::Debian | Base::Ubuntu)
    }

    fn names(self) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
        let (own, rest): (&[_], &[_]) = match self {
            Base::Arch => (&[], &[]),
            Base::Debian => (&[], DEBIAN),
            Base::Ubuntu => (UBUNTU, DEBIAN),
            Base::Fedora => (&[], FEDORA),
            Base::OpenSuse => (&[], OPENSUSE),
        };
        own.iter().chain(rest.iter().filter(move |(arch, _)| own.iter().all(|(other, _)| other != arch)))
    }

    /// [`Base::named`] for many, where one that this base doesn't have is an error.
    pub fn need(self, packages: &[&str]) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for package in packages {
            let Some(names) = self.named(package) else {
                bail!("{} has no `{package}` package", self.name());
            };
            out.extend(names.into_iter().map(String::from));
        }
        dedup(&mut out);
        Ok(out)
    }
}

/// Drop every name but the first of the same, in order.
fn dedup(names: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
}

/// What can't be on a base that `manifest` has, as far as the manifest itself
/// tells.
pub fn check(manifest: &Manifest) -> Result<()> {
    let Spec { distro, suite, mirror } = &manifest.base;
    if *distro == Base::Arch {
        if suite.is_some() {
            bail!("`base`: Arch has no releases, so it can't have a `suite`. `repos.snapshot` picks a day");
        }
        if mirror.is_some() {
            bail!("`base`: `mirror` is for other distros. Arch's mirrors are in /etc/pacman.d/mirrorlist");
        }
        return Ok(());
    }
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if let Some(s) = suite.as_deref().filter(|s| !word(s)) {
        bail!("`base`: `{s}` isn't the name of a release, like `{}`", distro.release());
    }
    if let Some(s) = suite.as_deref().filter(|s| *distro == Base::Fedora && !s.chars().all(|c| c.is_ascii_digit())) {
        bail!("`base`: Fedora's releases are numbers, like `{}`, not `{s}`", crate::dnf::RELEASE);
    }
    if let Some(s) = suite.as_deref().filter(|s| *distro == Base::OpenSuse && *s != crate::zypp::EDITION) {
        bail!("`base`: only openSUSE's `{}` works yet, not `{s}`", crate::zypp::EDITION);
    }
    if let Some(m) = mirror {
        let address = m.starts_with("https://") || m.starts_with("http://");
        if !address || m.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("`base`: `{m}` isn't the address of a mirror");
        }
    }
    // What the engine only knows how to do with Arch's packages. Better now than
    // halfway through an install.
    let repos = &manifest.repos;
    let kernel = manifest.system.kernel.as_deref().filter(|k| *k != crate::kernel::DEFAULT_KEY);
    let only_arch = [
        (kernel.is_some(), "`system.kernel` other than `linux`"),
        (repos.multilib, "`repos.multilib`"),
        (repos.cachyos || repos.cachy_optimized_packages, "`repos.cachyos`"),
        (!repos.rolling.is_empty(), "`repos.rolling`"),
        (manifest.boot.as_ref().is_some_and(|b| b.secure_boot == Some(true) && b.loader == "grub"), "`boot.secure_boot` with GRUB"),
    ];
    let these: Vec<&str> = only_arch.iter().filter(|(asked, _)| *asked).map(|(_, what)| *what).collect();
    if matches!(distro, Base::Fedora | Base::OpenSuse) && repos.snapshot.is_some() {
        let keeps = if *distro == Base::Fedora { "no archive by day" } else { "only the last few weeks" };
        bail!("`repos.snapshot`: {} keeps {keeps}. Leave it out, and use `manifest restore-versions` or restore points to go back", distro.name());
    }
    if !these.is_empty() {
        bail!("this doesn't work with {} as the base yet, only on Arch: {}", distro.name(), these.join(", "));
    }
    if let Some(why) = manifest.android.as_ref().and_then(|_| crate::android::problem(&manifest.base)) {
        bail!("`android`: {why}");
    }
    if let Some(boot) = manifest.boot.as_ref().filter(|b| b.esp.trim_end_matches('/') == "/boot") {
        bail!("`boot.esp` can't be {} with {} as the base: mount the EFI partition at {}", boot.esp, distro.name(), distro.esp());
    }
    Ok(())
}

/// Refuse a manifest for another base than this system's.
pub fn check_here(manifest: &Manifest, dry_run: bool) -> Result<()> {
    let (wanted, here) = (manifest.base.distro, Base::here());
    if wanted == here || dry_run {
        return Ok(());
    }
    bail!(
        "this manifest is for a system built on {}, and this one is built on {}. The base is chosen when a system is \
         installed. `manifest port` can rewrite a manifest for another; `{}:` in front of a package gets it from {} here too",
        wanted.name(),
        here.name(),
        wanted.key(),
        wanted.name()
    )
}

/// In place of a name: this base doesn't have it.
const NOT_THERE: &str = "-";

/// What Debian 13 calls the packages the engine asks for, where that differs.
/// Several where it splits one up. `tests::names` says which to look up when a
/// new release comes.
const DEBIAN: &[(&str, &str)] = &[
    // What our theme draws with, and a small one of SDDM's own: without a theme by
    // name it brings one of a whole desktop, with that one's settings.
    ("sddm", "sddm sddm-theme-maldives qml6-module-qtquick-controls"),
    // With what opens it with the login password, or the first login asks for one.
    ("gnome-keyring", "gnome-keyring libpam-gnome-keyring"),
    // The system.
    ("linux", "linux-image-amd64"),
    ("linux-headers", "linux-headers-amd64"),
    (
        "linux-firmware",
        "firmware-linux-free firmware-misc-nonfree firmware-amd-graphics firmware-intel-graphics firmware-intel-misc \
         firmware-iwlwifi firmware-realtek firmware-atheros firmware-mediatek firmware-brcm80211 firmware-sof-signed",
    ),
    ("intel-ucode", "intel-microcode"),
    ("amd-ucode", "amd64-microcode"),
    ("zram-generator", "systemd-zram-generator"),
    ("networkmanager", "network-manager"),
    ("wpa_supplicant", "wpasupplicant"),
    // sbctl, and what it does by other means where it isn't packaged.
    ("sbctl", "sbsigntool openssl libarchive-tools"),
    ("base-devel", "build-essential"),
    ("systemd-boot", "systemd-boot-tools systemd-boot-efi"),
    ("grub", "grub-common grub2-common"),
    ("dnf5", "dnf"),
    ("distribution-gpg-keys", NOT_THERE),
    ("gnupg", "gnupg gpgv"),
    // Every desktop's.
    ("pipewire", "pipewire pipewire-bin"),
    ("bluez-utils", "bluez"),
    ("noto-fonts", "fonts-noto-core"),
    ("noto-fonts-emoji", "fonts-noto-color-emoji"),
    ("ttf-dejavu", "fonts-dejavu"),
    ("mesa", "libgl1-mesa-dri libegl-mesa0 libglx-mesa0 mesa-va-drivers"),
    ("vulkan-icd-loader", "libvulkan1"),
    // One package has all of Mesa's Vulkan drivers.
    ("vulkan-swrast", "mesa-vulkan-drivers"),
    ("vulkan-intel", "mesa-vulkan-drivers"),
    ("vulkan-radeon", "mesa-vulkan-drivers"),
    ("vulkan-nouveau", "mesa-vulkan-drivers"),
    ("libnotify", "libnotify-bin"),
    ("gvfs", "gvfs gvfs-backends"),
    ("polkit-gnome", "mate-polkit"),
    ("xorg-server", "xserver-xorg"),
    ("xorg-xinit", "xinit"),
    ("xorg-xwayland", "xwayland"),
    ("wl-clip-persist", NOT_THERE),
    ("libinput-gestures", NOT_THERE),
    ("nss-mdns", "libnss-mdns"),
    // Login screens.
    ("gdm", "gdm3"),
    ("greetd-tuigreet", "tuigreet"),
    ("ly", NOT_THERE),
    ("cosmic-greeter", NOT_THERE),
    // Desktops, by recipe.
    ("plasma-meta", "kde-plasma-desktop plasma-nm plasma-pa powerdevil bluedevil libpam-kwallet5"),
    ("spectacle", "kde-spectacle"),
    ("cinnamon-translations", "cinnamon-l10n"),
    ("mate", "mate-desktop-environment-core"),
    ("mate-extra", "mate-desktop-environment-extras"),
    ("breeze-icons", "breeze-icon-theme"),
    ("deepin", NOT_THERE),
    ("cosmic-session", NOT_THERE),
    ("hyprland", NOT_THERE),
    ("niri", NOT_THERE),
    ("river", NOT_THERE),
    ("mako", "mako-notifier"),
    ("dmenu", "suckless-tools"),
    ("qt5-wayland", "qtwayland5"),
    ("xmonad-contrib", "libghc-xmonad-contrib-dev"),
    ("python-pyxdg", "python3-xdg"),
    // What setups list, where it's called something else or isn't there.
    ("firefox", "firefox-esr"),
    // Its command is a package of its own.
    ("docker", "docker.io docker-cli"),
    // For `sg`, which Debian 13 still has in `login`.
    ("shadow", "util-linux-extra"),
    ("fd", "fd-find"),
    ("openssh", "openssh-client openssh-server"),
    ("cronie", "cron"),
    ("p7zip", "7zip"),
    ("python", "python3"),
    ("python-pip", "python3-pip"),
    ("python-gobject", "python3-gi"),
    ("python-numpy", "python3-numpy"),
    ("go", "golang-go"),
    ("rust", "rustc cargo"),
    ("jdk-openjdk", "default-jdk"),
    ("libreoffice-fresh", "libreoffice"),
    ("libreoffice-still", "libreoffice"),
    ("kdeplasma-addons", "plasma-widgets-addons"),
    ("breeze-gtk", "breeze-gtk-theme"),
    ("kvantum", "qt6-style-kvantum"),
    ("librsvg", "librsvg2-bin"),
    ("xorg-xcursorgen", "x11-apps"),
    ("sof-firmware", "firmware-sof-signed"),
    ("noto-fonts-cjk", "fonts-noto-cjk"),
    ("ttf-liberation", "fonts-liberation"),
    ("ttf-roboto", "fonts-roboto"),
    ("ttf-opensans", "fonts-open-sans"),
    ("ttf-jetbrains-mono", "fonts-jetbrains-mono"),
    ("ttf-fira-code", "fonts-firacode"),
    ("otf-font-awesome", "fonts-font-awesome"),
    ("inter-font", "fonts-inter"),
    ("hyprpicker", NOT_THERE),
    ("noctalia", NOT_THERE),
    ("ttf-nunito", NOT_THERE),
    ("ttf-jetbrains-mono-nerd", NOT_THERE),
    ("ttf-firacode-nerd", NOT_THERE),
    ("ttf-nerd-fonts-symbols", NOT_THERE),
    ("adw-gtk-theme", NOT_THERE),
    ("capitaine-cursors", NOT_THERE),
    ("tela-circle-icon-theme-red", NOT_THERE),
    // Windows apps. Wine gets these two itself, when a program needs them.
    ("wine-mono", NOT_THERE),
    ("wine-gecko", NOT_THERE),
    ("freerdp", "freerdp3-x11"),
    ("openbsd-netcat", "netcat-openbsd"),
    ("libvirt", "libvirt-daemon-system libvirt-clients"),
    ("qemu-full", "qemu-system-x86 qemu-utils ovmf"),
];

/// Where Ubuntu 26.04 differs from that.
const UBUNTU: &[(&str, &str)] = &[
    ("docker", "docker.io"),
    ("docker-compose", "docker-compose-v2"),
    ("freerdp", "freerdp-x11"),
    // Ubuntu's doesn't say that it needs an X server for the login screen.
    ("sddm", "sddm xserver-xorg xauth sddm-theme-maldives qml6-module-qtquick-controls"),
    ("linux", "linux-image-generic"),
    ("linux-headers", "linux-headers-generic"),
    ("linux-firmware", "linux-firmware firmware-sof-signed"),
    // Its Mesa has the video drivers in it. A package by their name came later.
    ("mesa", "libgl1-mesa-dri libegl-mesa0 libglx-mesa0"),
    // 0.53, which can't read the settings that everything here is written in.
    ("hyprland", NOT_THERE),
    ("hyprpicker", "hyprpicker"),
    ("ttf-nunito", "fonts-nunito"),
    // Its own is only a way to get the snap, which wants Ubuntu's own init.
    ("firefox", NOT_THERE),
    ("chromium", NOT_THERE),
    ("thunderbird", NOT_THERE),
];

/// The same for Fedora 45.
const FEDORA: &[(&str, &str)] = &[
    ("print-manager", "plasma-print-manager"),
    // With what opens it with the login password, or the first login asks for one.
    ("gnome-keyring", "gnome-keyring gnome-keyring-pam"),
    // The system.
    ("linux", "kernel"),
    ("linux-headers", "kernel-devel-matched"),
    (
        "linux-firmware",
        "linux-firmware amd-gpu-firmware intel-gpu-firmware nvidia-gpu-firmware iwlwifi-mvm-firmware iwlwifi-mld-firmware \
         iwlwifi-dvm-firmware iwlegacy-firmware realtek-firmware atheros-firmware mediatek-firmware mt7xxx-firmware \
         brcmfmac-firmware intel-audio-firmware alsa-sof-firmware cirrus-audio-firmware",
    ),
    ("intel-ucode", "microcode_ctl"),
    ("amd-ucode", "amd-ucode-firmware"),
    ("networkmanager", "NetworkManager NetworkManager-wifi"),
    ("sbctl", "sbsigntools openssl bsdtar"),
    ("gnupg", "gnupg2 gnupg2-verify"),
    ("base-devel", "gcc gcc-c++ make patch"),
    ("git", "git-core"),
    ("systemd-boot", "systemd-boot-unsigned"),
    ("grub", "grub2-common grub2-tools grub2-tools-extra"),
    // Every desktop's.
    ("pipewire-pulse", "pipewire-pulseaudio"),
    ("bluez-utils", "bluez"),
    ("noto-fonts", "google-noto-sans-vf-fonts google-noto-sans-mono-vf-fonts google-noto-serif-vf-fonts"),
    ("noto-fonts-emoji", "google-noto-color-emoji-fonts"),
    ("ttf-dejavu", "dejavu-sans-fonts dejavu-sans-mono-fonts dejavu-serif-fonts"),
    ("mesa", "mesa-dri-drivers mesa-libEGL mesa-libGL mesa-libgbm mesa-va-drivers"),
    ("vulkan-icd-loader", "vulkan-loader"),
    // One package has all of Mesa's Vulkan drivers.
    ("vulkan-swrast", "mesa-vulkan-drivers"),
    ("vulkan-intel", "mesa-vulkan-drivers"),
    ("vulkan-radeon", "mesa-vulkan-drivers"),
    ("vulkan-nouveau", "mesa-vulkan-drivers"),
    ("polkit-gnome", "mate-polkit"),
    ("xorg-server", "xorg-x11-server-Xorg xorg-x11-drv-libinput"),
    ("xorg-xinit", "xorg-x11-xinit"),
    ("xorg-xwayland", "xorg-x11-server-Xwayland"),
    ("wl-clip-persist", NOT_THERE),
    ("libinput-gestures", NOT_THERE),
    // Login screens.
    ("greetd-tuigreet", "tuigreet"),
    ("lightdm-gtk-greeter", "lightdm-gtk"),
    // Desktops, by recipe.
    ("plasma-meta", "plasma-desktop plasma-workspace plasma-nm plasma-pa powerdevil bluedevil kscreen pam-kwallet"),
    ("xfce4", "xfce4-session xfce4-panel xfwm4 xfdesktop xfce4-settings xfce4-appfinder thunar"),
    ("xfce4-goodies", "xfce4-notifyd xfce4-power-manager xfce4-pulseaudio-plugin xfce4-screenshooter xfce4-taskmanager"),
    ("mate", "mate-desktop mate-session-manager mate-panel mate-control-center marco caja mate-settings-daemon mate-menus mate-notification-daemon"),
    ("mate-extra", "mate-terminal mate-applets mate-media mate-screensaver mate-power-manager mate-utils"),
    ("lxqt", "lxqt-session lxqt-panel lxqt-config lxqt-themes lxqt-runner lxqt-notificationd lxqt-powermanagement pcmanfm-qt"),
    ("lxde", "lxsession lxde-common lxpanel lxterminal openbox pcmanfm"),
    ("cosmic-terminal", "cosmic-term"),
    ("breeze-icons", "breeze-icon-theme"),
    ("deepin", NOT_THERE),
    ("hyprland", NOT_THERE),
    ("tint2", NOT_THERE),
    ("dex", "dex-autostart"),
    ("i3-wm", "i3"),
    ("qt5-wayland", "qt5-qtwayland"),
    ("qt6-wayland", "qt6-qtwayland"),
    // A program of Fedora's can't load Arch's Qt modules.
    ("qt6-declarative", "qt6-qtdeclarative"),
    ("qt6-multimedia", "qt6-qtmultimedia"),
    ("qt6-shadertools", "qt6-qtshadertools"),
    ("qt6-5compat", "qt6-qt5compat"),
    ("xmonad-contrib", "ghc-xmonad-contrib-devel"),
    ("python-pyxdg", "python3-pyxdg"),
    // What setups list, where it's called something else or isn't there.
    ("docker", "moby-engine docker-cli"),
    ("shadow", "shadow-utils"),
    ("fd", "fd-find"),
    ("openssh", "openssh-clients openssh-server"),
    ("p7zip", "7zip"),
    ("python", "python3"),
    ("python-pip", "python3-pip"),
    ("python-gobject", "python3-gobject"),
    ("python-numpy", "python3-numpy"),
    ("go", "golang"),
    ("rust", "rust cargo"),
    ("jdk-openjdk", "java-latest-openjdk-devel"),
    ("libreoffice-fresh", "libreoffice"),
    ("libreoffice-still", "libreoffice"),
    ("imagemagick", "ImageMagick"),
    ("librsvg", "librsvg2-tools"),
    ("xorg-xcursorgen", "xcursorgen"),
    ("sof-firmware", "alsa-sof-firmware"),
    ("noto-fonts-cjk", "google-noto-sans-cjk-vf-fonts"),
    ("ttf-liberation", "liberation-fonts"),
    ("ttf-roboto", "google-roboto-fonts"),
    ("ttf-opensans", "open-sans-fonts"),
    ("ttf-nunito", "vernnobile-nunito-fonts"),
    ("ttf-jetbrains-mono", "jetbrains-mono-fonts"),
    ("ttf-fira-code", "fira-code-fonts"),
    ("inter-font", "rsms-inter-fonts"),
    ("adw-gtk-theme", "adw-gtk3-theme"),
    ("starship", NOT_THERE),
    ("hyprpicker", NOT_THERE),
    ("ttf-jetbrains-mono-nerd", NOT_THERE),
    ("ttf-firacode-nerd", NOT_THERE),
    ("ttf-nerd-fonts-symbols", NOT_THERE),
    ("capitaine-cursors", NOT_THERE),
    ("tela-circle-icon-theme-red", NOT_THERE),
    // Windows apps.
    ("wine-gecko", "mingw64-wine-gecko mingw32-wine-gecko"),
    ("iproute2", "iproute"),
    ("openbsd-netcat", "netcat"),
    ("qemu-full", "qemu-kvm qemu-img edk2-ovmf"),
];

/// openSUSE Tumbleweed's.
const OPENSUSE: &[(&str, &str)] = &[
    ("print-manager", "plasma6-print-manager"),
    // With what opens it with the login password, or the first login asks for one.
    ("gnome-keyring", "gnome-keyring gnome-keyring-pam"),
    // The system.
    ("linux", "kernel-default"),
    ("linux-headers", "kernel-default-devel"),
    ("linux-firmware", "kernel-firmware-all sof-firmware"),
    ("intel-ucode", "ucode-intel"),
    ("amd-ucode", "ucode-amd"),
    ("btrfs-progs", "btrfsprogs"),
    ("networkmanager", "NetworkManager"),
    ("sbctl", "sbctl openssl bsdtar"),
    ("gnupg", "gpg2"),
    ("mokutil", "mokutil"),
    ("base-devel", "gcc gcc-c++ make patch"),
    ("git", "git-core"),
    ("grub", "grub2 grub2-common"),
    // Every desktop's.
    ("pipewire-pulse", "pipewire-pulseaudio"),
    ("bluez-utils", "bluez"),
    ("noto-fonts", "google-noto-sans-fonts google-noto-sans-mono-fonts google-noto-serif-fonts"),
    ("noto-fonts-emoji", "google-noto-coloremoji-fonts"),
    ("ttf-dejavu", "dejavu-fonts"),
    ("mesa", "Mesa Mesa-dri Mesa-libEGL1 Mesa-libGL1 libgbm1 Mesa-libva"),
    ("vulkan-icd-loader", "libvulkan1"),
    ("vulkan-swrast", "libvulkan_lvp"),
    ("vulkan-intel", "libvulkan_intel"),
    ("vulkan-radeon", "libvulkan_radeon"),
    ("vulkan-nouveau", "libvulkan_nouveau"),
    ("xorg-server", "xorg-x11-server xf86-input-libinput"),
    ("xorg-xinit", "xinit"),
    ("xorg-xwayland", "xwayland"),
    ("wl-clip-persist", NOT_THERE),
    ("libinput-gestures", NOT_THERE),
    // Login screens.
    ("greetd-tuigreet", "tuigreet"),
    ("ly", NOT_THERE),
    // Desktops, by recipe.
    ("plasma-meta", "plasma6-desktop plasma6-workspace plasma6-session plasma6-nm plasma6-pa powerdevil6 bluedevil6 kscreen6 pam_kwallet6"),
    ("xfce4", "xfce4-session xfce4-panel xfwm4 xfdesktop xfce4-settings xfce4-appfinder thunar"),
    ("xfce4-goodies", "xfce4-notifyd xfce4-power-manager xfce4-pulseaudio-plugin xfce4-screenshooter xfce4-taskmanager"),
    ("mate", "mate-desktop mate-session-manager mate-panel mate-control-center marco caja mate-settings-daemon mate-menus mate-notification-daemon"),
    ("mate-extra", "mate-terminal mate-applets mate-media mate-screensaver mate-power-manager mate-screenshot mate-search-tool"),
    ("lxqt", "lxqt-session lxqt-panel lxqt-config lxqt-themes lxqt-runner lxqt-notificationd lxqt-powermanagement pcmanfm-qt"),
    // Each part has its own.
    ("cinnamon-translations", "cinnamon-lang cinnamon-session-lang cinnamon-settings-daemon-lang cinnamon-screensaver-lang nemo-lang"),
    ("lxde", "lxsession lxde-common lxpanel lxterminal openbox pcmanfm"),
    ("cosmic-terminal", "cosmic-term"),
    ("plasma-systemmonitor", "plasma6-systemmonitor"),
    ("network-manager-applet", "NetworkManager-applet"),
    ("qtile", NOT_THERE),
    ("breeze-icons", "kf6-breeze-icons"),
    ("deepin", NOT_THERE),
    ("river", NOT_THERE),
    ("tint2", NOT_THERE),
    ("i3-wm", "i3"),
    ("qt5-wayland", "libqt5-qtwayland"),
    ("qt6-wayland", "qt6-wayland"),
    // What QML imports is apart from the libraries.
    ("qt6-declarative", "qt6-declarative-imports"),
    ("qt6-multimedia", "qt6-multimedia-imports"),
    ("qt6-5compat", "qt6-qt5compat-imports"),
    ("xmonad-contrib", "ghc-xmonad-contrib"),
    ("python-pyxdg", "python3-pyxdg"),
    // What setups list, where it's called something else or isn't there.
    ("firefox", "MozillaFirefox"),
    ("thunderbird", "MozillaThunderbird"),
    ("p7zip", "7zip"),
    ("python", "python3"),
    ("python-pip", "python3-pip"),
    ("python-gobject", "python3-gobject"),
    ("python-numpy", "python3-numpy"),
    ("rust", "rust cargo"),
    ("libreoffice-fresh", "libreoffice"),
    ("libreoffice-still", "libreoffice"),
    ("imagemagick", "ImageMagick"),
    ("librsvg", "rsvg-convert"),
    ("libnotify", "libnotify-tools"),
    ("xorg-xcursorgen", "xcursorgen"),
    ("kdeplasma-addons", "kdeplasma6-addons"),
    ("breeze-gtk", "gtk3-metatheme-breeze6"),
    ("kvantum", "kvantum-qt6"),
    ("noto-fonts-cjk", "google-noto-sans-cjk-fonts"),
    ("ttf-roboto", "google-roboto-fonts"),
    ("ttf-liberation", "liberation-fonts"),
    ("ttf-opensans", "google-opensans-fonts"),
    ("ttf-jetbrains-mono", "jetbrains-mono-fonts"),
    ("ttf-fira-code", "fira-code-fonts"),
    ("inter-font", "inter-fonts"),
    ("adw-gtk-theme", NOT_THERE),
    ("ttf-nunito", NOT_THERE),
    ("ttf-jetbrains-mono-nerd", NOT_THERE),
    ("ttf-firacode-nerd", NOT_THERE),
    ("ttf-nerd-fonts-symbols", NOT_THERE),
    ("capitaine-cursors", NOT_THERE),
    ("tela-circle-icon-theme-red", NOT_THERE),
    // Windows apps.
    ("openbsd-netcat", "netcat-openbsd"),
    ("qemu-full", "qemu-x86 qemu-tools qemu-ovmf-x86_64"),
    // Its kernel can't run it either.
    ("waydroid", NOT_THERE),
];

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(rest: &str) -> Result<Manifest> {
        Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0"{rest}}}"#))
    }

    #[test]
    fn another_release_is_written_down() {
        assert_eq!(Base::Debian.as_written("trixie"), serde_json::json!("debian"));
        let sid = Base::Debian.as_written("sid");
        let read: Spec = serde_json::from_value(sid).unwrap();
        assert_eq!((read.distro, read.suite.as_deref()), (Base::Debian, Some("sid")));
        assert_eq!((read.title(), Spec { suite: None, ..read }.title()), ("Debian sid".into(), "Debian 13".into()));
    }

    #[test]
    fn a_system_is_known_by_what_only_its_distro_has() {
        let dir = std::env::temp_dir().join(format!("manifest-base-{}", std::process::id()));
        let at = |name: &str, files: &[&str]| {
            let root = dir.join(name);
            for file in files {
                let file = root.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, "").unwrap();
            }
            Base::at(&root)
        };
        // Up to 44, from 45 on, and one the engine set up.
        assert_eq!(at("44", &["usr/lib/fedora-release", "etc/yum.repos.d/fedora.repo"]), Base::Fedora);
        assert_eq!(at("45", &["usr/lib/fedora-release", "usr/share/dnf5/repos.d/fedora.repo"]), Base::Fedora);
        let both = ["usr/lib/fedora-release", "usr/share/dnf5/repos.d/fedora.repo", "etc/yum.repos.d/fedora.repo"];
        assert_eq!(at("ours", &both), Base::Fedora);
        // Arch with dnf, for a stratum or to build a Fedora, and dpkg.
        let arch = ["etc/pacman.conf", "etc/yum.repos.d/fedora.repo", "usr/share/dnf5/repos.d/fedora.repo", "var/lib/dpkg/status"];
        assert_eq!(at("arch", &arch), Base::Arch);
        assert_eq!(at("debian", &["var/lib/dpkg/info/base-files.list"]), Base::Debian);
        assert_eq!(at("ubuntu", &["var/lib/dpkg/info/base-files.list", "etc/dpkg/origins/ubuntu"]), Base::Ubuntu);
        assert_eq!(at("opensuse", &["usr/lib/zypp/x", "etc/zypp/repos.d/x"]), Base::OpenSuse);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_manifest_says_what_its_system_is_built_on() {
        assert_eq!(manifest("").unwrap().base.distro, Base::Arch);
        assert_eq!(manifest(r#","base":"arch""#).unwrap().base.distro, Base::Arch);
        assert_eq!(manifest(r#","base":"Debian""#).unwrap().base, Spec { distro: Base::Debian, suite: None, mirror: None });
        let full = manifest(r#","base":{"distro":"debian","suite":"forky"}"#).unwrap().base;
        assert_eq!((full.distro, full.suite.as_deref()), (Base::Debian, Some("forky")));
        let e = format!("{:#}", manifest(r#","base":"gentoo""#).unwrap_err());
        assert!(e.contains("`gentoo`") && e.contains("arch, debian, ubuntu, fedora, opensuse"), "{e}");
        assert!(manifest(r#","base":{"distro":"debian","release":"13"}"#).is_err());
        // The EFI partition is where the base wants it, unless the manifest says.
        let esp = |rest: &str| manifest(rest).unwrap().boot.unwrap().esp;
        assert_eq!(esp(r#","boot":{"loader":"grub"}"#), "/boot");
        assert_eq!(esp(r#","base":"debian","boot":{"loader":"grub"}"#), "/boot/efi");
        assert_eq!(esp(r#","base":"debian","boot":{"loader":"grub","esp":"/efi"}"#), "/efi");
    }

    #[test]
    fn what_only_works_on_arch_is_said_before_an_install() {
        let on = |rest: &str| check(&manifest(&format!(r#","base":"debian"{rest}"#)).unwrap()).map_err(|e| e.to_string());
        assert_eq!(on(""), Ok(()));
        assert_eq!(on(r#","system":{"kernel":"linux","nvidia":"auto"}"#), Ok(()));
        let e = on(r#","system":{"kernel":"cachy"},"repos":{"multilib":true}"#).unwrap_err();
        assert!(e.contains("system.kernel") && e.contains("multilib") && !e.contains("android"), "{e}");
        assert!(on(r#","boot":{"loader":"grub","esp":"/boot"}"#).unwrap_err().contains("/boot/efi"));
        assert_eq!(on(r#","repos":{"snapshot":"2026-12-01"}"#), Ok(()));
        assert!(check(&manifest(r#","base":"fedora","repos":{"snapshot":"2026-12-01"}"#).unwrap()).is_err());
        assert!(check(&manifest(r#","base":{"distro":"fedora","suite":"45"}"#).unwrap()).is_ok());
        assert!(check(&manifest(r#","base":{"distro":"fedora","suite":"rawhide"}"#).unwrap()).is_err());
        assert!(check(&manifest(r#","base":{"distro":"arch","suite":"x"}"#).unwrap()).is_err());
        assert!(check(&manifest(r#","base":{"distro":"debian","suite":"a b"}"#).unwrap()).is_err());
        assert!(check(&manifest(r#","base":{"distro":"debian","mirror":"ftp"}"#).unwrap()).is_err());
    }

    #[test]
    fn android_is_refused_only_where_it_cant_run() {
        let on = |base: &str, rest: &str| check(&manifest(&format!(r#","base":{base},{rest}"#)).unwrap()).map_err(|e| e.to_string());
        let both = r#""android":{},"windows":{"apps":[{"name":"7-Zip"}],"vm":{}}"#;
        for base in [r#""arch""#, r#""debian""#, r#""ubuntu""#, r#""fedora""#, r#"{"distro":"debian","suite":"sid"}"#] {
            assert_eq!(on(base, both), Ok(()), "{base}");
        }
        assert_eq!(on(r#""opensuse""#, r#""windows":{"apps":[{"name":"7-Zip"}],"vm":{}}"#), Ok(()));
        let e = on(r#""opensuse""#, both).unwrap_err();
        assert!(e.contains("`android`") && e.contains("binder") && e.contains("Leave `android` out"), "{e}");
        assert!(on(r#"{"distro":"debian","suite":"bookworm"}"#, both).unwrap_err().contains("`trixie`"));
    }

    #[test]
    fn a_job_has_one_name_and_each_base_its_packages() {
        assert_eq!(Base::Arch.need(&["linux", "mesa"]).unwrap(), ["linux", "mesa"]);
        assert_eq!(Base::Debian.need(&["linux", "git"]).unwrap(), ["linux-image-amd64", "git"]);
        assert_eq!(Base::Debian.need(&["vulkan-intel", "vulkan-swrast"]).unwrap(), ["mesa-vulkan-drivers"]);
        assert_eq!(Base::Ubuntu.need(&["linux", "gdm"]).unwrap(), ["linux-image-generic", "gdm3"]);
        assert!(Base::Debian.need(&["hyprland"]).unwrap_err().to_string().contains("no `hyprland`"));
        for names in [DEBIAN, UBUNTU, FEDORA, OPENSUSE] {
            for (i, (arch, here)) in names.iter().enumerate() {
                assert!(!here.trim().is_empty(), "{arch}");
                assert!(names[..i].iter().all(|(other, _)| other != arch), "{arch} is there twice");
            }
        }
    }

    /// Every name the engine can ask a base for is one it has. Looks at a list of
    /// `Package: ` and `Provides: ` lines, made from the distro's package lists:
    ///
    /// `ON=debian NAMES=names.txt cargo test -- --ignored the_base_has_them_all`
    #[test]
    #[ignore = "needs the distro's package lists"]
    fn the_base_has_them_all() {
        let base = std::env::var("ON").unwrap();
        let base = *ALL.iter().find(|b| b.key() == base).unwrap();
        let list = std::fs::read_to_string(std::env::var("NAMES").unwrap()).unwrap();
        let mut there = std::collections::HashSet::new();
        for line in list.lines() {
            if let Some(names) = line.strip_prefix("Package: ").or(line.strip_prefix("Provides: ")) {
                there.extend(names.split(',').filter_map(|n| n.split_whitespace().next()));
            }
        }
        let mut asked: Vec<String> = match base {
            Base::Arch => &[][..],
            Base::Debian | Base::Ubuntu => crate::apt::BASE_PACKAGES,
            Base::Fedora => crate::dnf::BASE_PACKAGES,
            Base::OpenSuse => crate::zypp::BASE_PACKAGES,
        }
        .iter()
        .map(|p| p.to_string())
        .collect();
        asked.extend(base.names().filter(|(_, d)| *d != NOT_THERE).flat_map(|(_, d)| d.split_whitespace()).map(String::from));
        let blocks = crate::windows::packages(base).into_iter().chain(crate::winapps::BACKENDS.iter().flat_map(|b| crate::winapps::packages(b)));
        asked.extend(base.need(&blocks.collect::<Vec<_>>()).unwrap());
        for r in crate::desktop::catalog() {
            // All that an install asks for, printing and the login screen included.
            let raw = format!(r#"{{"schema_version":"1.0.0","base":"{}","desktop":"{}"}}"#, base.key(), r.key);
            let m = crate::load::load(&raw, &serde_json::Map::new(), false).unwrap().manifest;
            match crate::install::packages(&m) {
                Ok((packages, _)) => asked.extend(packages),
                Err(e) => println!("{}: {e}", r.key),
            }
        }
        dedup(&mut asked);
        let missing: Vec<&String> = asked.iter().filter(|n| !there.contains(n.as_str())).collect();
        assert!(missing.is_empty(), "{} doesn't have {missing:?}", base.name());
    }
}
