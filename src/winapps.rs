//! The **Windows VM tier** (`docs/strata-design.md` §14, Phase 6b) — individual
//! Windows apps painted onto the Linux desktop, for everything the wine tier
//! ([`crate::windows`]) can't run.
//!
//! ## What this is, and what it deliberately isn't
//!
//! The heavy lifting is done by FreeRDP, by **dockur/windows** (a container that installs
//! Windows unattended) and by the files of **[WinApps]** that make Windows allow a program
//! in a window of its own. The last two are **GPL-3.0**; this repo is MIT. So, exactly as
//! [`crate::strata`]'s design rules out vendoring crossfs (§1.3), we **never copy
//! their source into this tree**. We:
//!
//! 1. install them as *separate components* (AUR package / upstream clone),
//! 2. generate their configuration from the manifest, and
//! 3. drive their CLIs.
//!
//! That's the same "thin orchestrator of standard tools" contract as pacman,
//! debootstrap and waydroid — and it keeps the licence boundary clean.
//!
//! ## How an app gets onto the screen
//!
//! `windows-vm-run` starts Windows if needed and hands the app to [`crate::winlink`]: one
//! connection, shared by all apps, that shows each Windows window as a window of its own.
//! Nothing else connects, and there's no desktop to fall back to: Windows for one user
//! has room for one session, and everything else that asked for one got in the way.
//!
//! ## Why it's lazy
//!
//! Setting this up downloads and installs a **real Windows** (multi-GB, tens of
//! minutes, and the user's own licence question). Nothing here runs at install
//! time: `manifest windows-vm` is invoked on demand, the same "add if used" flow
//! as strata/Android/wine.
//!
//! [WinApps]: https://github.com/winapps-org/winapps

use crate::exec::Ctx;
use crate::manifest::WindowsVm;
use crate::winlink;
use anyhow::{bail, Context, Result};

/// Where the generated compose file lives (user-owned; it holds the VM's spec).
const COMPOSE_DIR: &str = "$HOME/.local/share/manifest-os/windows-vm";
/// WinApps reads this.
const WINAPPS_CONF_DIR: &str = "$HOME/.config/winapps";
/// The idle timeout, kept as data so the watchdog script can stay a thin stub.
const IDLE_CONF: &str = "/etc/manifest-os/windows-vm.conf";

/// Set up the Windows VM tier. Long-running and interactive by nature — the user
/// watches Windows install in a browser — so this is a command, never a step in
/// `install`.
pub fn setup(vm: &WindowsVm, ctx: &Ctx) -> Result<()> {
    let backend = vm.backend();
    if !BACKENDS.contains(&backend) {
        bail!("windows.vm.backend must be docker, podman or libvirt (got '{backend}')");
    }
    println!("  · Windows VM tier — backend: {backend}");
    if backend == "podman" && !ctx.dry_run && roots_disk(std::path::Path::new(&expand(&format!("{COMPOSE_DIR}/storage")))) {
        bail!(
            "this Windows was installed through Docker, so its disk belongs to root and Podman can't use it. \
             Keep windows.vm.backend on docker, or hand the disk over first:\n    \
             sudo docker rm -f WinApps\n    sudo chown -R \"$USER\": \"{COMPOSE_DIR}/storage\""
        );
    }
    if backend == "libvirt" {
        println!(
            "  · libvirt backend: you provide the Windows VM; this only configures WinApps \
             to connect to it"
        );
    }

    ensure_deps(vm, ctx)?;
    ensure_winapps(ctx)?;

    // The ISO is fetched automatically — say so, because "where do I get Windows?"
    // is the first thing a newcomer wonders.
    println!(
        "  · Windows {} will be downloaded from Microsoft automatically (no ISO to find)",
        vm.version()
    );

    // Offer the product key here rather than demanding it in the manifest: a key
    // is a licence credential, and Windows runs fine without one.
    let mut vm = vm.clone();
    if vm.product_key.is_none() {
        if let Some(k) = prompt_product_key() {
            vm.product_key = Some(k);
        }
    }
    // Only before the first install: the size becomes the partition layout, and
    // changing it afterwards means evicting the Recovery partition Windows puts
    // behind C:. Asking again later would imply a choice that isn't free.
    if vm.disk.is_none() && !guest_disk_exists() {
        if let Some(d) = prompt_disk_size(vm.disk()) {
            vm.disk = Some(d);
        }
    }
    let vm = &vm;

    // The Windows account password is written into the guest while Windows
    // installs, and nothing afterwards can change it from out here. Minting a
    // fresh one on a re-run therefore doesn't rotate anything -- it just locks
    // us out of the guest we already have, and every RDP connect dies at
    // post_connect with no message that says why. So: an existing setup's
    // password wins, and a new one is only generated when there is nothing yet
    // to be locked out of.
    let pass = vm
        .password
        .clone()
        .or_else(|| password_in_compose(&read_existing_compose().unwrap_or_default()))
        .unwrap_or_else(generated_password);
    if vm.password.is_some() {
        println!(
            "  · note: a password in the manifest is a credential leak if you share it — \
             prefer omitting it and letting one be generated"
        );
    }

    // The lazy runtime: on-demand start + idle stop, mirroring Android's
    // waydroid-launch/waydroid-idle. Thin stubs so `pacman -Syu` updates them.
    write_root_if_changed(
        ctx,
        "/usr/local/bin/windows-vm-run",
        &crate::android::thin_stub("windows-vm-run"),
        true,
    )?;
    let idle = vm.idle_minutes.unwrap_or(30);
    println!(
        "  · lazy lifecycle: the VM starts when an app needs it{}",
        if idle == 0 { ", and stays up (idle_minutes: 0)".to_string() }
        else { format!(", and stops after {idle} min idle") }
    );
    // The timeout is data; the script is a stub. Anything written as a real
    // file at setup time is stale forever -- `pacman -Syu` regenerates stubs,
    // never files -- and a watchdog that stops a running Windows install is
    // exactly the kind of fix that has to reach people who already ran setup.
    write_root_if_changed(
        ctx,
        IDLE_CONF,
        &format!("# Generated by ManifestOS. Minutes of disuse before the Windows VM stops;\n\
                  # 0 never stops it. Edit the manifest's windows.vm.idle_minutes.\n\
                  IDLE_MINUTES={idle}\n"),
        false,
    )?;
    write_root_if_changed(
        ctx,
        "/usr/local/bin/windows-vm-idle",
        &crate::android::thin_stub("windows-vm-idle"),
        true,
    )?;
    write_root_if_changed(ctx, "/usr/local/bin/manifest-freerdp", freerdp_wrapper(), true)?;
    write_root_if_changed(
        ctx,
        "/etc/systemd/user/windows-vm-idle.service",
        idle_service_unit(),
        false,
    )?;
    write_root_if_changed(
        ctx,
        "/etc/systemd/user/windows-vm-idle.timer",
        idle_timer_unit(),
        false,
    )?;
    ctx.shell("systemctl --user enable --now windows-vm-idle.timer >/dev/null 2>&1 || true", false)?;

    // WinApps' own config: how it reaches the guest.
    ctx.shell(&format!("mkdir -p \"{WINAPPS_CONF_DIR}\""), false)?;
    ctx.write_user(
        &expand(&format!("{WINAPPS_CONF_DIR}/winapps.conf")),
        &winapps_conf(vm, &pass),
    )?;
    ctx.shell(&format!("chmod 600 \"{WINAPPS_CONF_DIR}/winapps.conf\""), false)?;

    if backend != "libvirt" {
        ctx.shell(&format!("mkdir -p \"{COMPOSE_DIR}\""), false)?;
        // Debloat runs *during Windows setup* via dockur's /oem hook, so the junk
        // never gets a first run. Off only if the manifest says so.
        // The guest MUST be told to allow arbitrary RemoteApp programs, or every
        // launch is refused and FreeRDP exits instantly -- which looks exactly
        // like "the window didn't open". WinApps ships the registry files that
        // do it (oem/RDPApps.reg sets TSAppAllowList\fDisabledAllowList=1), and
        // dockur runs C:\OEM\install.bat during Windows setup.
        //
        // Their files are GPL-3.0, so they are COPIED AT RUNTIME from the clone
        // on the user's machine -- never into this tree. Same boundary as the
        // rest of this module.
        ctx.shell(&format!("mkdir -p \"{COMPOSE_DIR}/oem\""), false)?;
        ctx.shell(&setup_oem_step(), false)?;
        if vm.debloat.unwrap_or(true) {
            println!("  · debloating: removing preinstalled Store apps, Cortana and telemetry");
            ctx.write_user(&expand(&format!("{COMPOSE_DIR}/oem/debloat.ps1")), &debloat_ps1())?;
            // Chain onto WinApps' install.bat rather than replacing it: dockur
            // runs exactly one install.bat, and theirs is the one that enables
            // RemoteApp. Ours must not be what overwrites it.
            ctx.shell(&setup_debloat_bat_step(), false)?;
            // No WinApps oem at all: our own bat is better than nothing.
            ctx.shell(&setup_fallback_bat_step(), false)?;
        }
        // Last, so it appends to whichever install.bat the steps above settled
        // on. NOT gated on `debloat` -- a single-window app depends on this.
        println!(
            "  · guest setup: turning off Windows' automatic sign-in, so apps can open \
             in their own windows"
        );
        println!(
            "    (this is why http://localhost:8006 shows a lock screen — sign in there \
             if you want the full desktop)"
        );
        ctx.shell(&setup_autologon_step(), false)?;
        println!(
            "  · guest setup: allowing apps to launch from your home folder (Windows blocks \
             programs on a network drive, and the prompt is fatal to a single-window app)"
        );
        ctx.shell(&setup_guest_policy_step(), false)?;
        // A browser that renders. Edge is Chromium and Chromium comes across
        // RemoteApp blank, so every web sign-in is dead without this.
        println!(
            "  · guest setup: installing Waterfox as the browser (Edge can't render in a \
             single-window app, so web sign-ins need it)"
        );
        ctx.write_user(
            &expand(&format!("{COMPOSE_DIR}/oem/manifest-browser.ps1")),
            &browser_setup_ps1(WATERFOX_URL),
        )?;
        ctx.shell(&setup_browser_bat_step(), false)?;
        ctx.shell(&setup_installed_step(), false)?;
        let compose = compose_yaml(vm, &pass);
        ctx.write_user(&expand(&format!("{COMPOSE_DIR}/compose.yaml")), &compose)?;
        // WinApps reads ~/.config/winapps/compose.yaml — the path is hardcoded in
        // its script, not configurable — and it inspects a container hardcoded to
        // the name "WinApps". Without both, it exits "no such object: WinApps"
        // before it ever tries RDP. Same file, same absolute volumes, so the two
        // copies describe one container over one disk.
        ctx.write_user(&expand(&format!("{WINAPPS_CONF_DIR}/compose.yaml")), &compose)?;

        // An earlier setup named the container manifest-windows. Retire it, or it
        // holds ports 3389/8006 and WinApps still can't find what it's looking
        // for. The Windows disk lives in the storage volume, so nothing is lost.
        ctx.shell(
            &format!(
                "{docker}                 if dk inspect manifest-windows >/dev/null 2>&1; then                   echo '  · renaming the Windows container to what WinApps expects (your Windows install is kept)'
                   dk stop -t 120 manifest-windows >/dev/null 2>&1 || true
                   dk rm manifest-windows >/dev/null 2>&1 || true
                 fi",
                docker = docker_fn()
            ),
            false,
        )?;
        println!("  · starting the Windows container (first run installs Windows)");
        let up = if backend == "podman" {
            podman_up_step()
        } else {
            // `usermod -aG docker` does NOT affect the session already running, so
            // the socket is unreachable until re-login. Try the current session,
            // then `sg docker` (picks up the new membership without logging out),
            // then root. Whichever works, the container comes up now.
            format!(
                "cd \"{COMPOSE_DIR}\" && {{                    docker compose up -d 2>/dev/null                    || {{ echo '  · using the newly-added docker group (no re-login needed)';                          sg docker -c 'docker compose up -d'; }} 2>/dev/null                    || {{ echo '  · falling back to running docker as root';                          sudo docker compose up -d; }}; }}"
            )
        };
        if backend == "docker" {
            ctx.shell(PODMAN_AWAY, false)?;
        }
        ctx.shell(&up, false)?;
        // Deliberately does NOT touch the activity file. The watchdog already
        // counts from the container's start, and an activity file newer than
        // that start is exactly how it knows something has *used* the VM --
        // which is what tells an install apart from an idle desktop.
        println!();
        println!("  Windows is installing inside the container. Watch it at:");
        println!("      http://localhost:8006");
        println!("  This takes a while (typically 20-40 minutes) and needs no input.");
        println!("  After that, open any .exe or .msi: what it installs appears in your menu.");
    }
    Ok(())
}

/// Puts what's installed in Windows in the menu: `manifest windows-vm --link`. Opening an
/// installer does this by itself, so it's for what was installed some other way.
pub fn link_apps(ctx: &Ctx) -> Result<()> {
    ctx.shell(&vm_up_step(), false)?;
    // An older version had WinApps install launchers of its own, and each of those makes
    // its own connection, which takes Windows from the apps that are open.
    ctx.shell(retire_winapps_step(), false)?;
    println!("  · finding the apps installed in Windows");
    match refresh_app_launchers()? {
        0 => println!("  · no Windows apps found yet. Open an installer and they appear by themselves"),
        n => println!("  · {n} Windows apps in your menu"),
    }
    Ok(())
}

/// Has Windows list its Start menu, and makes a launcher for each app in it. Returns how
/// many there are, and says which are new.
pub fn refresh_app_launchers() -> Result<usize> {
    // An installer that ends and the menu in Windows that changed both ask for it.
    let _turn = winlink::turn("apps-lock")?;
    let menu = std::path::PathBuf::from(expand("$HOME/.local/share/applications"));
    let had = app_names(&menu);
    let list = winlink::dir().join("apps.tsv");
    let _ = std::fs::remove_file(&list);
    winlink::run("apps.ps1")?;
    let tsv = std::fs::read_to_string(&list).context("Windows didn't list its apps")?;
    let count = write_app_launchers(&tsv, &winlink::dir().join("icons"), &menu)?;
    let new: Vec<String> = app_names(&menu).into_iter().filter(|n| !had.contains(n)).collect();
    if !new.is_empty() {
        let text = match new.len() {
            1..=4 => format!("Added to your apps: {}", new.join(", ")),
            n => format!("Added {n} Windows apps to your apps"),
        };
        println!("  · {text}");
        winlink::notify(&text);
    }
    Ok(count)
}

/// The names of the installed Windows apps in the menu.
fn app_names(menu: &std::path::Path) -> std::collections::BTreeSet<String> {
    let entries = std::fs::read_dir(menu).into_iter().flatten().flatten();
    entries
        .filter(|e| e.file_name().to_string_lossy().starts_with("manifest-winvm-app-"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| t.lines().find_map(|l| l.strip_prefix("Name=").map(String::from)))
        .collect()
}

/// Takes out what WinApps' own installer put in the menu. Does nothing where it never ran.
/// Pure — unit-tested.
fn retire_winapps_step() -> &'static str {
    r#"command -v winapps >/dev/null 2>&1 || [ -x "$HOME/.local/bin/winapps" ] || exit 0
       SETUP="$HOME/.local/share/manifest-os/winapps/setup.sh"
       [ -x "$SETUP" ] || exit 0
       echo '  · taking out the launchers WinApps made'
       "$SETUP" --user --uninstall >/dev/null 2>&1
       [ ! -e /usr/local/bin/winapps ] || "$SETUP" --system --uninstall >/dev/null 2>&1
       true"#
}

/// Starts Windows if it's stopped, and waits until it can be reached. Pure — unit-tested.
fn vm_up_step() -> String {
    format!(
        r#"{docker}{start}{rdpready}
       [ -f "{COMPOSE_DIR}/compose.yaml" ] || {{ echo "The Windows VM isn't set up yet. Set it up with: manifest windows-vm" >&2; exit 1; }}
       if [ "$(dk inspect -f '{{{{.State.Running}}}}' WinApps 2>/dev/null)" != true ]; then
         echo '  · starting Windows (it is stopped when idle)'
         start_vm >/dev/null 2>&1 ||
           {{ echo '  ! could not start the Windows container' >&2; exit 1; }}
       fi
       wait_ready 180 || {{
         echo '  ! Windows is not ready yet, so nothing was changed.' >&2
         echo '    If it is still installing, watch http://localhost:8006 and try again later.' >&2
         exit 1; }}
       # This counts as using it, or the idle watchdog may stop it meanwhile.
       mkdir -p "${{XDG_STATE_HOME:-$HOME/.local/state}}"
       : > "${{XDG_STATE_HOME:-$HOME/.local/state}}/windows-vm-activity""#,
        docker = docker_fn(),
        start = start_vm_fn(),
        rdpready = rdp_ready_fn(),
    )
}

/// Applies the debloat to a Windows that is **already installed**.
///
/// The one that runs during setup can't be run again, so a Windows from before the list
/// grew keeps the shorter one. Asked for rather than automatic: removing app packages takes
/// minutes, and nobody wants to wait for that when they open an app.
///
/// The stamp is only for a run that left nothing out: it takes the offer away.
pub fn apply_debloat(ctx: &Ctx) -> Result<()> {
    ctx.shell(&vm_up_step(), false)?;
    println!("  · applying the debloat to the installed Windows");
    println!("    Removing app packages takes a few minutes. Nothing is uninstalled that an");
    println!("    app you added depends on: see the list in the source.");
    let (script, result) = (winlink::dir().join("debloat.ps1"), winlink::dir().join("debloat-result"));
    ctx.write_user(&script.to_string_lossy(), &debloat_runtime_ps1())?;
    if ctx.dry_run {
        return Ok(());
    }
    let _ = std::fs::remove_file(&result);
    winlink::run("debloat.ps1")?;
    let said = std::fs::read_to_string(&result).unwrap_or_default();
    match said.trim() {
        "ok" => {
            std::fs::write(expand(&format!("{COMPOSE_DIR}/.debloat-applied")), "")?;
            println!("  · debloat applied");
        }
        "" => bail!("the debloat did not report back, so it may not have finished"),
        other => println!("  ! debloat partly applied. Skipped {}.", other.trim_start_matches("partial: ")),
    }
    Ok(())
}

/// Turns the list of apps from Windows into launchers, and removes those of apps that are
/// gone. Returns how many there are.
fn write_app_launchers(tsv: &str, icons: &std::path::Path, dir: &std::path::Path) -> Result<usize> {
    std::fs::create_dir_all(dir)?;
    let mut made = Vec::new();
    for line in tsv.trim_start_matches('\u{feff}').lines() {
        let mut fields = line.trim_end().split('\t').map(str::trim);
        let (Some(name), Some(target)) = (fields.next(), fields.next()) else { continue };
        if name.is_empty() || target.is_empty() || !is_user_app(target) {
            continue;
        }
        let icon = fields
            .next()
            .filter(|i| !i.is_empty() && !i.contains('/'))
            .map(|i| icons.join(i))
            .filter(|i| i.is_file())
            .map_or("applications-other".into(), |i| i.to_string_lossy().into_owned());
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName={name}\n\
             Comment=Windows app (Manifest OS Windows VM)\n\
             Exec=windows-vm-run \"{exec}\"\nTryExec=/usr/local/bin/windows-vm-run\n\
             Icon={icon}\nTerminal=false\nCategories=Utility;X-Windows;\n",
            exec = exec_quote(target),
        );
        let file = format!("manifest-winvm-app-{}.desktop", slugify(name));
        std::fs::write(dir.join(&file), entry)?;
        if !made.contains(&file) {
            made.push(file);
        }
    }
    // An empty list is more likely one that went wrong than a Windows without any apps.
    if !made.is_empty() {
        for old in std::fs::read_dir(dir)?.flatten() {
            let name = old.file_name().to_string_lossy().into_owned();
            if name.starts_with("manifest-winvm-app-") && !made.contains(&name) {
                let _ = std::fs::remove_file(old.path());
            }
        }
    }
    Ok(made.len())
}

/// Escape a Windows path for a `.desktop` `Exec=` line. Pure — unit-tested.
///
/// A backslash goes through **two** unescapings on the way to the program: the
/// desktop-entry value parser, then Exec's own quoting. So each one has to be
/// written four times. Getting this wrong is not a cosmetic problem — the entry
/// fails validation and launchers simply never appear, which is exactly how
/// Inventor stayed missing from the menu after it had supposedly been added.
/// (Single quotes are a *reserved character* here and are not an alternative.)
fn exec_quote(path: &str) -> String {
    path.replace('\\', "\\\\\\\\").replace('"', "\\\\\"")
}

/// Whether a Start Menu target is something the user installed, rather than a
/// Windows accessory. Nobody sets up a Windows VM to get Character Map.
/// Pure — unit-tested.
fn is_user_app(target: &str) -> bool {
    let t = target.to_ascii_lowercase().replace('/', "\\");
    !(t.contains("\\windows\\") || t.contains("\\system32\\") || t.contains("\\syswow64\\"))
}

/// A filename-safe slug for a `.desktop` name. Pure — unit-tested.
fn slugify(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let s = out.trim_matches('-').to_string();
    if s.is_empty() { "app".into() } else { s }
}

/// What can run the VM.
pub(crate) const BACKENDS: [&str; 3] = ["docker", "podman", "libvirt"];

/// Host packages the tier needs, by the engine's names. FreeRDP is the actual
/// window transport.
pub(crate) fn packages(backend: &str) -> Vec<&'static str> {
    // `dialog` drives WinApps' setup wizard; gawk/curl/netcat are used by its
    // scripts. Missing any of them fails only at `--link`, long after setup.
    let mut pkgs = vec![
        // zenity is what makes opening a file show a progress window instead of
        // a terminal (see android::gui_install_script). GTK4, so it matches the
        // rest of the desktop.
        "freerdp", "iproute2", "libnotify", "git", "dialog", "gawk", "curl", "openbsd-netcat",
        "zenity",
    ];
    match backend {
        "podman" => pkgs.extend(["podman", "podman-compose"]),
        "libvirt" => pkgs.extend(["libvirt", "qemu-full", "virt-manager"]),
        // `sg`, from shadow, reaches Docker before you have logged in again.
        _ => pkgs.extend(["docker", "docker-compose", "shadow"]),
    }
    pkgs
}

fn ensure_deps(vm: &WindowsVm, ctx: &Ctx) -> Result<()> {
    // Every root step below is skipped when it has already been done. `--needed`
    // makes pacman a no-op, but it still asks for a password -- and this command
    // is re-entered from `windows-vm-run`, i.e. from a .desktop launcher with no
    // TTY, where an interactive sudo aborts the whole setup with
    // "sudo: a terminal is required". A second run on a configured machine must
    // need no root at all.
    crate::packages::ensure(&packages(vm.backend()), ctx)?;
    if vm.backend() == "docker" {
        // Docker must actually be running, and the user needs to reach it.
        ensure_service(ctx, "docker.service")?;
        ensure_group(ctx, "docker")?;
    }
    // Whoever sits at the desktop may use /dev/kvm anyway. Podman has no service
    // that could for someone else.
    // The shell looks itself: Ubuntu's `test` program knows of no groups or lists.
    if vm.backend() == "podman" && !ctx.check("sh", &["-c", "[ ! -e /dev/kvm ] || [ -w /dev/kvm ]"]) {
        ensure_group(ctx, "kvm")?;
        if !ctx.dry_run {
            bail!("you may use /dev/kvm, which Windows needs, once you've logged out and back in. Run `manifest windows-vm` again then");
        }
    }
    if vm.backend() == "libvirt" {
        for unit in libvirts_units(ctx.base) {
            ensure_service(ctx, unit)?;
        }
        ensure_group(ctx, "libvirt")?;
    }
    Ok(())
}

/// A container from when the backend was Podman has the ports that Docker's needs.
/// On Ubuntu 26.04 `podman stop` can't clean up its network and says it failed, so
/// what counts is `podman rm`, which refuses one that's still running.
const PODMAN_AWAY: &str = "if command -v podman >/dev/null && podman container exists WinApps; then \
    podman stop -t 120 WinApps; podman rm WinApps || exit 1; fi";

/// Start the container with Podman. Docker sees by itself whether what's there is
/// still what the file says; podman-compose 1.3, on Debian 13, doesn't, so the file it
/// was made from is kept. The Windows disk isn't in the container. Pure — unit-tested.
fn podman_up_step() -> String {
    // Not `podman compose`: that runs docker-compose where it's installed.
    format!(
        r#"cd "{COMPOSE_DIR}" || exit 1
           if podman container exists WinApps; then
             if [ "$(cat compose.yaml)" = "$(cat .compose-in-use 2>/dev/null)" ]; then exec podman start WinApps; fi
             podman stop -t 120 WinApps; podman rm WinApps || exit 1
           fi
           podman-compose up -d
           # It says it went well either way.
           [ "$(podman inspect -f '{{{{.State.Running}}}}' WinApps 2>/dev/null)" = true ] || {{
             echo '  ! Podman could not start the Windows container' >&2; exit 1; }}
           cp -p compose.yaml .compose-in-use"#
    )
}

/// Whether the Windows disk in `storage` was made by Docker, which runs as root.
/// Podman's root is you. A folder with nothing in it goes: whichever starts the
/// container makes it again.
fn roots_disk(storage: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let _ = std::fs::remove_dir(storage);
    let roots = |m: std::io::Result<std::fs::Metadata>| m.is_ok_and(|m| m.uid() == 0);
    roots(storage.metadata()) || std::fs::read_dir(storage).is_ok_and(|files| files.flatten().any(|f| roots(f.metadata())))
}

/// What to switch on for libvirt. Fedora and openSUSE have a service for each part
/// of it, started when something asks for that part. The one for all of them can't
/// run beside those, which are back on at the next start.
fn libvirts_units(base: crate::base::Base) -> &'static [&'static str] {
    match base {
        crate::base::Base::Fedora | crate::base::Base::OpenSuse => &[
            "virtqemud.socket", "virtnetworkd.socket", "virtstoraged.socket", "virtnodedevd.socket",
            "virtnwfilterd.socket", "virtsecretd.socket",
        ],
        _ => &["libvirtd.service"],
    }
}

/// Start and enable a service, but only if it isn't already both. Root is asked
/// for exactly when there is something to change — see [`ensure_deps`].
fn ensure_service(ctx: &Ctx, unit: &str) -> Result<()> {
    if ctx.check("systemctl", &["is-active", "--quiet", unit])
        && ctx.check("systemctl", &["is-enabled", "--quiet", unit])
    {
        return Ok(());
    }
    ctx.sudo("systemctl", &["enable", "--now", unit])
}

/// Put the user in a group, but only if they aren't in it yet.
fn ensure_group(ctx: &Ctx, group: &str) -> Result<()> {
    if ctx.check("sh", &["-c", &format!("id -nG | tr ' ' '\\n' | grep -qx {group}")]) {
        return Ok(());
    }
    ctx.shell(&format!("sudo usermod -aG {group} \"$USER\" || true"), false)?;
    println!("  · added you to the `{group}` group (log out and back in if the next step fails)");
    Ok(())
}

/// Install WinApps itself — **as a separate component**, never vendored. Prefers
/// the AUR package; falls back to an upstream clone into the user's data dir.
fn ensure_winapps(ctx: &Ctx) -> Result<()> {
    // Only fetch the source. WinApps' own `setup.sh` is a real installer that
    // manages /usr/local/bin/winapps-src — symlinking our own `winapps` next to
    // it makes its conflict check fail with "EXISTING 'SYSTEM' WINAPPS
    // INSTALLATION", so we deliberately install nothing ourselves.
    println!("  · fetching WinApps (GPL-3.0, installed separately — not part of ManifestOS)");
    ctx.shell(ensure_winapps_step(), false)
}

/// Fetch the WinApps checkout and clear symlinks an older ManifestOS made. The path of
/// `winapps` isn't written out here: WinApps' uninstaller, which `--link` runs, deletes
/// each file next to it that has that path in it, and the engine can be one.
/// Pure — unit-tested.
fn ensure_winapps_step() -> &'static str {
    r#"d="$HOME/.local/share/manifest-os/winapps"
       mkdir -p "$(dirname "$d")"
       if [ -d "$d/.git" ]; then
         git -C "$d" pull --ff-only >/dev/null 2>&1 || true
       else
         git clone --depth 1 https://github.com/winapps-org/winapps "$d" || exit 1
       fi
       chmod +x "$d/setup.sh" "$d/bin/winapps" 2>/dev/null || true
       # Remove symlinks an earlier version of ManifestOS created — they are
       # what WinApps' installer trips over: its conflict check is
       # a `-f` on its own name in there, which follows symlinks, so ours reads
       # as an existing system-wide installation and BOTH --system and --user
       # refuse with exit 3. Only ours (symlinks into our checkout) are touched;
       # a real WinApps install is left alone.
       for l in winapps winapps-setup; do
         l=/usr/local/bin/$l
         if [ -L "$l" ] && readlink "$l" | grep -q 'manifest-os/winapps'; then
           echo "  · removing our old symlink $l (it conflicts with WinApps' installer)"
           # Non-interactive first: this runs from a .desktop launcher too, and
           # a bare `sudo` there waits forever on a prompt nobody can see. Only
           # escalate interactively when there is a terminal to answer on.
           sudo -n rm -f "$l" 2>/dev/null ||
             { [ -t 0 ] && sudo rm -f "$l"; } ||
             echo "  ! could not remove $l — needs root; app detection will fail until it is gone" >&2
         fi
       done
       for l in "$HOME/.local/bin/winapps" "$HOME/.local/bin/winapps-setup"; do
         [ -L "$l" ] && readlink "$l" | grep -q 'manifest-os/winapps' && rm -f "$l"
       done
       true"#
}

/// Shell helper used by every generated script: run a docker command through
/// whichever privilege path works. `usermod -aG docker` doesn't affect a session
/// that's already running, so `sg docker` bridges the gap without a re-login.
///
/// Podman runs as you, so it needs none of that. The scripts are the same for every
/// backend, so they go by the one WinApps is told of.
fn docker_fn() -> &'static str {
    // NEVER interactive sudo here: these scripts are what .desktop launchers
    // Exec, and a launcher has no TTY — a password prompt there hangs forever
    // with nothing on screen (the same trap Waydroid's launchers hit). `-n`
    // fails immediately instead, and we say why somewhere the user can see it.
    "on_podman() { grep -qs '^WAFLAVOR=\"podman\"' \"$HOME/.config/winapps/winapps.conf\"; }
dk() {
         if on_podman; then
             [ \"$1\" = compose ] || { podman \"$@\"; return; }
             # Up to 1.6 at least it leaves stop_grace_period out, so whatever stops Windows says
             # how long that may take: Podman cuts it off after 10 seconds.
             shift; podman-compose \"$@\"; return
         fi
         if docker \"$@\" 2>/dev/null; then return 0; fi
         # It may have been reached and said no, as for a container that isn't there.
         if docker version >/dev/null 2>&1; then return 1; fi
         if sg docker -c \"docker $*\" 2>/dev/null; then return 0; fi
         if sg docker -c 'docker version' >/dev/null 2>&1; then return 1; fi
         if sudo -n docker \"$@\" 2>/dev/null; then return 0; fi
         if sudo -n docker version >/dev/null 2>&1; then return 1; fi
         msg='Log out and back in once — your user was added to the `docker` group and a session only picks that up at login.'
         echo \"windows-vm: cannot reach docker. $msg\" >&2
         command -v notify-send >/dev/null 2>&1 && notify-send 'Windows VM' \"$msg\"
         return 1
     }
"
}

/// Shell helper that closes a setup from before the ports were kept to this PC. It answers
/// the whole network, and an update doesn't reach its compose file. A container keeps the
/// ports it was made with, so that one goes, and the next start makes a new one: the Windows
/// disk isn't in it. Succeeds if it took one away.
///
/// One that's running is in use, and stays until it has stopped. But its `restart:
/// on-failure` is taken from it, or Docker brings it back when the computer starts.
fn close_ports_fn() -> String {
    // No space in the format: `sg` gets the command as one string. By its id, as another
    // start may have put a new one in its place meanwhile.
    format!(
        r#"close_ports() {{
         for c in "{COMPOSE_DIR}/compose.yaml" "{WINAPPS_CONF_DIR}/compose.yaml"; do
             grep -qsE '^ *- (8006:8006|3389:3389)' "$c" &&
                 sed -i -E 's/^( *- )(8006:8006|3389:3389)/\1127.0.0.1:\2/' "$c"
         done
         grep -qs '127.0.0.1:3389:3389' "{COMPOSE_DIR}/compose.yaml" || return 1
         vm=$(dk inspect -f '{{{{.Id}}}}={{{{.State.Running}}}}={{{{.HostConfig.PortBindings}}}}' WinApps 2>/dev/null)
         case "$vm" in
             '' | *127.0.0.1*) return 1 ;;
             *=true=*) dk update --restart=no "${{vm%%=*}}" >/dev/null 2>&1; return 1 ;;
             *) dk rm "${{vm%%=*}}" >/dev/null 2>&1 ;;
         esac
     }}
"#
    )
}

/// Shell helper that starts a stopped VM, and never with ports open to the network.
fn start_vm_fn() -> String {
    format!(
        r#"{close}start_vm() {{
         if close_ports; then (cd "{COMPOSE_DIR}" && dk compose up -d); return; fi
         dk start WinApps >/dev/null 2>&1 || (cd "{COMPOSE_DIR}" && dk compose up -d)
     }}
"#,
        close = close_ports_fn()
    )
}

/// Whether Windows is really serving RDP, and waiting until it does.
///
/// A plain TCP connect to 3389 proves nothing: docker publishes that port when
/// the *container* starts, so it answers throughout the ~40 minutes Windows
/// installs. This sends an X.224 Connection Request; only a real RDP server
/// replies with a Connection Confirm (`03 00 …`), and docker's proxy returns
/// nothing at all. The image may define no healthcheck, so this is the one
/// dependable readiness signal here.
fn rdp_ready_fn() -> &'static str {
    "wait_ready() {  # <seconds>
  i=0
  end=$(($(date +%s) + $1))
  while ! rdp_ready; do
    i=$((i+1)); [ $i -lt $(($1 / 2)) ] || [ \"$(date +%s)\" -lt \"$end\" ] || return 1
    sleep 0.5
  done
}
rdp_ready() {
  printf '\\003\\000\\000\\023\\016\\340\\000\\000\\000\\000\\000\\001\\000\\010\\000\\003\\000\\000\\000' \\
    | timeout 5 nc 127.0.0.1 3389 2>/dev/null | head -c 2 | od -An -tx1 | tr -d ' \\n' \\
    | grep -q '^0300'
}
"
}

/// Erase the Windows disk, used by `windows-vm-run`'s reinstall offer.
///
/// dockur creates `storage/` as `root:root`, so the obvious `rm -rf` from the
/// user's shell removes **nothing** — and with its error swallowed the
/// reinstall looks like it worked while booting the very same Windows, costing
/// another 20-40 minutes to find out. Delete it with the privilege that made
/// it: docker itself.
fn wipe_storage_fn() -> &'static str {
    "wipe_storage() {
         rm -rf \"$1\" 2>/dev/null
         # The image is already local, so this pulls nothing.
         if [ -n \"$(ls -A \"$1\" 2>/dev/null)\" ]; then
             dk run --rm --security-opt label=disable -v \"$1:/wipe\" --entrypoint /bin/sh docker.io/dockurr/windows \\
                 -c 'rm -rf /wipe/..?* /wipe/.[!.]* /wipe/*' >/dev/null 2>&1 || true
         fi
         # Never interactive: this is reachable from a launcher (see dk).
         if [ -n \"$(ls -A \"$1\" 2>/dev/null)\" ]; then
             sudo -n rm -rf \"$1\" >/dev/null 2>&1 || true
         fi
         rmdir \"$1\" 2>/dev/null || true
         # A reinstalled Windows generates a NEW RDP certificate, and FreeRDP
         # pins the old one. Our own launches pass /cert:ignore, but WinApps'
         # connection test uses /cert:tofu, which refuses a *changed* key --
         # \"NEW HOST IDENTIFICATION\" then ERRCONNECT_TLS_CONNECT_FAILED, with
         # nothing pointing at the stale pin as the cause.
         rm -f \"${XDG_CONFIG_HOME:-$HOME/.config}\"/freerdp/server/127.0.0.1_3389.pem 2>/dev/null || true
         # Empty is as good as gone: docker recreates the bind-mount directory.
         [ -z \"$(ls -A \"$1\" 2>/dev/null)\" ]
     }
"
}

/// Sets the VM up for a file opened from a file manager: what it's doing in a window,
/// and what went wrong in another. The log stays, for more than fits there.
fn set_up_in_window_fn() -> &'static str {
    r####"set_up_in_window() {
  log="${XDG_STATE_HOME:-$HOME/.local/state}/windows-vm-setup.log"
  MANIFEST_IN_WINDOW=1 manifest windows-vm > "$log" 2>&1 < /dev/null &
  pid=$!
  # By its PID, not through a pipe from it: see run_logged in manifest-install-gui.
  {
    while kill -0 "$pid" 2>/dev/null; do
      sed -n 's/^  · //p' "$log" | tail -n 1 | sed 's/&/\&amp;/g; s/</\&lt;/g; s/^/#/'
      sleep 1
    done
    echo 100
  } | zenity --progress --pulsate --auto-close --no-cancel --width=460 --title='Windows VM' --text='Setting up the Windows VM...' 2>/dev/null
  wait "$pid" && return
  # The engine repeats the command that failed, which can be a page long.
  why=$(grep -iE '^(fatal|error|E:|sudo:|  !)' "$log" | cut -c1-250 | tail -n 4)
  zenity --error --width=520 --no-markup --title='Windows VM' --text="The Windows VM could not be set up.

${why:-$(tail -n 3 "$log" | cut -c1-250)}

All of it is in $log" 2>/dev/null
  exit 75
}
"####
}

/// `windows-vm-run <file.exe>` — the lazy VM entry point, mirroring Android's
/// `waydroid-launch`: set the VM up if it has never been set up, **start it only
/// when something needs it**, then hand the installer over. Pure — unit-tested.
pub fn vm_run_script() -> String {
    format!(
        r####"#!/bin/sh
# ManifestOS — run a Windows program in the Windows VM (generated; do not edit).
# usage: windows-vm-run <file.exe|file.msi>          open a file from this machine
#        windows-vm-run 'C:\...\App.exe'             launch something already installed
[ $# -ge 1 ] || {{ echo 'usage: windows-vm-run <file.exe|file.msi>' >&2; exit 2; }}
f=$1
# A Windows path means the program is already inside the guest -- a menu entry
# for an installed app rather than an installer being handed across. Nothing
# needs copying, and there is no "did it install anything?" question to ask
# afterwards. WinApps only writes launchers for apps in its own hardcoded
# catalog, so anything it has never heard of (which is most things) reaches us
# this way or not at all.
case "$f" in
  [A-Za-z]:\\*) INGUEST=1 ;;
  *) INGUEST=0 ;;
esac
VMDIR="$HOME/.local/share/manifest-os/windows-vm"
# dash quits at a `: > file` in a folder that isn't there, whatever follows it.
mkdir -p "${{XDG_STATE_HOME:-$HOME/.local/state}}" 2>/dev/null
STATE="${{XDG_STATE_HOME:-$HOME/.local/state}}"
APPS="$HOME/.local/share/applications"
{docker}{start}{wipe}{ask}{setupwindow}
# Without a terminal nobody sees what's printed. This says how it's going, in passing.
tell() {{
  echo "$1"
  [ -t 0 ] || ! command -v notify-send >/dev/null 2>&1 ||
    notify-send -a Windows -t 10000 -h string:x-canonical-private-synchronous:manifest-windows Windows "$1" 2>/dev/null
  true
}}
# And this what went wrong, once: whoever started this for a file adds nothing to {said}.
fail() {{
  if [ ! -t 0 ] && command -v zenity >/dev/null 2>&1; then
    zenity --error --width=480 --no-markup --title='Windows' --text="$1" 2>/dev/null
    exit {said}
  fi
  printf '%s\n' "$1" >&2
  exit 1
}}
installing() {{
  text="Windows is being installed now. That takes 20-40 minutes and needs no input.

When it's done, open $(basename "$f" | sed 's/.*\\//') again."
  if [ -t 0 ]; then printf '\n%s\nWatch it at http://localhost:8006\n' "$text"
  elif zenity --question --width=460 --no-markup --title='Windows VM' --ok-label='Watch it' --cancel-label='Close' --text="$text" 2>/dev/null; then
    xdg-open http://localhost:8006 >/dev/null 2>&1
  fi
  exit {said}
}}
# The names of the installed Windows apps in the menu, so what's new can be told.
list_apps() {{
  sed -n 's/^Name=//p' "$APPS"/manifest-winvm-app-*.desktop 2>/dev/null | sort -u
}}

# 1. First use? Set the VM up (downloads and installs Windows — one time).
if [ ! -f "$VMDIR/compose.yaml" ]; then
  had=$(ls -A "$VMDIR/storage" 2>/dev/null)
  if ! ask "The Windows VM isn't set up yet.

It installs a real Windows once: a download of a few GB that takes 20-40 minutes. After that, Windows apps open like normal windows.

Set it up now?"; then
    [ -t 0 ] || ! command -v zenity >/dev/null 2>&1 || exit {said}
    echo "Cancelled. To set it up later: manifest windows-vm" >&2; exit 1
  fi
  if [ -t 0 ]; then manifest windows-vm || exit 1; else set_up_in_window; fi
  # A new Windows is only now being installed, so there's nothing to open this in yet.
  if [ -z "$had" ]; then
    installing
  fi
fi

# 1b. Migrate a setup made before we knew what WinApps requires. Two things are
#     hardcoded in its script and not configurable: the container must be named
#     "WinApps", and it reads its OWN ~/.config/winapps/compose.yaml. An older
#     compose satisfies neither, so winapps quits with "no such object: WinApps"
#     without ever reaching RDP. compose.yaml is a file written at setup time,
#     so a package upgrade cannot fix it -- do it here, where it is noticed.
if [ -f "$VMDIR/compose.yaml" ] && ! grep -q 'container_name: WinApps' "$VMDIR/compose.yaml" 2>/dev/null; then
  echo "Updating the Windows VM to work with WinApps (your Windows install is kept)..."
  # Volumes become absolute at the same time: the file now lives in two
  # directories, and a relative path would mean a different disk in each.
  sed -i "s|container_name: manifest-windows|container_name: WinApps|; s|- \./storage:/storage|- $VMDIR/storage:/storage|; s|- \./oem:/oem|- $VMDIR/oem:/oem|" "$VMDIR/compose.yaml" 2>/dev/null || true
  # The old container still holds 3389/8006, and the disk is in the volume.
  dk stop -t 120 manifest-windows >/dev/null 2>&1 || true
  dk rm manifest-windows >/dev/null 2>&1 || true
fi
mkdir -p "$HOME/.config/winapps" 2>/dev/null || true
cp -f "$VMDIR/compose.yaml" "$HOME/.config/winapps/compose.yaml" 2>/dev/null || true

# 2. Lazy start: the VM is not kept running, so bring it up on demand.
state=$(dk inspect -f '{{{{.State.Running}}}}' WinApps 2>/dev/null || echo missing)
if [ "$state" != "true" ]; then
  tell "Starting Windows. This takes a moment..."
  start_vm || {{
    fail "The Windows VM could not be started."; }}
fi

# 3. Wait until Windows is actually serving RDP.
#
#    A plain TCP connect to 3389 proves nothing: docker publishes that port when
#    the CONTAINER starts, so it answers throughout the ~40 minutes Windows is
#    installing. Ask the RDP server to identify itself instead -- an X.224
#    Connection Request gets a Connection Confirm (starts 03 00) only from a real
#    RDP server, and nothing at all from docker's proxy. The image may not define
#    a healthcheck at all, so this is the only dependable readiness signal here.
{rdpready}
# It answers before its setup is done as well, and opening an app then would sign out the
# very session that does the setup. The last thing that does is say so in link/installed.
if [ -f "$VMDIR/.installing" ]; then
  if [ -f "$VMDIR/link/installed" ] || [ -n "$(find "$VMDIR/.installing" -mmin +180 2>/dev/null)" ]; then
    rm -f "$VMDIR/.installing"
  else
    installing
  fi
fi
if ! rdp_ready; then
  echo "Waiting for Windows to be ready..."
  wait_ready 120                     # then try anyway
fi

# Only a Windows INSTALLED with TSAppAllowList\fDisabledAllowList=1 runs any program in a
# window of its own (WinApps' oem/RDPApps.reg, through dockur's C:\OEM\install.bat). The
# others show a whole desktop instead, and setup can't be run again on an installed Windows.
if [ ! -f "$VMDIR/.remoteapp-enabled" ]; then
  text="This Windows was set up before ManifestOS knew to let apps have their own window, and that can only be switched on while Windows installs."
  [ -t 0 ] || fail "$text

Run this in a terminal to be offered to install Windows again:
windows-vm-run '$f'"
  printf '%s\n\n' "$text" >&2
  echo "Windows can reinstall itself with it enabled. It runs unattended and" >&2
  echo "takes 20-40 minutes. ANYTHING INSIDE THIS WINDOWS IS ERASED -- your" >&2
  echo "Linux files are untouched." >&2
  printf 'Reinstall Windows now? [y/N] ' >&2
  read ans
  case "$ans" in
    [yY]|[yY][eE][sS])
      echo "Removing the old Windows VM..." >&2
      dk stop -t 120 WinApps >/dev/null 2>&1 || true
      dk rm WinApps >/dev/null 2>&1 || true
      # If the old disk survives, `manifest windows-vm` just boots the SAME
      # Windows -- the reinstall silently does nothing and the 40 minutes are
      # wasted. Never claim it happened without checking.
      wipe_storage "$VMDIR/storage" || {{
        echo "Couldn't erase the old Windows disk." >&2
        echo "It belongs to root (docker created it), and neither docker nor" >&2
        echo "passwordless root could remove it. Delete this folder as root," >&2
        echo "then open this file again:" >&2
        echo "    $VMDIR/storage" >&2
        exit 1; }}
      echo "Reinstalling. Watch it at http://localhost:8006" >&2
      manifest windows-vm || exit 1
      echo >&2
      echo "When Windows finishes, open this file again and it will get its own window." >&2
      exit 0 ;;
    *) echo "Left as it is." >&2; exit 1 ;;
  esac
fi

# 4. The file has to be reachable from inside Windows. dockur shares your home as a
#    network folder, so copy it there. By that folder's own name: the drive letter it also
#    has, Z:, is only there once Windows has shown a desktop, and here it never does.
base=$(basename "$f")
if [ "$INGUEST" = 1 ]; then
  WINPATH=$f
else
  mkdir -p "$HOME/Windows Transfer"
  [ "$f" -ef "$HOME/Windows Transfer/$base" ] || cp -f "$f" "$HOME/Windows Transfer/$base" ||
    fail "$base could not be copied to the folder Windows sees, $HOME/Windows Transfer."
  WINPATH='\\host.lan\Data\Windows Transfer\'"$base"
fi
: > "$STATE/windows-vm-activity" 2>/dev/null || true
if [ ! -f "$VMDIR/.debloat-applied" ] && [ -f "$VMDIR/oem/debloat.ps1" ] && [ -t 0 ]; then
  echo "(This Windows can be slimmed down further: manifest windows-vm --debloat)"
fi
# What older versions left behind.
rm -f "$VMDIR/.kiosk-unsupported" "$VMDIR/.kiosk.pid" "$VMDIR/.rail.pid" "$VMDIR/.guest-policy-set" "$VMDIR/.disk-extended" \
  "$HOME/.manifest-shell.ps1" "$HOME/.manifest-launch" "$HOME/.manifest-policy.ps1" "$HOME/.manifest-grow-disk.ps1" \
  "$HOME/.manifest-debloat.ps1" "$HOME/.manifest-apps.tsv" "$HOME/.manifest-browser-active" "$HOME/Windows Transfer/.manifest-enum-apps.ps1"

# 5. Open it, in a window of its own, and wait until it's closed. All apps share one
#    connection: see winlink.rs in the engine.
APPSBEFORE=$(mktemp) && list_apps > "$APPSBEFORE"
echo "Opening $base in Windows..."
began=$(date +%s)
out=$(manifest __winlink open "$WINPATH" 2>&1); rc=$?
if [ "$rc" = {no_answer} ]; then
  # Once for all apps that wait: another restart would end what the first brought back.
  exec 8> "$VMDIR/.restart-lock"
  flock 8 2>/dev/null
  if [ "$(stat -c %Y "$VMDIR/.restarted" 2>/dev/null || echo 0)" -lt "$began" ]; then
    tell "Windows isn't responding, so it's being restarted..."
    dk stop -t 120 WinApps >/dev/null 2>&1
    start_vm >/dev/null 2>&1
    : > "$VMDIR/.restarted"
  fi
  exec 8>&-
  wait_ready 180
  out=$(manifest __winlink open "$WINPATH" 2>&1); rc=$?
  [ "$rc" != {no_answer} ] || out="Windows isn't responding, even after a restart. Look at http://localhost:8006 for what it's doing. If it's installing or updating, wait for that and try again.

More is in $STATE/windows-vm-freerdp.log"
fi
if [ "$rc" != 0 ]; then
  rm -f "$APPSBEFORE"
  fail "$base could not be opened.

${{out#error: }}"
fi
echo "$base has closed."
if [ "$INGUEST" = 1 ]; then      # nothing can have been installed by it
  rm -f "$APPSBEFORE"
  exit 0
fi

# 6. What it installed belongs in the menu.
echo "Checking for newly installed Windows apps..."
manifest __winvm-apps 2>/dev/null       # and it says so
APPSAFTER=$(mktemp) && list_apps > "$APPSAFTER"
new=$(comm -13 "$APPSBEFORE" "$APPSAFTER" 2>/dev/null)
rm -f "$APPSBEFORE" "$APPSAFTER"
[ -z "$new" ] || exit 0
# Nothing new was installed, which is normal: plenty of Windows tools are a single
# portable .exe that IS the app (Rufus, for one). So make a launcher for the file itself.
# An installer or a package is no such app, and neither is one that's in the menu already.
name=$(printf '%s' "$base" | sed 's/\.[Ee][Xx][Ee]$//')
case $(printf '%s' "$base" | tr 'A-Z' 'a-z') in
  *setup*|*install*|*.msi) exit 0 ;;
esac
slug=$(printf '%s' "$name" | tr 'A-Z' 'a-z' | tr -c 'a-z0-9' '-' | sed 's/-\{{1,\}}/-/g; s/^-//; s/-$//')
entry="$APPS/manifest-winvm-$slug.desktop"
[ ! -e "$entry" ] || exit 0
mkdir -p "$APPS"
{{
  echo '[Desktop Entry]'
  echo 'Type=Application'
  echo "Name=$name"
  echo 'Comment=Windows app, running in the Windows VM'
  echo "Exec=windows-vm-run \"$HOME/Windows Transfer/$base\""
  echo 'Icon=applications-other'
  echo 'Terminal=false'
  echo 'Categories=Utility;'
}} > "$entry"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "$APPS" 2>/dev/null
tell "Added to your apps: $name"
exit 0
"####,
        docker = docker_fn(),
        start = start_vm_fn(),
        wipe = wipe_storage_fn(),
        rdpready = rdp_ready_fn(),
        ask = crate::android::ask_fn(),
        setupwindow = set_up_in_window_fn(),
        said = crate::android::SAID,
        no_answer = winlink::NO_ANSWER,
    )
}

/// `manifest-freerdp` — what WinApps runs instead of FreeRDP directly.
///
/// WinApps launches FreeRDP as `$FREERDP_COMMAND … &>/dev/null &`, so when a
/// launch fails there is nothing at all to read — the failure that cost us
/// three rounds of guessing produced an empty log. This wrapper keeps stderr in
/// a file, then execs the real binary. Pure — unit-tested.
pub fn freerdp_wrapper() -> &'static str {
    r####"#!/bin/sh
# ManifestOS — FreeRDP wrapper (generated; do not edit).
# Exists purely so FreeRDP's errors survive winapps' `&>/dev/null`.
LOG="${XDG_STATE_HOME:-$HOME/.local/state}/windows-vm-freerdp.log"
mkdir -p "$(dirname "$LOG")" 2>/dev/null || true
# Keep the log from growing without bound, but KEEP THE TAIL rather than
# emptying it. Truncating to nothing destroyed the record of a launch that was
# being investigated at the time, and made "no such launch in the log" look like
# evidence that it never happened. Half a megabyte, and the recent half survives.
if [ -f "$LOG" ] && [ "$(wc -c <"$LOG" 2>/dev/null || echo 0)" -gt 524288 ]; then
    tail -c 262144 "$LOG" > "$LOG.trim" 2>/dev/null && mv -f "$LOG.trim" "$LOG"
fi
{
  echo "--- $(date '+%Y-%m-%d %H:%M:%S')"
  echo "    args: $(printf '%s ' "$@" | sed 's#/p:[^ ]*#/p:...#g')"
} >> "$LOG" 2>/dev/null || true

# Is there an X server this can actually draw on? `xfreerdp3` is an X11 client:
# on a Wayland session with no XWayland it exits immediately, no window is ever
# mapped, and the launch looks exactly like "nothing happened" -- which on niri,
# where XWayland is a separate service that ships DISABLED, is what it was.
# The stale socket outlives the server, so the socket alone proves nothing.
x_usable() {
    [ -n "${DISPLAY:-}" ] || return 1
    n=${DISPLAY#*:}; n=${n%%.*}
    [ -S "/tmp/.X11-unix/X$n" ] || return 1
    pgrep -x Xwayland >/dev/null 2>&1 || pgrep -x Xorg >/dev/null 2>&1
}

if x_usable; then
    ORDER="xfreerdp3 xfreerdp sdl-freerdp3 wlfreerdp"
else
    # No X. Prefer the clients that can talk to Wayland directly; an X11 one is
    # kept last so a machine with nothing else still gets its real error.
    echo "    no usable X display (DISPLAY=${DISPLAY:-unset}) — preferring a Wayland client" >> "$LOG"
    ORDER="sdl-freerdp3 wlfreerdp xfreerdp3 xfreerdp"
fi

for c in $ORDER; do
    if command -v "$c" >/dev/null 2>&1; then
        if [ "$c" = xfreerdp3 ] || [ "$c" = xfreerdp ]; then
            x_usable || {
                m='No X display: Windows apps cannot open a window. Start XWayland with: systemctl --user enable --now xwayland-satellite'
                echo "    $m" >> "$LOG"
                # Say it out loud. A launcher has no terminal, so without this the
                # only symptom is an app that never appears.
                command -v notify-send >/dev/null 2>&1 && notify-send 'Windows VM' "$m"
                echo "$m" >&2
                exit 3
            }
        fi
        echo "    using $c" >> "$LOG"
        exec 2>>"$LOG"
        exec "$c" "$@"
    fi
done
echo "    no FreeRDP binary found (looked for xfreerdp3, xfreerdp, sdl-freerdp3, wlfreerdp)" >> "$LOG"
exit 127
"####
}

/// `windows-vm-idle` — the watchdog that stops the VM when nothing is using it,
/// the same shape as Android's `waydroid-idle`. Pure — unit-tested.
pub fn vm_idle_script() -> String {
    format!(
        r####"#!/bin/sh
# ManifestOS — stop the Windows VM when idle (generated; do not edit).
# The timeout is DATA, read at runtime, not a number baked in when this file was
# written. This script is delivered as a thin stub regenerated by `pacman -Syu`
# (see android::thin_stub); baking the value would mean a fix to the logic here
# ships to nobody, because the file on disk never changes again.
IDLE_MINUTES=$([ -r {IDLE_CONF} ] && . {IDLE_CONF} 2>/dev/null; echo "${{IDLE_MINUTES:-30}}")
IDLE=$((IDLE_MINUTES * 60))
{docker}{close}
# Here and not only when Windows is started: Docker can bring it back without us.
close_ports && echo "windows-vm-idle: took away a container that was open to the network"
[ "$IDLE" -eq 0 ] && exit 0   # 0 = never auto-stop
state=$(dk inspect -f '{{{{.State.Running}}}}' WinApps 2>/dev/null || echo missing)
[ "$state" = "true" ] || exit 0    # not running, nothing to do
# A live FreeRDP client means an app is on screen — keep it up.
if pgrep -x xfreerdp >/dev/null 2>&1 || pgrep -x xfreerdp3 >/dev/null 2>&1; then
  : > "${{XDG_STATE_HOME:-$HOME/.local/state}}/windows-vm-activity" 2>/dev/null || true
  exit 0
fi
ACT="${{XDG_STATE_HOME:-$HOME/.local/state}}/windows-vm-activity"
now=$(date +%s)
act=$([ -e "$ACT" ] && stat -c %Y "$ACT" 2>/dev/null || echo 0)
[ "$act" -eq 0 ] && {{ mkdir -p "$(dirname "$ACT")"; : > "$ACT"; exit 0; }}
# Idle means "up and unused for IDLE", not "the last app closed a while ago".
# A container started just now after a long gap is brand new, not stale: count
# from whichever is later, or a fresh start is instantly eligible to be killed.
started=$(dk inspect -f '{{{{.State.StartedAt}}}}' WinApps 2>/dev/null)
# Podman writes the time zone twice, as in `10:00:00.5 +0100 CET`, which date refuses.
started=$(date -d "$(echo "$started" | cut -d' ' -f1-3)" +%s 2>/dev/null || echo 0)
{decide}
if should_stop "$now" "$act" "$started" "$IDLE"; then
  echo "windows-vm-idle: stopping the idle Windows VM"
  dk stop -t 120 WinApps >/dev/null 2>&1 || true
  close_ports || true
fi
"####,
        IDLE_CONF = IDLE_CONF,
        docker = docker_fn(),
        close = close_ports_fn(),
        decide = idle_decision_fn(),
    )
}

/// The idle watchdog's whole decision, as a shell function — kept separate so a
/// test can drive it with made-up clocks instead of a real container.
///
/// This has been got wrong twice, in both directions, and each mistake is
/// invisible until it costs someone 40 minutes:
///   * counting only from the activity file killed a Windows install 16 minutes
///     in, because an install touches nothing and looks exactly like idle;
///   * then guarding on a "still installing" signal that was always true
///     disabled the watchdog entirely.
///
/// So the rule is about *use*, not about installing: a VM that nothing has
/// touched since it started is either installing or freshly up, and either way
/// stopping it is wrong. `windows-vm-run` touches the activity file when it
/// launches something, so the moment the VM is genuinely used the normal idle
/// timeout takes over again. The ceiling stops a guest that never comes up from
/// pinning the VM on for good, while staying far beyond any real install.
fn idle_decision_fn() -> &'static str {
    "# should_stop <now> <activity> <container-started> <idle-secs>
should_stop() {
    _now=$1; _act=$2; _started=$3; _idle=$4
    # Idle means \"up and unused for IDLE\", not \"the last app closed a while
    # ago\": a container started just now after a long gap is brand new, not
    # stale, so count from whichever is later.
    _last=$_act
    [ \"$_started\" -gt \"$_last\" ] && _last=$_started
    # Nothing has used it since it started -> installing, or only just up.
    if [ \"$_act\" -lt \"$_started\" ] && [ $((_now - _started)) -lt 7200 ]; then
        return 1
    fi
    [ $((_now - _last)) -ge \"$_idle\" ]
}
"
}

/// The compose file for the container-hosted Windows (dockur/windows). Pure —
/// unit-tested.
pub fn compose_yaml(vm: &WindowsVm, password: &str) -> String {
    // dockur/windows fetches the ISO straight from Microsoft for the requested
    // VERSION — nothing to source by hand. KEY/LANGUAGE are emitted only when
    // set; without a key Windows still installs and runs, just unactivated
    // (watermark + personalisation locked).
    let key_line = vm
        .product_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| format!("      KEY: \"{k}\"\n"))
        .unwrap_or_default();
    // dockur copies /oem into the guest and runs install.bat during setup — the
    // supported hook for post-install tweaks like debloating.
    // Absolute, not `./oem`: WinApps insists on reading a compose file from its
    // own directory (~/.config/winapps/compose.yaml, hardcoded), so the same
    // file is written in two places. Relative volumes would resolve against
    // whichever directory the file happens to sit in and silently split the
    // Windows disk across two locations.
    let oem_line = if vm.debloat.unwrap_or(true) {
        format!("      - {COMPOSE_DIR}/oem:/oem\n")
    } else {
        String::new()
    };
    let lang_line = vm
        .language
        .as_deref()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| format!("      LANGUAGE: \"{l}\"\n"))
        .unwrap_or_default();
    // Podman runs it as you. The groups are for /dev/kvm, where that takes one, and
    // Docker has NET_RAW anyway: without it the image can't pass RDP on to Windows.
    let podmans = if vm.backend() == "podman" { "      - NET_RAW\n    group_add:\n      - keep-groups\n" } else { "" };
    // One container needs no pod around it, which would stay when the container goes.
    let no_pod = if vm.backend() == "podman" { "x-podman:\n  in_pod: false\n" } else { "" };
    format!(
        "# Generated by ManifestOS (`manifest windows-vm`). Edit the manifest, not this.\n\
         # Runs Windows in a container (dockur/windows) so WinApps can show its\n\
         # applications as normal windows. Watch the install at http://localhost:8006\n\
         {no_pod}services:\n  \
           windows:\n    \
             image: docker.io/dockurr/windows\n    \
             container_name: WinApps\n    \
             environment:\n      \
               VERSION: \"{version}\"\n      \
               RAM_SIZE: \"{ram}\"\n      \
               CPU_CORES: \"{cpus}\"\n      \
               DISK_SIZE: \"{disk}\"\n      \
               USERNAME: \"{user}\"\n      \
               PASSWORD: \"{password}\"\n\
         {key_line}{lang_line}      \
               HOME: \"${{HOME}}\"\n    \
             devices:\n      \
               - /dev/kvm\n      \
               - /dev/net/tun\n    \
             cap_add:\n      \
               - NET_ADMIN\n\
         {podmans}    \
             # SELinux, on Fedora and openSUSE, keeps a container out of your home.\n    \
             security_opt:\n      \
               - label=disable\n    \
             ports:\n      \
               # Only from this PC. Your home is shared with Windows, and the viewer asks\n      \
               # for no password.\n      \
               - 127.0.0.1:8006:8006   # web viewer (watch the install)\n      \
               - 127.0.0.1:3389:3389/tcp   # RDP — how apps are painted onto your desktop\n      \
               - 127.0.0.1:3389:3389/udp\n    \
             volumes:\n      \
               - {COMPOSE_DIR}/storage:/storage\n      \
               - ${{HOME}}:/shared\n\
         {oem_line}    \
             restart: on-failure\n    \
             stop_grace_period: 2m\n",
        version = vm.version(),
        ram = vm.ram(),
        cpus = vm.cpus(),
        disk = vm.disk(),
        user = vm.username(),
        password = password,
        key_line = key_line,
        lang_line = lang_line,
        oem_line = oem_line,
        podmans = podmans,
        no_pod = no_pod,
    )
}

/// WinApps' own config — how it reaches the guest. Pure — unit-tested.
pub fn winapps_conf(vm: &WindowsVm, password: &str) -> String {
    let flavor = match vm.backend() {
        "podman" => "podman",
        "libvirt" => "libvirt",
        _ => "docker",
    };
    format!(
        "# Generated by ManifestOS (`manifest windows-vm`). Contains a password —\n\
         # keep it 0600. Edit the manifest's windows.vm block, not this file.\n\
         RDP_USER=\"{user}\"\n\
         RDP_PASS=\"{password}\"\n\
         RDP_DOMAIN=\"\"\n\
         RDP_IP=\"127.0.0.1\"\n\
         WAFLAVOR=\"{flavor}\"\n\
         RDP_SCALE=100\n\
         # Make it feel native: resize with the window, no cert prompt for our\n\
         # own loopback VM, reconnect quietly, and full-screen if a desktop is\n\
         # ever opened. RemoteApp windows are borderless regardless.\n\
         RDP_FLAGS=\"/dynamic-resolution /cert:ignore +auto-reconnect\"\n\
         # A RemoteApp window is already borderless and should size itself, so\n\
         # only the full-desktop fallback goes full-screen.\n\
         RDP_FLAGS_WINDOWS=\"/cert:ignore +auto-reconnect /f\"\n\
         RDP_FLAGS_NON_WINDOWS=\"/dynamic-resolution /cert:ignore +auto-reconnect\"\n\
         MULTIMON=\"false\"\n\
         DEBUG=\"true\"\n\
         # A wrapper, not xfreerdp3 directly: winapps launches FreeRDP with\n\
         # `&>/dev/null`, so when a launch fails there is nothing to read. The\n\
         # wrapper keeps stderr in a log we can show the user.\n\
         FREERDP_COMMAND=\"manifest-freerdp\"\n",
        user = vm.username(),
        password = password,
        flavor = flavor,
    )
}

/// Ask for a Windows product key, explaining plainly what skipping costs. Only
/// prompts on a terminal (never blocks a scripted run), and an empty answer is a
/// perfectly good answer.
/// Whether a Windows disk already exists. Empty counts as absent — docker
/// recreates the bind-mount directory, and a wipe can only empty it.
fn guest_disk_exists() -> bool {
    std::fs::read_dir(expand(&format!("{COMPOSE_DIR}/storage")))
        .map(|mut d| d.next().is_some())
        .unwrap_or(false)
}

/// Free bytes on the filesystem that will hold the guest's disk.
fn free_bytes_for_storage() -> Option<u64> {
    let dir = expand(COMPOSE_DIR);
    // The directory may not exist yet on a first run; ask about its parent.
    let probe = if std::path::Path::new(&dir).exists() { dir } else { expand("$HOME") };
    let out = std::process::Command::new("df")
        .args(["-B1", "--output=avail", &probe])
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).lines().nth(1)?.trim().parse().ok()
}

/// Ask how big the guest's disk should be, before Windows installs.
///
/// Only asked once, when there is no guest yet: the size is written into the
/// partition layout at install time, and growing it afterwards means removing
/// the Recovery partition Windows puts *after* C: (see `windows-vm-run`). Much
/// better to be right the first time.
///
/// The image is sparse — it occupies what Windows has written, not what it was
/// declared as — so a generous number is nearly free. What it is *not* free of
/// is the host filling up later: this is one file that can grow to the declared
/// size, and if the filesystem runs out underneath it the guest gets I/O errors
/// mid-write. That is worth care on a machine dual-booting Windows, where this
/// Linux partition is only a slice of the disk and the free space here is not
/// the free space on the drive.
fn prompt_disk_size(default: &str) -> Option<String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return std::env::var_os("MANIFEST_IN_WINDOW").and_then(|_| disk_size_in_window(default));
    }
    const GB: u64 = 1024 * 1024 * 1024;
    let free = free_bytes_for_storage();
    println!();
    println!("  How much disk should Windows get?");
    match free {
        Some(b) => println!("    · {} GB free on this filesystem right now.", b / GB),
        None => println!("    · (couldn't read the free space on this filesystem)"),
    }
    println!("    · The disk file is sparse: it only takes up what Windows actually");
    println!("      writes, so a large number costs nothing today.");
    println!("    · But it can grow to the full size later. Leave room — especially if");
    println!("      this machine dual-boots and Linux only has part of the drive.");
    println!("    · Windows itself uses ~25 GB. Growing it later is possible but");
    println!("      awkward, so pick generously now.");
    print!("  Size (e.g. 128G, or press Enter for {default}): ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return None;
    }
    let want = line.trim();
    if want.is_empty() {
        return None;
    }
    let parsed = parse_size_gb(want)?;
    if let Some(b) = free {
        let free_gb = b / GB;
        // Warn, don't refuse: over-committing is legitimate on a big filesystem
        // that will never actually be filled, and it is the user's disk.
        if parsed > free_gb {
            println!(
                "  ! {parsed} GB is more than the {free_gb} GB free here. That is allowed \
                 (the file is sparse), but if Windows ever fills it the host runs out first."
            );
        }
    }
    Some(want.to_string())
}

/// The same question for someone who opened a file and has no terminal. Closing the
/// window takes the default.
fn disk_size_in_window(default: &str) -> Option<String> {
    let free = free_bytes_for_storage().map(|b| format!("\n{} GB are free now.", b >> 30)).unwrap_or_default();
    // This kind of window doesn't wrap its text.
    let mut text = format!(
        "How much disk may Windows use at most?\n\nIt only takes up what Windows writes, about 25 GB at first.\n\
         Changing it later is awkward, so pick generously.{free}"
    );
    loop {
        let out = std::process::Command::new("zenity")
            .args(["--entry", "--width=460", "--title=Windows VM", "--ok-label=Continue"])
            .arg(format!("--cancel-label=Use {default}"))
            .arg(format!("--entry-text={default}"))
            .arg(format!("--text={text}"))
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let want = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if parse_size_gb(&want).is_some() {
            return Some(want);
        }
        text = format!("That isn't a size. Write it as {default}, for example.");
    }
}

/// Parse a `128G` / `128` / `1T` size into whole GB. Pure — unit-tested.
fn parse_size_gb(s: &str) -> Option<u64> {
    let t = s.trim();
    let (num, mult) = match t.chars().last()? {
        'g' | 'G' => (&t[..t.len() - 1], 1),
        't' | 'T' => (&t[..t.len() - 1], 1024),
        c if c.is_ascii_digit() => (t, 1),
        _ => return None,
    };
    num.trim().parse::<u64>().ok().filter(|n| *n > 0).map(|n| n * mult)
}

fn prompt_product_key() -> Option<String> {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    println!();
    println!("  Windows product key (optional).");
    println!("    · Leave blank to install without one — Windows works, but shows an");
    println!("      \"Activate Windows\" watermark and personalisation stays locked.");
    println!("    · Enter a key you own to activate it and clear the watermark.");
    print!("  Key (or press Enter to skip): ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return None;
    }
    let k = line.trim();
    if k.is_empty() {
        println!("  · no key — Windows will run unactivated (that's fine, and legal)");
        None
    } else {
        Some(k.to_string())
    }
}

fn idle_service_unit() -> &'static str {
    "[Unit]
     Description=Stop the idle Windows VM (ManifestOS)
     [Service]
     Type=oneshot
     ExecStart=/usr/local/bin/windows-vm-idle
"
}

fn idle_timer_unit() -> &'static str {
    "[Unit]
     Description=Check whether the Windows VM is idle (ManifestOS)
     [Timer]
     OnBootSec=10min
     OnUnitActiveSec=5min
     [Install]
     WantedBy=timers.target
"
}

/// dockur runs `oem/install.bat` inside Windows during setup. Keep it a one-liner
/// that hands off to PowerShell, where the real work is readable.
fn debloat_bat() -> &'static str {
    r#"@echo off
rem ManifestOS - runs during Windows setup (generated).
powershell -NoProfile -ExecutionPolicy Bypass -File %~dp0debloat.ps1 >%~dp0debloat.log 2>&1
exit /b 0
"#
}

/// What actually gets removed. Uninstalls *apps*, flips *policy/preference*
/// registry values, and *disables* (never deletes) services and scheduled tasks
/// with nothing to manage in a container guest — no system-file surgery, no
/// component removal, nothing that stops Windows updating or being repaired.
/// This VM exists to run one application, so the consumer extras are overhead.
///
/// The exclusions are as deliberate as the removals and are listed at the end of
/// the script with their reasons; a unit test pins each one. The two worth
/// knowing without reading it: **Defender stays**, because `Z:` is the user's
/// real `$HOME` mounted into a guest that runs arbitrary downloaded installers —
/// this is not a sandbox, so its AV is not redundant — and **WebView2 stays**,
/// because modern installers embed it to draw their own UI.
fn debloat_ps1() -> String {
    format!("# ManifestOS - Windows debloat (generated; runs once during setup).\n{DEBLOAT_BODY}\nWrite-Output \"ManifestOS debloat: done (admin=$admin, skipped: $($skipped -join ', '))\"\n")
}

/// The same debloat, run against a Windows that is **already installed**.
///
/// Setup-time debloat is a FirstLogonCommand and therefore elevated. This one is
/// not: it arrives over RDP, and unless the guest's account escapes UAC token
/// filtering it runs with a filtered token — so the machine-scope half (services,
/// scheduled tasks, HKLM policy, provisioned packages, hibernation, System
/// Restore) silently does nothing. With `$ErrorActionPreference =
/// 'SilentlyContinue'` over the whole script, "silently" is literal.
///
/// It does **not** self-elevate, though WinApps' own `install.bat` does
/// (`fltmc` then `Start-Process -Verb RunAs`): that asks on the screen.
///
/// So instead it reports. Everything doable unelevated is done, `$skipped` names
/// what wasn't, and the result lands on the share for the Linux side to read.
/// That split is kinder than it sounds: visual effects, transparency,
/// animations, notification toasts and per-user app removal are all user-scope,
/// and those are most of what is actually felt.
fn debloat_runtime_ps1() -> String {
    format!(
        "# ManifestOS - Windows debloat (generated; runs on an installed guest).\n\
         {DEBLOAT_BODY}\n\
         # The Linux side reads this and only stamps the guest when nothing was\n\
         # skipped. Writes OUT through the share are the direction that works.\n\
         if ($skipped.Count -eq 0) {{ $r = 'ok' }} else {{ $r = 'partial: ' + ($skipped -join ', ') }}\n\
         Set-Content -Path \"$PSScriptRoot\\debloat-result\" -Value $r -Encoding ASCII\n"
    )
}

/// Everything both debloat scripts do, guarded by `$admin` where a filtered
/// token cannot do the work. One body so the two callers can never drift.
const DEBLOAT_BODY: &str = r#"# Conservative by design: removes preinstalled Store apps, turns off consumer
# suggestions/telemetry, and disables (never deletes) services and tasks with
# nothing to manage in a container. No OS surgery - Windows still updates.
$ErrorActionPreference = 'SilentlyContinue'

# Setup-time this is always true (a FirstLogonCommand is elevated). Over RDP it
# may not be, and the machine-scope half below would then do nothing at all --
# silently, because of the line above. So it is checked, not assumed.
$admin = (New-Object Security.Principal.WindowsPrincipal(
            [Security.Principal.WindowsIdentity]::GetCurrent())
         ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$skipped = @()

$bloat = @(
  'Microsoft.3DBuilder','Microsoft.549981C3F5F10','Microsoft.BingNews',
  'Microsoft.BingWeather','Microsoft.BingSearch','Microsoft.GetHelp',
  'Microsoft.Getstarted','Microsoft.Messaging','Microsoft.MicrosoftOfficeHub',
  'Microsoft.MicrosoftSolitaireCollection','Microsoft.MicrosoftStickyNotes',
  'Microsoft.MixedReality.Portal','Microsoft.OneConnect','Microsoft.People',
  'Microsoft.SkypeApp','Microsoft.Wallet','Microsoft.WindowsFeedbackHub',
  'Microsoft.WindowsMaps','Microsoft.WindowsSoundRecorder','Microsoft.Xbox.TCUI',
  'Microsoft.XboxApp','Microsoft.XboxGameOverlay','Microsoft.XboxGamingOverlay',
  'Microsoft.XboxIdentityProvider','Microsoft.XboxSpeechToTextOverlay',
  'Microsoft.YourPhone','Microsoft.ZuneMusic','Microsoft.ZuneVideo',
  'Clipchamp.Clipchamp','MicrosoftTeams','MSTeams','Microsoft.Todos',
  'Microsoft.PowerAutomateDesktop','Microsoft.MicrosoftJournal',
  'Microsoft.Paint3D','Microsoft.Print3D','Microsoft.Microsoft3DViewer',
  'Microsoft.549981C3F5F10','Microsoft.Copilot','Microsoft.Windows.Ai.Copilot.Provider',
  'Microsoft.windowscommunicationsapps','Microsoft.WindowsAlarms',
  'Microsoft.OutlookForWindows','Microsoft.Family','Microsoft.GamingApp',
  'Microsoft.BingFinance','Microsoft.BingSports','Microsoft.BingFoodAndDrink',
  'Microsoft.BingHealthAndFitness','Microsoft.BingTravel','Microsoft.OneDriveSync'
)
# Third-party stubs Microsoft preinstalls. These ship under vendor-specific
# package names that change (and are region-dependent), so they are matched by
# wildcard rather than named -- the exact-name list above cannot catch them.
$bloatLike = @('*spotify*','*netflix*','*disney*','*tiktok*','*instagram*',
               '*facebook*','*linkedin*','*prime*video*','*amazon*',
               '*candycrush*','*booking*','*adobe*express*','*whatsapp*')

# -AllUsers on both, and the PROVISIONED package too. `Get-AppxPackage *x* |
# Remove-AppxPackage` (the form every debloat gist uses) removes it for the
# calling user only and leaves the provisioned copy in place, so the next profile
# Windows creates gets the whole lot back. Do not "simplify" to that.
#
# Unelevated, -AllUsers and the provisioned removal are both refused, so the
# calling user is all that can be cleaned. That is still worth doing -- it is the
# only profile this VM ever signs in as -- but it is not the same thing, so it
# counts as skipped.
if ($admin) {
  foreach ($b in $bloat) {
    Get-AppxPackage -AllUsers -Name $b | Remove-AppxPackage -AllUsers
    Get-AppxProvisionedPackage -Online | Where-Object DisplayName -eq $b |
      Remove-AppxProvisionedPackage -Online -AllUsers
  }
  foreach ($p in $bloatLike) {
    Get-AppxPackage -AllUsers $p | Remove-AppxPackage -AllUsers
    Get-AppxProvisionedPackage -Online | Where-Object DisplayName -like $p |
      Remove-AppxProvisionedPackage -Online -AllUsers
  }
} else {
  foreach ($b in $bloat)     { Get-AppxPackage -Name $b | Remove-AppxPackage }
  foreach ($p in $bloatLike) { Get-AppxPackage $p | Remove-AppxPackage }
  $skipped += 'provisioned app removal (needs admin)'
}

# OneDrive: nothing in this VM syncs, and its setup runs at every first logon.
foreach ($od in @("$env:SystemRoot\SysWOW64\OneDriveSetup.exe",
                  "$env:SystemRoot\System32\OneDriveSetup.exe")) {
  if (Test-Path $od) { Start-Process -FilePath $od -ArgumentList '/uninstall' -Wait }
}
Remove-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' `
  -Name 'OneDriveSetup' -ErrorAction SilentlyContinue

# ---- machine scope: everything below needs a full token ----------------------
if ($admin) {

# Consumer suggestions / 'recommended' junk and silent app installs.
$cd = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CloudContent'
New-Item -Path $cd -Force | Out-Null
Set-ItemProperty -Path $cd -Name 'DisableWindowsConsumerFeatures' -Value 1 -Type DWord
Set-ItemProperty -Path $cd -Name 'DisableSoftLanding' -Value 1 -Type DWord

# Telemetry to the minimum the OS supports.
$dc = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\DataCollection'
New-Item -Path $dc -Force | Out-Null
Set-ItemProperty -Path $dc -Name 'AllowTelemetry' -Value 0 -Type DWord

# Cortana and web results in search - useless in a single-app VM.
$ws = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\Windows Search'
New-Item -Path $ws -Force | Out-Null
Set-ItemProperty -Path $ws -Name 'AllowCortana' -Value 0 -Type DWord
Set-ItemProperty -Path $ws -Name 'DisableWebSearch' -Value 1 -Type DWord
Set-ItemProperty -Path $ws -Name 'ConnectedSearchUseWeb' -Value 0 -Type DWord

# Widgets / news feed.
$dsh = 'HKLM:\SOFTWARE\Policies\Microsoft\Dsh'
New-Item -Path $dsh -Force | Out-Null
Set-ItemProperty -Path $dsh -Name 'AllowNewsAndInterests' -Value 0 -Type DWord

} else {
  $skipped += 'machine policy: consumer features, telemetry, Cortana, widgets'
}

# ---- user scope: works with a filtered token, and is most of what is felt ----

# Faster, quieter desktop for RemoteApp use.
$adv = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced'
New-Item -Path $adv -Force | Out-Null
Set-ItemProperty -Path $adv -Name 'ShowTaskViewButton' -Value 0 -Type DWord
Set-ItemProperty -Path $adv -Name 'TaskbarDa' -Value 0 -Type DWord

# Notification noise. Every one of these is a toast that, under RemoteApp, is a
# top-level window RAIL surfaces onto the Linux desktop.
$cs = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager'
New-Item -Path $cs -Force | Out-Null
foreach ($n in @('SubscribedContent-338389Enabled','SubscribedContent-338393Enabled',
                 'SubscribedContent-353694Enabled','SubscribedContent-353696Enabled',
                 'SystemPaneSuggestionsEnabled','SilentInstalledAppsEnabled',
                 'SoftLandingEnabled','RotatingLockScreenOverlayEnabled')) {
  Set-ItemProperty -Path $cs -Name $n -Value 0 -Type DWord
}

# Services with nothing to manage in a container guest. Disabled, then stopped.
#
# Deliberately NOT here:
#   Spooler   -- apps enumerate printers at startup and a fair number hang or
#                throw without it, and "Print to PDF" is genuinely useful when
#                the host is Linux. Removing it buys almost nothing.
#   wuauserv  -- this guest reaches the internet.
#   TermService, UmRdpService -- they ARE the transport for this whole tier.
#   WinDefend -- see the closing note.
if ($admin) {
  foreach ($s in @('SysMain','WSearch','Fax','bthserv','BTAGService',
                   'WbioSrvc','SensorService','SensrSvc','SensorDataService',
                   'TabletInputService','WMPNetworkSvc','RetailDemo',
                   'MapsBroker','lfsvc','PhoneSvc','WalletService')) {
    Set-Service -Name $s -StartupType Disabled -ErrorAction SilentlyContinue
    Stop-Service -Name $s -Force -ErrorAction SilentlyContinue
  }
} else {
  $skipped += 'idle services'
}
# Nothing in this tier indexes: the app scan reads Start Menu .lnk files
# directly (see the enumerator), never the search index. Disabling WSearch
# above therefore costs us nothing.

# Visual effects off -- the biggest win of anything in this file. Animations,
# shadows and transparency are pixels that have to cross RDP, so they cost
# latency on every frame, not just GPU the guest hasn't got.
$vfx = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects'
New-Item -Path $vfx -Force | Out-Null
Set-ItemProperty -Path $vfx -Name 'VisualFXSetting' -Value 2 -Type DWord
$dsk = 'HKCU:\Control Panel\Desktop'
Set-ItemProperty -Path $dsk -Name 'UserPreferencesMask' -Type Binary `
  -Value ([byte[]](0x90,0x12,0x03,0x80,0x10,0x00,0x00,0x00))
Set-ItemProperty -Path $dsk -Name 'DragFullWindows' -Value '0' -Type String
Set-ItemProperty -Path $dsk -Name 'MenuShowDelay' -Value '0' -Type String
Set-ItemProperty -Path "$dsk\WindowMetrics" -Name 'MinAnimate' -Value '0' -Type String
Set-ItemProperty -Path $adv -Name 'TaskbarAnimations' -Value 0 -Type DWord
Set-ItemProperty -Path $adv -Name 'ListviewAlphaSelect' -Value 0 -Type DWord
New-Item -Path 'HKCU:\Software\Microsoft\Windows\DWM' -Force | Out-Null
Set-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\DWM' -Name 'EnableAeroPeek' -Value 0 -Type DWord
# Transparency is the expensive one over a remote pipe.
Set-ItemProperty -Path 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize' `
  -Name 'EnableTransparency' -Value 0 -Type DWord

# Telemetry and compatibility-appraiser tasks, plus defrag -- the host's
# filesystem backs this disk, and it is not being defragmented from in here.
if ($admin) {
  foreach ($t in @(
    '\Microsoft\Windows\Application Experience\Microsoft Compatibility Appraiser',
    '\Microsoft\Windows\Application Experience\ProgramDataUpdater',
    '\Microsoft\Windows\Application Experience\StartupAppTask',
    '\Microsoft\Windows\Customer Experience Improvement Program\Consolidator',
    '\Microsoft\Windows\Customer Experience Improvement Program\UsbCeip',
    '\Microsoft\Windows\DiskDiagnostic\Microsoft-Windows-DiskDiagnosticDataCollector',
    '\Microsoft\Windows\Defrag\ScheduledDefrag',
    '\Microsoft\Windows\Feedback\Siuf\DmClient',
    '\Microsoft\Windows\Windows Error Reporting\QueueReporting')) {
    Disable-ScheduledTask -TaskPath (Split-Path $t -Parent) `
      -TaskName (Split-Path $t -Leaf) -ErrorAction SilentlyContinue | Out-Null
  }

  # Hibernation: a hiberfil.sys the size of RAM, for a guest a container runtime
  # stops rather than suspends. Takes Fast Startup with it.
  powercfg /hibernate off 2>$null

  # System Restore: this guest is disposable -- the tier's answer to a broken
  # Windows is an unattended reinstall -- so restore points are disk spent on a
  # recovery path nobody will take.
  Disable-ComputerRestore -Drive 'C:\' -ErrorAction SilentlyContinue
} else {
  $skipped += 'telemetry/defrag tasks, hibernation, System Restore'
}

# NOT DONE, on purpose:
#
#   Pagefile off       -- only safe with RAM to spare, and the failure mode is an
#                         app dying mid-install with nothing that says why.
#   Windows Defender   -- normally the first thing a VM debloat turns off, and
#                         the wrong call HERE: Z: is the user's real $HOME,
#                         mounted in. Anything this guest runs can write to the
#                         host's home directory, so the guest is not a sandbox
#                         and its AV is not redundant -- and it exists to run
#                         arbitrary installers the user downloaded.
#   Edge / WebView2    -- WebView2 is what modern installers embed to draw their
#                         own UI; removing it breaks them, and Edge maintains it.
#   Optional features  -- Disable-WindowsOptionalFeature is slow, sometimes wants
#                         a reboot mid-setup, and IE11/DirectPlay/WMP cost
#                         almost nothing next to the appx list.
"#;

/// A random password for the Windows account, so a manifest never has to carry
/// one. Not cryptographic-grade secrecy — it guards a local loopback RDP service
/// — but unguessable and unique per machine.
fn generated_password() -> String {
    // Cheap entropy without adding a dependency: time + pid, hashed by mixing.
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        ^ (std::process::id() as u128).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    const ALPHABET: &[u8] = b"abcdefghijkmnopqrstuvwxyzABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut x = n | 1;
    let mut out = String::with_capacity(20);
    for _ in 0..20 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push(ALPHABET[((x >> 33) as usize) % ALPHABET.len()] as char);
    }
    out
}

/// Stage WinApps' `oem/` files for dockur, and decide whether the guest can
/// actually run a RemoteApp. Pure — unit-tested.
///
/// Windows refuses to run an arbitrary program as a RemoteApp unless
/// `TSAppAllowList\fDisabledAllowList=1`, which WinApps' `oem/RDPApps.reg`
/// sets — applied by dockur running `C:\OEM\install.bat` **during Windows
/// setup**. There is no re-running setup on an installed Windows, so this is
/// decided once, at install, and never again.
///
/// Hence `.remoteapp-enabled` answers *"was the Windows in `storage/` installed
/// with those files"*, which is emphatically not *"do we have those files
/// now"*. Stamping the latter is silent and permanent: `windows-vm-run` reads
/// the stamp to decide whether to offer the reinstall, so a wrong stamp
/// withdraws the only available fix.
///
/// This runs **before** the new compose is written, so `compose.yaml` here is
/// still the one the existing guest was built from.
fn setup_oem_step() -> String {
    // WinApps' oem files are GPL-3.0: copied at runtime from the user's clone,
    // never into this MIT tree. Same boundary as the rest of this module.
    format!(
        r#"src="$HOME/.local/share/manifest-os/winapps/oem"
           if [ -f "$src/RDPApps.reg" ]; then
             cp -f "$src"/*.reg "$src"/*.ps1 "$src"/install.bat "{COMPOSE_DIR}/oem/" 2>/dev/null || true
             # Empty counts as absent: docker recreates the bind-mount
             # directory, and a wipe can only empty it.
             if [ -z "$(ls -A "{COMPOSE_DIR}/storage" 2>/dev/null)" ] || grep -qs '/oem:/oem' "{COMPOSE_DIR}/compose.yaml"; then
               echo '  · guest setup: enabling single-window apps (WinApps oem/RDPApps.reg)'
               touch "{COMPOSE_DIR}/.remoteapp-enabled"
             else
               rm -f "{COMPOSE_DIR}/.remoteapp-enabled"
               echo '  ! this Windows was installed before single-window apps could be'
               echo '    enabled; opening an app will offer to reinstall it with them on'
             fi
           else
             rm -f "{COMPOSE_DIR}/.remoteapp-enabled"
             echo '  ! WinApps oem files not found — Windows will refuse single-window apps' >&2
           fi"#
    )
}

/// Turn off Windows' automatic sign-in, by appending to `C:\OEM\install.bat`.
/// Pure — unit-tested.
///
/// **This is what makes a RemoteApp possible at all.** Windows client editions
/// allow one interactive session, and dockur's answer file autologons the same
/// user at the console (`<AutoLogon>`, `LogonCount` 65432). So a RemoteApp
/// request arrives at a session that is already taken: Windows serves the
/// existing desktop and an *"Another user is signed in"* prompt, nobody answers
/// it, and ~30 s later the connection ends `ERRINFO_LOGOFF_BY_USER`. Verified on
/// real hardware — `RDPApps.reg` alone does **not** fix this, which is what five
/// release cycles assumed.
///
/// dockur runs `install.bat` as a **FirstLogonCommand**, i.e. inside that very
/// session, so this takes effect from the guest's *next* boot — the first
/// restart after installation is what frees the console.
///
/// `DefaultUserName` is deliberately left alone: it prefills the name on the
/// lock screen, which costs nothing and is friendlier.
fn setup_autologon_step() -> String {
    // CRLF: this is a batch file read by Windows. `>nul 2>&1` because `reg
    // delete` of a value that isn't there is a non-zero exit, not a problem.
    let winlogon = r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon";
    format!(
        r#"b="{COMPOSE_DIR}/oem/install.bat"
           if ! grep -qi 'AutoAdminLogon' "$b" 2>/dev/null; then
             {{
               printf '%s\r\n' 'reg add "{winlogon}" /v AutoAdminLogon /t REG_SZ /d 0 /f >nul 2>&1'
               printf '%s\r\n' 'reg delete "{winlogon}" /v DefaultPassword /f >nul 2>&1'
               printf '%s\r\n' 'reg delete "{winlogon}" /v AutoLogonCount /f >nul 2>&1'
             }} >> "$b"
           fi"#
    )
}

/// Stop Windows blocking every app we launch, by appending to
/// `C:\OEM\install.bat`. Pure — unit-tested.
///
/// We hand the guest a path in the shared folder (the user's own home). Windows treats that as a network location, so launching an `.exe`
/// from it raises **"Open File - Security Warning"** — and as a RemoteApp that
/// is fatal twice over: the app never starts, *and* the modal stays parked in
/// the guest's session. They accumulate, and because RAIL surfaces every
/// top-level window, the next launch of *any* app shows the old dialog instead
/// of what you asked for. Observed: launching Notepad produced a stale
/// "Open File - Security Warning" from an earlier attempt.
///
/// Zone 3 policy `1806` is "launching applications and unsafe files". Turning
/// the prompt off is a deliberate narrowing of a Windows security control, and
/// it is the right call *here*: the only network location involved is the
/// user's own `$HOME`, they picked the file themselves on the Linux side, and
/// the guest is a disposable container. It is not a general-purpose Windows.
fn setup_guest_policy_step() -> String {
    format!(
        r#"b="{COMPOSE_DIR}/oem/install.bat"
           if ! grep -qi 'DisableLocalMachineRun' "$b" 2>/dev/null; then
             {{
{bat}
             }} >> "$b"
           fi"#,
        bat = guest_policy_bat(),
    )
}

/// Chain the browser setup onto `install.bat`, so a new guest is installed with
/// it. Pure — unit-tested.
fn setup_browser_bat_step() -> String {
    format!(
        r#"b="{COMPOSE_DIR}/oem/install.bat"
           if ! grep -qi 'manifest-browser.ps1' "$b" 2>/dev/null; then
             printf '%s\r\n' 'powershell -NoProfile -ExecutionPolicy Bypass -File %~dp0manifest-browser.ps1 >%~dp0browser.log 2>&1' >> "$b"
           fi"#
    )
}

/// Has the end of Windows' setup say so, for `windows-vm-run`. Has to be the last thing in
/// `install.bat`. Pure — unit-tested.
fn setup_installed_step() -> String {
    format!(
        r#"b="{COMPOSE_DIR}/oem/install.bat"
           mkdir -p "{COMPOSE_DIR}/link"
           if ! grep -qi 'link.installed' "$b" 2>/dev/null; then
             printf '%s\r\n' 'echo done> "\\host.lan\Data\.local\share\manifest-os\windows-vm\link\installed"' >> "$b"
           fi
           if [ -z "$(ls -A "{COMPOSE_DIR}/storage" 2>/dev/null)" ]; then
             rm -f "{COMPOSE_DIR}/link/installed" "{COMPOSE_DIR}/.debloat-applied"
             : > "{COMPOSE_DIR}/.installing"
           fi"#
    )
}

/// Waterfox's enterprise policy file, shipped into the guest.
///
/// `OfferToSaveLogins` is the one that matters. Firefox-family "doorhanger"
/// panels come across RAIL as **full-desktop-sized transient windows that paint
/// nothing** — measured: "Save your password?" arrived at 1920x1091 and covered
/// the whole screen, blank, immediately after a successful sign-in. The same
/// shape breaks "Open File - Security Warning" (1916x1087) and installer
/// language pickers. Ordinary top-level windows are fine, which is why the
/// browser itself renders perfectly.
///
/// This does not fix that FreeRDP bug — nothing here can — it removes the
/// popup that a sign-in flow is guaranteed to hit.
const WATERFOX_POLICIES: &str = r#"{
  "policies": {
    "OfferToSaveLogins": false,
    "PasswordManagerEnabled": false,
    "DontCheckDefaultBrowser": true,
    "DisableAppUpdate": true,
    "DisableTelemetry": true,
    "DisableFirefoxStudies": true,
    "NoDefaultBookmarks": true,
    "OverrideFirstRunPage": "",
    "OverridePostUpdatePage": ""
  }
}
"#;

/// Install Waterfox in the guest and make it the default browser.
///
/// **Why a second browser at all.** Chromium — which is Edge, which is what
/// Windows hands every `https://` link to — renders as a blank window under
/// RemoteApp, and no flag fixes it: `--disable-gpu`,
/// `--disable-direct-composition` and the `HardwareAccelerationModeEnabled`
/// policy were all tried and all still blank. Gecko renders correctly, verified
/// on real hardware with the Autodesk sign-in page. Any app with a web-based
/// sign-in (Autodesk, Adobe, anything OAuth) is unusable otherwise.
///
/// Waterfox specifically: Gecko, but lighter than Firefox, which matters in a
/// tier that is already a whole Windows in a container.
///
/// **The default-browser part is the awkward bit.** Windows 11 hash-protects
/// the per-user `UserChoice` association, so it cannot simply be written. The
/// supported route is the `DefaultAssociationsConfiguration` policy pointing at
/// an XML — which needs Waterfox's ProgIds, and those carry an install-specific
/// hash. So the ProgIds are read out of the registry *in the guest* rather than
/// hardcoded here.
fn browser_setup_ps1(url: &str) -> String {
    format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
$exe = 'C:\Program Files\Waterfox\waterfox.exe'
if (-not (Test-Path $exe)) {{
    $tmp = Join-Path $env:TEMP 'waterfox-setup.exe'
    Invoke-WebRequest -Uri '{url}' -OutFile $tmp -UseBasicParsing
    Start-Process -FilePath $tmp -ArgumentList '/S' -Wait
    Remove-Item $tmp -Force
}}
if (-not (Test-Path $exe)) {{ return }}

# Popups are what break under RemoteApp, so switch off the ones a sign-in hits.
$dist = 'C:\Program Files\Waterfox\distribution'
New-Item -ItemType Directory -Path $dist -Force | Out-Null
Set-Content -Path (Join-Path $dist 'policies.json') -Encoding UTF8 -Value @'
{policies}
'@

# ProgIds carry a per-install hash, so discover them rather than guess.
$html = (Get-ChildItem HKLM:\SOFTWARE\Classes |
         Where-Object PSChildName -match '^Waterfox(HTML|-)' |
         Select-Object -First 1).PSChildName
$url  = (Get-ChildItem HKLM:\SOFTWARE\Classes |
         Where-Object PSChildName -match '^WaterfoxURL' |
         Select-Object -First 1).PSChildName
if (-not $html) {{ $html = 'WaterfoxHTML' }}
if (-not $url)  {{ $url  = 'WaterfoxURL' }}

# Windows 11 hash-protects UserChoice, so the supported lever is this policy.
$xml = 'C:\ProgramData\ManifestOS\default-apps.xml'
New-Item -ItemType Directory -Path (Split-Path $xml) -Force | Out-Null
@"
<?xml version="1.0" encoding="UTF-8"?>
<DefaultAssociations>
  <Association Identifier=".htm"   ProgId="$html" ApplicationName="Waterfox" />
  <Association Identifier=".html"  ProgId="$html" ApplicationName="Waterfox" />
  <Association Identifier=".xhtml" ProgId="$html" ApplicationName="Waterfox" />
  <Association Identifier=".shtml" ProgId="$html" ApplicationName="Waterfox" />
  <Association Identifier=".pdf"   ProgId="$html" ApplicationName="Waterfox" />
  <Association Identifier="http"   ProgId="$url"  ApplicationName="Waterfox" />
  <Association Identifier="https"  ProgId="$url"  ApplicationName="Waterfox" />
  <Association Identifier="ftp"    ProgId="$url"  ApplicationName="Waterfox" />
</DefaultAssociations>
"@ | Set-Content -Path $xml -Encoding UTF8
$key = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\System'
New-Item -Path $key -Force | Out-Null
Set-ItemProperty -Path $key -Name 'DefaultAssociationsConfiguration' -Value $xml -Type String

# Get Edge out of the way where Windows allows it. Edge cannot be uninstalled
# on a stock image and fighting that is a losing game -- but its shortcuts are
# what a user actually clicks, and every one of them opens a window that cannot
# render. Removing the shortcuts is enough; the associations above are what
# stop programs handing it URLs.
foreach ($p in @(
    "$env:PUBLIC\Desktop\Microsoft Edge.lnk",
    "$env:USERPROFILE\Desktop\Microsoft Edge.lnk",
    "$env:APPDATA\Microsoft\Windows\Start Menu\Programs\Microsoft Edge.lnk",
    "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\Microsoft Edge.lnk")) {{
    Remove-Item -LiteralPath $p -Force -EA SilentlyContinue
}}
# And stop it reinstating itself as the handler on update.
$edge = 'HKLM:\SOFTWARE\Policies\Microsoft\Edge'
New-Item -Path $edge -Force | Out-Null
Set-ItemProperty -Path $edge -Name 'DefaultBrowserSettingEnabled' -Value 0 -Type DWord
Set-ItemProperty -Path $edge -Name 'HideFirstRunExperience' -Value 1 -Type DWord
"#,
        url = url,
        policies = WATERFOX_POLICIES.trim_end(),
    )
}

/// Where Waterfox comes from. Pinned rather than "latest" so a build is
/// reproducible and a surprise upstream change can't break setup silently.
const WATERFOX_URL: &str =
    "https://cdn.waterfox.com/waterfox/releases/6.6.17/WINNT_x86_64/Waterfox%20Setup%206.6.17.exe";

/// Registry policy for the guest, as `printf` lines for `install.bat`.
///
/// `1806` — see [`setup_guest_policy_step`].
///
/// `MaxDisconnectionTime` and `fResetBroken` say what becomes of the session when nobody is
/// connected to it. The helper signs out by itself, so that's only after something went
/// wrong here, and whatever was open has to still be there for the next connection: an hour
/// is for that. Forever isn't good either, as that's what Windows does by itself.
///
/// Startup entries are blocked rather than deleted. An app that adds itself to
/// `Run` gets launched at every logon, and under RAIL each of those is a window
/// on the *Linux* desktop — so a guest slowly accumulates junk that appears
/// every time you open anything. `DisableLocalMachineRun` and friends are the
/// documented policies for "do not process the run list": the entries stay put
/// (uninstallers still find them), they simply never execute.
///
/// Scope note: this stops **Run/RunOnce**, which is how nearly everything
/// autostarts. It does not stop a *service* — deliberately, because that is how
/// licensing daemons work, and Inventor's is one.
const STARTUP_POLICY: [(&str, &str); 4] = [
    (r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer", "DisableLocalMachineRun"),
    (r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer", "DisableLocalMachineRunOnce"),
    (r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer", "DisableCurrentUserRun"),
    (r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\Explorer", "DisableCurrentUserRunOnce"),
];

/// The startup-blocking policy as `install.bat` lines. Pure — unit-tested.
fn startup_policy_bat() -> String {
    STARTUP_POLICY
        .iter()
        .map(|(k, v)| {
            format!("               printf '%s\\r\\n' 'reg add \"{k}\" /v {v} /t REG_DWORD /d 1 /f >nul 2>&1'\n")
        })
        .collect()
}

fn guest_policy_bat() -> String {
    format!(
        "{}{}",
        concat!(
            "               printf '%s\\r\\n' 'reg add \"HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\\Zones\\3\" /v 1806 /t REG_DWORD /d 0 /f >nul 2>&1'\n",
            "               printf '%s\\r\\n' 'reg add \"HKLM\\SOFTWARE\\Policies\\Microsoft\\Windows NT\\Terminal Services\" /v MaxDisconnectionTime /t REG_DWORD /d 3600000 /f >nul 2>&1'\n",
            "               printf '%s\\r\\n' 'reg add \"HKLM\\SOFTWARE\\Policies\\Microsoft\\Windows NT\\Terminal Services\" /v fResetBroken /t REG_DWORD /d 0 /f >nul 2>&1'\n",
        ),
        startup_policy_bat().trim_end(),
    )
}

/// Goes up whenever [`guest_policy_ps1`] changes, or a Windows that has it already never
/// gets what's new.
pub(crate) const GUEST_POLICY_VERSION: &str = "3";

/// The same policy for a Windows that was installed before it: a part of
/// `winlink/start.ps1`, which every connection runs. Pure — unit-tested.
pub(crate) fn guest_policy_ps1() -> String {
    let startup: String = STARTUP_POLICY
        .iter()
        .map(|(k, v)| {
            let hive = if k.starts_with("HKLM") { "HKLM:" } else { "HKCU:" };
            let path = k.split_once('\\').map(|x| x.1).unwrap_or_default();
            format!("New-Item -Path '{hive}\\{path}' -Force | Out-Null\nSet-ItemProperty -Path '{hive}\\{path}' -Name '{v}' -Value 1 -Type DWord\n")
        })
        .collect();
    format!(
        r#"# Launching an .exe from the shared folder raises "Open File - Security Warning" otherwise.
$z = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Internet Settings\Zones\3'
New-Item -Path $z -Force | Out-Null
Set-ItemProperty -Path $z -Name '1806' -Value 0 -Type DWord

# How long what's open is kept after a connection that broke. The helper signs out by itself.
$ts = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'
New-Item -Path $ts -Force | Out-Null
Set-ItemProperty -Path $ts -Name 'MaxDisconnectionTime' -Value 3600000 -Type DWord
Set-ItemProperty -Path $ts -Name 'fResetBroken' -Value 0 -Type DWord

# Stop apps autostarting. Entries are left in place -- uninstallers still find
# them -- they simply never run. Under RAIL every autostarted app is a window on
# the Linux desktop, appearing whenever anything is opened.
{startup}
# Automatic sign-in off, or there's another session from the next start on.
$wl = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon'
Set-ItemProperty -Path $wl -Name 'AutoAdminLogon' -Value '0' -Type String
Remove-ItemProperty -Path $wl -Name 'DefaultPassword'
Remove-ItemProperty -Path $wl -Name 'AutoLogonCount'
"#
    )
}

/// Append our debloat call to WinApps' `install.bat`. Pure — unit-tested.
///
/// Chained onto theirs rather than replacing it: dockur runs exactly one
/// `install.bat`, and theirs is the one that enables RemoteApp.
fn setup_debloat_bat_step() -> String {
    // CRLF, because this is a batch file read by Windows.
    format!(
        r#"b="{COMPOSE_DIR}/oem/install.bat"
           if [ -f "$b" ] && ! grep -qi 'debloat.ps1' "$b"; then
             printf '%s\r\n' 'powershell -NoProfile -ExecutionPolicy Bypass -File %~dp0debloat.ps1 >%~dp0debloat.log 2>&1' >> "$b"
           fi"#
    )
}

/// Write our own `install.bat` when WinApps' clone had none to chain onto.
/// Pure — unit-tested.
fn setup_fallback_bat_step() -> String {
    format!(
        "[ -f \"{COMPOSE_DIR}/oem/install.bat\" ] || printf '%s' \"$(cat <<'EOF'\n{bat}EOF\n)\" > \"{COMPOSE_DIR}/oem/install.bat\"",
        bat = debloat_bat()
    )
}

/// The compose file from a previous setup, if there is one. It is the only
/// record of what the installed guest was actually built with.
fn read_existing_compose() -> Option<String> {
    std::fs::read_to_string(expand(&format!("{COMPOSE_DIR}/compose.yaml"))).ok()
}

/// The Windows account password recorded in a compose file. Pure — unit-tested.
pub fn password_in_compose(compose: &str) -> Option<String> {
    compose
        .lines()
        .find_map(|l| l.trim().strip_prefix("PASSWORD:"))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|p| !p.is_empty())
}

/// Write a root-owned file only when its contents (or executable bit) would
/// actually change.
///
/// Re-running setup must not need a password. `windows-vm-run` re-enters
/// `manifest windows-vm` to heal a half-finished setup, and it does so from a
/// .desktop launcher with no TTY — where a single unnecessary `sudo` aborts
/// everything with "sudo: a terminal is required" and leaves the user with the
/// same broken state they started with.
fn write_root_if_changed(ctx: &Ctx, path: &str, content: &str, executable: bool) -> Result<()> {
    if !ctx.dry_run {
        let same = std::fs::read_to_string(path).map(|c| c == content).unwrap_or(false);
        let mode_ok = !executable || is_executable(path);
        if same && mode_ok {
            return Ok(());
        }
    }
    ctx.write_root(path, content)?;
    if executable {
        ctx.sudo("chmod", &["0755", path])?;
    }
    Ok(())
}

/// Does `path` already have an executable bit? Unix-only in practice; the
/// Windows arm exists so the host dev loop (`cargo build`/`cargo test` on the
/// Windows box) still compiles — `std::os::unix` doesn't exist there.
#[cfg(unix)]
fn is_executable(path: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).map(|m| m.permissions().mode() & 0o111 != 0).unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(_path: &str) -> bool {
    false
}

/// Expand a leading `$HOME` for the write_user path (which is a real path, not a
/// shell string).
fn expand(p: &str) -> String {
    match std::env::var("HOME") {
        Ok(h) => p.replace("$HOME", &h),
        Err(_) => p.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vm() -> WindowsVm {
        WindowsVm::default()
    }

    #[test]
    fn libvirt_is_switched_on_the_way_the_base_has_it() {
        use crate::base::Base;
        for base in [Base::Arch, Base::Debian, Base::Ubuntu] {
            assert_eq!(libvirts_units(base), ["libvirtd.service"], "{base:?}");
        }
        for base in [Base::Fedora, Base::OpenSuse] {
            assert!(libvirts_units(base).contains(&"virtqemud.socket"), "{base:?}");
            // The two stop each other.
            assert!(!libvirts_units(base).contains(&"libvirtd.service"), "{base:?}");
        }
    }

    #[test]
    fn compose_uses_declared_spec_and_kvm() {
        let mut v = vm();
        v.version = Some("10".into());
        v.ram = Some("16G".into());
        v.cpus = Some(8);
        v.disk = Some("128G".into());
        v.username = Some("matt".into());
        let c = compose_yaml(&v, "secret123");
        assert!(c.contains("VERSION: \"10\""), "{c}");
        assert!(c.contains("RAM_SIZE: \"16G\""), "{c}");
        assert!(c.contains("CPU_CORES: \"8\""), "{c}");
        assert!(c.contains("DISK_SIZE: \"128G\""), "{c}");
        assert!(c.contains("USERNAME: \"matt\""), "{c}");
        assert!(c.contains("PASSWORD: \"secret123\""), "{c}");
        // Needs KVM and the RDP port, or apps can't be painted onto the desktop.
        assert!(c.contains("/dev/kvm"), "{c}");
        // And only from this PC: the home folder is shared with Windows.
        let ports: Vec<&str> = c.lines().filter_map(|l| l.trim().strip_prefix("- ")).filter(|l| l.contains("3389") || l.contains("8006")).collect();
        assert!(ports.len() == 3 && ports.iter().all(|p| p.starts_with("127.0.0.1:")), "{c}");
        assert!(c.contains("3389:3389/tcp") && c.contains("8006:8006"), "{c}");
    }

    #[test]
    fn compose_defaults_are_sane() {
        let c = compose_yaml(&vm(), "p");
        assert!(c.contains("VERSION: \"11\""), "{c}");
        assert!(c.contains("RAM_SIZE: \"4G\""), "{c}");
        assert!(c.contains("CPU_CORES: \"4\""), "{c}");
        assert!(c.contains("USERNAME: \"manifest\""), "{c}");
    }

    #[test]
    fn product_key_and_language_are_optional() {
        // No key: Windows still installs, just unactivated — so no KEY line.
        let c = compose_yaml(&vm(), "p");
        assert!(!c.contains("KEY:"), "no key line when none given: {c}");
        assert!(!c.contains("LANGUAGE:"), "{c}");
        // A blank/whitespace key counts as absent, not as an empty key.
        let mut v = vm();
        v.product_key = Some("   ".into());
        assert!(!compose_yaml(&v, "p").contains("KEY:"), "blank key ignored");
        // A real key is passed through to the unattended install.
        v.product_key = Some("XXXXX-YYYYY-ZZZZZ-11111-22222".into());
        v.language = Some("English".into());
        let c = compose_yaml(&v, "p");
        assert!(c.contains("KEY: \"XXXXX-YYYYY-ZZZZZ-11111-22222\""), "{c}");
        assert!(c.contains("LANGUAGE: \"English\""), "{c}");
    }

    #[test]
    fn compose_still_parses_as_yaml_shape_with_a_key() {
        let mut v = vm();
        v.product_key = Some("AAAAA-BBBBB-CCCCC-DDDDD-EEEEE".into());
        let c = compose_yaml(&v, "p");
        // The KEY line must sit inside `environment:` at the same indent as its
        // siblings, or compose rejects the file.
        let env_indent = c.lines().find(|l| l.contains("VERSION:")).map(|l| l.len() - l.trim_start().len());
        let key_indent = c.lines().find(|l| l.contains("KEY:")).map(|l| l.len() - l.trim_start().len());
        assert_eq!(env_indent, key_indent, "KEY must align with VERSION:
{c}");
    }

    /// WinApps hardcodes BOTH of these -- `readonly CONTAINER_NAME="WinApps"`
    /// and `readonly COMPOSE_PATH="${HOME}/.config/winapps/compose.yaml"`.
    /// Neither is configurable, and getting either wrong makes it exit
    /// "no such object: WinApps" before it ever attempts RDP.
    #[test]
    fn container_and_compose_match_what_winapps_hardcodes() {
        let c = compose_yaml(&vm(), "p");
        assert!(c.contains("container_name: WinApps"), "winapps only inspects this name: {c}");
        let s = vm_run_script();
        // A setup made before we knew this must repair itself -- compose.yaml is
        // written once at setup time, so a package upgrade never touches it.
        assert!(s.contains("container_name: WinApps"), "detects the stale compose: {s}");
        assert!(s.contains("dk rm manifest-windows"), "retires the old container: {s}");
        assert!(s.contains(".config/winapps/compose.yaml"), "puts compose where winapps looks: {s}");
    }

    #[test]
    fn debloat_is_on_by_default_and_optional() {
        // Default on: this VM runs one app, so the consumer extras are overhead.
        assert!(compose_yaml(&vm(), "p").contains("/oem:/oem"), "oem hook mounted by default");
        let mut v = vm();
        v.debloat = Some(false);
        assert!(!compose_yaml(&v, "p").contains("/oem:/oem"), "opt-out leaves Windows stock");
        // Volumes must be ABSOLUTE: the same compose file is written to two
        // directories (ours and the one WinApps hardcodes), and a relative path
        // would resolve differently in each -- two storage dirs, two Windows
        // installs, neither of them the one the user set up.
        let c = compose_yaml(&vm(), "p");
        assert!(!c.contains("- ./"), "relative volumes split the disk in two: {c}");
        assert!(c.contains("$HOME/.local/share/manifest-os/windows-vm/storage:/storage"), "{c}");
    }

    #[test]
    fn debloat_is_conservative_not_os_surgery() {
        let ps = debloat_ps1();
        // Removes apps and flips policy — nothing that breaks servicing.
        assert!(ps.contains("Remove-AppxPackage"), "{ps}");
        assert!(ps.contains("DisableWindowsConsumerFeatures"), "{ps}");
        assert!(ps.contains("AllowTelemetry"), "{ps}");
        assert!(!ps.to_lowercase().contains("remove-windowspackage"), "no component removal: {ps}");

        // What must NOT be switched off, checked as *service-list entries* --
        // the quoted form. A plain substring check also fires on the comment
        // that explains why each one is excluded, and that comment is the part
        // worth keeping: without it the next person re-adds them.
        //
        //   wuauserv -- a VM that cannot patch itself is worse than a bloated one.
        //   Spooler  -- apps enumerate printers at startup and some hang or throw
        //               without it; removing it buys almost nothing.
        //   WinDefend -- Z: is the user's real $HOME, mounted into a guest that
        //               runs arbitrary downloaded installers. This guest is not a
        //               sandbox, so its AV is not redundant.
        //   TermService/UmRdpService -- they are the transport for the whole tier.
        for keep in ["'wuauserv'", "'Spooler'", "'WinDefend'", "'TermService'", "'UmRdpService'"] {
            assert!(!ps.contains(keep), "{keep} must not be in the disable list: {ps}");
        }
        // Nor may the pagefile be removed: safe only with RAM to spare, and it
        // fails as an app dying mid-install with nothing that says why. Matched
        // by the two mechanisms that do it, for the same reason as above -- the
        // word itself appears in the comment saying not to.
        for m in ["Win32_PageFileSetting", "AutomaticManagedPagefile"] {
            assert!(!ps.contains(m), "the pagefile stays: {ps}");
        }

        // The parts that earn their place. Visual effects are the biggest single
        // win -- animations and transparency are pixels crossing RDP, so they
        // cost latency per frame rather than GPU the guest hasn't got.
        assert!(ps.contains("VisualFXSetting"), "visual effects off: {ps}");
        assert!(ps.contains("EnableTransparency"), "{ps}");
        assert!(ps.contains("powercfg /hibernate off"), "no hiberfil in a container: {ps}");
        assert!(ps.contains("Disable-ComputerRestore"), "disposable guest: {ps}");
        assert!(ps.contains("Set-Service"), "idle services off: {ps}");
        assert!(ps.contains("Disable-ScheduledTask"), "telemetry tasks off: {ps}");
        // Provisioned packages too, or the next profile Windows creates gets the
        // whole lot back. Both removals need -AllUsers.
        assert!(ps.contains("Remove-AppxProvisionedPackage -Online -AllUsers"), "{ps}");
        assert!(ps.contains("Remove-AppxPackage -AllUsers"), "{ps}");
        // The batch shim hands off to it.
        assert!(debloat_bat().contains("debloat.ps1"), "{}", debloat_bat());
    }

    /// Applying the debloat to a guest that is already installed.
    ///
    /// The whole risk here is a silent no-op. An RDP logon can be handed a
    /// filtered token, and the script sets `$ErrorActionPreference =
    /// 'SilentlyContinue'` over everything — so without the elevation check the
    /// machine-scope half would fail invisibly and the guest would be stamped as
    /// done. That is the same class of bug as §5's plain desktop.
    #[test]
    fn the_runtime_debloat_reports_what_it_could_not_do() {
        let ps = debloat_runtime_ps1();
        let setup = debloat_ps1();
        // One body, two callers: the lists must never drift apart.
        assert!(ps.contains("'*spotify*'") && setup.contains("'*spotify*'"), "shared body: {ps}");
        assert!(ps.contains("$admin = (New-Object Security.Principal.WindowsPrincipal"), "{ps}");
        // Elevation is checked, not assumed, and the machine-scope half is
        // actually guarded by it rather than merely preceded by the check.
        for guarded in ["Set-Service", "Disable-ScheduledTask", "powercfg /hibernate off"] {
            let at = ps.find(guarded).expect(guarded);
            let guard = ps[..at].rfind("if ($admin) {").expect("guarded");
            let close = ps[..at].rfind("} else {");
            assert!(close.is_none_or(|c| c < guard), "{guarded} is outside an $admin guard: {ps}");
        }
        // It must NOT self-elevate: that asks on the screen.
        assert!(!ps.contains("-Verb RunAs"), "{ps}");
        assert!(ps.contains(r#"Set-Content -Path "$PSScriptRoot\debloat-result""#), "{ps}");
        assert!(ps.contains("if ($skipped.Count -eq 0) { $r = 'ok' }"), "{ps}");

        // The VM is stopped when idle, so on any normal day this finds it down. And it
        // counts as using it, or the idle watchdog stops it halfway.
        let s = vm_up_step();
        let start = s.find("dk start WinApps").expect("starts the VM");
        assert!(start < s.find("wait_ready 180").expect("waits"), "{s}");
        assert!(s.contains("windows-vm-activity"), "{s}");
    }

    /// Brace and paren balance across every generated PowerShell script.
    ///
    /// There is no `pwsh` on the dev host, so nothing else here would notice an
    /// unbalanced block. This
    /// is a smoke test, not a parser: it only proves the depth returns to zero and
    /// never goes negative. It is worth having because it is exactly what the
    /// `then : fi` bug (§11) was, in the other language.
    ///
    /// It works on these scripts because the only braces inside string literals
    /// are `-f` format placeholders (`"{0}`t{1}"`), which balance. Add a literal
    /// unmatched brace to a string and this will need a real parser instead.
    #[test]
    fn the_generated_powershell_at_least_balances() {
        for (what, ps) in [
            ("debloat (setup)", debloat_ps1()),
            ("debloat (runtime)", debloat_runtime_ps1()),
            ("browser", browser_setup_ps1(WATERFOX_URL)),
            ("policy", guest_policy_ps1()),
        ] {
            for (open, close) in [('{', '}'), ('(', ')')] {
                let mut depth = 0i32;
                for (n, line) in ps.lines().enumerate() {
                    if line.trim_start().starts_with('#') {
                        continue;
                    }
                    depth += line.matches(open).count() as i32;
                    depth -= line.matches(close).count() as i32;
                    assert!(depth >= 0, "{what}: unmatched {close} at line {}: {line}", n + 1);
                }
                assert_eq!(depth, 0, "{what}: {open}{close} left open at depth {depth}:\n{ps}");
            }
        }
    }

    #[test]
    fn winapps_conf_matches_the_backend() {
        let mut v = vm();
        assert!(winapps_conf(&v, "p").contains("WAFLAVOR=\"docker\""));
        v.backend = Some("podman".into());
        assert!(winapps_conf(&v, "p").contains("WAFLAVOR=\"podman\""));
        v.backend = Some("libvirt".into());
        assert!(winapps_conf(&v, "p").contains("WAFLAVOR=\"libvirt\""));
    }

    /// Runs `script` with stand-ins for Docker and Podman, for a VM set up with
    /// `backend`, and returns what it called. The container has been up for `up`.
    fn container_calls(name: &str, backend: &str, script: &str, up: &str) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("manifest-winvm-{name}-{}", std::process::id()));
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(home.join(".config/winapps")).unwrap();
        let mut v = vm();
        v.backend = Some(backend.into());
        std::fs::write(home.join(".config/winapps/winapps.conf"), winapps_conf(&v, "p")).unwrap();
        for file in ["podman", "podman-compose", "docker", "sg", "sudo", "pgrep", "notify-send"] {
            let body = match file {
                "podman" | "docker" => format!(
                    "echo \"{file} $*\" >> \"$HOME/calls\"\ncase \"$*\" in\n  *PortBindings*) cat \"$HOME/ports\" ;;\n  *Running*) echo true ;;\n  \
                     *StartedAt*) TZ=CET-1 date -d '{up}' '+%Y-%m-%d %H:%M:%S.123456789 %z CET' ;;\nesac\n"
                ),
                "pgrep" => "exit 1\n".into(),
                _ => format!("echo \"{file} $*\" >> \"$HOME/calls\"\n"),
            };
            std::fs::write(bin.join(file), format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(bin.join(file), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new("sh")
            .args(["-c", script])
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(home.join("calls")).unwrap_or_default();
        std::fs::remove_dir_all(&home).unwrap();
        assert!(out.status.success(), "{out:?}");
        calls.lines().map(String::from).collect()
    }

    /// Opens a file the way a file manager does, without a terminal. `answers` is a
    /// stand-in for zenity's `case "$*" in`. Returns each window and command.
    fn opened(name: &str, tool: &str, script: &str, file: &str, answers: &str, setup: &str) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("manifest-opened-{name}-{}", std::process::id()));
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let say = "one() { printf '%s' \"$*\" | tr '\\n' ' '; echo; }\n";
        for (program, body) in [
            ("zenity", format!("{say}one zenity \"$@\" >> \"$HOME/calls\"\ncase \"$*\" in\n{answers}\nesac\n")),
            ("manifest", format!("{say}one manifest \"$@\" >> \"$HOME/calls\"\n{setup}\n")),
            ("xdg-open", "echo \"xdg-open $*\" >> \"$HOME/calls\"\n".into()),
            ("sudo", "exec \"$@\"\n".into()),
            ("notify-send", "exit 0\n".into()),
            ("sleep", "exit 0\n".into()),
            (tool, script.trim_start_matches("#!/bin/sh\n").to_string()),
        ] {
            std::fs::write(bin.join(program), format!("#!/bin/sh\n{body}")).unwrap();
            std::fs::set_permissions(bin.join(program), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new("sh")
            .args(["-c", crate::android::gui_install_script(), "manifest-install-gui", file])
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(home.join("calls")).unwrap_or_default();
        std::fs::remove_dir_all(&home).unwrap();
        calls.lines().map(String::from).chain([format!("exit {}", out.status.code().unwrap())]).collect()
    }

    #[test]
    fn a_file_opened_without_a_terminal_can_still_set_the_vm_up() {
        let opened = |name: &str, answers: &str, setup: &str| {
            opened(name, "windows-install", &vm_run_script(), "/x/Setup (1).exe", answers, setup)
        };
        let has = |calls: &[String], what: &str| calls.iter().any(|c| c.contains(what));

        let no = opened("no", "  *--question*) exit 1 ;;", "");
        assert!(no[0].contains("isn't set up yet") && no[1..] == ["exit 0"], "asked once, and that's it: {no:#?}");

        let yes = opened("yes", "  *--progress*) cat >/dev/null ;;", "echo '  · fetching'");
        assert!(has(&yes, "manifest windows-vm") && has(&yes, "open Setup (1).exe again"), "{yes:#?}");
        assert!(has(&yes, "xdg-open http://localhost:8006") && !has(&yes, "--error"), "{yes:#?}");

        let bad = opened("bad", "  *--progress*) cat >/dev/null ;;", "echo '  $ git clone'; echo 'fatal: Permission denied'; exit 1");
        assert_eq!(bad.iter().filter(|c| c.contains("--error")).count(), 1, "one window says it: {bad:#?}");
        assert!(has(&bad, "fatal: Permission denied") && !has(&bad, "$ git clone") && !has(&bad, "being installed now"), "{bad:#?}");
    }

    #[test]
    fn a_package_opened_without_a_terminal_asks_in_a_window() {
        // Only where there's no such system to install it in: a stand-in finds none.
        let script = crate::strata::strata_install_script().replace("find_stratum() {", "find_stratum() { return 1;");
        let no = opened("deb-no", "strata-install", &script, "/x/a.deb", "  *--progress*) cat >/dev/null ;;\n  *--question*) exit 1 ;;", "");
        assert!(no.iter().any(|c| c.contains("No Debian/Ubuntu system")) && !no.iter().any(|c| c.contains("--error")), "{no:#?}");
        let yes = opened("deb-yes", "strata-install", &script, "/x/a.deb", "  *--progress*) cat >/dev/null ;;", "exit 1");
        assert!(yes.iter().any(|c| c == "manifest strata add debian --expose apt dpkg"), "{yes:#?}");
    }

    #[test]
    fn the_scripts_go_to_the_backend_the_vm_was_set_up_with() {
        let script = format!("{}dk start WinApps; dk compose up -d", docker_fn());
        assert_eq!(container_calls("podman", "podman", &script, "now"), ["podman start WinApps", "podman-compose up -d"]);
        assert_eq!(container_calls("docker", "docker", &script, "now"), ["docker start WinApps", "docker compose up -d"]);
    }

    /// A container keeps the ports it was made with, and no update reaches its compose file.
    #[test]
    fn a_setup_open_to_the_network_is_closed_when_windows_starts() {
        let old = compose_yaml(&vm(), "p").replace("127.0.0.1:", "");
        assert!(old.contains("- 3389:3389/udp"), "{old}");
        let start = |compose: &str, ports: &str| {
            format!(
                "mkdir -p \"{COMPOSE_DIR}\"; echo '{ports}' > \"$HOME/ports\"\n\
                 cat > \"{COMPOSE_DIR}/compose.yaml\" <<'E'\n{compose}E\ncp \"{COMPOSE_DIR}/compose.yaml\" \"{WINAPPS_CONF_DIR}/\"\n\
                 {}{}start_vm || exit 1\nfor d in \"{COMPOSE_DIR}\" \"{WINAPPS_CONF_DIR}\"; do\n\
                 [ \"$(grep -c '^      - 127.0.0.1:[0-9]*:' \"$d/compose.yaml\")\" = 3 ] || exit 1; done",
                docker_fn(),
                start_vm_fn()
            )
        };
        let (open, closed) = ("1d=false=map[3389/tcp:[{ 3389}] 8006/tcp:[{ 8006}]]", "1d=false=map[3389/tcp:[{127.0.0.1 3389}] 8006/tcp:[{127.0.0.1 8006}]]");
        let look = "inspect -f {{.Id}}={{.State.Running}}={{.HostConfig.PortBindings}} WinApps";
        for (backend, compose_up) in [("docker", "docker compose up -d"), ("podman", "podman-compose up -d")] {
            let again = [format!("{backend} {look}"), format!("{backend} rm 1d"), compose_up.into()];
            assert_eq!(container_calls(&format!("open-{backend}"), backend, &start(&old, open), "now"), again);
            // Changed already, by a setup that was interrupted: the container is still the old one.
            let new = compose_yaml(&vm(), "p");
            assert_eq!(container_calls(&format!("half-{backend}"), backend, &start(&new, open), "now"), again);
            let just_start = [format!("{backend} {look}"), format!("{backend} start WinApps")];
            assert_eq!(container_calls(&format!("closed-{backend}"), backend, &start(&new, closed), "now"), just_start);

            // Docker may start it without us, so the check for an idle one closes it as well,
            // also where Windows is never to be stopped.
            let idle = |compose: &str, ports: &str| {
                start(compose, ports).replace("start_vm || exit 1", &format!("(\n{}\n) || exit 1", vm_idle_script()))
            };
            let calls = |name: &str, script: &str| container_calls(&format!("{name}-{backend}"), backend, script, "now");
            let has = |calls: &[String], what: &str| calls.iter().any(|c| *c == format!("{backend} {what}"));
            let stopped = calls("idle-open", &idle(&old, open));
            assert!(has(&stopped, "rm 1d") && !stopped.iter().any(|c| c.contains("up -d") || c.contains("update")), "{stopped:?}");
            let running = calls("idle-runs", &idle(&old, &open.replace("false", "true")));
            assert!(has(&running, "update --restart=no 1d") && !running.iter().any(|c| c.contains(" rm ")), "in use: {running:?}");
            let fine = calls("idle-closed", &idle(&new, closed));
            assert!(!fine.iter().any(|c| c.contains(" rm ") || c.contains("update")), "{fine:?}");
        }
    }

    /// Or a container that's gone would ask you to log out and back in, every five minutes.
    #[test]
    fn a_container_that_isnt_there_is_no_unreachable_docker() {
        let missing = format!("{}! dk inspect -f '{{{{.HostConfig.PortBindings}}}}' WinApps", docker_fn());
        assert_eq!(
            container_calls("missing", "docker", &missing, "now"),
            ["docker inspect -f {{.HostConfig.PortBindings}} WinApps", "docker version"]
        );
    }

    #[test]
    fn podman_is_kept_from_a_disk_of_roots() {
        let dir = std::env::temp_dir().join(format!("manifest-storage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!roots_disk(&dir) && !dir.exists(), "one with nothing in it goes");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("data.img"), "").unwrap();
        let mine = std::os::unix::fs::MetadataExt::uid(&dir.metadata().unwrap()) != 0;
        assert_eq!(roots_disk(&dir), !mine);
        assert!(dir.join("data.img").exists());
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(roots_disk(std::path::Path::new("/proc")));
    }

    #[test]
    fn winapps_uninstaller_leaves_the_engine_alone() {
        assert!(!ensure_winapps_step().contains(concat!("/usr/local/bin/", "winapps")));
    }

    #[test]
    fn podmans_container_is_made_again_only_for_other_settings() {
        let up = |used: &str| {
            format!("mkdir -p \"{COMPOSE_DIR}\"; cd \"{COMPOSE_DIR}\"; echo new > compose.yaml; echo {used} > .compose-in-use\n{}", podman_up_step())
        };
        assert_eq!(container_calls("same", "podman", &up("new"), "now"), ["podman container exists WinApps", "podman start WinApps"]);
        assert_eq!(
            container_calls("other", "podman", &up("old"), "now"),
            ["podman container exists WinApps", "podman stop -t 120 WinApps", "podman rm WinApps", "podman-compose up -d", "podman inspect -f {{.State.Running}} WinApps"]
        );
        // And for Docker it goes.
        assert_eq!(
            container_calls("away", "docker", PODMAN_AWAY, "now"),
            ["podman container exists WinApps", "podman stop -t 120 WinApps", "podman rm WinApps"]
        );
    }

    /// Windows installs for longer than it takes to count as idle, and nothing uses
    /// it meanwhile. That's told by when the container started.
    #[test]
    fn podmans_windows_isnt_stopped_while_it_installs() {
        let script = |used: &str| {
            format!("mkdir -p \"$XDG_STATE_HOME\"; touch -d '{used}' \"$XDG_STATE_HOME/windows-vm-activity\"\n{}", vm_idle_script())
        };
        let stops = |calls: &[String]| calls.iter().any(|c| c == "podman stop -t 120 WinApps");
        let installing = container_calls("installs", "podman", &script("3 hours ago"), "50 minutes ago");
        assert!(!stops(&installing), "{installing:?}");
        let idle = container_calls("idle", "podman", &script("50 minutes ago"), "2 hours ago");
        assert!(stops(&idle), "{idle:?}");
    }

    #[test]
    fn the_container_has_what_each_backend_needs() {
        let mut v = vm();
        let docker = compose_yaml(&v, "p");
        v.backend = Some("podman".into());
        let podman = compose_yaml(&v, "p");
        assert!(podman.contains("    cap_add:\n      - NET_ADMIN\n      - NET_RAW\n    group_add:\n      - keep-groups\n    #"), "{podman}");
        // Docker takes `keep-groups` for the name of a group, and there's none.
        assert!(!docker.contains("keep-groups"), "{docker}");
        assert!(podman.contains("\nx-podman:\n  in_pod: false\nservices:\n") && docker.contains("8006\nservices:\n"), "{podman}\n{docker}");
        for compose in [docker, podman] {
            // Podman doesn't look on Docker Hub for a name without its server.
            assert!(compose.contains("    image: docker.io/dockurr/windows\n"), "{compose}");
            assert!(compose.contains("    security_opt:\n      - label=disable\n    ports:\n"), "{compose}");
        }
    }

    #[test]
    fn winapps_conf_carries_credentials_and_freerdp() {
        let c = winapps_conf(&vm(), "hunter2");
        assert!(c.contains("RDP_USER=\"manifest\""), "{c}");
        assert!(c.contains("RDP_PASS=\"hunter2\""), "{c}");
        assert!(c.contains("RDP_IP=\"127.0.0.1\""), "{c}");
        // A wrapper, because winapps discards FreeRDP's output entirely.
        assert!(c.contains("FREERDP_COMMAND=\"manifest-freerdp\""), "{c}");
        let w = freerdp_wrapper();
        assert!(w.contains("xfreerdp3"), "wrapper resolves a real binary: {w}");
        // An X11 client on a Wayland session with no XWayland exits at once and
        // maps no window -- the launch looks like "nothing happened", which is
        // exactly what it looked like on niri, where XWayland is a separate
        // service shipped DISABLED. The stale socket outlives the server, so a
        // socket check alone proves nothing; the server process must be there.
        assert!(w.contains("pgrep -x Xwayland"), "a stale socket is not a server: {w}");
        assert!(w.contains("ORDER=\"sdl-freerdp3"), "prefer a Wayland client with no X: {w}");
        assert!(w.contains("notify-send"), "a launcher has no terminal — say it out loud: {w}");
        // Trimming to EMPTY destroyed the record of the very launch under
        // investigation, and made its absence look like proof it never ran.
        assert!(w.contains("tail -c 262144"), "keep the tail, don't empty the log: {w}");
        assert!(!w.contains("-gt 262144 ] && : > \"$LOG\""), "no truncate-to-nothing: {w}");
        assert!(w.contains("exec 2>>\"$LOG\""), "wrapper must keep stderr: {w}");
    }

    #[test]
    fn vm_run_is_lazy_like_android() {
        let s = vm_run_script();
        // First use sets the VM up; after that it only STARTS it on demand.
        assert!(s.contains("isn't set up yet"), "{s}");
        assert_eq!(crate::android::SAID, 75, "set_up_in_window and manifest-install-gui have it as a number");
        assert!(s.contains("manifest windows-vm"), "first-run setup: {s}");
        assert!(s.contains("dk start WinApps"), "lazy start: {s}");
        // Readiness asks the RDP server to identify itself. A plain TCP connect
        // proves nothing — docker publishes 3389 when the CONTAINER starts, so
        // it answers for the whole ~40 minutes Windows is installing (measured:
        // "connection succeeded" while the log still read "Downloading Windows
        // 11"). An X.224 Connection Request gets a Confirm, starting 03 00, only
        // from a real RDP server. The image's healthcheck isn't usable either —
        // it may report nothing at all.
        assert!(s.contains("Waiting for Windows to be ready"), "{s}");
        assert!(s.contains("rdp_ready"), "readiness must probe the RDP server: {s}");
        assert!(s.contains("'^0300'"), "an X.224 Connection Confirm, not a bare connect: {s}");
        assert!(!s.contains("/dev/tcp/127.0.0.1/3389"), "TCP probe is a false positive: {s}");
        assert!(!s.contains("nc -z"), "a bare connect answers while Windows installs: {s}");
        assert!(s.contains("http://localhost:8006"), "points at the viewer: {s}");
        // Records activity so the idle watchdog can tell it's in use.
        assert!(s.contains("windows-vm-activity"), "{s}");
        // A reinstall regenerates the guest's RDP certificate, and a client that keeps the
        // old one refuses the new.
        assert!(s.contains("freerdp/server/127.0.0.1_3389.pem"), "clear the stale pin: {s}");
        // Nothing here makes a connection of its own: each one takes Windows from the rest.
        for own in ["/app:program", "/shell:", "/u:", "RDP_PASS", "run_wa", "winapps manual", "Z:\\"] {
            assert!(!s.contains(own), "{own}: {s}");
        }
        // POSIX sh: no process substitution (this runs under #!/bin/sh).
        assert!(!s.contains("<("), "process substitution is not POSIX sh: {s}");
        // Erasing a Windows install must never happen without being asked.
        let rm_at = s.find("wipe_storage \"$VMDIR/storage\"").expect("reinstall path");
        let prompt_at = s.find("Reinstall Windows now?").expect("prompt");
        assert!(prompt_at < rm_at, "must confirm BEFORE deleting the install:
{s}");
        assert!(s.contains("[ -t 0 ]"), "never prompt where there is no terminal: {s}");
        // dockur creates storage/ as root:root, so a plain `rm -rf` deletes
        // NOTHING -- and with the error swallowed the reinstall looks like it
        // worked while booting the very same Windows. It must be wiped with
        // docker's privilege, and the result must be checked.
        assert!(s.contains("dk run --rm --security-opt label=disable -v \"$1:/wipe\""), "wipe with docker's privilege: {s}");
        assert!(
            s.contains("wipe_storage \"$VMDIR/storage\" || {"),
            "a failed wipe must abort, not pretend it reinstalled: {s}"
        );
    }

    /// Runs `windows-vm-run` with a Windows that's up, without a terminal. `open` is what
    /// the stand-in for `manifest __winlink open` does.
    fn launched(name: &str, file: &str, open: &str, prepare: &dyn Fn(&std::path::Path)) -> (Vec<String>, i32, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        let home = std::env::temp_dir().join(format!("manifest-launched-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (bin, vmdir) = (home.join("bin"), home.join(".local/share/manifest-os/windows-vm"));
        for dir in [&bin, &vmdir.join("link"), &home.join("Downloads")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(vmdir.join("compose.yaml"), "container_name: WinApps\n").unwrap();
        std::fs::write(vmdir.join(".remoteapp-enabled"), "").unwrap();
        std::fs::write(home.join("Downloads/Setup 1.exe"), "MZ").unwrap();
        std::fs::write(home.join("Downloads/rufus.exe"), "MZ").unwrap();
        prepare(&vmdir);
        let note = "{ printf '%s ' \"$(basename \"$0\")\" \"$@\" | tr '\\n' ' '; echo; } >> \"$HOME/calls\"\n";
        for (program, body) in [
            ("docker", format!("{note}case \"$*\" in *Running*) echo true ;; esac")),
            ("nc", "printf '\\003\\000'".into()),
            ("sleep", "exit 0".into()),
            ("zenity", format!("{note}case \"$*\" in *--question*) exit 1 ;; esac")),
            ("notify-send", format!("{note}true")),
            ("manifest", format!("{note}apps=$HOME/.local/share/applications; case \"$2\" in open) {open} ;; esac")),
        ] {
            std::fs::write(bin.join(program), format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(bin.join(program), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out = std::process::Command::new("sh")
            .args(["-c", &vm_run_script(), "windows-vm-run", &file.replace('~', home.to_str().unwrap())])
            .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
            .env("HOME", &home)
            .env("XDG_STATE_HOME", home.join("state"))
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let calls = std::fs::read_to_string(home.join("calls")).unwrap_or_default();
        let calls = calls.lines().filter(|c| !c.contains("inspect")).map(|c| c.trim().to_string()).collect();
        let mut entries: Vec<String> = std::fs::read_dir(home.join(".local/share/applications"))
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        entries.retain(|e| e.ends_with(".desktop"));
        entries.sort();
        std::fs::remove_dir_all(&home).unwrap();
        (calls, out.status.code().unwrap(), entries)
    }

    #[test]
    fn an_app_opens_without_anything_else_on_the_screen() {
        let app = r"C:\Program Files\W\w.exe";
        let (calls, code, entries) = launched("app", app, "exit 0", &|_| ());
        assert_eq!((calls, code, entries.len()), (vec![format!("manifest __winlink open {app}")], 0, 0));

        // A file goes where Windows sees it, by a name that's always there.
        let (calls, code, entries) = launched("portable", "~/Downloads/rufus.exe", "test -f \"$HOME/Windows Transfer/rufus.exe\"", &|_| ());
        assert_eq!(calls[0], r"manifest __winlink open \\host.lan\Data\Windows Transfer\rufus.exe");
        assert_eq!(calls[1], "manifest __winvm-apps");
        assert_eq!((code, entries), (0, vec!["manifest-winvm-rufus.desktop".to_string()]), "it is the app itself");

        // An installer isn't, whatever came of it.
        let (calls, _, entries) = launched("cancelled", "~/Downloads/Setup 1.exe", "exit 0", &|_| ());
        assert!(entries.is_empty() && !calls.iter().any(|c| c.contains("Added")), "{calls:#?} {entries:?}");
        let installs = "mkdir -p \"$apps\"; echo 'Name=New App' > \"$apps/manifest-winvm-app-new.desktop\"";
        let (calls, _, entries) = launched("installed", "~/Downloads/Setup 1.exe", installs, &|_| ());
        assert_eq!(calls.last().unwrap(), "manifest __winvm-apps", "which is what says so");
        assert_eq!(entries, ["manifest-winvm-app-new.desktop"]);
    }

    #[test]
    fn what_goes_wrong_is_said_once_in_a_window() {
        let errors = |calls: &[String]| calls.iter().filter(|c| c.contains("--error")).cloned().collect::<Vec<_>>();
        let (calls, code, _) = launched("refused", r"C:\w.exe", "echo 'Error: Windows says: not found' >&2; exit 1", &|_| ());
        assert!(errors(&calls).len() == 1 && errors(&calls)[0].contains("w.exe could not be opened.  Error: Windows says: not found"), "{calls:#?}");
        assert_eq!(code, crate::android::SAID);
        assert!(!calls.iter().any(|c| c.contains("docker stop")), "only for a Windows that doesn't respond: {calls:#?}");

        // Restarted once, and that's enough.
        let once = "[ -e \"$HOME/again\" ] && exit 0; : > \"$HOME/again\"; exit 3";
        let (calls, code, _) = launched("stuck", r"C:\w.exe", once, &|_| ());
        assert_eq!((errors(&calls).len(), code), (0, 0), "{calls:#?}");
        assert_eq!(calls.iter().filter(|c| c.as_str() == "docker stop -t 120 WinApps").count(), 1, "{calls:#?}");
        let at = |what: &str| calls.iter().position(|c| c.starts_with(what)).unwrap();
        assert!(at("docker stop") < at("docker start WinApps"), "{calls:#?}");

        // Another app that waited as well has just had it restarted.
        let shared = ": > \"$HOME/.local/share/manifest-os/windows-vm/.restarted\"; ".to_string() + once;
        let (calls, code, _) = launched("shared", r"C:\w.exe", &shared, &|_| ());
        assert!(code == 0 && !calls.iter().any(|c| c.contains("stop -t")), "{calls:#?}");

        let (calls, _, _) = launched("dead", r"C:\w.exe", "exit 3", &|_| ());
        assert_eq!(calls.iter().filter(|c| c.contains("stop -t")).count(), 1, "{calls:#?}");
        assert!(errors(&calls).len() == 1 && errors(&calls)[0].contains("even after a restart"), "{calls:#?}");
    }

    #[test]
    fn nothing_opens_in_a_windows_that_is_still_being_installed() {
        let (calls, _, _) = launched("early", r"C:\w.exe", "exit 0", &|d| std::fs::write(d.join(".installing"), "").unwrap());
        assert!(calls.len() == 1 && calls[0].contains("being installed now") && calls[0].contains("open w.exe again"), "{calls:#?}");
        let (calls, _, _) = launched("done", r"C:\w.exe", "exit 0", &|d| {
            std::fs::write(d.join(".installing"), "").unwrap();
            std::fs::write(d.join("link/installed"), "done").unwrap();
        });
        assert_eq!(calls, [r"manifest __winlink open C:\w.exe"]);
        // Which the last thing Windows' setup runs says.
        assert!(setup_installed_step().contains(r"\\host.lan\Data\.local\share\manifest-os\windows-vm\link\installed"));

        let (calls, _, _) = launched("old", r"C:\w.exe", "exit 0", &|d| std::fs::remove_file(d.join(".remoteapp-enabled")).unwrap());
        assert!(calls.len() == 1 && calls[0].contains("in a terminal"), "no desktop instead: {calls:#?}");
    }

    /// Every generated script here is something a .desktop launcher Execs, and
    /// a launcher has no TTY: an interactive `sudo` prompt there waits forever
    /// with nothing on screen. This is the exact bug that made the Waydroid
    /// launchers fail silently, so pin it down for the Windows tier too.
    #[test]
    fn generated_scripts_never_prompt_for_a_password() {
        for (what, s) in [("vm_run", vm_run_script()), ("vm_idle", vm_idle_script())] {
            for line in s.lines() {
                let t = line.trim_start();
                if t.starts_with('#') || t.starts_with("//") {
                    continue;
                }
                if t.contains("sudo ") {
                    assert!(
                        t.contains("sudo -n "),
                        "{what}: sudo must be non-interactive (-n), got: {line}"
                    );
                }
            }
        }
    }

    #[test]
    fn vm_idle_stops_only_when_unused() {
        let s = vm_idle_script();
        // A live FreeRDP client means an app is on screen — must not stop.
        assert!(s.contains("pgrep -x xfreerdp"), "{s}");
        assert!(s.contains("dk stop -t 120 WinApps"), "{s}");
        // The timeout is READ at runtime, never baked in. This script ships as a
        // thin stub that `pacman -Syu` regenerates; a baked number would mean
        // the file on disk is written once at setup and never again, so a fix to
        // the logic here reaches nobody who already ran setup. That is exactly
        // what happened to the fix for the install-killing watchdog.
        assert!(s.contains(IDLE_CONF), "the timeout is data: {s}");
        assert!(s.contains("IDLE=$((IDLE_MINUTES * 60))"), "{s}");
        assert!(!s.contains("IDLE=1800"), "a baked timeout can never be updated: {s}");
        // 0 still disables auto-stop entirely, and 30 is still the default.
        assert!(s.contains(r#"${IDLE_MINUTES:-30}"#), "default when unset: {s}");
        assert!(s.contains("[ \"$IDLE\" -eq 0 ] && exit 0"), "{s}");
        // Installing Windows takes 20-40 min with no client attached and nothing
        // touching the activity file -- this watchdog's exact definition of
        // idle. It killed a running install once, 16 minutes in. `manifest
        // windows-vm` promises the install "needs no input"; it must not need
        // babysitting either.
        let guard = s.find("should_stop() {").expect("install guard");
        let stop = s.find("if should_stop ").expect("stop");
        assert!(guard < stop, "must not stop mid-install:\n{s}");
        // Two signals that look right and are not. Both were tried here.
        //   · windows.boot: dockur writes it from finish(), on container
        //     SHUTDOWN, so it is absent for the whole life of a guest that has
        //     never been stopped -- guarding on it disables this permanently.
        //   · a TCP probe of 3389: docker publishes that port when the CONTAINER
        //     starts, so it answers while Windows is still downloading and says
        //     nothing whatsoever about the guest.
        assert!(!s.contains("storage/windows.boot"), "windows.boot only exists after a stop: {s}");
        assert!(!s.replace(&close_ports_fn(), "").contains("3389"), "docker publishes 3389 before Windows listens: {s}");
        // The container's own start time has to reach the decision — the rest
        // of the rule is exercised against a clock in
        // `the_idle_decision_holds_up_against_a_clock`.
        assert!(s.contains("{{.State.StartedAt}}"), "count from the container start too: {s}");
        assert!(s.contains("should_stop \"$now\" \"$act\" \"$started\" \"$IDLE\""), "{s}");
    }

    #[test]
    fn generated_passwords_are_long_and_vary() {
        let a = generated_password();
        assert_eq!(a.len(), 20, "{a}");
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()), "{a}");
        // Two calls in the same process must not collide (pid is constant, so the
        // time component has to be doing work).
        let b = generated_password();
        assert_ne!(a, b, "passwords must not repeat");
    }

    /// The guest's password is written into Windows while it installs, and
    /// nothing out here can change it afterwards. A re-run that mints a fresh
    /// one doesn't rotate anything — it locks us out of the guest we already
    /// have, and FreeRDP's only symptom is a connection reset with no reason
    /// attached. So an existing setup's password has to be recoverable.
    #[test]
    fn an_existing_setups_password_is_read_back_from_its_compose() {
        let c = compose_yaml(&vm(), "hunter2");
        assert_eq!(password_in_compose(&c).as_deref(), Some("hunter2"), "{c}");
        // A round trip has to survive the exact file we write, quotes and all.
        let generated = generated_password();
        let c = compose_yaml(&vm(), &generated);
        assert_eq!(password_in_compose(&c).as_deref(), Some(generated.as_str()));
        // Nothing to reuse is a perfectly good answer — that's a first run.
        assert_eq!(password_in_compose(""), None);
        assert_eq!(password_in_compose("services:\n  windows:\n"), None);
        assert_eq!(password_in_compose("      PASSWORD: \"\"\n"), None);
        // USERNAME must not be mistaken for it.
        assert_eq!(password_in_compose("      USERNAME: \"manifest\"\n"), None);
    }

    /// Is there a `sh` to test against? There isn't on the Windows dev host,
    /// where these two tests would otherwise fail the whole suite and cost us
    /// the fast inner loop. They still run everywhere the generated shell
    /// actually matters (Docker, the build VM, CI).
    fn have_sh() -> bool {
        let ok = std::process::Command::new("sh")
            .arg("-c")
            .arg(":")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok();
        if !ok {
            println!("no `sh` on this host — skipping the shell-syntax check");
        }
        ok
    }

    /// Every shell fragment this module hands to `sh -c` must at least *parse*.
    ///
    /// The release loop pipes `manifest __script <name>` through `sh -n`, but
    /// that only ever covered the scripts `__script` exposes — the fragments
    /// below go straight to `ctx.shell()` and were checked by nothing. One of
    /// them ended `then : fi`, with `fi` separated from `:` by spaces alone, so
    /// `fi` parsed as an argument and the `if` was never closed. Being a *parse*
    /// error it fired whichever branch would have been taken, aborting
    /// `manifest windows-vm` for every user, one step before it wrote
    /// compose.yaml — leaving a guest built from whatever compose came before.
    #[test]
    fn every_generated_shell_fragment_parses() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if !have_sh() {
            return;
        }
        for (what, fragment) in [
            ("oem step", setup_oem_step()),
            ("debloat bat step", setup_debloat_bat_step()),
            ("fallback bat step", setup_fallback_bat_step()),
            ("autologon step", setup_autologon_step()),
            ("guest policy step", setup_guest_policy_step()),
            ("browser bat step", setup_browser_bat_step()),
            ("installed step", setup_installed_step()),
            ("vm up", vm_up_step()),
            ("retire winapps", retire_winapps_step().to_string()),
            ("podman's container away", PODMAN_AWAY.to_string()),
            ("podman up", podman_up_step()),
            ("ensure winapps", ensure_winapps_step().to_string()),
            // These are whole scripts. `windows-vm-run` is reachable via
            // `__script`, so the release loop can pipe it through `sh -n` by
            // hand -- the other two are written as real files and never were.
            ("windows-vm-run", vm_run_script()),
            ("windows-vm-idle", vm_idle_script()),
            ("manifest-freerdp", freerdp_wrapper().to_string()),
        ] {
            let mut sh = Command::new("sh")
                .arg("-n")
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn sh");
            sh.stdin.take().unwrap().write_all(fragment.as_bytes()).unwrap();
            let out = sh.wait_with_output().expect("run sh -n");
            assert!(
                out.status.success(),
                "{what} is not valid sh:\n{}\n--- fragment ---\n{fragment}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// The watchdog's decision, driven with made-up clocks. Both directions of
    /// this have already shipped wrong: counting only from the activity file
    /// killed a Windows install 16 minutes in, and the "still installing" guard
    /// that replaced it was always true, which disabled the watchdog outright.
    /// Neither shows up anywhere until someone loses 40 minutes.
    #[test]
    fn the_idle_decision_holds_up_against_a_clock() {
        use std::io::Write;
        use std::process::{Command, Stdio};
        if !have_sh() {
            return;
        }
        // ago_used, ago_started, expect_stop
        let cases = [
            // Mid-install: nothing touches the activity file for 20-90 minutes,
            // and the file itself is stale from whenever an app last ran.
            (10800, 2400, false, "installing 40 min, activity 3 h stale"),
            (10800, 5400, false, "installing 90 min, activity 3 h stale"),
            // Freshly started for a launch that hasn't happened yet.
            (10800, 30, false, "just started, activity 3 h stale"),
            // Genuinely in use.
            (300, 7200, false, "used 5 min ago, up 2 h"),
            // Genuinely idle -- the case this watchdog exists for.
            (2400, 7200, true, "used 40 min ago, up 2 h"),
            // Never came up at all: the ceiling has to release it eventually.
            (14400, 10800, true, "never used, up 3 h (past the ceiling)"),
        ];
        for (ago_used, ago_started, expect_stop, what) in cases {
            let script = format!(
                "{}\nnow=1000000\nshould_stop \"$now\" $((now-{ago_used})) $((now-{ago_started})) 1800",
                idle_decision_fn()
            );
            let mut sh = Command::new("sh")
                .arg("-s")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .expect("spawn sh");
            sh.stdin.take().unwrap().write_all(script.as_bytes()).unwrap();
            let stopped = sh.wait().expect("run sh").success();
            assert_eq!(stopped, expect_stop, "{what}: expected stop={expect_stop}");
        }
    }

    /// Edge is Chromium, Chromium renders as a blank window under RemoteApp,
    /// and Windows hands every https:// link to Edge — so a guest without a
    /// Gecko browser cannot complete a single web sign-in. Verified on real
    /// hardware: Edge blank with --disable-gpu, --disable-direct-composition
    /// and the HardwareAccelerationModeEnabled policy; Waterfox renders the
    /// same page perfectly.
    #[test]
    fn the_guest_gets_a_browser_that_can_actually_render() {
        let ps = browser_setup_ps1(WATERFOX_URL);
        assert!(ps.contains(WATERFOX_URL), "{ps}");
        assert!(ps.contains("'/S'"), "silent install, setup is unattended: {ps}");
        assert!(ps.contains("Test-Path $exe"), "don't redownload every run: {ps}");
        // The popup that a sign-in is guaranteed to hit, and that RAIL renders
        // as a blank full-screen window.
        assert!(ps.contains("OfferToSaveLogins"), "{ps}");
        // Windows 11 hash-protects UserChoice, so this is the supported lever —
        // and the ProgIds carry a per-install hash, so they must be discovered
        // in the guest rather than hardcoded here.
        assert!(ps.contains("DefaultAssociationsConfiguration"), "{ps}");
        assert!(ps.contains("Get-ChildItem HKLM:\\SOFTWARE\\Classes"), "discover ProgIds: {ps}");
        assert!(!ps.contains("WaterfoxHTML-"), "a hardcoded install hash would be wrong: {ps}");
        // Pinned, so a build is reproducible and upstream can't move under us.
        assert!(WATERFOX_URL.contains("6.6.17"), "pin the version: {WATERFOX_URL}");
        // One browser, standardised. Detecting "a browser" generically means
        // handling every engine's quirks; supporting exactly one that is known
        // to render collapses the problem. So Edge's shortcuts go, and the
        // associations cover every way a program can hand out a URL or page.
        for id in [".htm", ".html", ".xhtml", "http", "https", "ftp", ".pdf"] {
            assert!(ps.contains(&format!("Identifier=\"{id}\"")), "{id} unhandled: {ps}");
        }
        assert!(ps.contains("Microsoft Edge.lnk"), "remove the shortcuts a user clicks: {ps}");
        assert!(ps.contains("DefaultBrowserSettingEnabled"), "stop Edge reclaiming it: {ps}");
        // Edge cannot be uninstalled on a stock image; fighting that is a
        // losing game, so this only removes shortcuts and takes the handlers.
        assert!(!ps.contains("Remove-AppxPackage"), "do not fight Windows over Edge: {ps}");
        // It had a watcher that opened a terminal at every sign-in, for nobody.
        assert!(!ps.contains("schtasks"), "{ps}");
        // PowerShell continues lines with a backtick; `^` is cmd's and would
        // silently truncate the command.
        assert!(!ps.contains(" ^\n"), "cmd continuation in a PowerShell script: {ps}");
        // Chained onto the OEM hook, never replacing it.
        let bat = setup_browser_bat_step();
        assert!(bat.contains(">> \"$b\""), "append: {bat}");
        assert!(bat.contains("grep -qi 'manifest-browser.ps1'"), "idempotent: {bat}");
    }

    /// WinApps only writes launchers for apps in its own hardcoded catalog, so
    /// Inventor — and most things — got no menu entry at all. Measured on the
    /// guest: 44 Start Menu shortcuts, of which 18 are actually installed apps.
    #[test]
    fn installed_windows_apps_become_launchers() {
        // Windows' own accessories are not why anyone set up a Windows VM.
        assert!(!is_user_app(r"C:\WINDOWS\system32\charmap.exe"));
        assert!(!is_user_app(r"C:\Windows\System32\cmd.exe"));
        assert!(!is_user_app(r"C:\WINDOWS\SysWOW64\foo.exe"));
        assert!(is_user_app(r"C:\Program Files\Autodesk\Inventor 2027\Bin\Inventor.exe"));
        assert!(is_user_app(r"C:\Program Files\Waterfox\waterfox.exe"));
        // Slugs land in a filename, so they must be safe and stable.
        assert_eq!(slugify("Autodesk Inventor Professional 2027 - English"),
                   "autodesk-inventor-professional-2027-english");
        assert_eq!(slugify("DWG TrueView 2027"), "dwg-trueview-2027");
        assert_eq!(slugify("!!!"), "app", "never an empty filename");

        let dir = std::env::temp_dir().join(format!("manifest-launchers-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("icons")).unwrap();
        std::fs::write(dir.join("icons/ab.png"), "").unwrap();
        let apps = dir.join("applications");
        let write = |tsv: &str| write_app_launchers(tsv, &dir.join("icons"), &apps).unwrap();
        let read = |name: &str| std::fs::read_to_string(apps.join(format!("manifest-winvm-app-{name}.desktop")));
        let two = "\u{feff}Water Fox\tC:\\Program Files\\W\\w.exe\tab.png\r\nOther\tC:\\o.exe\t\r\nMap\tC:\\Windows\\map.exe\t\r\n";
        assert_eq!(write(two), 2);
        let fox = read("water-fox").unwrap();
        assert!(fox.contains(r#"Exec=windows-vm-run "C:\\\\Program Files\\\\W\\\\w.exe""#), "{fox}");
        assert!(fox.contains(&format!("Icon={}/icons/ab.png\n", dir.display())), "{fox}");
        assert!(read("other").unwrap().contains("Icon=applications-other\n"));
        // Uninstalled in Windows, so it goes here as well. Not when the list came back empty.
        std::fs::write(apps.join("manifest-winvm-portable.desktop"), "").unwrap();
        assert_eq!(write("Water Fox\tC:\\w.exe\t\n"), 1);
        assert!(read("other").is_err() && apps.join("manifest-winvm-portable.desktop").exists());
        assert_eq!(app_names(&apps).into_iter().collect::<Vec<_>>(), ["Water Fox"]);
        assert_eq!(write(""), 0);
        assert!(read("water-fox").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The size becomes the guest's partition layout at install time, so it is
    /// asked once, before Windows exists. Growing it afterwards means evicting
    /// the Recovery partition Windows parks behind C:.
    #[test]
    fn disk_sizes_parse_the_way_people_write_them() {
        assert_eq!(parse_size_gb("128G"), Some(128));
        assert_eq!(parse_size_gb("128g"), Some(128));
        assert_eq!(parse_size_gb("128"), Some(128));
        assert_eq!(parse_size_gb(" 256G "), Some(256));
        assert_eq!(parse_size_gb("1T"), Some(1024));
        // Nonsense must not silently become a disk size.
        assert_eq!(parse_size_gb(""), None);
        assert_eq!(parse_size_gb("big"), None);
        assert_eq!(parse_size_gb("0G"), None);
        assert_eq!(parse_size_gb("128M"), None, "MB-sized Windows is a typo, not a choice");
        assert_eq!(parse_size_gb("-5G"), None);
    }

    /// Windows client editions allow ONE interactive session, and dockur
    /// autologons the same user at the console -- so a RemoteApp request lands
    /// on a session that is already taken and gets the desktop plus "Another
    /// user is signed in" instead. `RDPApps.reg` does not fix that; freeing the
    /// session does. Confirmed on real hardware.
    #[test]
    fn automatic_sign_in_is_turned_off_so_a_remoteapp_has_a_session() {
        let s = setup_autologon_step();
        assert!(s.contains("AutoAdminLogon /t REG_SZ /d 0"), "{s}");
        assert!(s.contains("/v DefaultPassword /f"), "a stored password re-enables it: {s}");
        assert!(s.contains("/v AutoLogonCount /f"), "dockur sets LogonCount 65432: {s}");
        // Appended to the OEM hook we already own -- no custom.xml, nothing
        // vendored, and it must not replace WinApps' install.bat.
        assert!(s.contains("oem/install.bat"), "{s}");
        assert!(s.contains(">> \"$b\""), "append, never overwrite: {s}");
        // Idempotent: setup is re-entered freely, and this must not stack up.
        assert!(s.contains("grep -qi 'AutoAdminLogon'"), "{s}");
        // A batch file Windows reads: CRLF, not LF.
        assert!(s.contains(r"'%s\r\n'"), "batch files need CRLF: {s}");
    }

    /// Z: is a network location to Windows, so launching an .exe from it raises
    /// "Open File - Security Warning" — and as a RemoteApp that is fatal twice:
    /// the app never starts, and the modal stays parked in the guest session.
    /// They accumulate, and since RAIL surfaces every top-level window, the next
    /// launch of *any* app shows the stale dialog. Measured: asking for Notepad
    /// produced a security warning left over from an earlier attempt.
    #[test]
    fn apps_are_allowed_to_launch_from_the_shared_home() {
        let s = setup_guest_policy_step();
        // Zone 3, policy 1806 = "launching applications and unsafe files".
        assert!(s.contains(r"Internet Settings\Zones\3"), "{s}");
        assert!(s.contains("/v 1806 /t REG_DWORD /d 0 /f"), "{s}");
        assert!(s.contains(">> \"$b\""), "append to the OEM hook, never replace it: {s}");
        // Idempotent, and keyed on the NEWEST line in the block. Keying on the
        // oldest ("Internet Settings") meant a guest whose install.bat already
        // had the original policy never received anything added later.
        assert!(s.contains("grep -qi 'DisableLocalMachineRun'"), "idempotent: {s}");
        // Apps must not be able to autostart: under RAIL every autostarted app
        // is a window on the *Linux* desktop, appearing whenever anything opens.
        // Blocked, not deleted -- uninstallers still find their entries.
        for v in ["DisableLocalMachineRun", "DisableCurrentUserRun",
                  "DisableLocalMachineRunOnce", "DisableCurrentUserRunOnce"] {
            assert!(s.contains(v), "startup entries must be blocked ({v}): {s}");
        }
        // What's open outlives a connection that broke, so that the next one has it back.
        // Not for good: Windows itself has no limit.
        assert!(s.contains("MaxDisconnectionTime /t REG_DWORD /d 3600000"), "{s}");
        assert!(s.contains("fResetBroken /t REG_DWORD /d 0"), "{s}");
        // A Windows from before all this gets it from what each connection runs.
        let ps = guest_policy_ps1();
        assert!(ps.contains("Name '1806' -Value 0"), "{ps}");
        assert!(ps.contains("MaxDisconnectionTime"), "{ps}");
        assert!(ps.contains("DisableLocalMachineRun"), "startup entries blocked at runtime: {ps}");
        // Automatic sign-in lived only in install.bat, so a guest built before
        // it never got it -- and while it is on, dockur holds a console session,
        // every connect collides with it (that IS "another user is signed in"),
        // and an alternate shell is ignored.
        assert!(ps.contains("'AutoAdminLogon' -Value '0'"), "{ps}");
    }

    /// The stamp answers "was the Windows in storage/ INSTALLED with
    /// RDPApps.reg", which is not the same question as "do we have that file
    /// now". Getting it wrong is silent: windows-vm-run stops offering the
    /// reinstall that is the only way to fix an older guest.
    #[test]
    fn the_remoteapp_stamp_describes_the_guest_not_the_clone() {
        let s = setup_oem_step();
        // Decided from the guest's own evidence: an empty/absent disk (nothing
        // installed yet) or a compose that already mounted /oem.
        assert!(s.contains("ls -A"), "an empty storage dir counts as no guest: {s}");
        assert!(s.contains("grep -qs '/oem:/oem'"), "check what built the guest: {s}");
        // And it must actively clear a stamp it can't justify, not just skip it.
        assert!(s.contains("rm -f"), "an unjustified stamp must be removed: {s}");
        assert!(s.contains("touch"), "{s}");
    }
}
