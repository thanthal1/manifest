//! Secure Boot: a computer that only starts what's signed starts this system.
//!
//! The firmware trusts Microsoft, and Microsoft signs one small loader that
//! distributions share, **shim**. Shim also trusts a key the person approves,
//! once, on a blue screen when the computer starts. So nothing in the firmware's
//! own keys changes, and Windows beside this system never notices.
//!
//!   firmware → shim (Microsoft's signature) → GRUB or systemd-boot → kernel
//!                                             (both signed on this computer)
//!
//! * The key is this computer's own. **sbctl** makes it, keeps it and signs with
//!   it. Debian, Ubuntu and Fedora don't have sbctl, so there openssl makes the
//!   same key in the same place, and sbsign signs.
//! * Shim is Debian's build. Only a distribution can get one signed, and Arch
//!   doesn't have one. It's two files, pinned by checksum. No Debian is needed.
//! * A new kernel has to be signed before it can start. On Arch a pacman hook does
//!   that at once, and elsewhere what copies it to the EFI partition
//!   ([`crate::esp`]). A unit that watches does it for whatever else arrives there.
//!
//! The initramfs and the boot menu's settings aren't signed, as in other
//! distributions that work this way: this is for starting *with* Secure Boot on,
//! not a defence against someone who can write to `/boot`.

use crate::base::Base;
use crate::exec::{quote, Ctx, GET};
use crate::manifest::Boot;
use anyhow::{bail, Context, Result};
use std::path::Path;

/// Shim and its key manager. To update: take both from one Debian release, check
/// them against its signed `Packages`, and see that shim is signed by both of
/// Microsoft's authorities (2011 for older computers, 2023 for newer).
struct Deb {
    /// Under `pool/main/s/`.
    path: &'static str,
    sha256: &'static str,
}

const DEBS: [Deb; 2] = [
    Deb {
        path: "shim-signed/shim-signed_1.51~1+deb13u1+16.1-2~deb13u1_amd64.deb",
        sha256: "3c802fa303c0e6bf126adee74028d1042e3120360d159c2c05181dc9b2f61005",
    },
    Deb {
        path: "shim-helpers-amd64-signed/shim-helpers-amd64-signed_1+16.1+2~deb13u1_amd64.deb",
        sha256: "7e950d75d5a40ecc0a99f727452ce35780b47a04d9a2cc3b1ff7c2bb316c033e",
    },
];
/// The second keeps every version, the first only the newest.
const MIRRORS: [&str; 2] =
    ["https://deb.debian.org/debian/pool/main/s", "https://snapshot.debian.org/archive/debian/20261220T000000Z/pool/main/s"];

/// Where the engine's package has them, for an install without a network.
const PACKAGED: &str = "/usr/share/manifest-os/shim";
const DIR: &str = "/var/lib/manifest-os/secure-boot";
/// The code to type on the blue screen, for as long as it's needed. An installer
/// shows it when it's done.
pub const CODE: &str = "/var/lib/manifest-os/secure-boot/code";

const KEY: &str = "/var/lib/sbctl/keys/db/db.pem";
/// The other half of it, and what makes both where there's no sbctl: a key of the
/// same kind.
const MAKE_KEY: &str = "if command -v sbctl >/dev/null; then sbctl create-keys; exit; fi\n\
    umask 077; mkdir -p /var/lib/sbctl/keys/db\n\
    openssl req -new -x509 -newkey rsa:4096 -nodes -sha256 -days 7300 -subj '/CN=Manifest OS on this computer' \
    -keyout /var/lib/sbctl/keys/db/db.key -out /var/lib/sbctl/keys/db/db.pem 2>/dev/null";
/// Shell that signs a file, unless this key did already.
const SIGN_ONE: &str = r#"sign() {
    if command -v sbctl >/dev/null; then
        sbctl sign "$1" >/dev/null
    elif ! sbverify --cert /var/lib/sbctl/keys/db/db.pem "$1" >/dev/null 2>&1; then
        sbsign --key /var/lib/sbctl/keys/db/db.key --cert /var/lib/sbctl/keys/db/db.pem --output "$1.signed" "$1" >/dev/null 2>&1 &&
            mv -f "$1.signed" "$1"
    fi
}
"#;
pub(crate) const SIGN: &str = "/usr/local/bin/manifest-sign-kernels";
/// What signs the kernels, and hands the key to the firmware.
pub const TOOLS: [&str; 2] = ["sbctl", "mokutil"];
/// Held while kernels are signed: sbctl signs no file that's replaced meanwhile.
pub(crate) const LOCK: &str = "/run/manifest-sign-kernels.lock";
const HOOK: &str = "/etc/pacman.d/hooks/zz-manifest-sign-kernels.hook";
const SERVICE: &str = "/etc/systemd/system/manifest-sign-kernels.service";
const WATCH: &str = "/etc/systemd/system/manifest-sign-kernels.path";

/// What GRUB can do has to be inside its signed file: with Secure Boot on it
/// loads no module from the disk, and no font ([`build_grub`]). These are what
/// the settings grub-mkconfig writes can ask for, for every way a disk is laid
/// out. One that's missing shows an error at every start.
const GRUB_MODULES: &str = "all_video bli boot btrfs cat chain configfile cpuid cryptodisk echo efi_gop efifwsetup efinet \
    exfat ext2 f2fs fat font gcry_rijndael gcry_sha256 gcry_sha512 gettext gfxmenu gfxterm gfxterm_background gzio halt help \
    iso9660 jpeg keystatus linux loadenv loopback ls lsefi lsefimmap luks luks2 lvm mdraid09 mdraid1x minicmd normal ntfs \
    part_gpt part_msdos password_pbkdf2 play png probe raid5rec raid6rec reboot regexp search search_fs_file search_fs_uuid \
    search_label serial sleep smbios test tga tpm true video xfs zstd";

/// Whether this system's kernels are signed by this.
pub fn set_up() -> bool {
    Path::new(WATCH).exists()
}

/// Before the boot loader is installed: what signs, and its key.
pub fn prepare(ctx: &Ctx) -> Result<()> {
    println!("  · Secure Boot: starting through shim, signed with this computer's own key");
    crate::packages::ensure(&TOOLS, ctx)?;
    ctx.shell(&format!("[ ! -s {KEY} ] || exit 0\n{MAKE_KEY}"), true)
}

/// GRUB's own label (SBAT), for `grub-install --sbat`.
///
/// Holes in GRUB are closed by its generation, not by banning each file: shim
/// refuses a GRUB with a lower one than it, or an update of Windows, asks for.
/// Arch's label still says 4 on a GRUB that has everything up to 7 fixed, so
/// the number is worked out from the version instead.
fn grub_label(ctx: &Ctx) -> Result<String> {
    let path = format!("{DIR}/sbat.csv");
    if ctx.dry_run {
        return Ok(path);
    }
    let shipped = std::fs::read_to_string("/usr/share/grub/sbat.csv").context("reading GRUB's Secure Boot label")?;
    let version = ctx.output(false, "grub-install", &["--version"])?;
    ctx.write_root(&path, &true_label(&shipped, &version))?;
    Ok(path)
}

/// GRUB as one file with everything it needs inside, over the one grub-install
/// made. Its first settings only find the real ones, which stay in `/boot`.
/// `fonts` at the top is the one place it takes a font from with Secure Boot on.
pub fn build_grub(to: &str, ctx: &Ctx) -> Result<()> {
    let label = grub_label(ctx)?;
    ctx.shell(&build_script(to, &label), true).context("building GRUB for Secure Boot")
}

fn build_script(to: &str, label: &str) -> String {
    format!(
        r#"set -e
first=$(mktemp)
trap 'rm -f "$first"' EXIT
uuid=$(grub-probe --target=fs_uuid /boot/grub)
locked=$(grub-probe --target=cryptodisk_uuid /boot/grub 2>/dev/null || true)
{{
    for id in $locked; do echo "cryptomount -u $id"; done
    echo "search --no-floppy --fs-uuid --set=root $uuid"
    echo "set prefix=(\$root)$(grub-mkrelpath /boot/grub)"
    echo "configfile \$prefix/grub.cfg"
}} > "$first"
grub-mkstandalone -O x86_64-efi -o {to} --sbat={label} --modules="{GRUB_MODULES}" --install-modules="{GRUB_MODULES}" \
    --fonts= --locales= --themes= "boot/grub/grub.cfg=$first" "fonts/unicode.pf2=/usr/share/grub/unicode.pf2""#,
        to = quote(to),
        label = quote(label),
    )
}

/// The GRUB release that has every fix of a generation, newest first. From
/// shim's `SbatLevel_Variable.txt`, and each fix's commit in GRUB's history.
/// 7: CVE-2026-97876. 6: those of November 2025.
const GRUB_GENERATIONS: [((u32, u32), u32); 2] = [((2, 16), 7), ((2, 14), 6)];

fn true_label(shipped: &str, version: &str) -> String {
    // "grub-install (GRUB) 2:2.16-1"
    let number = version.split_whitespace().last().unwrap_or_default();
    let number = number.rsplit(':').next().unwrap_or_default();
    let mut parts = number.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<u32>().unwrap_or(0));
    let release = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    // A test release came before some of its fixes.
    let tested = !number.contains("rc") && !number.contains('~');
    let earned = GRUB_GENERATIONS.iter().find(|(since, _)| tested && release >= *since).map_or(0, |(_, g)| *g);
    shipped
        .lines()
        .map(|line| match line.strip_prefix("grub,").and_then(|rest| rest.split_once(',')) {
            Some((says, rest)) => format!("grub,{},{rest}\n", says.parse().unwrap_or(0).max(earned)),
            None => format!("{line}\n"),
        })
        .collect()
}

/// After the boot loader is installed. `loader` is its file, from the EFI
/// partition's top folder.
pub fn finish(esp: &str, loader: &str, ctx: &Ctx) -> Result<()> {
    fetch(DIR, true, ctx)?;
    ctx.shell(&chain(esp.trim_end_matches('/'), loader), true).context("setting shim up on the EFI partition")?;
    ctx.write_root(SIGN, &sign_script(esp, ctx.base))?;
    ctx.sudo("chmod", &["755", SIGN])?;
    // Where kernels that start are.
    let place = if ctx.base == Base::Arch { "/boot" } else { esp.trim_end_matches('/') };
    if ctx.base == Base::Arch {
        ctx.write_root(HOOK, HOOK_TEXT)?;
    }
    ctx.write_root(SERVICE, &SERVICE_TEXT.replace("{place}", place))?;
    ctx.write_root(WATCH, &WATCH_TEXT.replace("{place}", place))?;
    ctx.sudo(SIGN, &[]).context("signing the kernels")?;
    ctx.sudo("systemctl", &["enable", "manifest-sign-kernels.path"])?;
    if ctx.check("systemctl", &["is-system-running", "--quiet"]) || Path::new("/run/systemd/system").exists() {
        let _ = ctx.sudo("systemctl", &["start", "manifest-sign-kernels.path"]);
    }
    enroll(ctx)
}

/// Refuse a manifest that would put an unsigned boot loader where Secure Boot is
/// on: the computer wouldn't start again. One without `boot` changes nothing.
pub fn check_here(boot: Option<&Boot>, ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || !locks_out(boot, Path::new(WATCH).exists() && on()) {
        return Ok(());
    }
    bail!(
        "Secure Boot is on, and this manifest doesn't set `boot.secure_boot`, so this computer wouldn't start again. \
         Set it to true, or turn Secure Boot off in the firmware settings first"
    )
}

fn locks_out(boot: Option<&Boot>, in_use: bool) -> bool {
    in_use && boot.is_some_and(|b| b.secure_boot != Some(true))
}

/// Whether [`finish`] was done here and `boot.secure_boot` is gone since.
pub fn undo(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run || !Path::new(WATCH).exists() {
        return Ok(());
    }
    println!("  · Secure Boot support is off: this system now needs Secure Boot off to start");
    let _ = ctx.sudo("systemctl", &["disable", "--now", "manifest-sign-kernels.path"]);
    // The key stays: the computer may still trust it, and it's wanted again if
    // this is turned back on.
    ctx.sudo("rm", &["-f", SIGN, HOOK, SERVICE, WATCH, CODE])
}

/// Get shim and MokManager into `dir`, from the engine's package or Debian.
pub fn fetch(dir: &str, root: bool, ctx: &Ctx) -> Result<()> {
    ctx.shell(&fetch_script(dir), root).context("getting shim")
}

fn fetch_script(dir: &str) -> String {
    let mut s = format!("set -e\nmkdir -p {0} && cd {0}\n", quote(dir));
    for deb in &DEBS {
        let file = deb.path.rsplit('/').next().unwrap_or(deb.path);
        let ok = format!("echo '{}  {file}' | sha256sum -c --status 2>/dev/null", deb.sha256);
        s.push_str(&format!("{ok} || cp '{PACKAGED}/{file}' . 2>/dev/null || true\n"));
        for mirror in MIRRORS {
            s.push_str(&format!("{ok} || {GET} --retry 2 -o '{file}' '{mirror}/{}' || true\n", deb.path));
        }
        s.push_str(&format!("{ok} || {{ rm -f '{file}'; echo '{file} could not be downloaded, or is not the file it should be' >&2; exit 1; }}\n"));
    }
    s
}

/// A deb is an `ar` archive with a tar inside. bsdtar reads both, and pacman
/// needs it, so it's here.
fn unpack() -> String {
    let mut s = "new=$(mktemp -d)\ntrap 'rm -rf \"$new\"' EXIT\n".to_string();
    for deb in &DEBS {
        let file = deb.path.rsplit('/').next().unwrap_or(deb.path);
        s.push_str(&format!("bsdtar -xOf {DIR}/'{file}' 'data.tar.*' | bsdtar -xf - -C \"$new\"\n"));
    }
    s
}

/// Shim beside the signed boot loader, and the firmware's entry for it.
///
/// Shim starts the `grubx64.efi` in its own folder, whatever that really is.
/// Each file is made elsewhere and moved into place, the loader first: the
/// computer can start at every point in between.
fn chain(esp: &str, loader: &str) -> String {
    format!(
        r#"set -e
{SIGN_ONE}esp={esp} ours="$esp/EFI/ManifestOS"
{unpack}mkdir -p "$ours"
cp "$esp/{loader}" "$ours/loader.new"
sign "$ours/loader.new"
openssl x509 -in {KEY} -outform der -out "$ours/secure-boot.cer"
cp "$new/usr/lib/shim/mmx64.efi.signed" "$ours/mmx64.new"
cp "$new/usr/lib/shim/shimx64.efi.signed" "$ours/shimx64.new"
sync -f "$ours"
mv -f "$ours/mmx64.new" "$ours/mmx64.efi"
mv -f "$ours/loader.new" "$ours/grubx64.efi"
mv -f "$ours/shimx64.new" "$ours/shimx64.efi"
{entry}"#,
        esp = quote(esp),
        unpack = unpack(),
        entry = crate::boot::firmware_entry(esp, "EFI/ManifestOS/shimx64.efi"),
    )
}

/// Signs every kernel that isn't signed yet, wherever it came from. One copied
/// in at this moment is left until it's complete. Given files, it's only those.
fn sign_script(esp: &str, base: Base) -> String {
    // Elsewhere, what's in /boot is only copied from there.
    let boot = if base == Base::Arch { "/boot/vmlinuz* /boot/*/*/linux " } else { "" };
    format!(
        r#"#!/bin/sh
# Managed by Manifest OS: Secure Boot starts only signed kernels.
esp={esp}
{SIGN_ONE}exec 9>{LOCK}
flock 9
if [ "${{1:-}}" = --only ]; then
    sign "$2" && exit 0
    echo "couldn't sign $2: with Secure Boot on it won't start" >&2
    exit 1
fi
failed=0
for kernel in {boot}"$esp"/vmlinuz* "$esp"/*/*/linux "$esp"/EFI/Linux/*.efi "$esp"/restore/*; do
    [ -f "$kernel" ] && [ ! -L "$kernel" ] || continue
    # The restore points keep more than kernels there, and what's on its way in
    # is signed by what brings it.
    case "$kernel" in *.new | *.signed) continue ;; "$esp"/restore/*) [ "$(head -c 2 "$kernel")" = MZ ] || continue ;; esac
    while [ "${{1:-}}" = --wait ] && [ $(($(date +%s) - $(stat -c %Y "$kernel"))) -lt 4 ] && [ $(($(date +%s) - $(stat -c %Y "$kernel"))) -ge 0 ]; do
        sleep 1
    done
    sign "$kernel" || {{ echo "couldn't sign $kernel: with Secure Boot on it won't start" >&2; failed=1; }}
done
# The code is only good until it's used.
if [ -f {CODE} ] && mokutil --list-enrolled 2>/dev/null | grep -qi "$(openssl x509 -in {KEY} -noout -fingerprint -sha1 | cut -d= -f2)"; then
    rm -f {CODE}
fi
exit $failed
"#,
        esp = quote(esp.trim_end_matches('/')),
    )
}

const HOOK_TEXT: &str = "\
# Managed by Manifest OS: Secure Boot starts only signed kernels.
[Trigger]
Type = Path
Operation = Install
Operation = Upgrade
Target = boot/*
Target = usr/lib/modules/*/vmlinuz
Target = usr/lib/initcpio/*

[Action]
Description = Signing kernels for Secure Boot...
When = PostTransaction
Exec = /usr/local/bin/manifest-sign-kernels
";

const SERVICE_TEXT: &str = "\
# Managed by Manifest OS: Secure Boot starts only signed kernels.
[Unit]
Description=Sign kernels for Secure Boot
RequiresMountsFor={place}

[Service]
Type=oneshot
ExecStart=/usr/local/bin/manifest-sign-kernels --wait
";

/// The base's own kernels are seen to. Another stratum's package manager knows
/// nothing of it, and all of them share `/boot`.
const WATCH_TEXT: &str = "\
# Managed by Manifest OS: Secure Boot starts only signed kernels.
[Unit]
Description=Watch for new kernels from any distribution
RequiresMountsFor={place}

[Path]
PathChanged={place}
Unit=manifest-sign-kernels.service

[Install]
WantedBy=multi-user.target
";

/// Ask the computer to trust the key: shim shows the blue screen at the next
/// start. It asks for the code, so that whoever approves the key is whoever saw
/// it here. Digits, because that screen knows only the US keyboard.
///
/// Left alone for ten seconds, that screen gives up and forgets the key, and the
/// computer then refuses to start this system. So it's told to wait.
pub fn enroll(ctx: &Ctx) -> Result<()> {
    if ctx.dry_run {
        println!("  · would ask this computer to trust the key, with a code to type at the next start");
        return Ok(());
    }
    let der = "/run/manifest-secure-boot.cer";
    ctx.shell(&format!("openssl x509 -in {KEY} -outform der -out {der}"), true)?;
    // It says so in words: its exit status is the same for both.
    let said = trust(der, ctx);
    if said == Trust::Yes {
        println!("  · this computer trusts the key already");
        return ctx.sudo("rm", &["-f", der, CODE]);
    }
    if said == Trust::Asked && ctx.sudo_check("test", &["-s", CODE]) {
        let code = ctx.output(true, "cat", &[CODE])?;
        println!("{}", instructions(&code));
        return ctx.sudo("rm", &["-f", der]);
    }
    let asked = ctx.shell(
        &format!(
            "set -e\numask 077\nmkdir -p {DIR}\n\
             code=$(od -An -N4 -tu4 /dev/urandom | awk '{{ printf \"%08d\", $1 % 100000000 }}')\n\
             hash=$(mktemp)\ntrap 'rm -f \"$hash\" {der}' EXIT\n\
             mokutil --generate-hash=\"$code\" > \"$hash\"\n\
             mokutil --timeout -1 >/dev/null 2>&1 || true\n\
             said=$(mokutil --import {der} --hash-file \"$hash\" 2>&1) || {{ echo \"$said\" >&2; exit 1; }}\n\
             printf %s \"$code\" > {CODE}"
        ),
        true,
    );
    match asked {
        Ok(()) => println!("{}", instructions(&ctx.output(true, "cat", &[CODE])?)),
        Err(e) => println!(
            "  · note: couldn't ask this computer to trust the key ({e:#}). When it says “Verification failed”, choose \
             “Enroll key from disk”, then EFI, ManifestOS, secure-boot.cer"
        ),
    }
    Ok(())
}

fn instructions(code: &str) -> String {
    format!(
        "  · at the next start a blue screen asks about a key. Choose “Enroll MOK”, “Continue”, “Yes”, and type this code: {code}"
    )
}

#[derive(PartialEq, Clone, Copy, Debug)]
enum Trust {
    Yes,
    /// Asked for, and waiting for the blue screen.
    Asked,
    No,
}

fn trust(der: &str, ctx: &Ctx) -> Trust {
    // Exits with 1 when the key is known, so the status is no use.
    let said = ctx.output(true, "sh", &["-c", &format!("mokutil --test-key {der} 2>&1 || true")]).unwrap_or_default();
    read_trust(&said)
}

fn read_trust(said: &str) -> Trust {
    if said.contains("enrollment request") {
        Trust::Asked
    } else if ["already enrolled", "already in db", "built-in"].iter().any(|w| said.contains(w)) {
        Trust::Yes
    } else {
        Trust::No
    }
}

/// `manifest secure-boot`: how things stand.
pub fn status(ctx: &Ctx) -> Result<()> {
    if !Path::new("/sys/firmware/efi").exists() {
        println!("This computer started without UEFI, so it has no Secure Boot.");
        return Ok(());
    }
    println!("Secure Boot is {} on this computer.", if on() { "on" } else { "off" });
    if !Path::new(WATCH).exists() {
        println!("This system isn't signed for it. Put \"secure_boot\": true in the manifest's `boot` block and sync.");
        return Ok(());
    }
    let der = "/run/manifest-secure-boot.cer";
    ctx.output(true, "openssl", &["x509", "-in", KEY, "-outform", "der", "-out", der])?;
    let trusted = trust(der, ctx);
    let _ = ctx.output(true, "rm", &["-f", der]);
    match trusted {
        Trust::Yes => println!("The computer trusts this system's key, so it starts either way."),
        Trust::Asked => {
            println!("The computer hasn't been told to trust this system's key yet.");
            if let Ok(code) = ctx.output(true, "cat", &[CODE]) {
                println!("{}", instructions(&code));
            }
        }
        Trust::No => println!(
            "The computer doesn't trust this system's key, as far as it can tell. To be asked again at the next start: \
             manifest secure-boot enroll"
        ),
    }
    Ok(())
}

/// Whether the firmware checks signatures right now.
pub fn on() -> bool {
    std::fs::read("/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c")
        .is_ok_and(|v| v.get(4) == Some(&1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_system_that_relies_on_it_isnt_locked_out() {
        let boot = |json| serde_json::from_str::<Boot>(json).unwrap();
        let without = boot(r#"{"loader":"grub"}"#);
        assert!(locks_out(Some(&without), true));
        assert!(locks_out(Some(&boot(r#"{"loader":"grub","secure_boot":false}"#)), true));
        assert!(!locks_out(Some(&boot(r#"{"loader":"grub","secure_boot":true}"#)), true));
        assert!(!locks_out(Some(&without), false));
        assert!(!locks_out(None, true));
    }

    fn shell_accepts(script: &str) {
        let out = std::process::Command::new("sh").args(["-n", "-c", script]).output().unwrap();
        assert!(out.status.success(), "{}\n{script}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn the_scripts_are_shell() {
        shell_accepts(&chain("/boot/it's", "EFI/x.efi"));
        shell_accepts(&sign_script("/boot", Base::Arch));
        shell_accepts(&sign_script("/boot/it's", Base::Debian));
        shell_accepts(MAKE_KEY);
        shell_accepts(&fetch_script("/var/lib/x"));
        shell_accepts(&build_script("/boot/it's", "/x.csv"));
    }

    #[test]
    fn grub_is_labelled_with_what_its_version_fixed() {
        let shipped = "sbat,1,SBAT Version,sbat,1,x\ngrub,4,Free Software Foundation,grub,2:2.16-1,x\ngrub.arch,1,Arch Linux,grub,y,z\n";
        let label = |version: &str| true_label(shipped, version).lines().nth(1).unwrap()[..6].to_string();
        assert_eq!(label("grub-install (GRUB) 2:2.16-1"), "grub,7");
        assert_eq!(label("grub-install (GRUB) 2.14"), "grub,6");
        // Without the fixes, or not surely with them: what the package says.
        assert_eq!(label("grub-install (GRUB) 2:2.12-3"), "grub,4");
        assert_eq!(label("grub-install (GRUB) 2.16~rc1"), "grub,4");
        assert_eq!(label("who knows"), "grub,4");
        assert!(true_label(shipped, "2.16").contains("\ngrub.arch,1,Arch Linux,"));
        // A package that says more knows more.
        assert!(true_label("grub,9,F\n", "2.16").starts_with("grub,9,"));
    }

    #[test]
    fn what_mokutil_says_is_understood() {
        assert_eq!(read_trust("/run/k.cer is already enrolled"), Trust::Yes);
        assert_eq!(read_trust("/run/k.cer is already in db"), Trust::Yes);
        assert_eq!(read_trust("/run/k.cer is already in the enrollment request"), Trust::Asked);
        assert_eq!(read_trust("/run/k.cer is not enrolled"), Trust::No);
        assert_eq!(read_trust("/run/k.cer is already in the deletion request"), Trust::No);
        assert_eq!(read_trust(""), Trust::No);
    }

    /// A file that isn't the pinned one is thrown away, not used.
    #[test]
    fn only_the_pinned_files_are_taken() {
        let dir = std::env::temp_dir().join(format!("manifest-shim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = DEBS[0].path.rsplit('/').next().unwrap();
        std::fs::write(dir.join(file), "not shim").unwrap();
        // No mirror and no package: nothing better to get.
        let script = fetch_script(dir.to_str().unwrap()).replace("https://", "file:///nowhere/").replace(PACKAGED, "/nowhere");
        let ok = std::process::Command::new("sh").args(["-c", &script]).stderr(std::process::Stdio::null()).status().unwrap();
        assert!(!ok.success());
        assert!(!dir.join(file).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
