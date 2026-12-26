//! Kernels on the EFI partition, for a base that keeps them elsewhere.
//!
//! systemd-boot starts what's on that partition. Arch's packages put the kernel
//! there by the names the boot entry has. Debian's and Fedora's go elsewhere, one
//! for each version, on a filesystem dpkg and rpm can work with. So there a script
//! of the engine's copies the newest, by those same names, whenever a kernel is
//! installed or its initramfs built. The boot entry and [`crate::restore`] needn't know.

use crate::base::Base;
use crate::exec::{quote, Ctx};
use anyhow::Result;

const SCRIPT: &str = "/usr/local/bin/manifest-copy-kernel";
/// The checksums of the kernel that starts, before and after it was signed.
const SIGNED: &str = "/var/lib/manifest-os/secure-boot/copied";
/// Where Debian runs what's to happen after either.
const HOOKS: [&str; 3] =
    ["/etc/kernel/postinst.d/zz-manifest", "/etc/kernel/postrm.d/zz-manifest", "/etc/initramfs/post-update.d/zz-manifest"];
/// Where Fedora does.
const FEDORA_HOOK: &str = "/etc/kernel/install.d/95-manifest.install";
/// What they say goes to dpkg, which reads the usual output for itself.
const HOOK: &str = "#!/bin/sh\n# Managed by manifest.\nexec /usr/local/bin/manifest-copy-kernel >&2\n";
/// And once more when apt is done, which is when it's certain which kernel is
/// wanted.
const AFTER_APT: &str = "/etc/apt/apt.conf.d/96manifest-copy-kernel";
const AFTER_APT_TEXT: &str =
    "// Managed by manifest.\nDPkg::Post-Invoke { \"[ ! -x /usr/local/bin/manifest-copy-kernel ] || /usr/local/bin/manifest-copy-kernel || true\"; };\n";

/// Keep the newest kernel on the EFI partition at `esp`, from now on.
pub fn set_up(esp: &str, ctx: &Ctx) -> Result<()> {
    ctx.write_root(SCRIPT, &script(esp.trim_end_matches('/'), ctx.base))?;
    if ctx.base == Base::OpenSuse {
        // zypper has it run ([`crate::zypp::talk`]).
        crate::zypp::track(ctx)?;
        ctx.sudo("chmod", &["755", SCRIPT])?;
        return ctx.sudo(SCRIPT, &[]);
    }
    if ctx.base == Base::Fedora {
        ctx.write_root(FEDORA_HOOK, HOOK)?;
        ctx.sudo("chmod", &["755", SCRIPT, FEDORA_HOOK])?;
        return ctx.sudo(SCRIPT, &[]);
    }
    for hook in HOOKS {
        ctx.write_root(hook, HOOK)?;
    }
    ctx.write_root(AFTER_APT, AFTER_APT_TEXT)?;
    ctx.sudo("chmod", &[&["755", SCRIPT], &HOOKS[..]].concat())?;
    ctx.sudo(SCRIPT, &[])
}

/// For a boot loader that reads `/boot` itself.
pub fn undo(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || !std::path::Path::new(SCRIPT).exists() {
        return Ok(());
    }
    ctx.sudo("rm", &[&["-f", SCRIPT, AFTER_APT, FEDORA_HOOK], &HOOKS[..]].concat())
}

/// Do it now, if it's how this system starts. For root.
pub fn copy_now() {
    let quiet = std::process::Stdio::null;
    if std::path::Path::new(SCRIPT).exists() {
        let _ = std::process::Command::new(SCRIPT).stdin(quiet()).stdout(quiet()).status();
    }
}

/// A new kernel can't start with the old one's initramfs, so both are there whole
/// before either takes the other's place.
fn script(esp: &str, base: Base) -> String {
    // Fedora keeps the kernels with their modules. Its newest is the wanted one:
    // the engine takes newer ones away when it goes back (`crate::dnf::go_back`).
    let beside = "$(ls \"$modules\" | sort -rV)";
    let (versions, kernel, image) = if base == Base::OpenSuse {
        (beside, "$modules/$version/vmlinuz", "$boot/initrd-$version")
    } else if base == Base::Fedora {
        (beside, "$modules/$version/vmlinuz", "$boot/initramfs-$version.img")
    } else {
        (
            "$wanted $(ls \"$boot\" | sed -n 's/^vmlinuz-//p' | sort -rV)",
            "$boot/vmlinuz-$version",
            "$boot/initrd.img-$version",
        )
    };
    let wanted = if base.apt() { WANTED } else { "" };
    format!(
        r#"#!/bin/sh
# Managed by manifest: the newest kernel is on the EFI partition, where
# systemd-boot starts it.
set -e
esp={esp} boot="${{1:-/boot}}" modules="${{2:-/usr/lib/modules}}" sign="${{3:-{sign}}}" signed="${{4:-{SIGNED}}}" lock="${{5:-{lock}}}"
if [ ! -d "$esp/loader" ]; then
    echo "manifest: $esp isn't mounted, so it keeps the kernel it has"
    exit 0
fi
{wanted}for version in {versions}; do
    kernel="{kernel}" image="{image}"
    [ -s "$kernel" ] && [ -s "$image" ] || continue
    # A signed one isn't the same file, so what it was made from is noted.
    if [ -x "$sign" ]; then
        grep -qsF "  $kernel" "$signed" && sha256sum -c --status "$signed" 2>/dev/null
    else
        cmp -s "$kernel" "$esp/vmlinuz-linux"
    fi && cmp -s "$image" "$esp/initramfs-linux.img" && exit 0
    trap 'rm -f "$esp/vmlinuz-linux.new" "$esp/initramfs-linux.img.new"' EXIT
    cp "$kernel" "$esp/vmlinuz-linux.new"
    cp "$image" "$esp/initramfs-linux.img.new"
    [ ! -x "$sign" ] || "$sign" --only "$esp/vmlinuz-linux.new"
    sync -f "$esp"
    if [ -x "$sign" ]; then
        # Not while the one that's there is being signed.
        exec 9>"$lock"
        flock 9
    fi
    mv -f "$esp/vmlinuz-linux.new" "$esp/vmlinuz-linux"
    mv -f "$esp/initramfs-linux.img.new" "$esp/initramfs-linux.img"
    sync -f "$esp"
    [ ! -x "$sign" ] || sha256sum "$kernel" "$esp/vmlinuz-linux" > "$signed"
    echo "manifest: Linux $version starts from now on"
    exit 0
done
"#,
        esp = quote(esp),
        sign = crate::secureboot::SIGN,
        lock = crate::secureboot::LOCK,
    )
}

const WANTED: &str = r#"# The one the distro's kernel package is for goes first. That's the newest, unless the
# packages were taken back to an earlier day.
wanted="$(dpkg-query -W -f '${Depends}\n' linux-image-amd64 linux-image-generic 2>/dev/null | sed -n 's/^linux-image-\([^ ,]*\).*/\1/p')"
"#;

/// A kernel's version as something to compare: 6.12 is newer than 6.9.
pub fn numbers(version: &str) -> Vec<u64> {
    version.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn the_newest_kernel_with_an_initramfs_is_the_one_that_starts() {
        let dir = std::env::temp_dir().join(format!("manifest-esp-{}", std::process::id()));
        let (esp, boot) = (dir.join("e s p"), dir.join("boot"));
        fs::create_dir_all(&esp).unwrap();
        fs::create_dir_all(&boot).unwrap();
        let has = |version: &str, image: bool| {
            fs::write(boot.join(format!("vmlinuz-{version}")), format!("kernel {version}")).unwrap();
            if image {
                fs::write(boot.join(format!("initrd.img-{version}")), format!("image {version}")).unwrap();
            }
        };
        // A `dpkg-query` that says which one Debian's package is for.
        let tools = dir.join("tools");
        fs::create_dir_all(&tools).unwrap();
        let says = |depends: &str| {
            fs::write(tools.join("dpkg-query"), format!("#!/bin/sh\necho '{depends}'\n")).unwrap();
            assert!(std::process::Command::new("chmod").arg("+x").arg(tools.join("dpkg-query")).status().unwrap().success());
        };
        says("");
        let run = || {
            let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
            let out = std::process::Command::new("sh").env("PATH", path).args(["-c", &script(esp.to_str().unwrap(), Base::Debian), "sh"]).args([&boot, &dir, &dir.join("no-sign")]).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let read = |f: &str| fs::read_to_string(esp.join(f)).unwrap_or_default();
            (read("vmlinuz-linux"), read("initramfs-linux.img"))
        };
        let of = |v: &str| (format!("kernel {v}"), format!("image {v}"));
        has("6.9.7+deb13-amd64", true);
        // Not without the EFI partition.
        assert_eq!(run(), Default::default());
        fs::create_dir(esp.join("loader")).unwrap();
        assert_eq!(run(), of("6.9.7+deb13-amd64"));
        has("6.12.122+deb13-amd64", false);
        assert_eq!(run(), of("6.9.7+deb13-amd64"));
        has("6.12.122+deb13-amd64", true);
        assert_eq!(run(), of("6.12.122+deb13-amd64"));
        says("linux-image-6.9.7+deb13-amd64 (= 6.9.7-1)");
        assert_eq!(run(), of("6.9.7+deb13-amd64"));
        assert_eq!(fs::read_dir(&esp).unwrap().count(), 3);
        // Fedora's are elsewhere.
        for v in ["6.9.7-300.fc45.x86_64", "7.3.11-300.fc45.x86_64"] {
            fs::create_dir_all(dir.join("modules").join(v)).unwrap();
            fs::write(dir.join("modules").join(v).join("vmlinuz"), format!("kernel {v}")).unwrap();
            fs::write(boot.join(format!("initramfs-{v}.img")), format!("image {v}")).unwrap();
        }
        let out = std::process::Command::new("sh")
            .args(["-c", &script(esp.to_str().unwrap(), Base::Fedora), "sh"])
            .args([&boot, &dir.join("modules"), &dir.join("no-sign")])
            .status();
        assert!(out.unwrap().success());
        assert_eq!(fs::read_to_string(esp.join("initramfs-linux.img")).unwrap(), "image 7.3.11-300.fc45.x86_64");
        // With Secure Boot it's a signed copy, made once for each kernel.
        let (sign, count) = (dir.join("sign"), dir.join("count"));
        fs::write(&sign, format!("#!/bin/sh\nprintf ' signed' >> \"$2\"\necho >> '{}'\n", count.display())).unwrap();
        assert!(std::process::Command::new("chmod").arg("+x").arg(&sign).status().unwrap().success());
        let run = || {
            let out = std::process::Command::new("sh")
                .args(["-c", &script(esp.to_str().unwrap(), Base::Fedora), "sh"])
                .args([&boot, &dir.join("modules"), &sign, &dir.join("noted"), &dir.join("lock")])
                .status();
            assert!(out.unwrap().success());
            fs::read_to_string(esp.join("vmlinuz-linux")).unwrap()
        };
        for _ in 0..3 {
            assert_eq!(run(), "kernel 7.3.11-300.fc45.x86_64 signed");
        }
        assert_eq!(fs::read_to_string(&count).unwrap().len(), 1);
        fs::write(esp.join("vmlinuz-linux"), "another").unwrap();
        assert_eq!(run(), "kernel 7.3.11-300.fc45.x86_64 signed");
        fs::remove_dir_all(&dir).unwrap();
        assert!(numbers("6.12.122+deb13-amd64") > numbers("6.9.200+deb13-amd64"));
    }
}
