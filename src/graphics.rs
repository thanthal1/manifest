//! NVIDIA's driver: `system.nvidia`.
//!
//! Which one a card takes depends on its age, and the wrong one leaves the
//! screen black, so a manifest says `"auto"` and the card decides:
//!
//! - **`open`**: Turing (GTX 16, RTX 20) and newer. Arch's own `nvidia-open`.
//! - **`580xx`**: Maxwell, Pascal and Volta (GTX 750 to GTX 10). The last
//!   branch that drives them, from CachyOS's repository or the AUR.
//! - **`nouveau`**: anything older, which NVIDIA no longer maintains a driver
//!   for. It's in the kernel; only its Vulkan driver is added.
//!
//! nouveau drives every card at least well enough for a desktop, so a driver
//! that can't be installed, or whose module doesn't build, is taken off again.

use crate::base::Base;
use crate::exec::Ctx;
use crate::kernel::Kernel;
use crate::manifest::Manifest;
use crate::pacman;
use anyhow::{bail, Result};

pub const AUTO: &str = "auto";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    Open,
    Branch580,
    Nouveau,
}

impl Driver {
    pub fn key(self) -> &'static str {
        match self {
            Driver::Open => "open",
            Driver::Branch580 => "580xx",
            Driver::Nouveau => "nouveau",
        }
    }

    fn named(key: &str) -> Option<Driver> {
        [Driver::Open, Driver::Branch580, Driver::Nouveau].into_iter().find(|d| d.key() == key)
    }

    /// The driver for the card with this PCI device id. NVIDIA numbers its
    /// cards upwards: the first Maxwell is 1340 and the first Turing 1e02, and
    /// no older card comes after either (checked against the lists of
    /// supported cards of NVIDIA's open driver and of its 580, 470 and 390).
    fn for_card(device: u16) -> Driver {
        match device {
            0x1e00.. => Driver::Open,
            0x1340.. => Driver::Branch580,
            _ => Driver::Nouveau,
        }
    }

    /// One driver runs every card in the machine. The 580 branch still drives
    /// newer cards; no NVIDIA driver here drives one that needs nouveau, which
    /// then goes without.
    fn for_cards(devices: &[u16]) -> Option<Driver> {
        let each: Vec<Driver> = devices.iter().map(|&d| Driver::for_card(d)).collect();
        [Driver::Branch580, Driver::Open, Driver::Nouveau].into_iter().find(|d| each.contains(d))
    }
}

/// The driver for this machine's NVIDIA cards, if it has any. All of them are
/// looked at, so it finds the second card of an Intel or AMD laptop.
pub fn detect() -> Option<Driver> {
    let Ok(devs) = std::fs::read_dir("/sys/bus/pci/devices") else { return None };
    let cards: Vec<u16> = devs
        .flatten()
        .filter_map(|d| {
            let read = |f: &str| std::fs::read_to_string(d.path().join(f)).unwrap_or_default().trim().to_lowercase();
            card(&read("class"), &read("vendor"), &read("device"))
        })
        .collect();
    Driver::for_cards(&cards)
}

/// The device id of an NVIDIA display device, as sysfs spells the three.
fn card(class: &str, vendor: &str, device: &str) -> Option<u16> {
    if !class.starts_with("0x03") || vendor != "0x10de" {
        return None;
    }
    u16::from_str_radix(device.strip_prefix("0x")?, 16).ok()
}

pub fn check(choice: Option<&str>) -> Result<()> {
    match choice {
        None | Some(AUTO) => Ok(()),
        Some(k) if Driver::named(k).is_some() => Ok(()),
        Some(k) => bail!("unknown NVIDIA driver `{k}` (expected one of: auto, open, 580xx, nouveau)"),
    }
}

/// Turn `auto` into the driver `detected` for this machine, or into nothing
/// where there's nothing to do: no NVIDIA card, no desktop to draw, or a
/// manifest that lists NVIDIA's packages and so has made its own choice.
pub fn settle(manifest: &mut Manifest, detected: Option<&str>) {
    if manifest.system.nvidia.as_deref() != Some(AUTO) {
        return;
    }
    let left_to_us = manifest.desktop.as_deref().is_some_and(|d| !d.is_empty())
        && !manifest.packages.iter().any(|p| branch(p).is_some());
    manifest.system.nvidia =
        detected.filter(|d| left_to_us && Driver::named(d).is_some()).map(String::from);
}

/// Which driver a package belongs to, if it's a piece of NVIDIA's: its module
/// or its libraries. What only goes with one (`nvidia-settings`) isn't.
fn branch(package: &str) -> Option<&str> {
    let p = package.strip_prefix("lib32-").unwrap_or(package);
    if p == "nvidia" {
        return Some("closed");
    }
    let rest = match p.strip_prefix("nvidia-") {
        Some(rest) => rest,
        None if p.starts_with("linux-") => p.split_once("-nvidia-")?.1,
        None => return None,
    };
    match rest {
        "lts" | "dkms" | "beta" | "beta-dkms" => Some("closed"),
        "utils" | "open" | "open-lts" | "open-dkms" => Some("open"),
        _ => {
            let (number, part) = rest.split_at_checked(3)?;
            let part = part.strip_prefix("xx")?;
            let ours = matches!(part, "" | "-dkms" | "-utils") && number.bytes().all(|b| b.is_ascii_digit());
            ours.then(|| &rest[..5])
        }
    }
}

fn is_module(package: &str) -> bool {
    branch(package).is_some() && !package.ends_with("-utils")
}

/// What goes with a driver, whichever it is.
const COMPANIONS: &[&str] = &["libva-nvidia-driver", "nvidia-prime", "vulkan-nouveau", "lib32-vulkan-nouveau"];

fn cachyos(manifest: &Manifest, kernel: &Kernel) -> bool {
    manifest.repos.cachyos || kernel.needs_cachyos_repo
}

/// The package with the driver's module for `kernel`. Those built for a kernel
/// come with it and always fit. The rest are built on the machine by DKMS,
/// which is also the way where CachyOS's repository is beside Arch's: its
/// libraries win there, and Arch's module wants its own.
fn module(driver: Driver, manifest: &Manifest, kernel: &Kernel) -> &'static str {
    match (driver, kernel.key, cachyos(manifest, kernel)) {
        (Driver::Open, "linux-cachyos", _) => "linux-cachyos-nvidia-open",
        (Driver::Open, "linux", false) => "nvidia-open",
        (Driver::Open, "linux-lts", false) => "nvidia-open-lts",
        (Driver::Open, ..) => "nvidia-open-dkms",
        (Driver::Branch580, "linux-cachyos", _) => "linux-cachyos-nvidia-580xx",
        (Driver::Branch580, ..) => "nvidia-580xx-dkms",
        (Driver::Nouveau, ..) => unreachable!("nouveau is in the kernel"),
    }
}

/// Whether the driver needs Arch's 32-bit repository, whatever the manifest
/// says: CachyOS's 580 libraries depend on their 32-bit half.
pub fn needs_multilib(manifest: &Manifest, kernel: &Kernel) -> bool {
    manifest.system.nvidia.as_deref() == Some(Driver::Branch580.key()) && cachyos(manifest, kernel)
}

fn multilib(manifest: &Manifest, kernel: &Kernel) -> bool {
    manifest.repos.multilib || needs_multilib(manifest, kernel)
}

/// nouveau's Vulkan driver.
fn nouveau(multilib: bool) -> &'static [&'static str] {
    if multilib { &["vulkan-nouveau", "lib32-vulkan-nouveau"] } else { &["vulkan-nouveau"] }
}

/// The packages for the driver a manifest has settled on.
pub fn packages(manifest: &Manifest, kernel: &Kernel) -> Vec<String> {
    let others = crate::conditions::gpu_vendors().iter().any(|v| matches!(*v, "intel" | "amd"));
    packages_for(manifest, kernel, others)
}

/// `hybrid`: another GPU draws the desktop, and this one is asked for by app.
fn packages_for(manifest: &Manifest, kernel: &Kernel, hybrid: bool) -> Vec<String> {
    let Some(mut driver) = manifest.system.nvidia.as_deref().and_then(Driver::named) else { return Vec::new() };
    if manifest.base.distro != Base::Arch {
        driver = Driver::Nouveau;
    }
    let multilib = multilib(manifest, kernel);
    let mut out: Vec<&str> = Vec::new();
    match driver {
        Driver::Nouveau => out.extend(nouveau(multilib)),
        Driver::Open | Driver::Branch580 => {
            let module = module(driver, manifest, kernel);
            // The kernel with it, so a module for it is there to build against.
            out.push(kernel.package);
            if crate::kernel::builds_modules(&[module.to_string()]) {
                out.push(kernel.headers);
            }
            out.push(module);
            out.push(if driver == Driver::Open { "nvidia-utils" } else { "nvidia-580xx-utils" });
            if multilib {
                out.push(if driver == Driver::Open { "lib32-nvidia-utils" } else { "lib32-nvidia-580xx-utils" });
            }
            out.push("libva-nvidia-driver");
            if hybrid {
                out.extend(["nvidia-prime", "switcheroo-control"]);
            }
        }
    }
    out.into_iter().map(String::from).collect()
}

const MODPROBE_CONF: &str = "/etc/modprobe.d/manifest-nvidia.conf";
const MODPROBE: &str = "# Managed by manifest (system.nvidia)\noptions nvidia_drm modeset=1\n";
const LOAD_CONF: &str = "/etc/modules-load.d/manifest-nvidia.conf";
/// The driver takes the screen over from the firmware's, which goes away. Loaded
/// this early, that has happened by the time a login screen starts. Otherwise
/// the two race, and a login screen that wins loses its screen.
const LOAD: &str = "# Managed by manifest (system.nvidia)\nnvidia_drm\n";
const SWITCHEROO: &str = "switcheroo-control.service";

/// Set the driver up. Runs ahead of the manifest's own packages: some need a
/// Vulkan or OpenGL driver of whatever kind, and pacman would pick one itself.
pub fn apply(manifest: &Manifest, kernel: &Kernel, ctx: &Ctx) -> Result<()> {
    let Some(driver) = manifest.system.nvidia.as_deref().and_then(Driver::named) else { return Ok(()) };
    if ctx.base != Base::Arch {
        println!("  · NVIDIA: nouveau, the open driver in the kernel. NVIDIA's own can only be set up on an Arch base yet");
        return crate::packages::ensure(nouveau(false), ctx);
    }
    println!("  · NVIDIA: {}", driver.key());
    let packages = packages(manifest, kernel);
    if driver != Driver::Nouveau {
        match install(driver, kernel, &packages, ctx) {
            Ok(()) => return configure(&packages, ctx),
            Err(e) => println!(
                "  · warning: NVIDIA's driver couldn't be installed ({e:#}). This system uses nouveau, \
                 which is slower, until `manifest sync` manages it."
            ),
        }
    }
    let mut nvidias = installed(ctx);
    if !nvidias.is_empty() && ctx.check("pacman", &["-Q", "nvidia-prime"]) {
        nvidias.push("nvidia-prime".into()); // only runs things on its driver
    }
    remove(&nvidias, ctx)?;
    ctx.sudo("rm", &["-f", MODPROBE_CONF, LOAD_CONF])?;
    // Without it, Vulkan runs on the CPU: slow, not broken.
    if let Err(e) = crate::packages::ensure(nouveau(multilib(manifest, kernel)), ctx) {
        println!("  · warning: couldn't install nouveau's Vulkan driver ({e:#}). Skipping.");
    }
    Ok(())
}

fn install(driver: Driver, kernel: &Kernel, packages: &[String], ctx: &Ctx) -> Result<()> {
    let (packages, in_the_way) = plan(driver, packages, &installed(ctx));
    // A package that replaces another asks first, and nobody is there to say yes.
    remove(&in_the_way, ctx)?;
    pacman::install(&packages, ctx)?;
    let module = packages.iter().find(|p| is_module(p)).map(String::as_str).unwrap_or_default();
    // pacman is content when DKMS doesn't build the module, or with one built
    // for another version of the kernel: `nvidia-open` just asks for `linux`.
    if !ctx.dry_run && !ctx.check("sh", &["-c", &fits(kernel, module)]) {
        bail!("{module} has no module for the installed {}", kernel.package);
    }
    Ok(())
}

/// What to install, and what's installed that has to go first: another driver,
/// or this one's module in a form that can't be beside the wanted one. A DKMS
/// module of the same driver works for every kernel, so it stays.
fn plan(driver: Driver, packages: &[String], installed: &[String]) -> (Vec<String>, Vec<String>) {
    let ours = |p: &String| branch(p) == Some(driver.key());
    let dkms = installed.iter().find(|p| ours(p) && is_module(p) && p.ends_with("-dkms"));
    let packages: Vec<String> =
        packages.iter().map(|p| if is_module(p) { dkms.unwrap_or(p).clone() } else { p.clone() }).collect();
    let builds = packages.iter().any(|p| is_module(p) && p.ends_with("-dkms"));
    let in_the_way = installed
        .iter()
        .filter(|p| branch(p).is_some() && !packages.contains(p))
        .filter(|p| !ours(p) || (builds && is_module(p)))
        .cloned()
        .collect();
    (packages, in_the_way)
}

/// Whether the installed `module` package has one for the installed `kernel`.
fn fits(kernel: &Kernel, module: &str) -> String {
    let there = if module.ends_with("-dkms") {
        "dkms status -k \"$release\" | grep '^nvidia' | grep -q installed".to_string()
    } else {
        format!("pacman -Qql {module} | grep -qF \"/modules/$release/\"")
    };
    format!(
        "release=$(pacman -Qql {} | sed -n 's|^/usr/lib/modules/\\([^/]*\\)/vmlinuz$|\\1|p')\n\
         [ -n \"$release\" ] && {there}",
        kernel.package
    )
}

fn configure(packages: &[String], ctx: &Ctx) -> Result<()> {
    ctx.write_root(MODPROBE_CONF, MODPROBE)?;
    ctx.write_root(LOAD_CONF, LOAD)?;
    if packages.iter().any(|p| p == "switcheroo-control") && ctx.sudo("systemctl", &["enable", SWITCHEROO]).is_err() {
        println!("  · warning: couldn't enable {SWITCHEROO}. Skipping.");
    }
    Ok(())
}

/// The installed packages that are a driver's.
fn installed(ctx: &Ctx) -> Vec<String> {
    let all = ctx.output(false, "pacman", &["-Qq"]).unwrap_or_default();
    all.lines().map(str::trim).filter(|p| branch(p).is_some()).map(String::from).collect()
}

/// Take driver packages off, leaving what needs one to the next driver.
fn remove(packages: &[String], ctx: &Ctx) -> Result<()> {
    if packages.is_empty() {
        return Ok(());
    }
    let mut args = vec!["-Rdd", "--noconfirm"];
    args.extend(packages.iter().map(String::as_str));
    ctx.sudo("pacman", &args)
}

/// What `system.nvidia` a system with these packages has, and which of them it
/// brings: for writing a system down as a manifest.
pub fn capture(installed: &[String]) -> Option<(&'static str, Vec<String>)> {
    capture_on(installed, detect())
}

fn capture_on(installed: &[String], card: Option<Driver>) -> Option<(&'static str, Vec<String>)> {
    let module = installed.iter().find(|p| is_module(p));
    let driver = match module {
        Some(p) => Driver::named(branch(p)?)?,
        None if installed.iter().any(|p| p == "vulkan-nouveau") => Driver::Nouveau,
        None => return None,
    };
    let key = if card == Some(driver) { AUTO } else { driver.key() };
    let brought = installed.iter().filter(|p| branch(p).is_some() || COMPANIONS.contains(&p.as_str())).cloned().collect();
    Some((key, brought))
}

/// A driver the manifest lists itself that isn't the one for this card.
pub fn mismatch(manifest: &Manifest) -> Option<String> {
    mismatch_on(&manifest.packages, detect()?)
}

fn mismatch_on(packages: &[String], card: Driver) -> Option<String> {
    let listed = packages.iter().find(|p| is_module(p))?;
    if branch(listed) == Some(card.key()) || (card == Driver::Open && branch(listed) == Some("580xx")) {
        return None;
    }
    Some(format!(
        "This setup installs {listed}, which doesn't drive this computer's NVIDIA card. \
         With \"nvidia\": \"auto\" in its system block, and no NVIDIA packages of its own, it would get the {} driver.",
        card.key()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(json: &str) -> Manifest {
        Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{json}}}"#)).unwrap()
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn kernel(key: &str) -> &'static Kernel {
        crate::kernel::resolve(Some(key)).unwrap()
    }

    #[test]
    fn the_card_decides_the_driver() {
        for (device, driver) in [
            (0x06c0, Driver::Nouveau),   // GTX 480
            (0x1004, Driver::Nouveau),   // GTX 780
            (0x128b, Driver::Nouveau),   // GT 710
            (0x1381, Driver::Branch580), // GTX 750
            (0x13c2, Driver::Branch580), // GTX 970
            (0x1b80, Driver::Branch580), // GTX 1080
            (0x1d81, Driver::Branch580), // Titan V
            (0x1e04, Driver::Open),      // RTX 2080 Ti
            (0x2182, Driver::Open),      // GTX 1660 Ti
            (0x2684, Driver::Open),      // RTX 4090
        ] {
            assert_eq!(Driver::for_card(device), driver, "{device:04x}");
        }
        assert_eq!(Driver::for_cards(&[]), None);
        assert_eq!(Driver::for_cards(&[0x2684, 0x1b80]), Some(Driver::Branch580)); // drives both
        assert_eq!(Driver::for_cards(&[0x128b, 0x2684]), Some(Driver::Open));
    }

    #[test]
    fn only_nvidia_display_devices_are_cards() {
        assert_eq!(card("0x030000", "0x10de", "0x2684"), Some(0x2684));
        assert_eq!(card("0x030200", "0x10de", "0x25a2"), Some(0x25a2)); // a laptop's second card
        assert_eq!(card("0x040300", "0x10de", "0x22ba"), None); // its sound
        assert_eq!(card("0x030000", "0x8086", "0x46a6"), None);
    }

    #[test]
    fn auto_is_settled_by_the_machine_and_the_manifest() {
        let settled = |json: &str, detected| {
            let mut m = m(json);
            settle(&mut m, detected);
            m.system.nvidia
        };
        let auto = r#""system":{"nvidia":"auto"},"desktop":"sway""#;
        assert_eq!(settled(auto, Some("580xx")).as_deref(), Some("580xx"));
        assert_eq!(settled(auto, Some("none")), None);
        assert_eq!(settled(auto, None), None);
        assert_eq!(settled(r#""system":{"nvidia":"auto"}"#, Some("open")), None);
        let own = r#""system":{"nvidia":"auto"},"desktop":"sway","packages":["nvidia-open-dkms"]"#;
        assert_eq!(settled(own, Some("open")), None);
        // Chosen by name, it's what they get.
        assert_eq!(settled(r#""system":{"nvidia":"nouveau"}"#, Some("open")).as_deref(), Some("nouveau"));
    }

    #[test]
    fn packages_are_told_apart() {
        for (p, b) in [
            ("nvidia-open", Some("open")),
            ("nvidia-open-lts", Some("open")),
            ("nvidia-open-dkms", Some("open")),
            ("nvidia-utils", Some("open")),
            ("lib32-nvidia-utils", Some("open")),
            ("linux-cachyos-nvidia-open", Some("open")),
            ("linux-cachyos-nvidia-580xx", Some("580xx")),
            ("nvidia-580xx-dkms", Some("580xx")),
            ("lib32-nvidia-580xx-utils", Some("580xx")),
            ("nvidia-470xx-dkms", Some("470xx")),
            ("nvidia-dkms", Some("closed")),
            ("nvidia", Some("closed")),
            ("nvidia-settings", None),
            ("nvidia-580xx-settings", None),
            ("nvidia-prime", None),
            ("nvidia-container-toolkit", None),
            ("linux", None),
            ("linux-lts", None),
            ("dkms", None),
            ("open", None),
            ("v4l-utils", None),
        ] {
            assert_eq!(branch(p), b, "{p}");
        }
        assert!(is_module("nvidia-open") && !is_module("nvidia-utils") && !is_module("lib32-nvidia-580xx-utils"));
    }

    #[test]
    fn each_kernel_gets_a_module_that_fits_it() {
        let pk = |json: &str, k: &str, hybrid| packages_for(&m(json), kernel(k), hybrid);
        let open = r#""system":{"nvidia":"open"}"#;
        assert_eq!(pk(open, "linux", false), names(&["linux", "nvidia-open", "nvidia-utils", "libva-nvidia-driver"]));
        assert!(pk(open, "linux-lts", false).contains(&"nvidia-open-lts".into()));
        // No module is built for zen: DKMS builds one, against its headers.
        let zen = pk(open, "linux-zen", false);
        assert!(zen.contains(&"nvidia-open-dkms".into()) && zen.contains(&"linux-zen-headers".into()));
        assert!(pk(open, "cachy", false).contains(&"linux-cachyos-nvidia-open".into()));
        // CachyOS's libraries beside Arch's kernel: Arch's module may not match them.
        assert!(pk(r#""system":{"nvidia":"open"},"repos":{"cachyos":true}"#, "linux", false).contains(&"nvidia-open-dkms".into()));
        assert!(pk(open, "linux", true).contains(&"nvidia-prime".into()));
        assert!(pk(r#""system":{"nvidia":"open"},"repos":{"multilib":true}"#, "linux", false).contains(&"lib32-nvidia-utils".into()));
        assert_eq!(pk(r#""system":{"nvidia":"nouveau"}"#, "linux", true), names(&["vulkan-nouveau"]));
        let both = pk(r#""system":{"nvidia":"nouveau"},"repos":{"multilib":true}"#, "linux", false);
        assert_eq!(both, names(&["vulkan-nouveau", "lib32-vulkan-nouveau"]));
        assert!(pk(r#""desktop":"sway""#, "linux", true).is_empty());
    }

    #[test]
    fn cachyos_580_needs_the_32_bit_repository() {
        let old = m(r#""system":{"nvidia":"580xx"}"#);
        assert!(!needs_multilib(&old, kernel("linux")));
        assert!(needs_multilib(&old, kernel("cachy")));
        assert!(!needs_multilib(&m(r#""system":{"nvidia":"open"}"#), kernel("cachy")));
        let list = packages_for(&old, kernel("cachy"), false);
        assert!(list.contains(&"linux-cachyos-nvidia-580xx".into()) && list.contains(&"lib32-nvidia-580xx-utils".into()));
        assert!(!packages_for(&old, kernel("linux"), false).iter().any(|p| p.starts_with("lib32-")));
    }

    #[test]
    fn a_driver_replaces_the_one_before_it() {
        let open = names(&["linux", "nvidia-open", "nvidia-utils"]);
        assert_eq!(plan(Driver::Open, &open, &[]), (open.clone(), vec![]));
        assert_eq!(plan(Driver::Open, &open, &open[1..]), (open.clone(), vec![]));
        // From the 580 branch: all of it goes.
        let old = names(&["nvidia-580xx-dkms", "nvidia-580xx-utils"]);
        assert_eq!(plan(Driver::Open, &open, &old), (open.clone(), old));
        // DKMS builds for any kernel, so it isn't swapped for a built one...
        let dkms = names(&["nvidia-open-dkms", "nvidia-utils"]);
        assert_eq!(plan(Driver::Open, &open, &dkms), (names(&["linux", "nvidia-open-dkms", "nvidia-utils"]), vec![]));
        // ...but a built one makes way for it, and one for another kernel stays.
        assert_eq!(plan(Driver::Open, &dkms, &names(&["nvidia-open", "nvidia-utils"])).1, names(&["nvidia-open"]));
        assert!(plan(Driver::Open, &open, &names(&["nvidia-open-lts", "nvidia-utils"])).1.is_empty());
    }

    #[test]
    fn a_system_is_written_down_with_the_setting_not_its_packages() {
        let have = names(&["firefox", "nvidia-open", "nvidia-utils", "libva-nvidia-driver", "nvidia-settings"]);
        let (key, brought) = capture_on(&have, Some(Driver::Open)).unwrap();
        assert_eq!((key, brought), ("auto", names(&["nvidia-open", "nvidia-utils", "libva-nvidia-driver"])));
        // Not what the card would get by itself: say which.
        assert_eq!(capture_on(&names(&["vulkan-nouveau"]), Some(Driver::Open)).unwrap().0, "nouveau");
        assert!(capture_on(&names(&["firefox"]), Some(Driver::Open)).is_none());
        assert!(capture_on(&names(&["nvidia-470xx-dkms"]), Some(Driver::Nouveau)).is_none());
    }

    #[test]
    fn a_listed_driver_that_wont_drive_the_card_is_pointed_out() {
        let open = names(&["nvidia-open-dkms", "nvidia-utils"]);
        assert!(mismatch_on(&open, Driver::Open).is_none());
        assert!(mismatch_on(&open, Driver::Branch580).unwrap().contains("the 580xx driver"));
        assert!(mismatch_on(&names(&["nvidia-580xx-dkms"]), Driver::Open).is_none()); // still drives it
        assert!(mismatch_on(&names(&["firefox"]), Driver::Open).is_none());
    }

    #[test]
    fn a_misspelt_driver_is_refused() {
        assert!(check(None).is_ok() && check(Some("auto")).is_ok() && check(Some("580xx")).is_ok());
        assert!(check(Some("propietary")).unwrap_err().to_string().contains("580xx"));
    }
}
