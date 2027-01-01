//! manifest — declare a complete Linux system in one manifest.json and
//! reproduce it with one command. (Installing to a blank disk is Manifest OS's
//! job: `manifest-os tui` / `manifest-os provision`.)
//!
//! This is the lean core CLI. Per the design, the core stays tiny: it reads a
//! manifest, and (eventually) defers schema-specific logic to a versioned
//! parser fetched per `schema_version`. Phase 1 implements the install flow
//! locally.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use manifest::exec::Ctx;
use manifest::manifest::Manifest;
use manifest::{
    android, brl, desktop, diff, export, follow, history, install, kernel, load, lookup, pacman, pkglock, restore, secureboot, strata, system,
    survey, outcomes, update, winapps, wincompat, windows as winapps_wine, winopen,
};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "manifest",
    version,
    about = "Declare it. Share it. Deploy it.",
    long_about = "Reproduce a complete Linux system from a single manifest.json."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Winlink {
    /// Hold it, until Windows signs out.
    Serve,
    /// Open this path inside Windows, and wait until it's closed.
    Open { path: String },
}

#[derive(Subcommand)]
enum Compat {
    /// What to try a Windows program or installer in, and why. Runs nothing.
    Check { file: PathBuf },
    /// Whether how apps go here is shared with others: `on`, `off`, or what is sent.
    Share {
        #[arg(value_parser = ["on", "off"])]
        to: Option<String>,
    },
    /// Forget how Windows apps went here.
    Forget,
}

#[derive(Subcommand)]
// One instance, parsed once at startup — the size gap between `Provision` and
// the small variants doesn't matter, and boxing would clutter the flag structs.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Install from a manifest: a file, one on GitHub, or a web address. Every command
    /// that takes a manifest takes these.
    Install {
        /// Path to a manifest.json.
        file: PathBuf,
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
        /// JSON object of survey answers ({"id": value}) for unattended installs.
        #[arg(long)]
        answers: Option<PathBuf>,
        /// For an installer that converts this system to Bedrock Linux next:
        /// the manifest's strata become Bedrock's, and join on the first boot.
        #[arg(long)]
        before_bedrock: bool,
    },
    /// Validate a manifest's structure and schema version.
    Verify {
        /// Path to a manifest.json.
        file: PathBuf,
    },
    /// Print what a manifest builds, as JSON, for front-ends: name,
    /// description, desktop, kernel, strata, package count, and its survey
    /// questions. With --answers, also check those answers the way an install
    /// would, list any problems, and exit 1 if there are some. Read-only.
    Describe {
        /// Path to a manifest.json.
        file: PathBuf,
        /// A JSON object of survey answers to check.
        #[arg(long)]
        answers: Option<PathBuf>,
    },
    /// Rewrite a manifest for another base distro, and print it: its packages get
    /// the names they have there, and those that distro doesn't have come from Arch.
    /// For one that doesn't say its `base`; one that does is made for that.
    Port {
        /// Path to a manifest.json, or its address.
        file: PathBuf,
        /// The base: arch, debian, ubuntu, fedora or opensuse.
        #[arg(long)]
        to: String,
    },
    /// List the packages an install would ask the host's package manager for,
    /// dependencies not included,
    /// and the repositories it adds to Arch's, as JSON. Read-only.
    Packages {
        /// Path to a manifest.json.
        file: PathBuf,
        /// Look each one up in the repositories and the AUR instead, and fail
        /// if one doesn't exist, those of other distros (`debian:htop`) too.
        /// Downloads the package lists; asks for sudo.
        #[arg(long)]
        check: bool,
        /// A JSON object of survey answers.
        #[arg(long)]
        answers: Option<PathBuf>,
    },
    /// Capture the running system into a manifest.json: explicitly-installed
    /// packages, desktop, system settings, repos, users and services. Prints to
    /// stdout by default.
    Export {
        /// Write the manifest to this file instead of stdout.
        #[arg(long, short)]
        output: Option<PathBuf>,
        /// Also install a pacman hook that regenerates the system manifest
        /// (/etc/manifest-os/system.json) after every package change.
        #[arg(long)]
        install_hook: bool,
    },
    /// Manage foreign-distro strata (Debian/Ubuntu/Fedora binaries on the host
    /// PATH). See `docs/strata-design.md`.
    Strata {
        #[command(subcommand)]
        action: StrataAction,
    },
    /// Install the `paru` AUR helper if it isn't already present (a cached
    /// prebuilt if one exists, else a source build). What the command-not-found
    /// handler runs when you type `paru` without it installed.
    Paru,
    /// Set up Android-app support via Waydroid (install + init + the
    /// `android-install` command + a first-login session hook). What the
    /// command-not-found handler runs when you type `waydroid` without it set up.
    /// Apps and image pins come from the manifest's `android` block; this bare
    /// command sets up the container with Waydroid's defaults.
    Android,
    /// Install Wine and the bits a Windows app needs. Run on demand the first
    /// time you open a Windows program — you don't need to run it yourself.
    WindowsSetup {
        /// What runs Proton, for games, and not Wine.
        #[arg(long)]
        proton: bool,
    },
    /// How Windows apps went on this computer, and what to try one in.
    Compat {
        #[command(subcommand)]
        what: Option<Compat>,
    },
    /// Set up the **Windows VM tier** for apps Wine can't run (CAD, kernel
    /// anti-cheat, Store apps): a real Windows in a container, with individual
    /// apps shown as normal windows via WinApps + FreeRDP. Long-running — it
    /// installs Windows — so it's never part of `install`. Re-run with `--link`
    /// once Windows has finished installing to add the app launchers.
    WindowsVm {
        /// Detect the installed Windows apps and create menu launchers. Run this
        /// after the Windows install completes.
        #[arg(long)]
        link: bool,
        /// Apply the current debloat list to a Windows that is already installed.
        /// Setup-time debloat runs during Windows setup and cannot be re-run, so
        /// a guest built before the list grew keeps the old one; this is the way
        /// out that isn't a 40-minute reinstall. Takes a few minutes.
        #[arg(long)]
        debloat: bool,
        /// Path to a manifest whose `windows.vm` settings to use (optional).
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// (internal) Re-scan the Windows VM's Start Menu and refresh menu entries.
    /// Run automatically after anything is installed — nobody should have to
    /// type a command to see an app they just installed.
    #[command(name = "__winvm-apps", hide = true)]
    WinvmApps,
    /// (internal) The connection to the Windows VM that all its apps share.
    #[command(name = "__winlink", hide = true)]
    Winlink {
        #[command(subcommand)]
        what: Winlink,
    },
    /// (internal) Open a Windows program or installer: what `windows-install` runs.
    #[command(name = "__winopen", hide = true)]
    WinOpen { file: PathBuf },
    /// (internal) Open an installed Windows app: what `windows-app` runs.
    #[command(name = "__winrun", hide = true)]
    WinRun {
        #[arg(long, default_value = "wine")]
        tier: String,
        #[arg(long)]
        proton_version: Option<String>,
        #[arg(long)]
        game_id: Option<String>,
        slug: String,
        /// Its path on C:.
        program: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Update everything, everywhere: the Arch host (repos + AUR), every foreign
    /// stratum via its own package manager (apt/dnf/apk), Bedrock Linux, Flatpak
    /// apps, and the Waydroid Android image. One that fails doesn't stop the
    /// others.
    Update {
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// (internal) Print a generated helper script's body. The installed commands
    /// (`android-install`, `waydroid-launch`, `strata-install`) are thin stubs
    /// that `exec` this, so their behaviour tracks the installed binary and
    /// updates with `pacman -Syu` — no regeneration needed.
    #[command(name = "__script", hide = true)]
    Script {
        /// Which script: android-install | waydroid-launch | strata-install.
        name: String,
    },
    /// (internal) Regenerate the shell integration (command-not-found) and the
    /// file-manager handlers/defaults. Run by a pacman PostTransaction hook on
    /// every `manifest-os` upgrade, so these track the installed binary without
    /// a manual `manifest strata add` / `manifest android` re-run.
    #[command(name = "__refresh-integration", hide = true)]
    RefreshIntegration,
    /// (internal) What libzypp runs before and after packages change.
    #[command(name = "__zypp-plugin", hide = true)]
    ZyppPlugin { job: String },
    /// (internal) Run a shell command that doesn't wait for the disk.
    #[command(name = "__unsynced", hide = true)]
    Unsynced { line: String },
    /// (internal) Build the strata on standard input, for [`manifest::brl::begin`].
    #[command(name = "__strata", hide = true)]
    EarlyStrata,
    /// (internal) What applying the manifest on standard input would write as root.
    #[command(name = "__files", hide = true)]
    Files,
    /// Re-apply an edited manifest to the running system. Installs whatever the
    /// edit added — packages, a desktop, a theme, keybindings — and switches the
    /// default desktop if `desktop` changed. Services and `sudo` the edit took out
    /// are switched off. Nothing is uninstalled, and the manifest is recorded as
    /// it's written. Idempotent; safe to re-run.
    Sync {
        /// A manifest.json, or where on GitHub one is: `github.com/you/setup`.
        file: PathBuf,
        /// Follow it there: say when it changes, or with `=auto` apply that too.
        /// See `manifest follow`.
        #[arg(long, value_name = "UPDATES", num_args = 0..=1, require_equals = true, default_missing_value = "ask")]
        follow: Option<follow::Updates>,
        /// Also write the apps this system has into the manifest, if it doesn't
        /// name them. Without this they stay installed, and `manifest diff` lists them.
        #[arg(long)]
        keep_apps: bool,
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
        /// JSON object of survey answers ({"id": value}) for unattended syncs.
        #[arg(long)]
        answers: Option<PathBuf>,
    },
    /// Follow a manifest on GitHub, or in another git repository: what changes
    /// there from now on comes to this system. Without an address, say what's
    /// followed and whether there's news.
    Follow {
        /// `github.com/you/setup`, or a link to the file on GitHub.
        address: Option<String>,
        /// What to do when it changes: `ask` says so, `auto` applies it with
        /// nobody there, and `off` leaves it to `manifest pull`.
        #[arg(long)]
        updates: Option<follow::Updates>,
        /// No longer follow anything. The system stays as it is.
        #[arg(long, conflicts_with_all = ["address", "updates"])]
        stop: bool,
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Get what changed in the manifest this system follows, and apply that. What
    /// was changed on this system stays.
    Pull {
        /// Show what would change.
        #[arg(long)]
        dry_run: bool,
        /// Only look whether there's news, and remember it for `manifest follow`.
        #[arg(long, conflicts_with = "dry_run")]
        check: bool,
        /// What systemd runs.
        #[arg(long, hide = true)]
        scheduled: bool,
    },
    /// Apply an edited manifest, doing no more than the edit needs. Settings,
    /// theme, wallpaper, keybindings and files are written again in seconds.
    /// Users, services and the boot loader are set up again too if they changed,
    /// still without a network. If something has to be installed it's a full
    /// `sync`.
    Reconfigure {
        /// Path to a manifest.json.
        file: PathBuf,
        /// Also write the apps this system has into the manifest, if it doesn't
        /// name them. Without this they stay installed, and `manifest diff` lists them.
        #[arg(long)]
        keep_apps: bool,
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
        /// JSON object of survey answers ({"id": value}) for unattended runs.
        #[arg(long)]
        answers: Option<PathBuf>,
    },
    /// Preview what applying a manifest would change, compared to the
    /// last-applied one. Without one, show what was changed by hand since:
    /// packages of any distro, services, system settings and files the manifest
    /// writes. It also lists what an earlier manifest set up and this one doesn't
    /// name. Read-only — makes no changes.
    Diff {
        /// Path to a manifest.json.
        file: Option<PathBuf>,
        /// JSON object of survey answers ({"id": value}) for unattended diffs.
        #[arg(long)]
        answers: Option<PathBuf>,
    },
    /// List the manifests applied to this system (the rollback history), or the
    /// package-version snapshots with `--versions`.
    History {
        /// Show package-version snapshots instead of applied manifests.
        #[arg(long)]
        versions: bool,
    },
    /// Save the system as it is to the history, to go back to with `manifest
    /// rollback`: its manifest, with whatever was changed by hand since written
    /// into it. Changes nothing on the system.
    Snapshot {
        /// What to call it.
        name: Option<String>,
        /// Show what would be saved.
        #[arg(long)]
        dry_run: bool,
    },
    /// What System Snapshots shows, as JSON. Any user at this computer may run
    /// it as root (data/polkit), so it must never do or tell more than that.
    #[command(name = "__view", hide = true)]
    View {
        /// An entry's id: what going back to it would change.
        id: Option<String>,
        /// Answers by id, as a JSON object: what giving them would change.
        #[arg(long, conflicts_with = "id")]
        answers: Option<String>,
    },
    /// The questions this system's manifest asks, and your answers. With `ID=VALUE`,
    /// change one: everything in the manifest that uses it follows, and only what
    /// that needs is done. With just an `ID` it asks, as it does for a secret.
    Answers {
        /// `ID=VALUE`, or `ID` to be asked. As many as you like.
        changes: Vec<String>,
        /// Take them from a JSON file, by id, or from standard input with `-`.
        #[arg(long, value_name = "FILE")]
        from: Option<String>,
        /// Print the questions and answers as JSON, for front-ends.
        #[arg(long, conflicts_with_all = ["changes", "from"])]
        json: bool,
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print this system's manifest: the last one applied, as recorded in the
    /// history, with passwords blanked. Needs root, since a manifest can hold
    /// secrets of its own.
    Current,
    /// Undo a manifest change: re-apply a previously-recorded manifest.
    /// Defaults to the one before the current; pass a git ref or "N applies
    /// ago" as a bare number (e.g. `manifest rollback 2`).
    Rollback {
        /// Which recorded manifest to restore (default: the previous one).
        reference: Option<String>,
        /// Preview the rollback without changing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Restore the exact package versions from a recorded snapshot — the fix for
    /// a `pacman -Syu` that broke something. Downgrades from the local package
    /// cache, falling back to the Arch Linux Archive. Defaults to the snapshot
    /// before the current; pass a git ref or "N snapshots ago" as a bare number.
    RestoreVersions {
        /// Which version snapshot to restore (default: the previous one).
        reference: Option<String>,
    },
    /// Apply the parts of the last-applied manifest that need Bedrock Linux
    /// (its `bedrock` settings, the system's name, and on a running system the
    /// strata it doesn't have yet). Run it once, right after converting a
    /// system: an install or sync on Bedrock does it too.
    Bedrock {
        /// Print every step without executing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// The restore points in the boot menu (`system.restore_points`): the whole
    /// system as it was before an update or an apply. Lists them, or with an
    /// action goes back to one, makes one or deletes one.
    RestorePoints {
        #[command(subcommand)]
        action: Option<RestoreAction>,
    },
    /// Snapshot the current package versions into the rollback history if they
    /// changed. Run automatically by a pacman hook after every transaction.
    #[command(hide = true)]
    SnapshotPackages,
    /// Whether this computer starts this system with Secure Boot on. `enroll` has
    /// it ask again, at the next start, whether to trust this system's key.
    SecureBoot {
        #[command(subcommand)]
        action: Option<SecureBootAction>,
    },
    /// Hold every package at its current version, or resume newest updates. With
    /// no argument, prints the current state. Newest-by-default is the secure
    /// default; pinning trades that for stability ("use exact versions").
    PinVersions {
        /// "on" to hold current versions, "off" to resume normal updates.
        state: Option<String>,
    },
    /// List the desktop environments / window managers a manifest can set up.
    Desktops,
    /// List the kernels a manifest can install.
    Kernels,
}

#[derive(Subcommand)]
enum RestoreAction {
    /// Start this one the next time: its number in the list, or its id.
    Use { which: String },
    /// Forget the one picked with `use`: the next start is this system.
    Stay,
    /// Make one of the system as it is now.
    Make {
        /// What's about to happen, for its name: "before ...".
        #[arg(long)]
        before: Option<String>,
        #[arg(long, hide = true)]
        holder: Option<u32>,
    },
    /// Delete one.
    Delete { which: String },
    /// The list as JSON, for front-ends.
    List,
    /// What pacman's hook runs.
    #[command(hide = true)]
    BeforePackages,
    /// What runs at each start.
    #[command(hide = true)]
    Started,
}

#[derive(Subcommand)]
enum SecureBootAction {
    /// Ask at the next start whether to trust this system's key.
    Enroll,
    /// Put the signed loader's packages in a folder, for a package or an ISO.
    #[command(hide = true)]
    Fetch { dir: PathBuf },
}

#[derive(Subcommand)]
enum StrataAction {
    /// Bootstrap a stratum for <distro> and expose its binaries on the host PATH,
    /// ahead of the host's own (on Bedrock Linux the rest are on it too), then
    /// record the updated system manifest. This is what the command-not-found
    /// helper runs when you accept its offer to add e.g. Debian for `apt`.
    Add {
        /// debian | ubuntu | fedora | alpine, and on Bedrock Linux also arch |
        /// centos | devuan | gentoo | opensuse | void | void-musl.
        distro: String,
        /// A binary to put on the host PATH. Accepts several after one flag
        /// (`--expose htop tree`) and is also repeatable — the auto-expose shim
        /// passes every newly-installed binary in one `--expose a b c`.
        #[arg(long, num_args = 1..)]
        expose: Vec<String>,
        /// Release/suite to bootstrap (bookworm, noble, 42). Defaults per distro.
        #[arg(long)]
        suite: Option<String>,
        /// Stratum name — its dir + shim namespace. Defaults to <distro>.
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a stratum: the reverse of `add`. On Bedrock Linux, `brl remove`
    /// does it, closing the programs running from it. Elsewhere it deletes its
    /// PATH shims in /strata/.bin, its enter helper, its app-menu entries, unmounts and deletes
    /// its rootfs /strata/<name> (everything installed inside it goes too), and
    /// records the system manifest without it. A bare name it held on PATH goes
    /// to the next stratum that exposes the same binary. Removing the last
    /// stratum also removes the shared PATH entry and sudoers rule.
    Remove {
        /// The stratum's name, as `brl list` or `ls /strata` shows it (debian, ubuntu, fedora).
        name: String,
        /// Print every step without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Don't ask before deleting. Needed when there's no terminal to ask on.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

fn main() {
    if let Err(e) = run() {
        eprintln!("\nerror: {e:#}");
        std::process::exit(1);
    }
}

/// Commands that build from the AUR (`paru`, `android`, `update`) must run as the
/// normal user — `makepkg`/`paru` refuse root and the engine escalates per-step
/// itself. If invoked via `sudo` (SUDO_USER set), bail with a clear message
/// instead of the cryptic "makepkg as root" failure. pkexec (the GUI path) does
/// not set SUDO_USER, so this only catches an explicit `sudo manifest …`.
/// Other bases have no AUR, so there it's fine.
fn refuse_if_run_via_sudo(cmd: &str) -> Result<()> {
    if std::env::var_os("SUDO_USER").is_some() && manifest::base::Base::here() == manifest::base::Base::Arch {
        anyhow::bail!(
            "`manifest {cmd}` builds from the AUR (paru/makepkg), which can't run under sudo.\n\
             Run it WITHOUT sudo — it prompts for your password only when it needs root:\n\
             \n    manifest {cmd}\n"
        );
    }
    Ok(())
}

fn only_on_arch(cmd: &str) -> Result<()> {
    let base = manifest::base::Base::here();
    if base != manifest::base::Base::Arch {
        anyhow::bail!("`manifest {cmd}` gets packages from the AUR, which is Arch's. This system is built on {}.", base.name());
    }
    Ok(())
}

fn run() -> Result<()> {
    match Cli::parse().command {
        Command::Install {
            file,
            dry_run,
            answers,
            before_bedrock,
        } => {
            let (manifest, json) = load_manifest(&file, answers.as_deref(), Here::Not)?;
            let mut ctx = Ctx::new(dry_run);
            ctx.before_bedrock = before_bedrock;
            history::apply(&manifest, &json, Some(install::Mode::Install), &ctx)
        }
        Command::Strata { action } => match action {
            add @ StrataAction::Add { .. } => strata_add(add),
            StrataAction::Remove { name, dry_run, yes } => strata_remove(&name, dry_run, yes),
        },
        Command::Paru => {
            only_on_arch("paru")?;
            refuse_if_run_via_sudo("paru")?;
            let ctx = Ctx::new(false);
            pacman::bootstrap_paru(&ctx)
        }
        Command::Android => {
            refuse_if_run_via_sudo("android")?;
            let ctx = Ctx::new(false);
            if let Some(why) = android::problem(&manifest::base::Spec { distro: ctx.base, ..Default::default() }) {
                anyhow::bail!("{why}");
            }
            android::apply(&manifest::manifest::Android::default(), &ctx)
        }
        Command::Update { dry_run } => {
            if !dry_run {
                refuse_if_run_via_sudo("update")?;
            }
            let ctx = Ctx::new(dry_run);
            update::run(&ctx)
        }
        Command::Files => manifest::renew::print_plan(),
        Command::RefreshIntegration => {
            let mut ctx = Ctx::new(false);
            // Shell integration + .deb/.rpm handler + the GUI wrapper + defaults.
            // First, and deliberately: the package-version hook bakes an
            // absolute path to `manifest`, so it goes stale when the binary
            // moves (a locally-built /usr/local/bin/manifest, then the
            // package's /usr/bin/manifest), and a stale one fails EVERY pacman
            // transaction with "call to execv failed". This is what repairs it,
            // so it must not sit behind another step's `?` — every later step
            // here is one bad `sudo` away from skipping it forever.
            pkglock::repair_hook(&ctx);
            export::repair_hook(&ctx);
            strata::refresh_enter_helpers(&ctx);
            let wrote = manifest::drift::remembered().unwrap_or_default().own;
            ctx.keep = manifest::renew::changed(&wrote).into_keys().collect();
            strata::write_cnf_handler(&ctx)?;
            // write_cnf_handler already refreshes the Android file handlers too
            // (they're registered even without Waydroid — opening an .apk offers
            // to set it up), so there's nothing extra to do here.
            // Everything else the engine wrote for this system's manifest.
            manifest::renew::after_update(&ctx);
            Ok(())
        }
        Command::WindowsSetup { proton } => {
            refuse_if_run_via_sudo("windows-setup")?;
            let ctx = Ctx::new(false);
            winapps_wine::setup(proton, &ctx)
        }
        Command::WinvmApps => {
            let n = winapps::refresh_app_launchers()?;
            println!("  · {n} Windows apps in your menu");
            Ok(())
        }
        Command::Winlink { what: Winlink::Serve } => manifest::winlink::serve(),
        Command::Winlink { what: Winlink::Open { path } } => match manifest::winlink::open(&path)? {
            manifest::winlink::Ending::Closed => Ok(()),
            manifest::winlink::Ending::Failed(why) => anyhow::bail!("Windows says: {why}"),
            manifest::winlink::Ending::NoAnswer => std::process::exit(manifest::winlink::NO_ANSWER),
        },
        Command::WindowsVm { link, debloat, file } => {
            refuse_if_run_via_sudo("windows-vm")?;
            let ctx = Ctx::new(false);
            if link {
                return winapps::link_apps(&ctx);
            }
            if debloat {
                return winapps::apply_debloat(&ctx);
            }
            // Take settings from a manifest when given one, else sensible defaults.
            let vm = match &file {
                Some(f) => {
                    let (m, _) = load_manifest(f, None, Here::Not)?;
                    m.windows
                        .as_ref()
                        .and_then(|w| w.vm.clone())
                        .unwrap_or_default()
                }
                None => manifest::manifest::WindowsVm::default(),
            };
            winapps::setup(&vm, &ctx)
        }
        Command::WinOpen { file } => std::process::exit(winopen::open(&file)?),
        Command::WinRun { tier, proton_version, game_id, slug, program, args } => {
            let tier = match wincompat::Tier::named(&tier) {
                Some(tier) if tier != wincompat::Tier::Vm => tier,
                _ => anyhow::bail!("unknown tier `{tier}` (expected `wine` or `proton`)"),
            };
            let place = winopen::Place { tier, slug, proton: proton_version, game: game_id };
            std::process::exit(winopen::launch(&place, &program, &args)?)
        }
        Command::Compat { what } => compat(what),
        Command::Script { name } => {
            let body = match name.as_str() {
                "android-install" => android::installer_script(manifest::base::Base::here()),
                "waydroid-launch" => android::launcher_script(),
                "waydroid-arm-setup" => android::arm_setup_script(manifest::base::Base::here()),
                "manifest-install-gui" => android::gui_install_script().to_string(),
                "strata-install" => strata::strata_install_script(),
                "windows-install" => winapps_wine::install_script().to_string(),
                "windows-vm-run" => winapps::vm_run_script(),
                "windows-vm-idle" => winapps::vm_idle_script(),
                other => anyhow::bail!("unknown generated script: {other}"),
            };
            print!("{body}");
            Ok(())
        }
        Command::Sync {
            file,
            dry_run,
            keep_apps,
            answers,
            follow,
        } => {
            let address = file.to_string_lossy();
            if follow::is_remote(&address) && follow::followed(&address) {
                println!("This system follows that, so this gets what changed there, as `manifest pull` does.\n");
                if follow.is_some() {
                    follow::run(None, follow, false, &Ctx::new(dry_run))?;
                }
                return follow::pull(follow::Pull::Now, &Ctx::new(dry_run));
            }
            let follow = follow.map(|updates| follow::Follow::at(&address, updates)).transpose()?;
            let (mut manifest, mut json) = load_manifest(&file, answers.as_deref(), Here::With(follow.as_ref()))?;
            if keep_apps {
                json = history::keep_apps(&mut manifest, json)?;
            }
            let ctx = Ctx::new(dry_run);
            history::apply(&manifest, &json, Some(install::Mode::Sync), &ctx)?;
            if follow.is_none() && manifest.follow.is_none() && follow::is_remote(&address) && !dry_run {
                println!("\nTo have what changes there later as well: manifest follow {address}");
            }
            Ok(())
        }
        Command::Follow { address, updates, stop, dry_run } => {
            follow::run(address.as_deref(), updates, stop, &Ctx::new(dry_run))
        }
        Command::Pull { dry_run, check, scheduled } => {
            if !scheduled && !dry_run && !check {
                refuse_if_run_via_sudo("pull")?;
            }
            let how = match (scheduled, check) {
                (_, true) => follow::Pull::Look,
                (true, _) => follow::Pull::Scheduled,
                _ => follow::Pull::Now,
            };
            follow::pull(how, &Ctx::new(dry_run))
        }
        Command::Reconfigure {
            file,
            dry_run,
            keep_apps,
            answers,
        } => {
            let (mut manifest, mut json) = load_manifest(&file, answers.as_deref(), Here::With(None))?;
            if keep_apps {
                json = history::keep_apps(&mut manifest, json)?;
            }
            let ctx = Ctx::new(dry_run);
            // Compared with the last-applied manifest: only what the edit needs is
            // done, up to a full sync if something has to be installed.
            history::apply(&manifest, &json, None, &ctx)
        }
        Command::Diff { file, answers } => {
            let Some(file) = file else { return history::show_changes() };
            let (manifest, _) = load_manifest(&file, answers.as_deref(), Here::With(None))?;
            let applied = history::recorded()?.map(|json| history::resolved(&json)).transpose()?;
            diff::run(&manifest, applied.as_ref());
            Ok(())
        }
        Command::History { versions } => {
            if versions {
                pkglock::show()
            } else {
                history::show()
            }
        }
        Command::Packages { file, check, answers } => {
            let raw = follow::read(&file.to_string_lossy())?;
            let answers = answers.as_deref().map(survey::read_answers).transpose()?.unwrap_or_default();
            let manifest = load::load(&raw, &answers, false)?.manifest;
            if check {
                return lookup::check(&manifest, &Ctx::new(false));
            }
            let (packages, repos) = install::packages(&manifest)?;
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "repos": repos, "packages": packages }))?);
            Ok(())
        }
        Command::Current => {
            print!("{}", history::current_json().context("no manifest has been applied to this system yet")?);
            Ok(())
        }
        Command::Answers { changes, from, json, dry_run } => {
            manifest::answers::run(&manifest::answers::Request { changes: &changes, from: from.as_deref(), json, dry_run })
        }
        Command::Snapshot { name, dry_run } => history::snapshot(name.as_deref(), &Ctx::new(dry_run)),
        Command::View { id, answers } => {
            let view = match answers {
                Some(answers) => history::view_answers(&answers)?,
                None => history::view(id.as_deref())?,
            };
            println!("{view}");
            Ok(())
        }
        Command::Rollback { reference, dry_run } => {
            history::rollback(reference.as_deref(), dry_run)
        }
        Command::RestoreVersions { reference } => {
            pkglock::restore(reference.as_deref(), &Ctx::new(false))
        }
        Command::Bedrock { dry_run } => manifest::bedrock::after_conversion(&Ctx::new(dry_run)),
        Command::RestorePoints { action } => {
            if let Some(done) = restore::as_root_again() {
                return done;
            }
            match action {
                None => restore::show(),
                Some(RestoreAction::Use { which }) => restore::go_back_to(&which),
                Some(RestoreAction::Stay) => restore::stay(),
                Some(RestoreAction::Make { before, holder }) => restore::make(before.as_deref(), holder),
                Some(RestoreAction::Delete { which }) => restore::delete(&which),
                Some(RestoreAction::List) => {
                    println!("{}", serde_json::to_string_pretty(&restore::list())?);
                    Ok(())
                }
                Some(RestoreAction::BeforePackages) => restore::before_packages(),
                Some(RestoreAction::Started) => restore::started(),
            }
        }
        Command::EarlyStrata => manifest::brl::build_early(),
        Command::Unsynced { line } => Err(manifest::unsynced::run(&line).into()),
        Command::ZyppPlugin { job } => manifest::zypp::talk(&job),
        Command::SnapshotPackages => {
            pkglock::snapshot(&Ctx::new(false))?;
            pkglock::spare_the_next_start();
            Ok(())
        }
        Command::SecureBoot { action } => {
            let ctx = Ctx::new(false);
            match action {
                None => secureboot::status(&ctx),
                Some(SecureBootAction::Enroll) => secureboot::enroll(&ctx),
                Some(SecureBootAction::Fetch { dir }) => secureboot::fetch(&dir.to_string_lossy(), false, &ctx),
            }
        }
        Command::PinVersions { state } => match state.as_deref() {
            Some("on") | Some("true") => pkglock::set_pin(true, &Ctx::new(false)),
            Some("off") | Some("false") => pkglock::set_pin(false, &Ctx::new(false)),
            None => {
                println!(
                    "Version pin is {}.\n  Enable:  manifest pin-versions on\n  Disable: manifest pin-versions off",
                    if pkglock::pin_status() { "ON (holding current versions)" } else { "OFF (newest updates)" }
                );
                Ok(())
            }
            Some(other) => anyhow::bail!("unknown state `{other}` — use `on` or `off`"),
        },
        Command::Describe { file, answers } => {
            let raw = follow::read(&file.to_string_lossy())?;
            let summary = manifest::describe::summary(&raw)?;
            let mut out = serde_json::to_value(&summary)?;
            let mut problems = 0;
            if let Some(path) = answers {
                let txt = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading answers file {}", path.display()))?;
                let given: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&txt)
                    .with_context(|| format!("{} must be a JSON object of answers", path.display()))?;
                let found = manifest::survey::check_answers(&summary.survey, &given);
                problems = found.len();
                out["problems"] = serde_json::to_value(found)?;
            }
            println!("{}", serde_json::to_string_pretty(&out)?);
            if problems > 0 {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Port { file, to } => {
            let mut doc: serde_json::Value = serde_json::from_str(&follow::read(&file.to_string_lossy())?)?;
            let to: manifest::base::Spec = serde_json::from_value(to.into())?;
            let root = doc.as_object_mut().context("the manifest is not a JSON object")?;
            for change in manifest::port::looked_up(root, &to)? {
                eprintln!("  · {change}");
            }
            println!("{}", serde_json::to_string_pretty(&doc)?);
            Ok(())
        }
        Command::Verify { file } => {
            let raw = follow::read(&file.to_string_lossy())?;
            // Expand plugin blocks first, so an unknown block is a verify error
            // and the reported package count includes what plugins contribute.
            let expanded = manifest::plugins::expand(&raw)?;
            let manifest = Manifest::from_str(&expanded)?;
            let kernel = kernel::resolve(manifest.system.kernel.as_deref())?;
            manifest::repos::check(&manifest.repos.custom)?;
            manifest::survey::check_survey(&manifest.survey)?;
            manifest::survey::check_types(&manifest.survey)?;
            manifest::survey::check_types(&manifest.settings)?;
            let default_note = if manifest.system.kernel.is_none() {
                " (default)"
            } else {
                ""
            };
            let plugin_note = if expanded != raw {
                " (plugins expanded)"
            } else {
                ""
            };
            println!(
                "✓ valid — schema v{}, {} package(s), kernel: {}{}{}",
                manifest.schema_version,
                manifest.packages.len(),
                kernel.package,
                default_note,
                plugin_note,
            );
            for w in manifest::advice::warnings(&manifest) {
                println!("  · warning: {w}");
            }
            Ok(())
        }
        Command::Desktops => {
            println!("Supported desktops (use as \"desktop\" in a manifest):\n");
            for r in desktop::catalog() {
                let kind = match r.session {
                    desktop::Session::Wayland => "wayland",
                    desktop::Session::X11 => "x11",
                    desktop::Session::Both => "wayland/x11",
                };
                let dm = r.default_dm.unwrap_or("(tty)");
                println!(
                    "  {:<14} {:<12} dm:{:<14} {}",
                    r.key, kind, dm, r.display_name
                );
                println!("                 {}", r.notes);
            }
            println!("\nOverride the login manager with the manifest's \"display_manager\" field.");
            Ok(())
        }
        Command::Kernels => {
            println!("Supported kernels (use as system.kernel in a manifest):\n");
            for k in kernel::catalog() {
                let def = if k.key == kernel::DEFAULT_KEY {
                    "  [default]"
                } else {
                    ""
                };
                println!("  {:<16} {}{}", k.key, k.display, def);
                println!("                   {}", k.notes);
            }
            println!(
                "\nUnset system.kernel installs `{}`. Headers are installed alongside.",
                kernel::DEFAULT_KEY
            );
            Ok(())
        }
        Command::Export {
            output,
            install_hook,
        } => export::run(output.as_deref(), install_hook, &Ctx::new(false)),
    }
}

/// Read a manifest, run its survey (using `answers` when unattended), inject the
/// answers, and fold in any conditional packages. Returns the parsed manifest
/// plus the final substituted JSON (recorded into the rollback history so a
/// re-apply reproduces exactly this state). Shared by `install` and `sync`.
/// `manifest strata add <distro>` — add a stratum to this system and apply it.
/// Bases off the current system captured as a manifest (so existing strata are
/// preserved), upserts the new stratum, applies just the strata step (bootstrap
/// + shims), and records the updated manifest to the rollback history.
fn strata_add(action: StrataAction) -> Result<()> {
    let StrataAction::Add {
        distro,
        expose,
        suite,
        name,
    } = action
    else {
        unreachable!("strata_add takes the add action");
    };
    let ctx = Ctx::new(false);
    let name = name.unwrap_or_else(|| distro.clone());

    let mut root = system_manifest()?;
    export::add_stratum(&mut root, &name, &distro, suite.as_deref(), &expose);

    // Apply only the strata (bootstrap the new rootfs + regenerate shims) — not
    // the whole install pipeline.
    let strata_val = root.get("strata").cloned().unwrap_or_else(|| serde_json::json!([]));
    let strata: Vec<manifest::manifest::Stratum> = serde_json::from_value(strata_val)
        .context("re-reading the strata list after adding one")?;
    strata::check(&strata)?;
    strata::apply(&strata, system::current_locale().as_deref(), &ctx)?;
    if brl::running() {
        manifest::bedrock::apply(&brl::with_pins(&Default::default(), &strata), &ctx)?;
    }
    // Refresh the shell integration (PATH + command-not-found) so re-running
    // `strata add` on an older system also updates it.
    strata::write_cnf_handler(&ctx)?;

    // Record the updated system manifest so rollback/diff see the new stratum.
    let json = serde_json::to_string_pretty(&root)? + "\n";
    let mname = root
        .get("meta")
        .and_then(|m| m.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("system")
        .to_string();
    history::record(&json, &mname, &ctx);
    println!("\n✓ stratum '{name}' ({distro}) added.");
    let exposed = if expose.is_empty() { String::new() } else { format!(" ({})", expose.join(", ")) };
    if brl::running() {
        println!("  · its programs{exposed} are on PATH already; the package manager needs sudo as usual");
        return Ok(());
    }
    println!(
        "  · exposed binaries{exposed} are on PATH in new shells. To use them now:\n\
         \x20     exec $SHELL   # or open a new terminal\n\
         \x20   Run them WITHOUT sudo — the shim elevates itself."
    );
    Ok(())
}

/// `manifest strata remove <name>`: take a stratum off this system and record
/// the system manifest without it. The reverse of [`strata_add`]: the same
/// manifest is the base, the stratum is dropped from it, the host side is undone
/// by `strata::remove`, and the result goes to the rollback history.
fn strata_remove(name: &str, dry_run: bool, yes: bool) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Write};
    let ctx = Ctx::new(dry_run);

    let mut root = system_manifest()?;
    let listed = export::remove_stratum(&mut root, name);
    let strata_val = root.get("strata").cloned().unwrap_or_else(|| serde_json::json!([]));
    let remaining: Vec<manifest::manifest::Stratum> = serde_json::from_value(strata_val)
        .context("re-reading the strata list after removing one")?;

    if !dry_run && !yes {
        if !std::io::stdin().is_terminal() {
            anyhow::bail!(
                "`manifest strata remove {name}` deletes the '{name}' stratum and everything \
                 installed in it. Pass --yes to confirm without a terminal."
            );
        }
        eprint!(
            "Remove stratum '{name}'? This closes its programs and deletes everything \
             installed in it. [y/N] "
        );
        std::io::stderr().flush().ok();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES") {
            println!("Nothing removed.");
            return Ok(());
        }
    }

    strata::remove(name, &remaining, &ctx)?;
    if !listed {
        println!("  · note: '{name}' wasn't in this system's manifest, only its files were left");
    }

    let json = serde_json::to_string_pretty(&root)? + "\n";
    let mname = root
        .get("meta")
        .and_then(|m| m.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("system")
        .to_string();
    if dry_run {
        let left: Vec<&str> = remaining.iter().map(|s| s.name.as_str()).collect();
        println!(
            "  · the recorded manifest would list strata: {}",
            if left.is_empty() { "(none)".to_string() } else { left.join(", ") }
        );
    }
    history::record(&json, &mname, &ctx);
    if dry_run {
        println!("\n(dry run) stratum '{name}' would be removed.");
    } else {
        println!("\n✓ stratum '{name}' removed.");
    }
    Ok(())
}

/// What a manifest is for.
enum Here<'a> {
    /// A system that has none yet.
    Not,
    /// This one, which has users and a boot loader that one from somewhere else
    /// doesn't know. And what it's to follow from now on.
    With(Option<&'a follow::Follow>),
}

/// Read a manifest and its answers and get it ready to apply, asking on a
/// terminal what the answers leave open. See [`manifest::load`].
fn load_manifest(
    file: &std::path::Path,
    answers: Option<&std::path::Path>,
    here: Here,
) -> Result<(Manifest, String)> {
    use std::io::IsTerminal;
    let file = file.to_string_lossy();
    let mut raw = follow::read(&file)?;
    if let Here::With(follow) = here {
        if follow::is_remote(&file) {
            raw = follow::for_here(&raw)?;
        }
        if let Some(follow) = follow {
            raw = follow::following(&raw, follow)?;
        }
    }
    let answers = answers.map(survey::read_answers).transpose()?.unwrap_or_default();
    let ask = std::io::stdin().is_terminal();
    let loaded = match manifest::answers::from_before(&raw, &answers) {
        Some(before) => {
            if !before.is_empty() {
                let ids: Vec<&str> = before.keys().map(String::as_str).collect();
                eprintln!("  · your answers from before are used again: {}", ids.join(", "));
            }
            load::load_again(&raw, before, &answers, ask)?
        }
        None => load::load(&raw, &answers, ask)?,
    };
    if let Some(note) = loaded.note() {
        eprintln!("  · note: {note}");
    }
    Ok((loaded.manifest, loaded.recorded))
}

/// This system's manifest, to change and record again: the last one applied,
/// with what was changed by hand since. Only a system no manifest was ever
/// applied to is captured instead: a capture has no files, theme or settings in
/// it, so recording one over a real manifest would lose them.
fn system_manifest() -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&history::with_changes()?.0)?)
}

fn compat(what: Option<Compat>) -> Result<()> {
    match what {
        None => {
            let all = outcomes::all();
            if all.is_empty() {
                println!("No Windows app has been opened here yet.");
            }
            for o in &all {
                let how = match &o.why {
                    _ if o.worked => "worked".to_string(),
                    Some(why) => format!("didn't work: {}", why.text()),
                    None => "didn't work".to_string(),
                };
                println!("{}  {} with {} ({}): {how}", o.day, o.app, o.tier.label(), o.runner);
            }
            println!("\nSharing is {}.", if outcomes::sharing() == Some(true) { "on" } else { "off" });
        }
        Some(Compat::Check { file }) => {
            let (app, a) = winopen::look(&file)?;
            let advice = winopen::advice(&app, &a);
            println!("{}: try {}", app.name(), advice.tier().label());
            for why in a.reasons.iter().chain(&advice.why) {
                println!("  · {why}");
            }
            let then: Vec<&str> = advice.order[1..].iter().map(|t| t.label()).collect();
            println!("If that doesn't work: {}", then.join(", then "));
        }
        Some(Compat::Share { to: None }) => {
            println!("{}\n\nSharing is {}.", winopen::SHARE, if outcomes::sharing() == Some(true) { "on" } else { "off" });
        }
        Some(Compat::Share { to: Some(to) }) => {
            outcomes::share(to == "on")?;
            println!("Sharing is {to}.{}", if to == "on" { " It starts with the next app. `manifest compat share` says what is sent." } else { " Nothing is sent." });
        }
        Some(Compat::Forget) => {
            outcomes::forget()?;
            println!("Forgotten.");
        }
    }
    Ok(())
}
