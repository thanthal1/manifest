//! From the text of a manifest and the survey's answers to a [`Manifest`] ready
//! to apply: tokens filled in, plugins expanded, conditions settled.
//!
//! `install`, `sync` and the rest all come through here, and so does an
//! installer that wants to know, before it erases a disk, whether a manifest
//! will be accepted: [`load`] then [`crate::install::check`] is all that
//! `manifest install` does before it starts changing things.

use crate::manifest::Manifest;
use crate::{conditions, gestures, plugins, survey};
use anyhow::{Context, Result};

pub struct Loaded {
    /// What to apply on this machine.
    pub manifest: Manifest,
    /// What to record: the manifest as JSON with the answers settled in it,
    /// and conditions on the hardware left for the machine it's applied to.
    pub recorded: String,
}

/// Get a manifest ready to apply. `interactive` asks on the terminal what the
/// answers leave open; without it, a required question nobody answered is an
/// error.
pub fn load(
    raw: &str,
    answers: &serde_json::Map<String, serde_json::Value>,
    interactive: bool,
) -> Result<Loaded> {
    let mut answered = survey::answer(raw, answers, interactive)?;
    // Let auto-detected hardware facts (`{{gpu}}`, `{{scale}}`, …) fill tokens
    // too, at lower priority than survey answers / variables. Detect without
    // manifest `detect` overrides here — those aren't parsed yet and only
    // matter to `when`, which re-detects below.
    answered.add_base_facts(
        conditions::Facts::detect(&std::collections::BTreeMap::new()).pairs(),
    );
    // With no `users`, the main user is whoever is running this.
    answered.add_base_facts(std::env::var("USER").ok().map(|u| (survey::USER.to_string(), u)));
    let substituted = survey::substitute(raw, &answered);
    let substituted = survey::fill_standard(&substituted, &answered)?;
    // Expand any plugin blocks (`docker`, `tailscale`, …) into core primitives
    // before parsing, so nothing downstream — including the recorded/rollback
    // JSON — needs to know a plugin was ever involved.
    let substituted = plugins::expand(&substituted)?;
    let mut manifest = Manifest::from_str(&substituted)?;
    let extra = survey::conditional_packages(&manifest.conditional_packages, &answered);
    let mut recorded = substituted.clone();
    if !extra.is_empty() {
        println!("survey: +{} conditional package(s)", extra.len());
        manifest.packages.extend(extra.iter().cloned());
        // Fold the survey-gated packages into the JSON we record, so a rollback
        // restores the exact package set without re-running the survey.
        recorded = add_packages(&substituted, &extra).unwrap_or(substituted);
    }

    // Resolve `when` conditions: fold matching `conditional` overlays in and
    // drop `when`-gated files that don't apply, evaluated against survey/
    // variable answers plus auto-detected hardware (gpu/cpu/virt/firmware). The
    // recorded JSON keeps the hardware conditions so a rollback re-evaluates
    // them on the machine it runs on.
    let mut facts = conditions::Facts::detect(&manifest.detect);
    facts.overlay(answered.own_pairs());
    facts.mark_lists(answered.lists());
    conditions::resolve(&mut manifest, &facts);
    // A rollback re-detects the hardware but has no answers: settle what the
    // answers decided in the record now.
    if let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&recorded) {
        conditions::settle(&mut v, &facts, answered.own_ids());
        if let Ok(text) = serde_json::to_string_pretty(&v) {
            recorded = text + "\n";
        }
    }

    // Touchpad gestures on a desktop without native support pull in the
    // libinput-gestures daemon — fold those packages into the manifest AND the
    // recorded JSON so they install now and a rollback/export reproduces them.
    // (Done after `resolve`, so the desktop a `conditional` overlay might set is
    // already final.)
    let gesture_pkgs: Vec<String> =
        gestures::required_packages(&manifest.gestures, manifest.desktop.as_deref())
            .into_iter()
            .filter(|p| !manifest.packages.contains(p))
            .collect();
    if !gesture_pkgs.is_empty() {
        println!("gestures: +{} package(s) (libinput-gestures)", gesture_pkgs.len());
        manifest.packages.extend(gesture_pkgs.iter().cloned());
        recorded = add_packages(&recorded, &gesture_pkgs).unwrap_or(recorded);
    }

    Ok(Loaded { manifest, recorded })
}

/// Return `json` with `extra` appended to its top-level `packages` array.
pub fn add_packages(json: &str, extra: &[String]) -> Result<String> {
    let mut v: serde_json::Value = serde_json::from_str(json)?;
    let pkgs = v
        .as_object_mut()
        .context("manifest is not a JSON object")?
        .entry("packages")
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    if let Some(arr) = pkgs.as_array_mut() {
        for p in extra {
            arr.push(serde_json::Value::String(p.clone()));
        }
    }
    Ok(serde_json::to_string_pretty(&v)? + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the answers decided is settled in the recorded manifest, since a
    /// rollback has no answers; the hardware part is left for the machine.
    #[test]
    fn the_record_keeps_what_answers_decided() {
        let raw = r#"{"schema_version":"1.0.0",
              "detect": { "gpu": "nvidia" },
              "survey": [ { "id": "apps", "type": "multiselect", "label": "Apps", "options": ["obs", "gimp"] } ],
              "conditional": [
                { "when": { "apps": "obs" }, "packages": ["obs-studio"] },
                { "when": { "apps": "gimp" }, "packages": ["gimp"] },
                { "when": { "gpu": "nvidia", "apps": "obs" }, "packages": ["nvidia-utils"] }
              ]}"#;
        let answers = serde_json::json!({"apps": ["obs"]}).as_object().unwrap().clone();
        let Loaded { manifest, recorded } = load(raw, &answers, false).unwrap();

        // `detect` pins the GPU, and no detected fact undoes that.
        assert_eq!(manifest.packages, ["obs-studio", "nvidia-utils"]);
        let v: serde_json::Value = serde_json::from_str(&recorded).unwrap();
        assert_eq!(
            v["conditional"],
            serde_json::json!([
                { "when": {}, "packages": ["obs-studio"] },
                { "when": { "gpu": "nvidia" }, "packages": ["nvidia-utils"] }
            ])
        );
        // And a rollback, re-reading the record, gets the same packages.
        let mut again = Manifest::from_str(&recorded).unwrap();
        let facts = conditions::Facts::detect(&again.detect);
        conditions::resolve(&mut again, &facts);
        assert_eq!(again.packages, manifest.packages);
    }
}
