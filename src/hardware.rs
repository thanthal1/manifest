//! Fixes for specific hardware, applied only when that hardware is present.
//!
//! **Intel Wi-Fi that dies until reboot.** Intel's CNVi cards (AX201/AX211 and
//! kin: the controller lives in the chipset, the radio on a separate module)
//! sometimes lose the radio half: the firmware crash dump reads `0x0BADCAFE`
//! from it, the driver's one restart fails with "Hardware became unavailable
//! during restart", and Wi-Fi stays dead until a reboot. Two things here:
//!
//! - a udev rule that keeps the card fully powered (no runtime suspend, no
//!   D3cold), since the radio vanishing looks like it lost power;
//! - `manifest-wifi-recover`, a small root service that follows the kernel log
//!   and, when the driver gives up, detaches the card from the PCI bus and
//!   re-attaches it, which is what the reboot was doing. NetworkManager (or
//!   iwd) reconnects by itself.
//!
//! Both are harmless on a card that never crashes, so every Intel Wi-Fi card
//! gets them rather than a list of known-bad models.

use crate::exec::Ctx;
use anyhow::Result;

pub fn apply(ctx: &Ctx) -> Result<()> {
    if intel_wifi_in(&pci_devices()) {
        println!("  · Intel Wi-Fi: keep it powered, recover it after firmware crashes");
        ctx.write_root(WIFI_POWER_RULE_PATH, WIFI_POWER_RULE)?;
        ctx.write_root(WIFI_RECOVER_PATH, WIFI_RECOVER)?;
        ctx.sudo("chmod", &["0755", WIFI_RECOVER_PATH])?;
        ctx.write_root(WIFI_RECOVER_UNIT_PATH, WIFI_RECOVER_SERVICE)?;
        if ctx.sudo("systemctl", &["enable", WIFI_RECOVER_UNIT]).is_err() {
            println!("  · warning: couldn't enable {WIFI_RECOVER_UNIT}. Skipping.");
        }
    }
    Ok(())
}

/// `(class, vendor)` of every PCI device, as sysfs spells them (`0x028000`,
/// `0x8086`). Empty where there's no sysfs (a container, a test).
fn pci_devices() -> Vec<(String, String)> {
    let Ok(devs) = std::fs::read_dir("/sys/bus/pci/devices") else { return Vec::new() };
    devs.flatten()
        .map(|d| {
            let read = |f: &str| std::fs::read_to_string(d.path().join(f)).unwrap_or_default().trim().to_string();
            (read("class"), read("vendor"))
        })
        .collect()
}

/// Is any of these an Intel network controller of the Wi-Fi kind (PCI class
/// 0x0280, "network controller: other", which is where Wi-Fi cards sit)?
fn intel_wifi_in(devs: &[(String, String)]) -> bool {
    devs.iter().any(|(class, vendor)| {
        class.to_ascii_lowercase().starts_with("0x0280") && vendor.eq_ignore_ascii_case("0x8086")
    })
}

const WIFI_POWER_RULE_PATH: &str = "/etc/udev/rules.d/80-manifest-wifi-power.rules";
const WIFI_RECOVER_PATH: &str = "/usr/local/bin/manifest-wifi-recover";
const WIFI_RECOVER_UNIT: &str = "manifest-wifi-recover.service";
const WIFI_RECOVER_UNIT_PATH: &str = "/etc/systemd/system/manifest-wifi-recover.service";

const WIFI_POWER_RULE: &str = r#"# Managed by Manifest OS — keep Intel Wi-Fi cards fully powered. On CNVi cards
# (AX201/AX211…) the radio module sometimes vanishes (the crash dump reads
# 0x0BADCAFE from it) and the driver can't bring it back, so don't let the card
# runtime-suspend or drop into D3cold. Costs very little.
ACTION=="add|bind", SUBSYSTEM=="pci", ATTR{vendor}=="0x8086", ATTR{class}=="0x028000", ATTR{power/control}="on", ATTR{d3cold_allowed}="0"
"#;

const WIFI_RECOVER_SERVICE: &str = r#"# Managed by Manifest OS — bring Intel Wi-Fi back after a firmware crash,
# without a reboot. See /usr/local/bin/manifest-wifi-recover.
[Unit]
Description=Recover Intel Wi-Fi after firmware crashes
After=systemd-journald.service

[Service]
ExecStart=/usr/local/bin/manifest-wifi-recover watch
Restart=always
RestartSec=5

[Install]
WantedBy=multi-user.target
"#;

const WIFI_RECOVER: &str = r#"#!/bin/bash
# Managed by Manifest OS — bring Intel Wi-Fi back after a firmware crash the
# driver can't recover from.
#
# On CNVi cards (AX201/AX211…) the radio module sometimes stops answering (the
# crash dump reads 0x0BADCAFE from it). The driver tries one restart, logs
# "Hardware became unavailable during restart", and Wi-Fi stays dead until a
# reboot. What a reboot does that the driver can't is re-power the card, so
# this detaches it from the PCI bus and re-attaches it; the network manager
# then reconnects by itself.
#
#   manifest-wifi-recover watch   follow the kernel log and recover when needed
#   manifest-wifi-recover now     recover once, right away
set -u
STATE=/run/manifest-wifi-pci
log() { echo "manifest-wifi-recover: $*"; }

remember() {   # the card's PCI address, while it's still on the bus
  local d
  for d in /sys/bus/pci/drivers/iwlwifi/0000:*; do
    [ -e "$d" ] && basename "$d" > "$STATE" && return 0
  done
  return 1
}

recover() {
  remember
  local addr; addr=$(cat "$STATE" 2>/dev/null)
  log "re-attaching Wi-Fi${addr:+ ($addr)}"
  if [ -n "$addr" ] && [ -e "/sys/bus/pci/devices/$addr/remove" ]; then
    echo 1 > "/sys/bus/pci/devices/$addr/remove"
    sleep 2
  fi
  echo 1 > /sys/bus/pci/rescan
  sleep 3
  if [ -n "$addr" ] && [ -e "/sys/bus/pci/devices/$addr" ]; then
    log "Wi-Fi is back on the bus"
  else
    log "Wi-Fi didn't come back; a reboot is needed this time"
  fi
}

case "${1:-watch}" in
  now) recover ;;
  watch)
    remember
    last=0
    journalctl -k -f -n 0 -o cat | while IFS= read -r line; do
      case "$line" in
        *"Hardware became unavailable during restart"*|*"iwlwifi"*"Failed to start RT ucode"*|*"iwlwifi"*"Failed to run INIT ucode"*)
          now=$(date +%s)
          if [ $((now - last)) -lt 120 ]; then log "crashed again within 2 minutes; not looping"; continue; fi
          last=$now
          sleep 3          # let the driver finish giving up
          recover ;;
      esac
    done ;;
esac
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(class: &str, vendor: &str) -> (String, String) {
        (class.to_string(), vendor.to_string())
    }

    #[test]
    fn only_intel_wifi_gets_the_wifi_fix() {
        // an Alder Lake laptop: Intel GPU, Intel AX211, Intel everything else
        let laptop = [dev("0x030000", "0x8086"), dev("0x028000", "0x8086"), dev("0x060400", "0x8086")];
        assert!(intel_wifi_in(&laptop));
        // Intel GPU and Ethernet, Realtek / MediaTek Wi-Fi: nothing to fix
        assert!(!intel_wifi_in(&[dev("0x030000", "0x8086"), dev("0x020000", "0x8086"), dev("0x028000", "0x10ec")]));
        assert!(!intel_wifi_in(&[dev("0x028000", "0x14c3")]));
        assert!(!intel_wifi_in(&[]));
    }

    #[test]
    fn the_rule_and_the_watcher_agree_on_the_card() {
        // the udev rule matches the same card the detection picked
        assert!(WIFI_POWER_RULE.contains(r#"ATTR{vendor}=="0x8086", ATTR{class}=="0x028000""#));
        // the unit runs the script where it's installed
        assert!(WIFI_RECOVER_SERVICE.contains(&format!("ExecStart={WIFI_RECOVER_PATH} watch")));
        assert!(WIFI_RECOVER_UNIT_PATH.ends_with(WIFI_RECOVER_UNIT));
        // and the script reacts to the line the driver logs when it gives up
        assert!(WIFI_RECOVER.contains("Hardware became unavailable during restart"));
        assert!(WIFI_RECOVER.starts_with("#!/bin/bash\n"));
    }
}
