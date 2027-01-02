# manifest

> *Declare it. Share it. Deploy it.*

Declare a complete Linux system — packages, kernel, repos, services, dotfiles,
theme, and pre/post hooks — in a single `manifest.json`, and reproduce it
exactly on any machine with one command.

```bash
manifest install ./my-setup.json
```

`manifest` is the engine: it makes the running system (or a mounted root) match
a manifest. It doesn't partition disks or install operating systems — that's
[Manifest OS](https://github.com/thanthal1/manifest-os), a separate project built on this one,
whose installer bootstraps a base system and then runs `manifest install`
inside it.

## Status

A system is built on **Arch**, **Debian**, **Ubuntu**, **Fedora** or **openSUSE**:
the manifest's [`base`](#the-distribution-underneath-base) says which, and pacman, apt,
dnf or zypper does the work. The manifest lifecycle (`export` / `diff` / `sync` / `history` /
`rollback`) works on all of them. Some things only work on Arch yet (the AUR,
CachyOS, kernel switching, NVIDIA's own driver, Android and Windows
apps). A manifest that asks for one on another base is refused before anything
is changed.

Beyond the host's own packages, a manifest can also declare **foreign
software**: a `strata` block runs **Debian/Ubuntu/Fedora/Alpine** apps beside
the host's, an `android` block runs **Android apps via Waydroid**, and a
`windows` block runs **Windows apps** under Wine or Proton or, for what those can't run, in
a Windows VM whose apps show up as ordinary windows. All of them launch from your
normal menu. See [Foreign software](#foreign-software-run-non-arch-apps) below
and [HANDOFF.md](https://github.com/thanthal1/manifest-os/blob/main/HANDOFF.md) for the full map and what's verified.

Every package change also snapshots the exact package versions, so a bad update
is one `manifest restore-versions` away from undone
([History, rollback and package versions](#history-rollback-and-package-versions)).

The core install flow:

| Step | What it does |
|------|--------------|
| Enable repos | multilib / CachyOS (CachyOS implied by `kernel: "cachy"`) / any signed one |
| Bootstrap paru | the one hardcoded AUR helper |
| `pre_install` hooks | author shell, run first |
| Install packages | one `paru -S` for official + AUR + kernel |
| Dotfiles | `git clone` + per-file placement (one repo or a list) |
| Enable services | systemd system + user units |
| `post_install` hooks | author shell, run last |

> Setting up the disk is **not** the manifest's job. It can say what kind of disk
> a system is on ([The disk](#the-disk)), but no apply changes one: partitioning and formatting belong to [Manifest OS's installer](https://github.com/thanthal1/manifest-os#the-installer-and-the-iso).

## Contents

- [A manifest at a glance](#a-manifest-at-a-glance): every top-level field
- Setting up the system: [The distribution underneath](#the-distribution-underneath-base) ·
  [Bootloader](#bootloader) ·
  [Dotfiles](#dotfiles) · [Declarative config](#declarative-config-instead-of-hooks) ·
  [Theme, wallpaper and keybindings](#theme-wallpaper-and-keybindings) ·
  [System basics](#system-basics) · [The disk](#the-disk) · [Kernels](#kernels-always-one-switchable) ·
  [NVIDIA cards](#nvidia-cards) ·
  [Desktops](#desktops-one-field-full-setup)
- Making it adapt: [Adaptive manifests](#adaptive-manifests-variables-conditions-machine-detection) ·
  [Display scaling & settings app](#display-scaling--settings-app) ·
  [Login screen](#login-screen) · [Branding](#branding) ·
  [Bedrock Linux](#bedrock-linux) · [Touchpad gestures](#touchpad-gestures) ·
  [Plugins](#plugins-new-blocks-without-bloating-the-core)
- Beyond the base: [Foreign software](#foreign-software-run-non-arch-apps)
  (strata, Android, [Windows apps](#windows-apps)) ·
  [Missing commands and foreign files](#missing-commands-and-foreign-files)
- Done for you: [Hardware fixes](#hardware-fixes-automatic)
- Living with it: [A manifest on GitHub](#a-manifest-on-github) ·
  [Packages of one day](#packages-of-one-day) ·
  [History, rollback and package versions](#history-rollback-and-package-versions) ·
  [Commands](#commands)
- Getting it: [Try it](#try-it-safely-anywhere) · [Manifest OS](#manifest-os)

## A manifest at a glance

A manifest is one JSON file. Only `schema_version` is required; everything
else is optional and opt-in by presence.

```json
{
  "schema_version": "1.0.0",
  "meta": { "name": "my-setup", "author": "you", "description": "…", "tags": ["niri"], "version": "1.0" },
  "desktop": "niri",
  "repos": { "multilib": true },
  "packages": ["firefox", "neovim", "ripgrep"],
  "services": { "system": ["bluetooth.service"], "user": ["pipewire.service"] }
}
```

- **`meta`**: name, author, description, tags, version, and `license`
  (`free`/`paid`, catalog metadata the installer ignores).
- **`packages`**: official and AUR names together, installed in one `paru -S`.
- **`repos`**: `multilib`, `cachyos` (implied by `kernel: "cachy"`), and
  `cachy_optimized_packages`. Without that last one, CachyOS's optimized
  builds of Arch's packages aren't used. The kernel comes from its plain
  repository, and so do the few dozen of Arch's packages that CachyOS changes,
  such as `mesa`, `linux-firmware` and `pacman`. The rest is Arch's.
  `custom` adds any other signed repository:

  ```json
  "repos": { "custom": [{
    "name": "mine", "server": "https://example.org/repo/$arch",
    "key": "-----BEGIN PGP PUBLIC KEY BLOCK-----\n…"
  }] }
  ```

  `key` is the public key its packages are signed with, as `gpg --armor
  --export` prints it. It's required, because packages run as root. These
  repositories come after Arch's, so they add packages and never replace
  Arch's. Take one out of the manifest and the next sync removes it, and stops
  trusting its key.

  Every package has to be signed. If the list of packages is signed as well,
  that's checked too, except on a GitHub release, which can serve a new list
  with the old signature for a minute after an upload.

  `snapshot` keeps the packages at those of a day, and `rolling` names the ones
  that stay at their newest all the same; see
  [Packages of one day](#packages-of-one-day).
- **`services`**: systemd units to enable, `system` and `user`.

Every top-level field:

| Field | What it does | Section |
|---|---|---|
| `schema_version`, `meta` | version (required) and catalog metadata | above |
| `packages`, `repos`, `services` | packages ([from any distro](#packages-from-another-distro)), extra repos, units to enable | above |
| `system` | hostname, locale, timezone, keyboard layout, console keymap, kernel | [System basics](#system-basics) |
| `boot` | bootloader (systemd-boot or GRUB) | [Bootloader](#bootloader) |
| `desktop`, `display_manager` | a whole desktop from one name | [Desktops](#desktops-one-field-full-setup) |
| `dotfiles` | git repos placed into `$HOME` file by file | [Dotfiles](#dotfiles) |
| `users`, `files`, `snippets`, `flatpak`, `defaults` | accounts, whole files, fragments of files, Flatpak apps, default apps | [Declarative config](#declarative-config-instead-of-hooks) |
| `theme`, `wallpaper`, `keybindings` | one look and one set of shortcuts on any desktop | [Theme, wallpaper and keybindings](#theme-wallpaper-and-keybindings) |
| `network` | Wi-Fi networks to join | [Wi-Fi](#wi-fi) |
| `disk` | what kind of disk it's on: a wish to an installer, and then a record | [The disk](#the-disk) |
| `variables`, `survey`, `detect`, `conditional`, `conditional_packages` | adapt to the machine and the person | [Adaptive manifests](#adaptive-manifests-variables-conditions-machine-detection) |
| `display`, `settings` | HiDPI scale, and a settings panel after install | [Display scaling](#display-scaling--settings-app) |
| `login` | the login screen | [Login screen](#login-screen) |
| `branding` | the system's name and logo | [Branding](#branding) |
| `follow` | the repository it comes from, and what to do when it changes there | [A manifest on GitHub](#a-manifest-on-github) |
| `bedrock` | Bedrock Linux's own settings | [Bedrock Linux](#bedrock-linux) |
| `gestures` | touchpad gestures | [Touchpad gestures](#touchpad-gestures) |
| `strata`, `android`, `windows` | Debian/Fedora/…, Android and Windows apps | [Foreign software](#foreign-software-run-non-arch-apps) |
| `plugins` (and any block a plugin defines) | new blocks such as `docker`, `tailscale` | [Plugins](#plugins-new-blocks-without-bloating-the-core) |
| `pre_install`, `post_install` | shell hooks, the escape hatch | [Declarative config](#declarative-config-instead-of-hooks) |

## The distribution underneath (`base`)

```json
"base": "debian"
"base": { "distro": "debian", "suite": "trixie", "mirror": "https://deb.debian.org/debian" }
"base": { "distro": "fedora", "suite": "45" }
```

`base` is the distro the kernel, the init system and the plain `packages` come
from. Left out, it's Arch. It's chosen when a system is installed, by
[Manifest OS](https://github.com/thanthal1/manifest-os), and stays: a manifest
for another base is refused. Packages from any other distro still fit beside it,
[with its name in front](#packages-from-another-distro).

**Share a setup without a `base`** and it can go on any of them. It's written with
Arch's names, and whoever installs it picks the base: an installer, or
`manifest port setup.json --to debian`, then writes one that says the same there.

- Packages get the names that distro has for them: `firefox` is `firefox-esr` on
  Debian, `docker` is `moby-engine` on Fedora.
- One it doesn't have comes from Arch, as `arch:starship`. A small Arch goes beside
  the system for those, about 1 GB. It's built from Arch's own bootstrap archive,
  with its signature checked.
- What only Arch can do is left out, and said: another kernel, 32-bit packages,
  CachyOS's repositories.
- What's under `conditional` for a base by its name stays as it is, for what the
  engine can't know.

It's refused where the desktop isn't there at all, for `android` on openSUSE, and for
hooks that run `pacman`. A setup that only works on one base says so with `base`, `"arch"`
included, and then it isn't moved. `manifest describe` has how a setup does on each
base, under `bases`. A setup that a system [follows](#a-manifest-on-github) goes through the
same each time it changes.

| | Arch | Debian | Ubuntu | Fedora | openSUSE |
|---|---|---|---|---|---|
| Packages | pacman, and the AUR through paru | apt | apt | dnf | zypper |
| Release (`suite`) unless it says another | none, it rolls | `trixie` (13); `sid` rolls | `resolute` (26.04) | `45` | `tumbleweed`, which rolls. Leap doesn't work yet |
| `repos.snapshot` (packages of one day) | yes | yes | yes | no: Fedora keeps no archive by day | no: openSUSE keeps only the last few weeks |
| `manifest restore-versions` | yes | yes | yes | yes | yes, for those weeks |
| Restore points | yes | yes | yes | yes | yes |
| `system.kernel` | all | its own | its own | its own | its own |
| `system.nvidia` | NVIDIA's or nouveau | nouveau | nouveau | nouveau | nouveau |
| `boot.secure_boot` | yes | with systemd-boot | with systemd-boot | with systemd-boot | with systemd-boot |
| `windows` | yes | yes | yes | yes | yes |
| `android` | yes | yes, from 13 on | yes | yes | no: its kernel lacks binder |
| `repos.multilib`, `repos.cachyos` | yes | not yet | not yet | not yet | not yet |

**With a `base`, `packages` has the names that base gives them**: `network-manager` on
Debian is `networkmanager` on Arch and `NetworkManager` on Fedora and openSUSE. What
should differ from base to base goes under `conditional`:

```json
"conditional": [
  { "when": { "base": "arch" },   "packages": ["networkmanager"] },
  { "when": { "base": "debian" }, "packages": ["network-manager"] }
]
```

Everything else says the same on each. A `desktop`, printing, compressed swap or
restore points bring the base's own packages, whatever those are called there. A
few desktops aren't on every base: Debian has no Hyprland, niri, river, COSMIC or
Deepin, Ubuntu the same (its Hyprland is too old for settings in Lua), Fedora no Hyprland or Deepin, and openSUSE
no river or Deepin. The group
that administers the system is `wheel` in a manifest on every base, whatever the
base calls it. A repository of `repos.custom`
says which base it's for (`"base": "debian"`), and is passed over on another.

## Bootloader

A `boot` block installs and configures the bootloader so a non-default kernel
actually boots. UEFI/BIOS is auto-detected; the root device and CPU microcode
are resolved automatically.

```json
"boot": {
  "loader": "systemd-boot",      // or "grub"
  "cmdline": ["quiet", "splash"],
  "timeout": 4,
  "other_systems": true,         // GRUB: list Windows and other Linuxes too
  "secure_boot": true            // start with Secure Boot on
}
```

- **systemd-boot** (UEFI): `bootctl install`, writes `loader.conf` + a
  per-kernel entry with `root=PARTUUID=…` and the microcode initrd.
- **grub** (UEFI or BIOS): sets `/etc/default/grub`, runs `grub-install` for the
  detected firmware, then `grub-mkconfig`. On UEFI it's also the fallback
  loader (`EFI/BOOT/BOOTX64.EFI`), so the disk boots in another computer or
  after the firmware loses its settings. Another system's fallback on a shared
  EFI partition is left alone.
- **`timeout`**: how many seconds the menu waits. Left out, it's 1, or longer when
  there's another system to pick: 5 with GRUB, 3 with systemd-boot. With
  systemd-boot, holding Space while the computer starts opens the menu too.
- **`other_systems`** (grub): finds the other systems on this computer with
  `os-prober` and lists them in the menu, which then waits at least 5 seconds.
  `false` stops listing them. systemd-boot lists only what shares its own EFI
  partition, so there it's noted and does nothing. With Windows, see
  `hardware_clock` under [System basics](#system-basics). On UEFI, GRUB 2.16
  also lists the firmware's own entries as “(EFI BootNext)”: starting Windows
  that way leaves GRUB out of what BitLocker measures, so it's the one to use
  if BitLocker asks for its recovery key.

- **`secure_boot`** (UEFI, either loader): the system starts with Secure Boot on,
  beside Windows or alone. See [Secure Boot](#secure-boot).

### Secure Boot

`"secure_boot": true` works with Secure Boot on or off, so it can be set first
and Secure Boot switched on later. It changes none of the firmware's own keys.

At the next start a blue screen asks, once, whether to trust this system's key.
Choose “Enroll MOK”, “Continue”, “Yes”, and type the code the install or sync
showed. `manifest secure-boot` shows it again and says how things stand;
`manifest secure-boot enroll` asks again. If the computer ever says
“Verification failed”, choose “Enroll key from disk”, then `EFI`, `ManifestOS`,
`secure-boot.cer`.

How it works: the firmware starts **shim**, a small loader signed by Microsoft,
which starts what's signed with the key you approved. The key is made on your
computer by [sbctl](https://github.com/Foxboron/sbctl), which signs the boot
loader and the kernels, or by openssl and sbsign on a base without sbctl. Shim is Debian's build, pinned by checksum: Arch has no
signed one, and it needs nothing else from Debian. New kernels are signed as they
arrive: the base's own right away, those of any other distribution on Bedrock
Linux by a service that watches where they start from.

- Some computers have a firmware setting for this: “Allow Microsoft 3rd party
  UEFI CA”. It has to be on, or shim itself doesn't start.
- To stop using it, turn Secure Boot off in the firmware first. With it on, a
  manifest whose `boot` doesn't have `secure_boot` is refused, because the
  computer wouldn't start again.
- The initramfs and the boot menu's settings aren't checked, as in most
  distributions. Encrypt the disk if someone else can get at the computer.
- A GRUB update doesn't change the signed copy. Run `manifest sync` after one:
  Windows updates can stop old versions of GRUB from starting.

Opt-in by presence — omit `boot` and the installer leaves the bootloader alone.
This step is designed for the ISO's chroot context and must be tested in a VM.

## Dotfiles

```json
"dotfiles": {
  "source": "https://github.com/you/dotfiles",
  "branch": "main",
  "method": "symlink"            // or "copy"
}
```

The repo is treated as a mirror of `$HOME` and placed **per file** — a repo's
`.config/nvim/init.lua` lands at `~/.config/nvim/init.lua` without replacing the
whole `~/.config`. `symlink` links each file back to a persistent clone (so
editing the repo updates the live config); `copy` copies them. `.git`, README
and LICENSE are skipped.

**`subdir` / `into`** retarget where files are read from and written to, for
repos that don't mirror `$HOME`. `subdir:"config", into:"~/.config"` maps
`<repo>/config/*` → `~/.config/*`.

**`dotfiles` may also be a list** — map several repo directories (or several
repos) to different targets in one manifest. Each unique repo is cloned only
once, even when mapped multiple times:

```json
"dotfiles": [
  { "source": "https://github.com/JaKooLit/Hyprland-Dots", "subdir": "config",       "into": "~/.config",            "method": "copy" },
  { "source": "https://github.com/JaKooLit/Hyprland-Dots", "subdir": "assets/.icons", "into": "~/.icons",             "method": "copy" },
  { "source": "https://github.com/JaKooLit/Wallpaper-Bank", "subdir": "wallpapers",   "into": "~/Pictures/wallpapers", "method": "copy" }
]
```

## Declarative config (instead of hooks)

The manifest prefers **declared state** over shell. Common things that would
otherwise be `post_install` commands have first-class blocks the CLI executes:

```json
"users": [
  { "name": "matt", "groups": ["wheel","video"], "shell": "/bin/zsh", "sudo": true }
],
"files": [
  { "path": "/etc/sysctl.d/99-swappiness.conf", "content": "vm.swappiness=10\n", "mode": "644" },
  { "path": "~/.config/foo/bar.conf", "content": "..." }
],
"flatpak": {
  "apps": ["com.visualstudio.code"]
},
"defaults": {
  "browser": "firefox.desktop",
  "images": "org.gnome.Loupe.desktop"
}
```

- **`users`** — creates accounts (idempotent), sets groups/shell, drops a
  validated `/etc/sudoers.d` file for `sudo: true`, and sets `password` via
  `chpasswd` over stdin (never logged; prefer a survey `secret`). It's a first
  password: an account that has one keeps it.
  `full_name` is shown on the login screen. `locked: true` locks the
  password instead (`usermod -L`). `{ "name": "root", "locked": true }`
  needs a `sudo` user beside it, and lets rescue and emergency mode open a
  root shell without the password nobody has.
- **`files`** — writes a file verbatim: `~/...` in the main user's home and
  owned by them, absolute paths as root, creating parent dirs and applying `mode`/`owner`. Replaces
  `mkdir`/`echo >`/`cat >` hooks. `source` fetches the content from a URL or
  a local path instead of inlining it, and `when` writes the file only on
  matching machines (see [Adaptive manifests](#adaptive-manifests-variables-conditions-machine-detection)).
- **`snippets`** — insert a fragment into an existing file instead of owning
  all of it (below).
- **`flatpak`** — installs Flatpak if needed, adds `remotes` such as Flathub,
  and installs or updates the declared `apps`.
- **`defaults`** — writes the primary user's `mimeapps.list` without needing a
  desktop session. `browser`, `files` (folders), `images`, `video`, `audio`,
  `pdf`, `text` and `archives` each cover their usual MIME types, and `mime`
  maps any other type to a desktop file
  (`"application/epub+zip": "org.gnome.Papers.desktop"`).

### Wi-Fi

```json
"network": {
  "wifi": [
    { "ssid": "Home", "password": "correct horse battery" },
    { "ssid": "Library", "open": true },
    { "ssid": "Attic", "password": "you can't see me", "hidden": true }
  ]
}
```

The system joins these by itself when they're in range. `password` is what you'd
type (8 to 63 characters), or the network's key as 64 hex digits. WPA2 and WPA3
networks both work. Enterprise networks, with a username, can't be described yet.

- They're written as root-only files for NetworkManager, or for iwd if that's what
  the setup uses. A setup with neither gets NetworkManager.
- **The password isn't kept** in the recorded manifest. An entry without one leaves
  what the system already knows. That's why a network that has no password has to say
  `"open": true`.
- **The name is kept.** Leave your own networks out of a manifest you share.
- Taking a network out of the manifest doesn't make the system forget it.
  `manifest diff` lists it.

[Manifest OS](https://github.com/thanthal1/manifest-os)'s installer writes the
network you're on into this field.

### The main user

The first entry in `users` is the main user, the person the setup is for. Don't
spell their name out elsewhere, because whoever installs the manifest will
usually pick their own. Use `~/…` for their home in `files` and `snippets`, and
`{{user}}` for their name anywhere:

```json
"post_install": ["sudo -u {{user}} /home/{{user}}/.local/src/thing/install.sh"]
```

With no `users`, both mean whoever runs the manifest.

`{{keyboard}}` is likewise the layout in `system.keyboard`, or the one picked at
install, or else the one the machine already has. Hyprland and
niri take theirs only from their own config, so put it there
(`kb_layout = "{{keyboard}}"`), or a keyboard chosen at install time won't reach
the desktop.

### Snippets: a piece of a file

`files` owns whole files. A snippet drops one fragment into the right place in
a file you otherwise leave alone, like a keybind into your niri config:

```json
"snippets": [
  { "id": "waybar-bind", "path": "~/.config/niri/config.kdl",
    "section": "binds", "content": "Mod+W { spawn \"waybar\"; }" }
]
```

The fragment is wrapped in comment markers carrying its `id`, so re-applying
replaces it in place, never duplicating it. `section` names a brace block
(`binds { … }`) or an INI `[section]`; without one, the fragment is appended.
The comment style follows the file (`//`, `/* */` or `#`), and a missing file
is created.

`pre_install` / `post_install` remain only as an escape hatch for the genuinely
one-off.

## Theme, wallpaper and keybindings

Each environment stores these differently (gsettings, xfconf, KDE's own tools,
plain config files). A manifest says them once, and the engine applies them the
native way for whichever `desktop` it sets up. Settings that only a running
session can write are applied at the next login, once, so you can still change them
afterwards.

```json
"theme": {
  "gtk": "Materia-dark", "icons": "Papirus-Dark",
  "cursor": "Bibata-Modern-Classic", "cursor_size": 24,
  "font": "Noto Sans 11", "monospace_font": "JetBrains Mono 11",
  "dark": true
},
"wallpaper": { "source": "https://example.com/bg.jpg", "mode": "fill" },
"keybindings": [
  { "keys": "SUPER+Enter", "action": "terminal" },
  { "keys": "SUPER+B", "command": "firefox" }
]
```

- **`theme`** selects installed themes by name; put their packages in
  `packages`.
  - It writes the GTK 2/3/4 settings files and the cursor files, which are the
    whole theme under bare window managers.
  - On full desktops it also applies the theme through gsettings, xfconf or
    KDE's tools.
  - On KDE Plasma, `global` applies a global theme first, e.g.
    `"org.kde.breezedark.desktop"`.
  - `sources` lists git URLs for theme assets that aren't packaged. Each is
    cloned and its installer run, by default `sudo sh ./install.sh`; give
    `{ "url": …, "run": … }` to change that.
- **`wallpaper`** is a URL or a path, as a plain string or with a fit `mode`:
  `fill` (default), `fit`, `stretch`, `center` or `tile`.
  - The image is saved under `/usr/share/backgrounds/manifest`, and a small
    `manifest-wallpaper` script applies it at first login on any desktop.
  - Window managers get the daemon they need (swaybg or feh), started by
    [`manifest-session`](#window-managers-manifest-session).
- **`keybindings`** are `+`-joined modifiers (SUPER/CTRL/ALT/SHIFT; WIN and
  META mean SUPER) and a key (a letter, `Enter`, `F5`, `XF86AudioRaiseVolume`…).
  - Give each one either a `command`, used as-is everywhere, or an `action`:
    `terminal`, `browser`, `launcher`, `lock`, `screenshot`, `close_window`,
    `fullscreen`, `volume_up`, `volume_down`, `volume_mute`, `brightness_up` or
    `brightness_down`.
  - An action becomes the desktop's own command (`kitty` on one, `konsole` on
    another).
  - They're written into niri, Hyprland, Sway and i3 configs, KDE's custom
    shortcuts, LXQt's shortcut daemon, and the GNOME, Cinnamon, MATE and Xfce
    settings databases.

## Adaptive manifests (variables, conditions, machine detection)

A manifest can adapt to the machine and to the person installing it, instead of
being a fixed snapshot:

```json
"variables": { "editor": "nvim" },
"survey":  [ { "id": "laptop", "type": "boolean", "label": "Is this a laptop?" } ],
"detect":  { "gpu": "auto", "is_vm": "auto" },
"conditional": [
  { "when": { "gpu": "amd" },    "packages": ["radeontop"] },
  { "when": { "laptop": true },  "packages": ["tlp", "brightnessctl"] }
],
"files": [
  { "path": "~/.config/foo.conf", "content": "editor={{editor}}", "when": { "is_vm": false } }
]
```

- **`variables`** — author-defined values, substituted as `{{name}}` anywhere.
- **`survey`** — questions asked at install; answers become tokens too.
  - Types: `text`, `secret`, `boolean`, `select`, `multiselect`, `number`,
    `path`, `color`.
  - Each question can have a `description`, a `default` (used when unattended)
    and `options`.
  - Optional validation: a `pattern` regex, or `min` / `max`.
  - A `section` puts a question under a heading. A section's questions are
    consecutive.
  - A `when` asks a question only if earlier answers match, written like any
    other `when` (below): `{ "install_gaming": true }`. A question that
    isn't asked takes its
    default and is never required. The survey is checked before anything
    runs: a `when` naming a later question, or a value the question can't
    take, is an error.
  - The system keeps the answers, so [one can be changed later](#changing-an-answer-later).
- **`detect`** — auto-detected facts (`gpu`, `cpu`, `virt`, `is_vm`, `firmware`,
  `scale`, `nvidia_driver`) exposed as tokens. A `when` can also ask `has_desktop`: whether the
  manifest sets up a desktop.
- **`when`** — gate a `conditional` overlay, or any single `files` entry, on
  those facts.
  - `{ "gpu": "nvidia", "is_vm": false }` needs every key to match (AND).
  - `{ "gpu": ["nvidia", "amd"] }` matches any listed value (OR).
  - A `multiselect` answer matches when the value is among those picked:
    `{ "apps": "obs" }`, or `"apps != obs"` when it isn't.
  - The older string form `"gpu != nvidia"` still works.
- **`conditional`** — a slice of manifest applied only when its `when`
  holds. It can carry `packages`, `files`, `services`, `snippets`,
  `keybindings`, `flatpak` and hooks. It can also choose a `desktop` or
  `theme`, but only when the base manifest didn't already set one, and fill in
  what the base says nothing about in [`disk`](#the-disk).
  `conditional_packages` (`{ "if": "gpu == nvidia", "packages": […] }`) is
  the older, packages-only form.

### Changing an answer later

A system's manifest keeps the questions, and your answers beside them in an
`answers` block. The `{{id}}`s stay where the author put them, so changing an answer
changes everything that uses it:

```bash
manifest answers                    # the questions, and what you answered
manifest answers accent=#ff8800     # change one, and do only what that needs
manifest answers wifi_key           # be asked for it, as a secret has to be
manifest answers system.timezone=Asia/Tokyo    # what every install asks can be changed too
```

`--dry-run` shows what it would do, and `manifest rollback` goes back to the answers
from before. Some rules:

- **Secrets aren't kept**: neither a `secret` question's answer, nor one that's a
  user's or a Wi-Fi network's password. What needs one is left as it is on the system, and the engine
  says so, until you give it again.
- **A newer version of the same setup** (by `meta.name`) gets the answers you gave
  before, and only asks what's new. `--answers` goes before them.
- **Edits by hand** keep working. If you change something that was only an answer,
  such as a time zone, `manifest snapshot` changes the answer. Anything else is
  written into the manifest in its place, and the lines you didn't touch keep their
  `{{id}}`s.
- What this machine said, such as `{{gpu}}`, is filled in and isn't a question.

For a front-end, `--json` prints the questions and answers, and `--from FILE` (`-` for
standard input) takes new ones as a JSON object by id. Hand a secret over that way:
anyone on the computer can see a program's arguments.

## Display scaling & settings app

`display.scale` scales the desktop, cursor and lock screen for HiDPI panels; set
it to `"{{scale}}"` to auto-detect from the panel resolution. A manifest can also
expose a **`settings`** block — the same question format as `survey`, but for
changing *after* the install with [`manifest answers`](#changing-an-answer-later),
so a well-authored manifest can double as a settings panel (scale, accent colour,
wallpaper, opacity, …). Manifest OS's System Snapshots shows them with the answers:

```json
"display":  { "scale": "{{scale}}" },
"settings": [ { "id": "scale", "type": "scale", "label": "Display scale", "default": 1.0 } ]
```

The scale reaches GTK and Qt apps through `GDK_SCALE` / `QT_SCALE_FACTOR` and
the cursor size, plus each full desktop's own setting at first login. A
compositor's per-output scale belongs in its own config: use `{{scale}}` there.
Set `"native_scaling": true` to leave scaling entirely to the desktop. KDE
Plasma needs this, because its own scaling stacks on top of the OS's.

## Login screen

The greeter (SDDM on GNOME/KDE/Hyprland, tuigreet on greetd desktops) is themed
by an optional `login` block — omit it for a sensible default, style the bundled
theme, or select a completely different one:

```json
"login": {
  "accent": "{{accent}}",
  "background": "/usr/share/backgrounds/manifest/current",
  "tuigreet_theme": "border=magenta;text=white;prompt=green;time=cyan"
}
```

On greetd, `"greeter_command": "/usr/local/bin/aqua-greeter"` runs another
greeter (one you've installed, like a desktop shell's own login screen) in
place of tuigreet. If its program isn't there once the `post_install` hooks have
run, the engine says so and uses tuigreet, so nobody is left without a login.

`accent`/`panel`/`background`/`font` restyle the bundled SDDM theme;
`"theme": "sugar-candy"` (with the package installed) selects *that* theme and
skips ours entirely — it's a default, never a lock-in. The lock screen
(`hyprlock`/`swaylock`) is a separate, session-level thing you configure as an
ordinary `files` entry.

## Branding

What the installed system calls itself, in `os-release`, on "About" pages, and
in fastfetch. Omit it to leave the base distro's name:

```json
"branding": {
  "name": "My OS",
  "home_url": "https://example.org",
  "logo": "{ }",
  "icon": "https://example.org/logo.svg"
}
```

Only `name` is needed. `id` (what programs see) comes from the name, `id_like`
is `arch`, and without a `version` the system is marked as rolling. `logo` is
text art, which becomes fastfetch's logo for everyone without a fastfetch config
of their own. `icon` is an SVG: a URL, a path, or the SVG itself.

The name goes in `/etc/os-release`, which package upgrades leave alone. On
Bedrock Linux it's also copied over Bedrock's own os-release at each boot,
because that's the one fastfetch reads there.

## Bedrock Linux

On a [Bedrock Linux](https://bedrocklinux.org) system, `bedrock` sets what's in
its `bedrock.conf`, section by section:

```json
"bedrock": {
  "init": { "timeout": 0 }
}
```

That one skips the wait at Bedrock's boot menu: it starts the default init at
once, and still stops to ask if that default can't be started. Keys you don't
mention keep Bedrock's value, and a list becomes a comma-separated one.

The file doesn't exist until a system has been converted to Bedrock. If the
manifest was applied before that, run `sudo manifest bedrock` after the
conversion; it uses the manifest already applied. On any other system the block
does nothing.

## Touchpad gestures

Like `keybindings`, one `gestures` list works across environments — **native
first**, daemon only where needed:

```json
"gestures": [
  { "fingers": 3, "action": "workspace" },
  { "fingers": 4, "direction": "up", "command": "swaync-client -t" }
]
```

A `workspace` swipe uses each compositor's native support (Hyprland's
`workspace_swipe`, niri's built-in swipes) — no extra packages. Anything else
(custom `command`s, or any gesture on Sway/i3/…) is wired through the
**`libinput-gestures`** daemon, which the engine installs, configures
(`~/.config/libinput-gestures.conf` + `input` group + autostart). You don't have
to name it in `packages`.

## Plugins (new blocks without bloating the core)

The core schema stays small; new capabilities grow at the edges. A **plugin**
teaches the manifest a new top-level block — `docker`, `tailscale`, `ollama`,
`k3s`, `steam`, … — by declaring how it *expands* into primitives the engine
already knows (`packages`, `services`, `files`, `repos`, hooks, `conditional`):

```json
"docker":    { "compose": true },
"tailscale": {},
"ollama":    { "webui": true },
"steam":     { "gamemode": true }
```

The engine never learns what "docker" means — plugin blocks are folded into core
fields *before* it parses the manifest. Plugins load from a plugins directory
(bundled ones live in [`plugins/`](plugins)) or, so a shared manifest is fully
self-contained, from the manifest's own inline `plugins: [ … ]` array. Expansion
is pure data — no code runs — so a plugin is as reviewable as any other block,
and the marketplace scanner vets what it expands into. A block that no plugin
claims is an error from `verify` and `install`, so a typo can't pass silently. See
[`plugins/README.md`](plugins/README.md) to write one, and
[`examples/reference/plugins-demo.json`](examples/reference/plugins-demo.json)
for bundled + inline plugins together.

## Foreign software (run non-Arch apps)

Not everything ships for Arch. Two blocks let a manifest pull in software from
elsewhere and run it beside `pacman` — launchable from your normal app menu.
Full design: [`docs/strata-design.md`](docs/strata-design.md).

#### Packages from another distro

Put its name in front, anywhere a manifest lists packages:

```json
"packages": ["neovim", "debian:cowsay", "fedora:toolbox", "alpine:figlet"]
```

`neovim` is the host's, and `arch:neovim` says so out loud. The others come from
the stratum of that name, or else of that distro, and one is made if the
manifest declares none. So `strata` is only for saying more: a release, a
mirror, what goes ahead of the host's own. If the host has the same program too,
the host's runs until `expose` says otherwise. `manifest packages FILE --check`
looks each one up in its own distro.

**Strata** — Debian/Ubuntu/Fedora/Alpine binaries on your PATH. A stratum is a
full foreign-distro rootfs under `/strata/<name>` that is *never booted*; the
engine enters it via a private-namespace chroot and drops per-binary shims so an
`apt`-installed and a `pacman`-installed binary run from one shell.

```json
"strata": [
  { "name": "debian", "distro": "debian", "suite": "bookworm",
    "snapshot": "20260701T000000Z",
    "packages": ["build-essential"], "expose": ["apt", "dpkg", "gcc"] }
]
```

`expose` is an explicit allowlist of binaries to put on the host PATH. A Debian
or Ubuntu stratum gets security fixes and updates, unless it's a `snapshot` or
has a `mirror` of its own; Fedora is its newest release unless `suite` says.
`snapshot` routes the bootstrap through the distro's dated archive so the
rootfs is reproducible; without it, you get "latest at install time" and a
warning. `share` picks what the stratum sees of the host, from `home`,
`resolv`, `tmp`, `x11` and `wayland` (by default, a sensible set).

Or add one on the fly: `sudo manifest strata add fedora --expose dnf`. Installing
inside a stratum (`apt install …`) auto-exposes the new binaries and mirrors GUI
apps' launchers to your menu (one-click, no password). Type an uninstalled
`apt`/`dnf`/`apk` and you're offered the right stratum; double-click a `.deb`/
`.rpm` and it installs into the matching one.

On a [Bedrock Linux](https://bedrocklinux.org) system the same block makes real
Bedrock strata, equal to the one the engine runs in: nothing is under `/strata`,
there are no shims, and everything a stratum installs is on the PATH and in the
menu at once. `expose` puts a program ahead of another stratum's of that name
(a `pin/bin` line in `bedrock.conf`), and `share` does nothing, as Bedrock
decides that for all strata. The engine still builds Debian, Ubuntu, Fedora, Alpine
and Arch itself, checking their signatures, and hands them to `brl import`.
`centos`, `devuan`, `gentoo`, `opensuse`, `void` and `void-musl` work
there too, through `brl fetch`, which doesn't check signatures: the engine warns.
An installer that converts the system to Bedrock after applying the manifest
says so with `manifest install --before-bedrock`, and the strata join on the
first boot.

**Android** — Android apps via [Waydroid](https://waydro.id) (a container on the
host kernel, not a VM), composited into your Wayland session.

```json
"android": {
  "system": "GAPPS", "idle_minutes": 45,
  "apps": ["org.telegram.messenger"], "expose": ["org.telegram.messenger"]
}
```

A **lazy lifecycle** keeps it out of your way: nothing runs at boot, Android
starts on the first app launch and auto-stops after `idle_minutes` unused.
On GNOME and Plasma, which don't say whether one of its windows is open, it stays
running once started (`waydroid session stop` stops it).
`android-install <apk | .apkm/.apks/.xapk | fdroid-id>` installs single APKs,
APKMirror split bundles, or F-Droid ids — and those file types open-to-install.
F-Droid is set up in-container as an app store.

On another base than Arch, Waydroid comes from the distro: Fedora has it, and
Debian 13 has it among its backports, which the engine switches on for this. Ubuntu
26.04 doesn't, so there it's from [Waydroid's own repository](https://repo.waydro.id),
trusted for that alone. openSUSE's kernel is built without binder, which Android
needs, so a manifest with `android` is refused there before anything is changed.

`system` picks the image: `VANILLA` (no Google), `GAPPS` (Play services, which
many apps need) or `FOSS` (microG). `mode` is `multi_windows` (each app is its
own window, the default) or `fullscreen` (one Android desktop). To reproduce
an exact image instead of "newest at install time", pin `system_channel` and
`vendor_channel`.

### Windows apps

Three tiers, picked per app: Wine for tools, Proton for games, and a real Windows for
what neither can run.

```json
"windows": {
  "winetricks": ["corefonts"],
  "apps": [
    { "name": "Notepad++", "installer": "https://…/npp.installer.x64.exe",
      "exe": "Program Files/Notepad++/notepad++.exe" },
    { "name": "Some Game", "installer": "/home/me/setup.exe", "tier": "proton",
      "proton_version": "GE-Proton11-19", "exe": "Some Game/game.exe" }
  ],
  "vm": { "version": "11", "ram": "8G", "cpus": 4, "idle_minutes": 30 }
}
```

- `tier` is `wine`, `proton`, `vm` or `auto`. Without one it's Proton for what looks
  like a game, and Wine for the rest. That never depends on how an app went on this
  computer, so a manifest does the same everywhere.
- An app for the `vm` isn't installed by the manifest. You're told to open its
  installer in the VM.
- Each app gets its own prefix (`~/.local/share/manifest-os/wine/<app>` or
  `…/proton/<app>`), so one app's tweaks can't break another. One that Wine made is
  never opened with Proton, or the other way around.
- Per app: `winetricks` verbs, a `windows_version` (`win10`, `win7`…), and the
  `exe` that the menu launcher opens.

**Wine** is for small Windows tools, with no VM.
- The first time, `manifest windows-setup` installs Wine and what apps need.
- It's the base's own Wine. Debian's runs 64-bit programs only, and most installers
  are 32-bit, so there the engine also switches on the `i386` architecture and
  installs `wine32`.

**Proton** is Valve's Wine with what games need, and Steam isn't needed for it.
- [umu](https://github.com/Open-Wine-Components/umu-launcher) starts it.
  `manifest windows-setup --proton` installs that, checked against a known checksum.
- With the first app, umu downloads GE-Proton and the container it runs in: about
  1 GB, and 2.5 GB on disk, for each user.
- GE-Proton updates itself. `proton_version` keeps an app on one release.
- Close an app before you add a missing library to it: winetricks needs its prefix to
  itself.
- `game_id` is the game's name in [umu's database](https://umu.openwinecomponents.org/),
  for the fixes it has there.

**Opening an `.exe` or `.msi`** asks once what to use, with the best guess first
(`windows-install`).
- The guess comes from what the file is, and from how it or another version of it went
  before. One that worked opens the same way again, without a question.
- If it fails, you see why, and the next best is one click away. When a known library
  is missing, so is adding that.
- What a program prints is in `~/.local/state/manifest-os/windows/`.
- `manifest compat` lists how apps went, `manifest compat check <file>` says what it
  would recommend and why, and `manifest compat forget` clears the list.

**Sharing how apps went** is off until you turn it on. You're asked once, the first time
an app fails, or use `manifest compat share on`.
- Sent to manifestengine.org for each app you open from then on: its name and version as
  its maker wrote it, the file's checksum, whether Wine or Proton ran it and which
  version, whether it worked or what was missing, your distro, and the day.
- Never sent: names of files or folders, your name, or anything that identifies the
  computer. An app that doesn't say its own name isn't sent at all.
- You get the list of what others found, whole, so the site doesn't learn which app you
  have. It can change what's recommended, but never makes something open unasked.

**The compatibility check** recognizes what Wine structurally can't run:
kernel anti-cheat, kernel drivers, Store (MSIX/APPX) packages, hardware licence
dongles and heavy CAD.
- It matches the app's name against a knowledge base, and scans the installer
  for telltale strings such as `vgk.sys` and `HASP`.
- EasyAntiCheat and BattlEye work under Proton in games whose developer allows it, so
  those are worth a try there.
- It always says why. `"force": true` installs anyway, and so does naming a `tier`.

**The Windows VM** is for everything else: CAD, drivers, Store apps. Some anti-cheat
refuses to run in a VM too.
- Windows runs in a container (dockur/windows installs it unattended), and FreeRDP
  shows each window of an app as its own window on your desktop. No Windows
  desktop, no taskbar, no sign-in screen, and nothing that starts by itself.
- All apps share one connection. The first takes about 10 seconds, or 25 if
  Windows was stopped; the ones after it open right away.
- dockur/windows is GPL, and so are the files from
  [WinApps](https://github.com/winapps-org/winapps) that make Windows allow this, so
  they're installed as separate components, never copied into this MIT tree.
- `manifest windows-vm` sets it up on demand, never at install time: it's a
  multi-gigabyte Windows install. What you install in it appears in your menu by
  itself; `--link` looks again.
- `~/Windows Transfer` is a shared folder: in Windows it's the drive `S:`, and it's
  at the side of every Open and Save dialog.
- Windows draws at the scale of your screen.
- Like Android, it starts when you open an app and stops after `idle_minutes`
  (30 by default; `0` keeps it running).
- `vm` settings: `backend` (`docker`, `podman`, `libvirt`), `version` (`11`,
  `10`, LTSC `11e`/`10e`, Server `2022`/`2025`), `ram`, `cpus`, `disk`,
  `language`.
- With `podman` it runs as you, without root or a service. A Windows that was
  installed through Docker stays with Docker, unless you hand its disk over:
  `manifest windows-vm` says how.
- `debloat` (on by default) strips the Store extras, Cortana, suggestions and
  telemetry during setup; Windows still updates normally.
- Leave `password` and `product_key` out of shared manifests: a password is
  generated and kept with 0600 permissions, and setup asks for the key. The
  marketplace scanner flags both.

> Wine and the VM are verified on real hardware, the VM tier with Docker on niri. Proton
> is too (GE-Proton11-20 on Intel graphics, with niri), but only with small test programs:
> no real game yet. It needs an X display, which on niri is xwayland-satellite.

**Update everything at once** — one command refreshes every source:

```bash
manifest update    # Arch (repos + AUR), each stratum, Bedrock Linux, Flatpak, Waydroid
```

One that fails, because its mirror is down for example, doesn't keep the others
from their security fixes: the end says which to try again. It also says when a
new kernel needs a restart.

The engine updates with the rest if it was installed as a package:
[`packaging/build.sh`](packaging/build.sh) makes one, and
[`packaging/repo.sh`](packaging/repo.sh) a signed repository to serve it from,
and [`packaging/publish.sh`](packaging/publish.sh) puts that on GitHub. The key
is [`packaging/key.asc`](packaging/key.asc).

## Missing commands and foreign files

Every system gets a command-not-found handler and file handlers, so foreign
software is one prompt away:

- Type `apt`, `dnf` or `apk` with no stratum for it, and you're offered the
  matching one. Type `paru` and it's installed (`manifest paru`). Type
  `waydroid` and Android is set up (`manifest android`).
- Open a `.deb` or `.rpm` and it installs into the matching stratum. An `.apk`
  (or an APKMirror `.apkm`/`.apks`/`.xapk` bundle) installs into Android, and
  an `.exe` or `.msi` asks whether to use Wine, Proton or the Windows VM.
- Opened from a menu or file manager, with no terminal to type a password
  into, the install asks for it graphically instead.

## Hardware fixes (automatic)

No manifest field: the engine looks at the machine's actual hardware and adds
fixes only where they apply.

- **GPU Vulkan driver.** Every desktop ships lavapipe, a software Vulkan
  device, as a safety net. The real driver now goes in beside it: `vulkan-intel`
  for Intel GPUs, `vulkan-radeon` for AMD. Without it, GTK 4 apps (which draw
  with Vulkan) render on the CPU and take seconds to open. With `repos.multilib`, their
  32-bit halves come too: Steam needs one, and pacman would otherwise pick an
  NVIDIA driver for it on any computer. NVIDIA's comes with its driver, which a manifest asks for: see [NVIDIA cards](#nvidia-cards).
- **Intel Wi-Fi that dies until reboot.** Intel's CNVi cards (AX201/AX211 and
  similar) sometimes lose their radio after a firmware crash, and the driver
  can't bring it back.
  - A udev rule keeps the card fully powered.
  - `manifest-wifi-recover`, a small root service, watches the kernel log and
    re-attaches the card when the driver gives up, which is what a reboot was
    doing.
  - Both are harmless on cards that never crash.

> Strata are verified on real hardware; Android/Waydroid orchestration is verified
> but its rendering needs a real GPU (design-and-ship, hardware-pending).

## System basics

The `system` block sets the machine's identity and localization. All applied
with file operations (so they also work inside `arch-chroot`):

```json
"system": {
  "hostname": "archbox",
  "locale":   "en_US.UTF-8",
  "timezone": "America/New_York",
  "keyboard": "gb",
  "kernel":   "linux-zen"
}
```

| Field | Effect |
|---|---|
| `hostname` | writes `/etc/hostname` + the `/etc/hosts` loopback block |
| `locale` | uncomments it in `/etc/locale.gen`, runs `locale-gen`, sets `/etc/locale.conf` |
| `timezone` | symlinks `/etc/localtime` (validated), syncs the RTC (best-effort). On Bedrock Linux, which keeps that link itself, it's set in `bedrock.conf`, and so is `locale`. |
| `keyboard` | the layout as XKB names it (`us`, `gb`, `de`). Written to `/etc/X11/xorg.conf.d/00-keyboard.conf` (systemd-localed, GNOME, Plasma, Xorg) and as `XKB_DEFAULT_LAYOUT` (wlroots compositors such as sway, when their config names no layout). Also sets the console keymap that systemd pairs with it, unless `keymap` is set. A compositor config that sets its own layout (Hyprland's `kb_layout`, niri's `xkb`) keeps it. |
| `keymap` | the console's own keymap, written to `/etc/vconsole.conf`. Only needed when it differs from what `keyboard` picks. On a system whose initramfs asks for a disk passphrase, a new keymap rebuilds it, so it asks with that layout. |
| `kernel` | see below |
| `zram` | `true` swaps into compressed memory, up to 8 GB of it, before any swap on disk (installs `zram-generator`; from the next boot), and turns off zswap, which would compress everything twice. `false` turns it off again. |
| `restore_points` | how many copies of the system as it was before an update to keep in the boot menu, up to 20. Needs btrfs and systemd-boot, and does nothing without. `0` makes no more. See [Restore points](#restore-points) |
| `hardware_clock` | what the computer's own clock keeps: `"utc"`, as Linux has it, or `"local"`, as Windows does (`/etc/adjtime`). Beside Windows, use `"local"`, or each system shows the wrong time after the other ran. |
| `nvidia` | `"auto"` sets up the driver this machine's NVIDIA card takes. See [NVIDIA cards](#nvidia-cards) |
| `printing` | `true` sets up CUPS so that it finds printers by itself, on the network and on USB, with an app to see them in (`cups`, `nss-mdns`, `ipp-usb`, and Plasma's `print-manager` or `system-config-printer`). `"auto"` does that on a setup with a desktop. `false` stops it from starting. Printers that take AirPrint or IPP Everywhere, most since about 2010, need no driver; for an older one add its driver to `packages` (`gutenprint`, `hplip`, `brlaser`). |

Every field is optional and idempotent.

**Questions every install asks.** Unless the manifest sets them, the survey
also asks for `system.timezone`, `system.locale` and `system.keyboard`, as
`select` questions under "Language and region", their choices read from the
machine (its zoneinfo, `/usr/share/i18n/SUPPORTED` and XKB's layout list).
`manifest describe` lists them with the manifest's own questions. An answer
(`{"system.timezone": "Europe/Dublin"}`) is written into `system`; without
one nothing is, since the default is only a suggestion, so a `sync` never
resets a machine's time zone. A survey can't use `system.` ids of its own.

**Seeing the result first.** `manifest::survey::render(raw, answers)` returns
the manifest an install with those answers applies: every `{{id}}` filled in
and the region answers in `system`, asking nothing. An installer's review page
shows that, rather than the file the person picked.

## The disk

```json
"disk": { "filesystem": "btrfs", "encrypted": true, "separate_home": false, "swap_gb": 8 }
```

What kind of disk the system is on. Every field is optional: `filesystem` is
`ext4`, `btrfs` or `xfs`, and `swap_gb` is the size of a swap partition (`0` for none). A manifest
is shared, so it can't name a device, and the passphrase isn't in it.

**Making a filesystem erases it, so no apply ever changes a disk.** The block does
two other things:

- **Before an install, it's a wish.** An installer starts from it, and the person
  has the last word. `manifest::disk::wanted(raw, answers)` is what it reads. A
  question can decide it, so that people are asked what they want and not which
  filesystem:

  ```json
  "survey": [{ "id": "work", "type": "boolean", "label": "Will this computer have work files on it?" }],
  "conditional": [{ "when": { "work": true }, "disk": { "encrypted": true } }]
  ```

  What the manifest itself says about a field comes before a `conditional`. A setup
  that asks for [restore points](#restore-points) and names no filesystem gets
  btrfs, which they need: `Wanted::filesystem` in what `wanted` returns says so.
- **On a running system, it's a record.** Whatever the engine records says what the
  disk is, so the system's own manifest installs the same kind again. If the disk
  is changed later (encrypted in place, converted to btrfs), `manifest diff` shows
  it as a change made by hand, and `manifest snapshot` or the next apply writes it
  into the manifest. A manifest that describes another disk can still be applied:
  it says so, and the disk stays.

## Kernels (always one, switchable)

Every install gets a kernel — without one the system won't boot. Omit
`system.kernel` and you get stock Arch **`linux`** (the bootstrap default);
set it to switch. The matching `*-headers` come along whenever the system
builds modules with DKMS (`virtualbox-host-dkms`, or any package that pulls in `dkms`),
so those drivers build cleanly. Otherwise they're left out: they're 70 MiB to
download and over 300 MiB on disk. To build modules by hand, list the headers
in `packages`.

| `system.kernel` | Package | Notes |
|---|---|---|
| *(unset)* / `linux` | `linux` | Mainline, Arch default |
| `linux-lts` | `linux-lts` | Long-term support |
| `linux-zen` | `linux-zen` | Desktop-tuned |
| `linux-hardened` | `linux-hardened` | Security mitigations |
| `cachy` | `linux-cachyos` | BORE/EEVDF, x86-64-v3/v4; pulls the CachyOS repo + key |

`manifest kernels` lists them. Installing a kernel auto-regenerates the
initramfs (pacman's mkinitcpio hook); adding a *bootloader* entry is the ISO
boot step's job, not the manifest's.

## NVIDIA cards

```json
"system": { "nvidia": "auto" }
```

Which driver a card takes depends on its age, and the wrong one leaves the
screen black. `auto` reads the card and picks:

| Driver | Cards | From |
|---|---|---|
| `open` | GTX 16, RTX 20 and newer | Arch (`nvidia-open`), or CachyOS for its kernel |
| `580xx` | GTX 750 to GTX 10, Titan V | the AUR, or CachyOS where its repository is on |
| `nouveau` | anything older | the kernel; NVIDIA no longer maintains a driver for them |

- **On any machine.** Without an NVIDIA card, or without a desktop, `auto` does
  nothing, so it can be in a manifest for everyone. Name a driver to have it
  either way, or to choose nouveau over NVIDIA's.
- **The module fits the kernel.** One built for `system.kernel` where there is
  one, otherwise DKMS and the kernel's headers.
- **Laptops with two GPUs** also get `prime-run` and switcheroo-control, which is
  how GNOME and Plasma offer to run an app on the NVIDIA card.
- **32-bit libraries** come along with `repos.multilib`, for Steam and Wine.
- **If it doesn't work out** (the download fails, the module doesn't build), the
  driver is taken off again and the card runs on nouveau, with a warning. The
  next `sync` tries again.
- **A manifest that lists NVIDIA's packages itself** has chosen, and `auto`
  leaves it alone. If its driver isn't for the card, the install says so.

What `auto` picks is the fact `nvidia_driver` (`open`, `580xx`, `nouveau` or
`none`), for a `when`: `{ "nvidia_driver": ["open", "580xx"] }` is where CUDA works.

## Desktops (one field, full setup)

Add a single `"desktop"` field and the installer expands it into the entire
environment — core packages, a display manager, XDG portals, a polkit agent,
companion apps (terminal, notifications, launcher, bar, wallpaper, applets),
services, and any greeter/session config that has to be written:

```json
{ "schema_version": "1.0.0", "meta": { "name": "x" }, "desktop": "hyprland" }
```

25 environments are supported out of the box (`manifest desktops` to list):

- **Desktops:** GNOME, KDE Plasma, Xfce, Cinnamon, MATE, LXQt, LXDE, Budgie,
  Deepin, COSMIC
- **Wayland WMs:** Hyprland, Sway, Niri, River, labwc, Wayfire
- **X11 WMs:** i3, bspwm, awesome, Qtile, Openbox, xmonad, herbstluftwm,
  Fluxbox, IceWM

### Window managers: `manifest-session`

A full desktop starts many small services that a bare window manager doesn't.
Every window manager recipe installs them, and one command starts them. If your
setup has a config for the window manager, run it once from there:

```
exec manifest-session                                                # Sway, i3
spawn-at-startup "manifest-session"                                  # niri
hl.on("hyprland.start", function() hl.exec_cmd("manifest-session") end)  -- Hyprland
```

Without one it's started for you on Hyprland, i3, IceWM, labwc, niri, Openbox,
Qtile and Sway, on top of the window manager's stock config. The others leave no
way to do that.

- What you copy survives closing the window it came from, with a history in
  `cliphist`.
- Portals learn about the session, so file pickers, screen sharing and dark mode
  work in browsers and sandboxed apps.
- Administrator password prompts appear, USB sticks mount, Bluetooth devices
  pair, and Documents, Downloads and the other folders exist.
- The manifest's `theme` reaches GTK 4 apps, and its `wallpaper` is drawn.

Apps save logins in `gnome-keyring`, which logging in unlocks. Electron apps
(Discord, VS Code, Slack) don't know any window manager and wouldn't use it, so
`/etc/profile.d/zz-manifest-keyring.sh` sets `GNOME_DESKTOP_SESSION_ID`, the
older sign they still look for. It's left out where `http_proxy` or the like is
set, because Chromium and Electron would then ignore the proxy. Start such an
app with `--password-store=gnome-libsecret` there.

KDE apps, such as Dolphin, bring a wallet of their own, which can't be opened
beside `gnome-keyring`: saving a password failed without a word. So on every
desktop that has `gnome-keyring`, `/etc/xdg/kwalletrc` has them save in that.
Plasma keeps its wallet, and a file of your own there is left alone.

A config of your own decides whether to run it, so a setup with its own shell can
go its own way. (i3 and Openbox start it wherever autostart entries run. A
`~/.config/autostart/manifest-session.desktop` of your own replaces that one.) A
shell that does only some of this says which parts to leave to it:
`--no-passwords`, `--no-clipboard`, `--no-history`, `--no-usb`,
`--no-bluetooth`. See [`aqua.json`](examples/aqua.json), which starts it from
`~/.config/autostart`.

Hyprland reads only `hyprland.lua` since 0.57. It ignores a `hyprland.conf`.

Each recipe picks a sensible display manager (GDM/SDDM/LightDM/greetd/ly/
cosmic-greeter) and writes its config automatically. Override it per manifest
with `"display_manager"`. See the four flagship desktops in
[`examples/`](examples): [`tokyonight-aurora.json`](examples/tokyonight-aurora.json)
(Hyprland), [`catppuccin-plasma.json`](examples/catppuccin-plasma.json) (KDE Plasma),
[`niri-rice.json`](examples/niri-rice.json) (Niri) and
[`sway-pro.json`](examples/sway-pro.json) (Sway). Smaller feature-demos and extra
configs live in [`examples/reference/`](examples/reference).

> Every package name across the catalog is validated against the real Arch repos
> in CI-style container runs — no broken package names.

## A manifest on GitHub

Wherever a command takes a manifest, it takes one on GitHub too:

```bash
manifest describe github.com/you/setup                              # its manifest.json
manifest sync https://github.com/you/setup/blob/main/laptop.json    # or the link to a file
```

`github.com/you/setup#next` is another branch. Any other git repository works by
what `git clone` takes, if that ends in `.git` or starts with `git@`, `ssh://` or
`file://`. Any other web address is taken for the file itself.

One that's applied to a system that has a manifest keeps that one's user, computer
name, and `boot` and `disk` if it has none.

**Following it** brings later changes to this system too:

```bash
manifest sync github.com/you/setup --follow         # apply it, and say when it changes
manifest sync github.com/you/setup --follow=auto    # apply its changes too, by itself
manifest follow github.com/you/setup                # only what changes from now on
manifest follow                                     # what's followed, and whether there's news
manifest pull [--check | --dry-run]                 # get what changed, or only look
manifest follow --updates auto                      # or ask, or off
manifest follow --stop
```

It's a field of this system's manifest:

```json
"follow": {
  "source": "https://github.com/you/setup",
  "branch": "main", "path": "laptop.json",
  "updates": "auto", "every": "day"
}
```

- **`updates`** is `ask` (the default), `auto` or `off`. With `ask` a notification
  says there's news, and `manifest pull` applies it. `manifest update` says so too,
  or with `auto` applies it.
- **`every`** is how often to look: `hour` (the default), `day` or `week`.
- **`branch`** is the repository's own default if left out, and **`path`** is
  `manifest.json`.

**With `auto`, whoever can change the repository can change this computer, as
root.** So only follow one that's yours, or whose owners you'd give your password.
A manifest that's read from somewhere else can't switch this on: its own `follow` is
ignored.

What happens with a change:

- **Only what changed there changes here.** What this system has of its own stays:
  its user, its name, its answers, apps you added. Where both changed the same
  thing, this system's stays, and `pull` says so.
- **It's a sync like any other**, in the history with the commit it came from.
  What you changed by hand is recorded first. `manifest rollback` undoes it, and
  it stays undone: only later changes come.
- **What needs someone waits for them**, with a notification: a new question
  without a default, or an app that only the AUR has, which can't be built as root.
- **One that fails isn't tried again by itself.** A newer one is, so pushing the
  fix is enough.
- It waits while something else is being installed.

A private repository needs a key that root can use, since root looks for changes.
Without one, `manifest pull` still works as you.

## Packages of one day

Normally a manifest installs the newest packages, so the same one gives other
versions next month. With a day in it, it gives the same ones every time:

```json
"repos": { "snapshot": "2026-12-22" }
```

- **All of Arch's packages** are those of that day, from the
  [Arch Linux Archive](https://archive.archlinux.org), on this machine and any
  other. Newer ones that are installed already go back to it. A day is in the
  archive from the day after.
- **To update**, set a later day and `manifest sync`. `manifest rollback` goes back
  to the versions of the day before that. Without `snapshot`, it's the newest again.
- **Nothing newer comes in by itself**, and that includes security fixes. `manifest
  diff` says how old the packages are. `manifest update` still updates what isn't
  of that day.
- **CachyOS's packages**, such as its kernel, are its plain builds of that day.
  CachyOS keeps the last three versions of each. If the day is older than those,
  it's the oldest there is, and the install says so. What Arch has too is Arch's:
  the optimized builds (`cachy_optimized_packages`) aren't kept by day, so they're
  only used again without `snapshot`.
- **What it doesn't pin:** packages from the AUR and from `repos.custom`, which
  have no archive of earlier days. An AUR package may not build against old
  libraries. A Debian or Ubuntu [stratum](#foreign-software-run-non-arch-apps) has
  a `snapshot` of its own.
- pacman's package lists come from the archive, and the files your
  first mirror still has from there, as that's faster.

### Packages that keep rolling

Some you'd rather have at their newest, a browser for one:

```json
"repos": { "snapshot": "2026-12-22", "rolling": ["firefox"] }
```

`manifest update` and `manifest sync` bring those up to date, and leave the rest at
the day. If one needs something newer than the day has, that comes along, and the
output says which. The more of the system a package is built on, the more that is:
rolling a browser takes a library or two, rolling a whole desktop takes most of
the system. pacman checks that everything fits together before anything changes.
Take a name out, and it goes back to the version of that day.

## History, rollback and package versions

Two separate histories, so a bad edit and a bad update are each one command
from undone:

- **Manifests.** Every `install` and `sync` commits the applied manifest to a
  root-only git repo (`/var/lib/manifest-os/history`; every install includes
  git for it), with user and Wi-Fi passwords
  scrubbed. `manifest diff FILE` previews a change, `manifest history` lists past
  ones, and `manifest rollback [N | ref]` goes back to an earlier manifest: the
  last one that was applied in full, unless you say which.
  The recorded manifest is as it was written, with
  [the answers](#changing-an-answer-later) beside its questions. They're filled in,
  and hardware conditions checked, each time it's used.
  - `manifest current` prints the newest one: *the* manifest of this system.
    It's the only copy the engine keeps, and what `diff`, `rollback` and
    `strata add` start from.
- **Changes made by hand.** An app installed with `pacman` or `apt`, a service
  switched on, an edited file: the manifest doesn't know about them.
  - `manifest diff` without a file shows them.
  - `manifest snapshot [NAME]` writes them into the manifest and records it, so
    the system and its manifest agree again. Nothing on the system changes.
  - `sync`, `reconfigure` and `rollback` record them first, as an entry of their
    own, so there's always a way back to how things were.
  - It sees packages (Arch's, and those of Debian, Ubuntu, Alpine and Fedora
    strata on Bedrock Linux), services, the `system` block, the files a manifest
    manages, and the engine's own scripts and login files. It doesn't see users, themes, Flatpak or Android apps, a
    managed file that was deleted, or anyone's own files.
- **The engine's own files.** An apply writes scripts, login files and units that
  come with the engine, such as the one that picks software rendering on a computer
  without 3D. When the engine's package is updated, those get the new version's text.
  - One that was changed by hand stays as it is, and `manifest diff` lists it. The
    next apply records it, then puts the engine's back. To keep yours, write it into
    the manifest with `manifest snapshot`.
  - If a new version sets up something more, the update says so and changes none of
    them. `manifest sync` does it all.
- **The manifest is recorded as you wrote it.** `sync` and `reconfigure` never add
  anything to its lists. Nothing is uninstalled either: apps on the system that it
  doesn't name stay, and `manifest diff` lists them. To have them in the manifest,
  as when trying a setup someone shared, apply it with `--keep-apps`.
- **What's no longer in the manifest.** Taking something out, by an edit or a
  rollback, takes it away where it gives access or runs by itself: a user's
  `sudo` (and the `wheel` group), services, printing, `zram`, making restore
  points, and the boot menu's settings, which go back to Arch's own.
  - The rest stays, since removing it could lose someone's work: accounts, apps,
    files, the values of settings. `manifest diff` lists what stayed until it's
    gone or in the manifest again. Something you switched on yourself is listed
    too, and never switched off.
  - Applying a manifest never takes `sudo` from the person applying it, or while
    nobody else in it could administer the system. Nor does it switch off the
    last service that brings up the network. So it's safe to try a setup someone
    else wrote.
- **An apply that doesn't finish.** It's in the history from the moment it begins,
  marked `unfinished` until it's done. If it fails, or the power goes, `manifest
  diff` says so. Then `manifest sync` tries again, and `manifest rollback` goes
  back to the manifest before it.
- **What a rollback does.** Files, settings and the boot menu go back to what the
  earlier manifest says, services it doesn't name are switched off, and anything
  it names that's gone or off comes back. Apps installed since stay. It only needs
  a network if it has something to install. Something only the AUR has can't be
  built as root, so a rollback run as root that needs it stops before changing
  anything.
- **Package versions.** After every pacman transaction, a hook records the
  exact version of every package, AUR included, in
  `/var/lib/manifest-os/versions`.
  - `manifest history --versions` lists the snapshots.
  - `manifest restore-versions [ref]` downgrades to one: from the local cache,
    else the Arch Linux Archive.
  - Newest-by-default is the secure default. `manifest pin-versions on` holds
    everything at its current version until `off`. To have the versions in the
    manifest, use [a day](#packages-of-one-day).
- **A view of the running system.** `manifest export` captures what the machine
  has now (packages, users, services, settings) as a manifest. With
  `--install-hook`, a capture is kept in `/etc/manifest-os/system.json` and
  refreshed after every package change. It's for looking at and comparing: it
  can't see files, themes or keybindings, so it's never what the system is
  rebuilt from.

### Restore points

`manifest rollback` needs a system that starts. For one that doesn't:

```json
"system": { "restore_points": 5 }
```

Before every `sync`, `rollback` and `manifest update`, and before pacman
upgrades or removes something by itself, the engine takes a btrfs snapshot of
the system and adds it to the boot menu, with a copy of its kernel. That takes a
few seconds, and room only for what changes afterwards.

To go back, pick one in the boot menu. **It becomes the system**: it starts by
default from then on, and the one you left is in the menu as "until you went
back", so this can be undone the same way. One that doesn't start changes
nothing.

- **What goes back.** Everything outside `/home`: packages, `/etc`, every
  stratum, the manifest and its history, and btrfs subvolumes inside the system. **That includes data in `/var`**, such as
  a database, Docker's volumes or a virtual machine's disk. What was added there
  since is in the system you left, so copy it out before that one is deleted.
- **What stays.** `/home`, and any other partition.
- **How many.** The newest `restore_points` of them, and the system you last left.
  When less than a tenth of the disk is free, the oldest goes first.
- **What it needs.** `/` on btrfs in a subvolume, `/home` outside that subvolume,
  no `subvol=` for `/` in `/etc/fstab`, and systemd-boot, with room on the EFI
  partition: about 50 MB for every different kernel. Asking for them is enough to
  get a disk like this from Manifest OS's installer, where the computer can start
  from one. On anything else the engine says what's missing
  and makes none.
- If one can't be made, the engine says so and carries on.
- **It isn't a backup.** It's on the same disk.

```bash
manifest restore-points             # list them
manifest restore-points use 2       # go back to one at the next start
manifest restore-points stay        # change your mind about that
manifest restore-points make        # make one now
manifest restore-points delete 3
```

## Try it (safely, anywhere)

The `--dry-run` flag prints every step without touching the system, so it works
even on a non-Arch dev machine:

```bash
cargo run -- verify  examples/reference/minimal.json
cargo run -- install examples/reference/minimal.json --dry-run
```

For a real install, run it inside a **throwaway Arch VM with snapshots** — the
install is destructive and meant to be rolled back during development.

## Commands

```bash
manifest install <file.json> [--dry-run] [--answers a.json]   # apply a manifest
manifest verify  <file.json>               # validate structure + schema version
manifest describe <file.json> [--answers a.json]   # what it builds + its survey, as JSON; checks answers
manifest packages <file.json> [--answers a.json]   # the packages an install would ask for, as JSON
manifest packages <file.json> --check       # look every one up, without changing anything
manifest port <file.json> --to debian             # rewrite a setup for another base, and print it
manifest export  [-o out.json] [--install-hook]   # capture the running system into a manifest
manifest diff    [<file.json>]             # preview what applying would change, or how this system differs
manifest snapshot [<name>] [--dry-run]     # save what was changed by hand into this system's manifest
manifest sync    <file.json> [--keep-apps]  # re-apply an edited manifest (full)
manifest follow [<repository>] [--updates ask|auto|off] [--stop]   # have changes on GitHub come to this system
manifest pull [--check | --dry-run]        # get what changed there
manifest reconfigure <file.json>           # the same, doing no more than the edit needs
manifest answers [<id>=<value> …] [--from a.json] [--dry-run]   # what this system's manifest asks, or change an answer
manifest current                           # print this system's manifest: the last one applied
manifest history [--versions]              # applied manifests, or package-version snapshots
manifest rollback [<ref> | N] [--dry-run]  # go back to an earlier manifest
manifest restore-versions [<ref>]          # put back the package versions from a snapshot
manifest restore-points [use N | stay | make | delete N]   # the whole system as it was, in the boot menu
manifest pin-versions [on | off]           # hold every package at its version, or resume
manifest update [--dry-run]                # update Arch, strata, Bedrock Linux, Flatpak, Waydroid
manifest bedrock [--dry-run]               # after converting to Bedrock Linux: apply what had to wait for it
manifest desktops | kernels                # list supported desktops/WMs / kernels
manifest strata add <distro> [--expose …]  # add a Debian/Ubuntu/Fedora/Alpine/Arch stratum
manifest paru                              # install the paru AUR helper
manifest android                           # set up Android apps via Waydroid
manifest windows-setup [--proton]          # install Wine and what Windows apps need, or what runs Proton
manifest compat [check <file> | share [on|off] | forget]   # how Windows apps went, and what to try one in
manifest windows-vm [--link] [--debloat] [--file m.json]   # set up the Windows VM tier
```

`<file.json>` can be [on GitHub](#a-manifest-on-github), or any web address.

`--dry-run` prints every command without executing — safe to inspect on any OS.

`manifest describe` is for front-ends such as Manifest OS's installer: it prints
a manifest's name, description, desktop, kernel, strata, package count, survey
questions and anything to warn about (like a system with no networking, which
`verify` and an install point out too) as JSON, and with `--answers` checks those answers by the same
rules an install uses, exiting 1 if any would be rejected. Rust front-ends can
call the same functions directly: `describe::summary`, `survey::questions` and
`survey::check_answers`, plus `survey::sections` (the headings),
`survey::asked` (which questions are asked, given the answers so far) and
`survey::check_answer` (one answer, for checking a row as it's filled in).

## Schema

See [`examples/reference/minimal.json`](examples/reference/minimal.json) for a
minimal v1.0.0 manifest, or [`examples/tokyonight-aurora.json`](examples/tokyonight-aurora.json)
for a complete all-declarative desktop. The schema is defined in
[`src/manifest.rs`](src/manifest.rs).

## Manifest OS

[Manifest OS](https://github.com/thanthal1/manifest-os) is the metadistribution built on this
engine: a live ISO whose installer (GTK, text, or headless
`manifest-os provision`) partitions a disk, bootstraps a base and applies a
manifest; the System Snapshots desktop app; the signed package repo; and the
marketplace review pipeline for shared manifests.

**Fix the engine, not the OS.** Manifest OS is how this engine gets built: it
is the engine's main user and its stress test. When the distro needs something
a manifest can't express, the change lands here (a new field, a better step, a
fix), never as a workaround in the installer. So most engine changes start as
a Manifest OS problem. See [Manifest OS's build
philosophy](https://github.com/thanthal1/manifest-os#build-philosophy-fix-the-engine-not-the-os)
for the line between the two.

Two auditors keep the bundled examples honest:
[`scripts/audit-examples.sh`](scripts/audit-examples.sh) (fast: URL liveness,
package existence, compositor-config validity) and Manifest OS's
[`scripts/audit-vms.sh`](https://github.com/thanthal1/manifest-os/blob/arch-reference/scripts/audit-vms.sh) (full VM installs).

## License

MIT
