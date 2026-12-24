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

use crate::exec::Ctx;
use crate::kernel::Kernel;
use crate::manifest::Boot;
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
    match boot.loader.as_str() {
        "systemd-boot" => systemd_boot(boot, kernel, name, fw, ctx),
        "grub" => grub(boot, name, fw, ctx),
        other => bail!("unknown bootloader `{other}` (systemd-boot|grub)"),
    }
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
    // Asked for outright: in a chroot, which is how an installer runs this,
    // bootctl otherwise leaves the firmware without a boot entry.
    ctx.sudo("bootctl", &["--variables=yes", "--graceful", "install"])?;

    let ucode = detect_ucode();
    if let Some(u) = ucode {
        crate::pacman::ensure(&[u], ctx)?;
    }

    let entry_id = format!("manifest-{}", kernel.package);
    let timeout = boot.timeout.unwrap_or(3);
    let loader_conf =
        format!("default {entry_id}.conf\ntimeout {timeout}\nconsole-mode keep\neditor no\n");
    ctx.write_root(&format!("{}/loader/loader.conf", boot.esp), &loader_conf)?;

    let root = root_param(ctx)?;
    let mut options = format!("root={root} rw");
    let mounted = ctx.output(false, "findmnt", &["-no", "OPTIONS", "/"])?;
    if let Some(subvol) = btrfs_subvolume(&mounted) {
        options.push_str(&format!(" rootflags=subvol={subvol}"));
    }
    for c in &boot.cmdline {
        options.push(' ');
        options.push_str(c);
    }

    let mut entry = format!(
        "title   {name} ({})\nlinux   /vmlinuz-{}\n",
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
fn btrfs_subvolume(options: &str) -> Option<&str> {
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

// ---------------------------------------------------------------------------
// GRUB
// ---------------------------------------------------------------------------

fn grub(boot: &Boot, name: &str, fw: Firmware, ctx: &Ctx) -> Result<()> {
    println!("  · bootloader: grub");
    let mut pkgs = vec!["grub"];
    if let Firmware::Uefi = fw {
        pkgs.push("efibootmgr");
    }
    if boot.other_systems == Some(true) {
        pkgs.push("os-prober");
    }
    crate::pacman::ensure(&pkgs, ctx)?;

    // Brand the boot menu — the grub package ships GRUB_DISTRIBUTOR="Arch".
    ctx.sudo("sed", &["-i", &set_quoted("GRUB_DISTRIBUTOR", name), "/etc/default/grub"])?;

    if let Some(t) = menu_wait(boot) {
        if Some(t) != boot.timeout {
            println!("  · the boot menu waits {t} seconds, so there's time to pick another system");
        }
        ctx.shell(&grub_setting("GRUB_TIMEOUT", &t.to_string()), true)?;
    }
    // GRUB 2.16 lists the firmware's own boot entries too, whatever is said about
    // other systems: Windows a second time, this very system, the network card.
    ctx.shell(&grub_setting("GRUB_DISABLE_BOOTNEXT", "true"), true)?;
    if let Some(list) = boot.other_systems {
        // grub-mkconfig leaves other systems out unless told otherwise.
        ctx.shell(&grub_setting("GRUB_DISABLE_OS_PROBER", if list { "false" } else { "true" }), true)?;
    }
    if !boot.cmdline.is_empty() {
        ctx.sudo("sed", &["-i", &set_quoted("GRUB_CMDLINE_LINUX_DEFAULT", &boot.cmdline.join(" ")), "/etc/default/grub"])?;
    }

    match fw {
        // A distinct bootloader-id (\EFI\ManifestOS\, not the generic \EFI\GRUB\)
        // so installing alongside another distro never overwrites *its* GRUB EFI
        // binary — both keep their own firmware entry.
        Firmware::Uefi => {
            ctx.sudo(
                "grub-install",
                &[
                    "--target=x86_64-efi",
                    &format!("--efi-directory={}", boot.esp),
                    "--bootloader-id=ManifestOS",
                ],
            )?;
            // The system boots without it, so a failure here isn't fatal.
            if let Err(e) = grub_fallback(&boot.esp, true, ctx) {
                println!("  · note: no fallback boot loader was written: {e:#}");
            }
        }
        Firmware::Bios => {
            let disk = root_disk(ctx)?;
            ctx.sudo("grub-install", &["--target=i386-pc", &disk])?;
        }
    }
    ctx.sudo("grub-mkconfig", &["-o", "/boot/grub/grub.cfg"])?;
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

/// How long the menu waits. One that never shows can't start another system.
fn menu_wait(boot: &Boot) -> Option<u32> {
    match boot.timeout {
        Some(t) if t < 5 && boot.other_systems == Some(true) => Some(5),
        t => t,
    }
}

/// Set `key` in /etc/default/grub, where it may be missing or commented out.
fn grub_setting(key: &str, value: &str) -> String {
    let conf = "/etc/default/grub";
    format!(
        "if grep -q '^#*{key}=' {conf}; then sed -i 's|^#*{key}=.*|{key}={value}|' {conf}; \
         else echo '{key}={value}' >> {conf}; fi"
    )
}

/// Copy GRUB to `EFI/BOOT/BOOTX64.EFI` as well, the path firmware tries when it
/// has no boot entry: a disk moved to another computer, or firmware that lost
/// its settings. (`bootctl install` does this itself for systemd-boot.)
///
/// An EFI partition can be shared, and the fallback may be another system's. So
/// it's written only when there's none, or when it's the one written here
/// before, known by the checksum kept beside our loader. That also refreshes it
/// after a GRUB update: an old copy can't load the new modules.
fn grub_fallback(esp: &str, root: bool, ctx: &Ctx) -> Result<()> {
    let esp = esp.trim_end_matches('/').replace('\'', r"'\''");
    let script = format!(
        r#"set -e
efi='{esp}/EFI'
ours="$efi/ManifestOS/grubx64.efi" mark="$efi/ManifestOS/fallback.sha256"
fallback="$efi/BOOT/BOOTX64.EFI"
if [ -e "$fallback" ] && ! cmp -s "$ours" "$fallback" &&
    [ "$(sha256sum < "$fallback")" != "$(cat "$mark" 2>/dev/null)" ]; then
    echo "  · left the fallback boot loader alone: it's another system's"
    exit 0
fi
mkdir -p "$efi/BOOT"
trap 'rm -f "$fallback.new"' EXIT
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
    fn the_disk_is_found_under_every_layer() {
        assert_eq!(disk_below("sda2 part\nsda  disk\n"), Some("sda"));
        assert_eq!(disk_below("vg-root lvm\ncryptroot crypt\nnvme0n1p2 part\nnvme0n1 disk\n"), Some("nvme0n1"));
        assert_eq!(disk_below(""), None);
    }

    #[test]
    fn a_menu_with_other_systems_can_be_seen() {
        let wait = |json: &str| menu_wait(&serde_json::from_str(json).unwrap());
        assert_eq!(wait(r#"{"loader":"grub","timeout":0}"#), Some(0));
        assert_eq!(wait(r#"{"loader":"grub","timeout":0,"other_systems":true}"#), Some(5));
        assert_eq!(wait(r#"{"loader":"grub","timeout":9,"other_systems":true}"#), Some(9));
        assert_eq!(wait(r#"{"loader":"grub","other_systems":true}"#), None);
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
    fn only_a_real_subvolume_needs_rootflags() {
        assert_eq!(btrfs_subvolume("rw,relatime,subvolid=256,subvol=/@\n"), Some("@"));
        assert_eq!(btrfs_subvolume("rw,relatime,subvolid=5,subvol=/"), None);
        assert_eq!(btrfs_subvolume("rw,relatime"), None);
    }

    #[test]
    fn the_fallback_loader_is_ours_or_left_alone() {
        let esp = std::env::temp_dir().join(format!("manifest-esp it's-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&esp);
        let (ours, fallback) = (esp.join("EFI/ManifestOS/grubx64.efi"), esp.join("EFI/BOOT/BOOTX64.EFI"));
        std::fs::create_dir_all(ours.parent().unwrap()).unwrap();
        let ctx = Ctx::new(false);
        let run = |loader: &str| {
            std::fs::write(&ours, loader).unwrap();
            grub_fallback(esp.to_str().unwrap(), false, &ctx).unwrap();
            std::fs::read_to_string(&fallback).unwrap()
        };
        // None yet: written. Then ours: it follows a GRUB update.
        assert_eq!(run("grub 1"), "grub 1");
        assert_eq!(run("grub 2"), "grub 2");
        // Another system replaced it: kept, now and later.
        std::fs::write(&fallback, "windows").unwrap();
        assert_eq!(run("grub 2"), "windows");
        assert_eq!(run("grub 3"), "windows");
        // No loader of ours to copy: an error, and nothing left behind.
        std::fs::remove_file(&ours).unwrap();
        std::fs::remove_file(&fallback).unwrap();
        assert!(grub_fallback(esp.to_str().unwrap(), false, &ctx).is_err());
        assert_eq!(std::fs::read_dir(esp.join("EFI/BOOT")).unwrap().count(), 0);
        std::fs::remove_dir_all(&esp).unwrap();
    }
}
