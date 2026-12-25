//! Building the initramfs once when a system is installed.
//!
//! pacman rebuilds it after every transaction that touches a kernel, firmware
//! or one of its hooks. An install has three of those, or four with an
//! encrypted disk and a keymap, and only the last one's result is ever started.
//!
//! So whoever puts the base system on a new disk calls [`hold`] first, and the
//! engine calls [`release`] once everything the initramfs is made of is there,
//! before the boot loader is set up. Only for a disk that can't start yet: on a
//! running system, being interrupted in between would leave a kernel without
//! its modules, so an ordinary apply never holds anything.

use anyhow::Result;

use crate::exec::Ctx;

/// A hook here goes before Arch's own of the same name, and one that names
/// nothing to do switches it off.
const HOOK: &str = "/etc/pacman.d/hooks/90-mkinitcpio-install.hook";
/// Tells our file from one somebody made to keep mkinitcpio off for good.
const MARK: &str = "# manifest: held until the end of the install";

/// Keep pacman from building the initramfs in the new system at `root`, and
/// from copying its kernel to /boot, until [`release`].
pub fn hold(root: &str, ctx: &Ctx) -> Result<()> {
    ctx.write_root(&format!("{root}{HOOK}"), &format!("{MARK}, which then builds the initramfs once.\n"))
}

/// Do what was held, if anything was: Arch's own script puts every kernel in
/// /boot and builds what goes with it.
pub(crate) fn release(ctx: &Ctx) -> Result<()> {
    ctx.shell(&release_script(""), true)
}

/// Shell that is true while the initramfs is held.
pub(crate) fn held() -> String {
    held_in("")
}

fn held_in(root: &str) -> String {
    format!("grep -qsF '{MARK}' '{root}{HOOK}'")
}

/// mkinitcpio also fails over things the system starts without, such as a
/// missing module. pacman lets that pass, so this does, if there's an image.
fn release_script(root: &str) -> String {
    format!(
        "{held} || exit 0\n\
         rm '{root}{HOOK}'\n\
         cd '{root}/' || exit 1\n\
         echo '  · building the initramfs, now that everything it needs is there'\n\
         {{ ls -d usr/lib/modules/*/vmlinuz; echo mkinitcpio; }} | '{root}/usr/share/libalpm/scripts/mkinitcpio' install && exit 0\n\
         ls boot/vmlinuz-* boot/initramfs-*.img >/dev/null || exit 1\n\
         echo '  · warning: mkinitcpio reported a problem, listed above'",
        held = held_in(root)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

    fn run(root: &Path) -> bool {
        Command::new("sh").args(["-c", &release_script(root.to_str().unwrap())]).status().unwrap().success()
    }

    /// A new system whose mkinitcpio script notes what it was asked and does `then`.
    fn system(name: &str, then: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("manifest-initramfs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["etc/pacman.d/hooks", "usr/lib/modules/7.1-arch", "usr/share/libalpm/scripts", "boot"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::write(root.join("usr/lib/modules/7.1-arch/vmlinuz"), "").unwrap();
        let script = root.join("usr/share/libalpm/scripts/mkinitcpio");
        fs::write(&script, format!("#!/bin/sh\necho \"$1\" >>asked; cat >>asked\n{then}\n")).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join(&HOOK[1..]), format!("{MARK}\n")).unwrap();
        root
    }

    #[test]
    fn what_was_held_is_done_once() {
        let root = system("once", "");
        assert!(run(&root));
        let asked = "install\nusr/lib/modules/7.1-arch/vmlinuz\nmkinitcpio\n";
        assert_eq!(fs::read_to_string(root.join("asked")).unwrap(), asked);
        assert!(!root.join(&HOOK[1..]).exists(), "later updates build it as usual");
        assert!(run(&root), "nothing is held any more");
        assert_eq!(fs::read_to_string(root.join("asked")).unwrap(), asked);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn somebodys_own_mask_is_left_alone() {
        let root = system("mask", "");
        fs::write(root.join(&HOOK[1..]), "# I use dracut\n").unwrap();
        assert!(run(&root));
        assert!(root.join(&HOOK[1..]).exists() && !root.join("asked").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_failed_build_stops_the_install_only_without_an_image() {
        let root = system("fail", "exit 1");
        assert!(!run(&root));
        fs::remove_dir_all(root).unwrap();
        let root = system("warn", "touch boot/vmlinuz-linux boot/initramfs-linux.img; exit 1");
        assert!(run(&root));
        fs::remove_dir_all(root).unwrap();
    }
}
