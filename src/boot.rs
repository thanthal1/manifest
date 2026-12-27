//! Bootloader installation and configuration.
//!
//! This is what turns "a kernel is installed" into "the machine boots it". It
//! supports the two bootloaders almost everyone on Arch uses:
//!
//!   * **systemd-boot** — UEFI only, no config language; we run `bootctl
//!     install` and hand-write `loader.conf` + one entry per kernel.
//!   * **GRUB** — UEFI or BIOS; we set `/etc/default/grub`, run `grub-install`
//!     for the detected firmware, then `grub-mkconfig`.
//!
//! It is designed to run in the **install/chroot context**, where `/` is the
//! target root and the ESP is mounted at `esp` (default `/boot`). It is opt-in:
//! nothing here runs unless the manifest has a `boot` block, because
//! reinstalling a bootloader on a healthy daily-driver is rarely what you want.
//!
//! NOTE: this is the one area that cannot be exercised in a container (no ESP,
//! no real disk, no EFI variables) — it must be tested in a VM.

use crate::base::Base;
use crate::exec::Ctx;
use crate::kernel::Kernel;
use crate::manifest::Boot;
use crate::secureboot;
use anyhow::{bail, Result};
use std::path::Path;

#[derive(Clone, Copy)]
enum Firmware {
    Uefi,
    Bios,
}

impl Firmware {
    fn label(self) -> &'static str {
        match self {
            Firmware::Uefi => "UEFI",
            Firmware::Bios => "BIOS",
        }
    }
}

/// `name` is what the menu calls the system (`branding.name`).
pub fn apply(boot: &Boot, kernel: &Kernel, name: Option<&str>, ctx: &Ctx) -> Result<()> {
    let name = name.unwrap_or("Manifest OS");
    let fw = detect_firmware(ctx);
    println!("  · firmware: {}", fw.label());
    if boot.secure_boot == Some(true) && !secure(boot, fw) {
        println!("  · note: Secure Boot is part of UEFI, and this computer started without it");
    }
    match boot.loader.as_str() {
        "systemd-boot" => systemd_boot(boot, kernel, name, fw, ctx)?,
        "grub" => grub(boot, name, fw, ctx)?,
        other => bail!("unknown bootloader `{other}` (systemd-boot|grub)"),
    }
    if !secure(boot, fw) {
        secureboot::undo(ctx)?;
    }
    Ok(())
}

/// The packages this boot loader is made of here, by the engine's names. They're
/// installed with all the others, and [`apply`] looks for them again.
pub fn packages_here(boot: &Boot, ctx: &Ctx) -> Vec<&'static str> {
    packages(boot, detect_firmware(ctx), ctx.base)
}

fn packages(boot: &Boot, fw: Firmware, base: Base) -> Vec<&'static str> {
    if boot.loader == "systemd-boot" && matches!(fw, Firmware::Uefi) {
        let mut pkgs = vec!["efibootmgr"];
        // Arch has it in systemd itself. On Debian it's not the package of that name,
        // which would write entries of its own.
        if base != Base::Arch {
            pkgs.push("systemd-boot");
        }
        pkgs.extend(detect_ucode());
        return pkgs;
    }
    let mut pkgs = vec!["grub"];
    if let Firmware::Uefi = fw {
        pkgs.push("efibootmgr");
    }
    if base.apt() {
        // Its other GRUB packages run grub-install themselves, for their own
        // choice of disk.
        pkgs.push(if let Firmware::Uefi = fw { "grub-efi-amd64-bin" } else { "grub-pc-bin" });
    }
    if base == Base::Fedora {
        pkgs.push(if let Firmware::Uefi = fw { "grub2-efi-x64-modules" } else { "grub2-pc-modules" });
    }
    if base == Base::OpenSuse {
        pkgs.push(if let Firmware::Uefi = fw { "grub2-x86_64-efi" } else { "grub2-i386-pc" });
    }
    if boot.other_systems == Some(true) {
        // It looks into the other partitions with grub-mount, which needs fuse3.
        // Without it, it finds nothing, and says nothing.
        pkgs.extend(["os-prober", "fuse3"]);
    }
    pkgs
}

/// Whether to set the system up for Secure Boot.
fn secure(boot: &Boot, fw: Firmware) -> bool {
    boot.secure_boot == Some(true) && matches!(fw, Firmware::Uefi)
}

/// UEFI systems expose `/sys/firmware/efi`. In dry-run we assume UEFI, which is
/// the overwhelmingly common case on modern hardware.
fn detect_firmware(ctx: &Ctx) -> Firmware {
    if ctx.dry_run {
        return Firmware::Uefi;
    }
    if Path::new("/sys/firmware/efi").exists() {
        Firmware::Uefi
    } else {
        Firmware::Bios
    }
}

// ---------------------------------------------------------------------------
// systemd-boot
// ---------------------------------------------------------------------------

/// Shell that has the firmware start `loader`, a file on the EFI partition at
/// `esp`, before anything else. An entry of ours for another one there goes, and
/// so do those older versions left behind that point at no disk.
pub(crate) fn firmware_entry(esp: &str, loader: &str) -> String {
    format!(
        r#"if [ -d /sys/firmware/efi/efivars ] && command -v efibootmgr >/dev/null; then
    esp={esp}
    id=$(findmnt -nro PARTUUID "$esp") dev=$(findmnt -nvro SOURCE "$esp")
    nowhere='HD(0,GPT,00000000-0000-0000-0000-000000000000,'
    efibootmgr -v | grep -F "$nowhere" | sed -n 's/^Boot\([0-9A-Fa-f]\{{4\}}\)[* ] *\(Fallback \)\{{0,1\}}Linux Boot Manager[[:space:]].*/\1/p' |
        while read -r n; do efibootmgr -q -b "$n" -B; done
    if [ -n "$id" ] && ! efibootmgr -v | grep -i "$id" | grep -i '^Boot[0-9A-Fa-f]*[* ] *ManifestOS[[:space:]]' | grep -qiF '{file}'; then
        efibootmgr -v | grep -i "$id" | sed -n 's/^Boot\([0-9A-Fa-f]\{{4\}}\)[* ] *\(ManifestOS\|Linux Boot Manager\)[[:space:]].*/\1/p' |
            while read -r n; do efibootmgr -q -b "$n" -B; done
        efibootmgr -q -c -d "/dev/$(lsblk -ndo PKNAME "$dev")" -p "$(cat "/sys/class/block/${{dev##*/}}/partition")" \
            -L ManifestOS -l '\{file}' ||
            echo '  · note: this computer took no boot entry for Manifest OS. It starts from the disk itself'
    fi
fi"#,
        esp = crate::exec::quote(esp),
        file = loader.replace('/', "\\"),
    )
}

/// Where `bootctl install` puts it.
const SYSTEMD_BOOT: &str = "EFI/systemd/systemd-bootx64.efi";

fn systemd_boot(boot: &Boot, kernel: &Kernel, name: &str, fw: Firmware, ctx: &Ctx) -> Result<()> {
    // systemd-boot is UEFI-only. Rather than abort an otherwise-finished install
    // (leaving an unbootable disk), fall back to GRUB on BIOS — it boots the same
    // kernel and works on both firmwares.
    if let Firmware::Bios = fw {
        println!("  · note: systemd-boot needs UEFI but this is BIOS — installing GRUB instead");
        return grub(boot, name, fw, ctx);
    }
    println!("  · bootloader: systemd-boot");
    if boot.other_systems == Some(true) {
        println!("  · note: systemd-boot lists only systems on its own EFI partition. Start any other from the computer's own boot menu");
    }
    if secure(boot, fw) {
        secureboot::prepare(ctx)?;
    }
    // The firmware's entry is made below, and for Secure Boot it's shim's. In a
    // chroot, which is how an installer runs this, bootctl takes the system for a
    // container: it makes none, or if told to, one that points at no disk.
    crate::packages::ensure(&packages(boot, fw, ctx.base), ctx)?;
    // Debian's bootctl is from before `--variables`.
    let bootctl = if ctx.base.apt() { "--no-variables" } else { "--variables=no" };
    ctx.sudo("bootctl", &[bootctl, "--graceful", &format!("--esp-path={}", boot.esp), "install"])?;
    if !secure(boot, fw) {
        ctx.shell(&firmware_entry(&boot.esp, SYSTEMD_BOOT), true)?;
    }

    let mut ucode = detect_ucode();
    crate::initramfs::release(ctx)?;
    if ctx.base != Base::Arch {
        crate::esp::set_up(&boot.esp, ctx)?;
        // It's in the initramfs already.
        ucode = None;
    }

    let entry_id = format!("manifest-{}", kernel.package);
    let timeout = systemd_boot_wait(boot, lists_windows(&boot.esp, ctx));
    let loader_conf =
        format!("default {entry_id}.conf\ntimeout {timeout}\nconsole-mode keep\neditor no\n");
    ctx.write_root(&format!("{}/loader/loader.conf", boot.esp), &loader_conf)?;

    let root = root_param(ctx)?;
    let mut options = format!("root={root} rw");
    let mounted = ctx.output(false, "findmnt", &["-no", "OPTIONS", "/"])?;
    if let Some(subvol) = btrfs_subvolume(&mounted) {
        options.push_str(&format!(" rootflags=subvol={subvol}"));
        // On Bedrock Linux the other distros are mounted before anything reads
        // fstab, and take this from the root filesystem.
        if mounted.trim().split(',').any(|o| o == "noatime") {
            options.push_str(",noatime");
        }
    }
    for c in [MOUNT_BURST].into_iter().chain(boot.cmdline.iter().map(String::as_str)) {
        options.push(' ');
        options.push_str(c);
    }

    // The sort key keeps it above the restore points, which have a longer one.
    let mut entry = format!(
        "title   {name} ({})\nsort-key manifest\nlinux   /vmlinuz-{}\n",
        kernel.display, kernel.package
    );
    // Microcode initrd must precede the main initramfs.
    if let Some(u) = ucode {
        entry.push_str(&format!("initrd  /{u}.img\n"));
    }
    entry.push_str(&format!(
        "initrd  /initramfs-{}.img\noptions {options}\n",
        kernel.package
    ));
    ctx.write_root(
        &format!("{}/loader/entries/{entry_id}.conf", boot.esp),
        &entry,
    )?;
    println!("  · wrote loader entry `{entry_id}` (root={root})");
    if secure(boot, fw) {
        secureboot::finish(&boot.esp, SYSTEMD_BOOT, ctx)?;
        fallback_note(fallback(&boot.esp, true, true, ctx));
    }
    Ok(())
}

/// The device `/` is on. `-v` leaves out the folder findmnt appends when `/` is
/// a btrfs subvolume or a bind mount (`/dev/sda2[/bedrock/strata/arch]`), which
/// it always is on Bedrock Linux.
fn root_device(ctx: &Ctx) -> Result<String> {
    ctx.output(false, "findmnt", &["-nvo", "SOURCE", "/"])
}

/// The btrfs subvolume in a mount's options, if it isn't the top one, which is
/// what the kernel mounts by itself.
pub(crate) fn btrfs_subvolume(options: &str) -> Option<&str> {
    options.trim().split(',').find_map(|o| o.strip_prefix("subvol=/")).filter(|s| !s.is_empty())
}

/// The `root=` parameter for a kernel entry: prefer a stable PARTUUID over the
/// kernel-assigned device name.
fn root_param(ctx: &Ctx) -> Result<String> {
    if ctx.dry_run {
        return Ok("PARTUUID=<resolved-at-install>".to_string());
    }
    let dev = root_device(ctx)?;
    if dev.is_empty() {
        bail!("could not determine the root device (findmnt returned nothing)");
    }
    let partuuid = ctx
        .output(true, "blkid", &["-s", "PARTUUID", "-o", "value", &dev])
        .unwrap_or_default();
    Ok(if partuuid.is_empty() {
        dev
    } else {
        format!("PARTUUID={partuuid}")
    })
}

/// The packages on this system that starting it brought, of those `installed`.
/// The `boot` block stands for them.
pub fn brought(installed: &[String]) -> Vec<&'static str> {
    let has = |p: &str| installed.iter().any(|i| i == p);
    let mut brought = vec!["grub", "efibootmgr", "os-prober"];
    if has("os-prober") {
        brought.push("fuse3");
    }
    if crate::secureboot::set_up() {
        brought.extend(crate::secureboot::TOOLS.iter().filter_map(|t| Base::here().named(t)).flatten());
    }
    brought.retain(|p| has(p));
    brought
}

// ---------------------------------------------------------------------------
// GRUB
// ---------------------------------------------------------------------------

fn grub(boot: &Boot, name: &str, fw: Firmware, ctx: &Ctx) -> Result<()> {
    println!("  · bootloader: grub");
    crate::packages::ensure(&packages(boot, fw, ctx.base), ctx)?;
    crate::initramfs::release(ctx)?;

    if ctx.base.apt() {
        ctx.shell("[ -e /etc/default/grub ] || cp /usr/share/grub/default/grub /etc/default/grub", true)?;
        crate::esp::undo(ctx)?;
    }
    if ctx.base == Base::Fedora {
        // Fedora's own installer writes this file. The menu is made the way every
        // other distro makes it: Fedora's has entries of its own beside it.
        ctx.shell(&format!("[ -e /etc/default/grub ] || printf '{FEDORA_GRUB}' > /etc/default/grub"), true)?;
        ctx.shell(&grub_setting("GRUB_ENABLE_BLSCFG", "false"), true)?;
        crate::esp::undo(ctx)?;
    }
    let (install, folder) = if matches!(ctx.base, Base::Fedora | Base::OpenSuse) { ("grub2-install", "/boot/grub2") } else { ("grub-install", "/boot/grub") };

    // Brand the boot menu — the grub package names the distro.
    ctx.sudo("sed", &["-i", &set_quoted("GRUB_DISTRIBUTOR", name), "/etc/default/grub"])?;

    let wait = grub_wait(boot);
    if boot.timeout.is_some_and(|t| t != wait) {
        println!("  · the boot menu waits {wait} seconds, so there's time to pick another system");
    }
    ctx.shell(&grub_setting("GRUB_TIMEOUT", &wait.to_string()), true)?;
    // GRUB 2.16 lists the firmware's own boot entries too, whatever is said about
    // other systems: Windows a second time, this very system, the network card.
    ctx.shell(&grub_setting("GRUB_DISABLE_BOOTNEXT", "true"), true)?;
    if let Some(list) = boot.other_systems {
        // grub-mkconfig leaves other systems out unless told otherwise.
        ctx.shell(&grub_setting("GRUB_DISABLE_OS_PROBER", if list { "false" } else { "true" }), true)?;
    }
    ctx.shell(&grub_option(MOUNT_BURST, "/etc/default/grub"), true)?;
    if !boot.cmdline.is_empty() {
        ctx.sudo("sed", &["-i", &set_quoted("GRUB_CMDLINE_LINUX_DEFAULT", &boot.cmdline.join(" ")), "/etc/default/grub"])?;
    }

    match fw {
        // A distinct bootloader-id (\EFI\ManifestOS\, not the generic \EFI\GRUB\)
        // so installing alongside another distro never overwrites *its* GRUB EFI
        // binary — both keep their own firmware entry.
        Firmware::Uefi => {
            let esp = format!("--efi-directory={}", boot.esp);
            let mut args = vec!["--target=x86_64-efi", &esp];
            if secure(boot, fw) {
                secureboot::prepare(ctx)?;
                // Into a folder of its own: the one that starts the computer
                // is only ever replaced by a signed one.
                args.extend(["--bootloader-id=ManifestOS.unsigned", "--no-nvram"]);
                ctx.sudo(install, &args)?;
                let file = "EFI/ManifestOS.unsigned/grubx64.efi";
                secureboot::build_grub(&format!("{}/{file}", boot.esp.trim_end_matches('/')), ctx)?;
                secureboot::finish(&boot.esp, file, ctx)?;
                ctx.sudo("rm", &["-r", &format!("{}/EFI/ManifestOS.unsigned", boot.esp.trim_end_matches('/'))])?;
            } else {
                args.push("--bootloader-id=ManifestOS");
                if ctx.base == Base::Fedora {
                    // It would rather have Fedora's signed one used, which only
                    // knows Fedora's own menu.
                    args.push("--force");
                }
                ctx.sudo(install, &args)?;
            }
            fallback_note(fallback(&boot.esp, secure(boot, fw), true, ctx));
        }
        Firmware::Bios => {
            let disk = root_disk(ctx)?;
            ctx.sudo(install, &["--target=i386-pc", &disk])?;
        }
    }
    ctx.sudo("mkdir", &["-p", folder])?;
    ctx.sudo(&install.replace("install", "mkconfig"), &["-o", &format!("{folder}/grub.cfg")])?;
    Ok(())
}

/// /etc/default/grub as Arch and Debian start it, with a line for each thing the
/// engine sets in place.
const FEDORA_GRUB: &str = "GRUB_DEFAULT=0\\nGRUB_TIMEOUT=5\\nGRUB_DISTRIBUTOR=\"Fedora\"\\nGRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\\nGRUB_CMDLINE_LINUX=\"\"\\n";

/// Put back the base's own values for what an earlier manifest set in
/// /etc/default/grub and this one leaves open. [`apply`] does the rest.
/// systemd-boot's files are written whole every time.
pub fn forget(dropped: &[crate::diff::Dropped], ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || !std::path::Path::new("/etc/default/grub").exists() {
        return Ok(());
    }
    for d in dropped {
        let (key, value) = match d.category.as_str() {
            crate::diff::KERNEL_OPTIONS => ("GRUB_CMDLINE_LINUX_DEFAULT", if ctx.base == Base::Arch { "\"loglevel=3 quiet\"" } else { "\"quiet\"" }),
            crate::diff::OTHER_SYSTEMS => ("GRUB_DISABLE_OS_PROBER", "true"),
            _ => continue,
        };
        ctx.shell(&grub_setting(key, value), true)?;
    }
    Ok(())
}

/// sed's script for a line of /etc/default/grub with text in it. A kernel
/// parameter can have a quote in it (`dyndbg="file x +p"`), or something that
/// means more to sed.
fn set_quoted(key: &str, text: &str) -> String {
    let quoted = text.replace('\\', "\\\\").replace('"', "\\\"");
    let escaped = quoted.replace('\\', "\\\\").replace('&', "\\&").replace('|', "\\|");
    format!("s|^{key}=.*|{key}=\"{escaped}\"|")
}

/// How long the menu waits when the manifest doesn't say and there's no other
/// system to pick. Holding a key opens it too, but not every keyboard is ready
/// that early.
const WAIT_ALONE: u32 = 1;

/// How long GRUB's menu waits. One that never shows can't start another system.
fn grub_wait(boot: &Boot) -> u32 {
    match (boot.timeout, boot.other_systems == Some(true)) {
        (t, true) => t.unwrap_or(5).max(5),
        (t, false) => t.unwrap_or(WAIT_ALONE),
    }
}

/// How long systemd-boot's menu waits. It lists a Windows on its own EFI
/// partition (`windows`) whether or not the manifest mentions one.
fn systemd_boot_wait(boot: &Boot, windows: bool) -> u32 {
    let others = windows || boot.other_systems == Some(true);
    boot.timeout.unwrap_or(if others { 3 } else { WAIT_ALONE })
}

fn lists_windows(esp: &str, ctx: &Ctx) -> bool {
    let loader = format!("{}/EFI/Microsoft/Boot/bootmgfw.efi", esp.trim_end_matches('/'));
    !ctx.dry_run && ctx.output(true, "test", &["-e", &loader]).is_ok()
}

/// Set `key` in /etc/default/grub, where it may be missing or commented out.
/// systemd starts no mount for the rest of a second in which more than five
/// changed, which a boot always has: the root filesystem waits for most of a
/// second for nothing, and what's mounted later waits again. The kernel hands
/// options it doesn't know to systemd as its environment, and the last one
/// counts, so a manifest's own goes after this.
const MOUNT_BURST: &str = "SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST=100";

/// Add a kernel option to whatever GRUB passes already, which can be what the
/// system needs to start at all. It comes before the manifest's own.
fn grub_option(option: &str, conf: &str) -> String {
    format!("grep -qF '{option}' {conf} || echo 'GRUB_CMDLINE_LINUX=\"$GRUB_CMDLINE_LINUX {option}\"' >> {conf}")
}

fn grub_setting(key: &str, value: &str) -> String {
    let conf = "/etc/default/grub";
    format!(
        "if grep -q '^#*{key}=' {conf}; then sed -i 's|^#*{key}=.*|{key}={value}|' {conf}; \
         else echo '{key}={value}' >> {conf}; fi"
    )
}

/// The system boots without it, so a failure isn't fatal.
fn fallback_note(result: Result<()>) {
    if let Err(e) = result {
        println!("  · note: no fallback boot loader was written: {e:#}");
    }
}

/// Copy our loader to `EFI/BOOT/BOOTX64.EFI` as well, the path firmware tries when it
/// has no boot entry: a disk moved to another computer, or firmware that lost
/// its settings. (`bootctl install` does this itself for systemd-boot.)
///
/// An EFI partition can be shared, and the fallback may be another system's. So
/// it's written only when there's none, or when it's the one written here
/// before, known by the checksum kept beside our loader. That also refreshes it
/// after a GRUB update: an old copy can't load the new modules.
///
/// With Secure Boot (`shim`) it's shim, and what shim starts goes beside it.
fn fallback(esp: &str, shim: bool, root: bool, ctx: &Ctx) -> Result<()> {
    let loader = if shim { "shimx64.efi" } else { "grubx64.efi" };
    let beside = if shim { "grubx64.efi mmx64.efi" } else { "" };
    let esp = esp.trim_end_matches('/').replace('\'', r"'\''");
    let script = format!(
        r#"set -e
efi='{esp}/EFI'
ours="$efi/ManifestOS/{loader}" mark="$efi/ManifestOS/fallback.sha256"
fallback="$efi/BOOT/BOOTX64.EFI"
if [ -e "$fallback" ] && ! cmp -s "$ours" "$fallback" && ! cmp -s "$efi/systemd/systemd-bootx64.efi" "$fallback" &&
    [ "$(sha256sum < "$fallback")" != "$(cat "$mark" 2>/dev/null)" ]; then
    echo "  · left the fallback boot loader alone: it's another system's"
    exit 0
fi
mkdir -p "$efi/BOOT"
trap 'rm -f "$fallback.new"' EXIT
[ -f "$ours" ]
for f in {beside}; do
    cp "$efi/ManifestOS/$f" "$fallback.new"
    mv -f "$fallback.new" "$efi/BOOT/$f"
done
cp "$ours" "$fallback.new"
mv -f "$fallback.new" "$fallback"
sha256sum < "$fallback" > "$mark"
echo "  · wrote the fallback boot loader, for firmware with no boot entry""#
    );
    ctx.shell(&script, root)
}

/// The whole disk holding `/`, for BIOS `grub-install` (which targets a disk,
/// not a partition). e.g. root `/dev/sda2` -> `/dev/sda`.
fn root_disk(ctx: &Ctx) -> Result<String> {
    if ctx.dry_run {
        return Ok("/dev/<disk>".to_string());
    }
    let dev = root_device(ctx)?;
    let below = ctx.output(true, "lsblk", &["-nslo", "NAME,TYPE", &dev]).unwrap_or_default();
    match disk_below(&below) {
        Some(disk) => Ok(format!("/dev/{disk}")),
        None => bail!("could not determine the boot disk for BIOS grub-install"),
    }
}

/// The disk in `lsblk -nslo NAME,TYPE`, which lists a device and everything
/// under it: LVM and encryption put several layers between `/` and its disk.
fn disk_below(lsblk: &str) -> Option<&str> {
    lsblk.lines().find_map(|l| {
        let mut words = l.split_whitespace();
        let name = words.next()?;
        (words.next() == Some("disk")).then_some(name)
    })
}

/// Detect the CPU microcode package from `/proc/cpuinfo`. Safe to read in any
/// mode; returns `None` off-Linux or on unknown vendors.
fn detect_ucode() -> Option<&'static str> {
    let cpu = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    if cpu.contains("GenuineIntel") {
        Some("intel-ucode")
    } else if cpu.contains("AuthenticAMD") {
        Some("amd-ucode")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boot_loaders_packages_are_known_ahead() {
        let boot = |loader: &str| -> Boot { serde_json::from_value(serde_json::json!({ "loader": loader })).unwrap() };
        let of = |loader: &str, fw, base| {
            let cpus = ["intel-ucode", "amd-ucode"];
            packages(&boot(loader), fw, base).into_iter().filter(|p| !cpus.contains(p)).collect::<Vec<_>>()
        };
        assert_eq!(of("systemd-boot", Firmware::Uefi, Base::Arch), ["efibootmgr"]);
        assert_eq!(of("systemd-boot", Firmware::Uefi, Base::Fedora), ["efibootmgr", "systemd-boot"]);
        // Which a BIOS can't start.
        assert_eq!(of("systemd-boot", Firmware::Bios, Base::Arch), ["grub"]);
        assert_eq!(of("grub", Firmware::Uefi, Base::Debian), ["grub", "efibootmgr", "grub-efi-amd64-bin"]);
    }

    #[test]
    fn the_disk_is_found_under_every_layer() {
        assert_eq!(disk_below("sda2 part\nsda  disk\n"), Some("sda"));
        assert_eq!(disk_below("vg-root lvm\ncryptroot crypt\nnvme0n1p2 part\nnvme0n1 disk\n"), Some("nvme0n1"));
        assert_eq!(disk_below(""), None);
    }

    #[test]
    fn the_menu_waits_longer_with_another_system_to_pick() {
        let boot = |rest: &str| serde_json::from_str::<Boot>(&format!(r#"{{"loader":"x"{rest}}}"#)).unwrap();
        // What the manifest says, then GRUB's wait and systemd-boot's.
        for (rest, grub, systemd) in [
            ("", 1, 1),
            (r#","other_systems":false"#, 1, 1),
            (r#","other_systems":true"#, 5, 3),
            (r#","timeout":0"#, 0, 0),
            (r#","timeout":9"#, 9, 9),
            (r#","timeout":0,"other_systems":true"#, 5, 0),
            (r#","timeout":9,"other_systems":true"#, 9, 9),
        ] {
            assert_eq!((grub_wait(&boot(rest)), systemd_boot_wait(&boot(rest), false)), (grub, systemd), "{rest}");
        }
        assert_eq!(systemd_boot_wait(&boot(""), true), 3);
        assert_eq!(systemd_boot_wait(&boot(r#","timeout":0"#), true), 0);
    }

    #[test]
    fn a_grub_setting_is_set_once_wherever_it_was() {
        let conf = std::env::temp_dir().join(format!("manifest-grub-{}", std::process::id()));
        let run = |before: &str| {
            std::fs::write(&conf, before).unwrap();
            let script = grub_setting("GRUB_X", "false").replace("/etc/default/grub", conf.to_str().unwrap());
            for _ in 0..2 {
                assert!(std::process::Command::new("sh").args(["-c", &script]).status().unwrap().success());
            }
            std::fs::read_to_string(&conf).unwrap()
        };
        assert_eq!(run("A=1\n#GRUB_X=true\n"), "A=1\nGRUB_X=false\n");
        assert_eq!(run("GRUB_X=true\nGRUB_XY=1\n"), "GRUB_X=false\nGRUB_XY=1\n");
        assert_eq!(run("A=1\n"), "A=1\nGRUB_X=false\n");
        std::fs::remove_file(&conf).unwrap();
    }

    #[test]
    fn a_kernel_parameter_comes_through_whole() {
        let conf = std::env::temp_dir().join(format!("manifest-cmdline-{}", std::process::id()));
        let line = r#"quiet dyndbg="file a|b +p" x=a&b c:\d"#;
        std::fs::write(&conf, "X=\"old\"\n").unwrap();
        assert!(std::process::Command::new("sed").args(["-i", &set_quoted("X", line)]).arg(&conf).status().unwrap().success());
        // Read the way grub-mkconfig does.
        let out = std::process::Command::new("sh").args(["-c", ". \"$1\"; printf %s \"$X\"", "sh"]).arg(&conf).output().unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), line);
        std::fs::remove_file(&conf).unwrap();
    }

    #[test]
    fn an_option_is_added_once_to_what_grub_has() {
        let conf = std::env::temp_dir().join(format!("manifest-option-{}", std::process::id()));
        std::fs::write(&conf, "GRUB_CMDLINE_LINUX=\"cryptdevice=UUID=ab:root\"\n").unwrap();
        let sh = |script: &str| std::process::Command::new("sh").args(["-c", script, "sh"]).arg(&conf).output().unwrap();
        for _ in 0..2 {
            assert!(sh(&grub_option("A=1", &conf.display().to_string())).status.success());
        }
        let out = sh(". \"$1\"; printf %s \"$GRUB_CMDLINE_LINUX\"");
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "cryptdevice=UUID=ab:root A=1");
        std::fs::remove_file(&conf).unwrap();
    }

    #[test]
    fn only_a_real_subvolume_needs_rootflags() {
        assert_eq!(btrfs_subvolume("rw,relatime,subvolid=256,subvol=/@\n"), Some("@"));
        assert_eq!(btrfs_subvolume("rw,relatime,subvolid=5,subvol=/"), None);
        assert_eq!(btrfs_subvolume("rw,relatime"), None);
    }

    #[test]
    fn the_fallback_loader_is_ours_or_left_alone() {
        let esp = std::env::temp_dir().join(format!("manifest-esp it's-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&esp);
        let (ours, copy) = (esp.join("EFI/ManifestOS/grubx64.efi"), esp.join("EFI/BOOT/BOOTX64.EFI"));
        std::fs::create_dir_all(ours.parent().unwrap()).unwrap();
        let ctx = Ctx::new(false);
        let run = |loader: &str| {
            std::fs::write(&ours, loader).unwrap();
            fallback(esp.to_str().unwrap(), false, false, &ctx).unwrap();
            std::fs::read_to_string(&copy).unwrap()
        };
        // None yet: written. Then ours: it follows a GRUB update.
        assert_eq!(run("grub 1"), "grub 1");
        assert_eq!(run("grub 2"), "grub 2");
        // Another system replaced it: kept, now and later.
        std::fs::write(&copy, "windows").unwrap();
        assert_eq!(run("grub 2"), "windows");
        assert_eq!(run("grub 3"), "windows");
        // No loader of ours to copy: an error, and nothing left behind.
        std::fs::remove_file(&ours).unwrap();
        std::fs::remove_file(&copy).unwrap();
        assert!(fallback(esp.to_str().unwrap(), false, false, &ctx).is_err());
        assert_eq!(std::fs::read_dir(esp.join("EFI/BOOT")).unwrap().count(), 0);
        // Turned on for Secure Boot, over the plain one: shim, with what it starts.
        run("grub 4");
        for f in ["shimx64.efi", "mmx64.efi"] {
            std::fs::write(esp.join("EFI/ManifestOS").join(f), f).unwrap();
        }
        fallback(esp.to_str().unwrap(), true, false, &ctx).unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "shimx64.efi");
        assert_eq!(std::fs::read_to_string(esp.join("EFI/BOOT/grubx64.efi")).unwrap(), "grub 4");
        assert_eq!(std::fs::read_to_string(esp.join("EFI/BOOT/mmx64.efi")).unwrap(), "mmx64.efi");
        // And off again.
        assert_eq!(run("grub 5"), "grub 5");
        std::fs::remove_dir_all(&esp).unwrap();
    }
}
