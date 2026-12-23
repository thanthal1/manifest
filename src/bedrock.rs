//! Bedrock Linux's own settings: the `bedrock` block, written into
//! `/bedrock/etc/bedrock.conf`.
//!
//! The block has that file's shape, sections of keys, so anything Bedrock can
//! be told a manifest can say. Only the declared keys change: the rest of the
//! file, comments included, is Bedrock's.
//!
//! The file exists only once a system has been converted to Bedrock, and an
//! installer applies the manifest before converting. [`after_conversion`] is
//! for the moment after: it applies what had to wait.

use crate::exec::Ctx;
use crate::manifest::{BedrockSettings, Manifest, System};
use crate::{branding, brl, history, load, placement};
use anyhow::{bail, Context, Result};
use serde_json::Value;

const CONF: &str = "/bedrock/etc/bedrock.conf";

/// The manifest's settings, and where its strata are Bedrock's, what those need.
pub fn wanted(manifest: &Manifest, ctx: &Ctx) -> BedrockSettings {
    let converted = std::path::Path::new(CONF).exists();
    let bedrock = brl::here(ctx) || converted;
    let settings = brl::with_pins(&manifest.bedrock, if bedrock { &manifest.strata } else { &[] });
    if converted { with_locale(settings, &manifest.system) } else { settings }
}

/// `settings` with the time zone and language Bedrock is to keep. Converting a
/// system takes them over, and from then on Bedrock's are the ones that count:
/// it puts /etc/localtime back, and sets LANG for every shell.
fn with_locale(mut settings: BedrockSettings, system: &System) -> BedrockSettings {
    let mut say = |key: &str, value: Option<String>| {
        if let Some(v) = value {
            settings.entry("locale".into()).or_default().entry(key.into()).or_insert(Value::String(v));
        }
    };
    say("timezone", system.timezone.clone());
    say("LANG", system.locale.clone());
    let generated = system.locale.as_ref().filter(|l| l.ends_with(".UTF-8") && !l.starts_with("C."));
    say("localegen", generated.map(|l| format!("{l} UTF-8")));
    settings
}

/// Whether bedrock.conf can hold these settings, without touching it.
pub fn check(settings: &BedrockSettings) -> Result<()> {
    set("", settings).map(|_| ())
}

pub fn apply(settings: &BedrockSettings, ctx: &Ctx) -> Result<()> {
    if ctx.dry_run {
        for (section, keys) in settings {
            for (key, value) in keys {
                println!("  · would set [{section}] {key} = {} in {CONF}", text(section, key, value)?);
            }
        }
        return Ok(());
    }
    let Ok(old) = std::fs::read_to_string(CONF) else {
        // Still catch a value Bedrock couldn't take, while there's someone to tell.
        check(settings)?;
        println!("  · not a Bedrock Linux system (yet): run `manifest bedrock` once it's converted");
        return Ok(());
    };
    let (new, unknown) = set(&old, settings)?;
    for section in unknown {
        println!("  · warning: bedrock.conf has no [{section}] section; skipped it");
    }
    if new == old {
        println!("  · bedrock.conf already says so");
        return Ok(());
    }
    // [init] is only read while booting; the rest needs loading, if Bedrock is up.
    write(&new, settings.keys().any(|s| s != "init"), ctx)
}

fn write(new: &str, load: bool, ctx: &Ctx) -> Result<()> {
    // Moved into place, so a crash can't leave Bedrock half a file to boot from.
    let staged = format!("{CONF}.manifest-new");
    ctx.write_root(&staged, new)?;
    ctx.sudo("chmod", &["--reference", CONF, &staged])?;
    ctx.sudo("mv", &["-f", &staged, CONF])?;
    if load && brl::running() {
        ctx.sudo("/bedrock/bin/brl", &["apply"])?;
    }
    Ok(())
}

/// Forget the programs pinned to a stratum that's gone.
pub fn unpin(stratum: &str, ctx: &Ctx) -> Result<()> {
    let old = std::fs::read_to_string(CONF).unwrap_or_default();
    let new = without_pins(&old, stratum);
    if new == old {
        return Ok(());
    }
    write(&new, true, ctx)
}

fn without_pins(conf: &str, stratum: &str) -> String {
    let gone = |l: &String| pin_of(l).is_some_and(|(s, _)| s == stratum);
    logical_lines(conf).into_iter().filter(|l| !gone(l)).collect()
}

/// The programs pinned to a stratum, by name.
pub fn pinned(stratum: &str) -> Vec<String> {
    let conf = std::fs::read_to_string(CONF).unwrap_or_default();
    let mut bins: Vec<String> =
        logical_lines(&conf).iter().filter_map(|l| pin_of(l)).filter(|(s, _)| s == stratum).map(|(_, b)| b).collect();
    bins.sort();
    bins
}

/// The stratum and program of a line like `pin/bin/apt = debian:$PATH/apt`.
fn pin_of(line: &str) -> Option<(String, String)> {
    let bin = key_of(line)?.strip_prefix(brl::PIN)?.to_string();
    let line = meaning(line);
    let (stratum, _) = line.split_once('=')?.1.trim().split_once(':')?;
    Some((stratum.to_string(), bin))
}

/// Apply the parts of the last-applied manifest that had to wait for Bedrock.
pub fn after_conversion(ctx: &Ctx) -> Result<()> {
    let applied = history::current_json().context("no manifest has been applied to this system yet")?;
    // Loaded, not just read: its conditions may add strata.
    let manifest = load::load(&applied, &Default::default(), false)?.manifest;
    if !std::path::Path::new(CONF).exists() {
        bail!("this isn't a Bedrock Linux system: there's no {CONF}");
    }
    let settings = wanted(&manifest, ctx);
    if !settings.is_empty() {
        apply(&settings, ctx)?;
    }
    if manifest.branding.is_some() {
        branding::name_bedrock(ctx)?;
    }
    if brl::running() {
        brl::finish(&placement::strata(&manifest)?, ctx)?;
        if !ctx.dry_run {
            crate::drift::remember_new_strata(&applied, ctx)?;
        }
    }
    Ok(())
}

/// `conf` with `settings` in it, and the sections it doesn't have. Bedrock
/// ignores a section it doesn't know, so adding one would only look like it
/// worked.
fn set(conf: &str, settings: &BedrockSettings) -> Result<(String, Vec<String>)> {
    let mut lines = logical_lines(conf);
    let mut unknown = Vec::new();
    for (section, keys) in settings {
        let header = lines.iter().position(|l| section_of(l).as_deref() == Some(section));
        if header.is_none() {
            unknown.push(section.clone());
        }
        for (key, value) in keys {
            let line = format!("{key} = {}\n", text(section, key, value)?);
            let Some(header) = header else { continue };
            let end = lines[header + 1..]
                .iter()
                .position(|l| section_of(l).is_some())
                .map_or(lines.len(), |n| header + 1 + n);
            let places: Vec<usize> =
                (header + 1..end).filter(|&i| key_of(&lines[i]).as_deref() == Some(key)).collect();
            match places.split_first() {
                Some((first, repeats)) => {
                    lines[*first] = line;
                    for i in repeats.iter().rev() {
                        lines.remove(*i);
                    }
                }
                None => lines.insert(header + 1, line),
            }
        }
    }
    Ok((lines.concat(), unknown))
}

/// `conf` as Bedrock reads it: a line ending in `\` goes on in the next.
fn logical_lines(conf: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in conf.split_inclusive('\n') {
        match out.last_mut() {
            Some(last) if last.ends_with("\\\n") => last.push_str(line),
            _ => out.push(line.to_string()),
        }
    }
    out
}

/// A line's meaning: continuations joined, comments and space around it gone.
fn meaning(line: &str) -> String {
    let joined = line.replace("\\\n", "");
    joined.split(['#', ';']).next().unwrap_or_default().trim().to_string()
}

fn section_of(line: &str) -> Option<String> {
    let line = meaning(line);
    Some(line.strip_prefix('[')?.strip_suffix(']')?.trim().to_string())
}

fn key_of(line: &str) -> Option<String> {
    Some(meaning(line).split_once('=')?.0.split_whitespace().collect())
}

/// A value as bedrock.conf writes it, refusing what its format can't hold.
fn text(section: &str, key: &str, value: &Value) -> Result<String> {
    if key.is_empty() || key.contains(|c: char| c.is_whitespace() || "=#;[]\\".contains(c)) {
        bail!("bedrock: `{key}` in `{section}` can't be a bedrock.conf key");
    }
    let one = |v: &Value| match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    let text = match value {
        Value::Array(items) => items.iter().map(one).collect::<Option<Vec<_>>>().map(|v| v.join(", ")),
        other => one(other),
    };
    let Some(text) = text else {
        bail!("bedrock: `{section}.{key}` must be text, a number, true/false or a list of those");
    };
    if text.contains(|c: char| c.is_control() || "#;".contains(c)) || text.ends_with('\\') {
        bail!("bedrock: `{section}.{key}` has a character bedrock.conf can't hold (a line break, `#`, `;` or a final `\\`)");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# Bedrock
[locale]
timezone = UTC

[init]
#
# timeout = 99 in a comment
#
timeout = 30
default = arch:/sbin/init
paths = /sbin/init, \\
        /sbin/other
modules = usbhid

[global]
timeout = not this one
";

    fn settings(v: Value) -> BedrockSettings {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn bedrock_keeps_the_time_zone_and_language_too() {
        let m = Manifest::from_str(
            r#"{"schema_version":"1.0.0","system":{"timezone":"Asia/Tokyo","locale":"de_DE.UTF-8"},
                "bedrock":{"locale":{"LANG":"C.UTF-8"}}}"#,
        )
        .unwrap();
        let conf = "[locale]\ntimezone = Europe/Dublin\nlocalegen = en_US.UTF-8 UTF-8\nLANG = en_US.UTF-8\n";
        let (new, _) = set(conf, &with_locale(m.bedrock.clone(), &m.system)).unwrap();
        // The block itself has the last word.
        assert_eq!(new, "[locale]\ntimezone = Asia/Tokyo\nlocalegen = de_DE.UTF-8 UTF-8\nLANG = C.UTF-8\n");
        assert!(with_locale(Default::default(), &System::default()).is_empty());
    }

    #[test]
    fn only_the_declared_keys_change() {
        let (new, unknown) = set(SAMPLE, &settings(serde_json::json!({"init": {"timeout": 0}}))).unwrap();
        assert_eq!(new, SAMPLE.replace("timeout = 30", "timeout = 0"));
        assert!(unknown.is_empty());
        // Applying it again changes nothing.
        assert_eq!(set(&new, &settings(serde_json::json!({"init": {"timeout": 0}}))).unwrap().0, new);
    }

    #[test]
    fn a_stratums_pins_go_with_it() {
        let conf = "[cross-bin]\nbin = $PATH\npin/bin/apt = deb:$PATH/apt\npin/bin/git = local:$PATH/git\n";
        assert_eq!(without_pins(conf, "deb"), conf.replace("pin/bin/apt = deb:$PATH/apt\n", ""));
        assert_eq!(pin_of("pin/bin/apt = deb:$PATH/apt\n"), Some(("deb".into(), "apt".into())));
        assert_eq!(pin_of("bin = $PATH\n"), None);
    }

    #[test]
    fn lists_continued_lines_and_new_keys() {
        let (new, _) = set(
            SAMPLE,
            &settings(serde_json::json!({"init": {"paths": ["/sbin/init", "/x"]}, "locale": {"LANG": "C.UTF-8"}})),
        )
        .unwrap();
        assert!(new.contains("\npaths = /sbin/init, /x\nmodules"), "{new}");
        assert!(new.contains("[locale]\nLANG = C.UTF-8\ntimezone"), "{new}");
    }

    #[test]
    fn what_bedrock_would_ignore_or_misread_is_caught() {
        let (new, unknown) = set(SAMPLE, &settings(serde_json::json!({"inti": {"timeout": 0}}))).unwrap();
        assert_eq!((new.as_str(), unknown), (SAMPLE, vec!["inti".to_string()]));
        for bad in [
            serde_json::json!({"init": {"timeout": "0 # none"}}),
            serde_json::json!({"init": {"timeout": "0\n[global]"}}),
            serde_json::json!({"init": {"time out": 0}}),
            serde_json::json!({"init": {"timeout": {"a": 1}}}),
        ] {
            assert!(set(SAMPLE, &settings(bad.clone())).is_err(), "{bad}");
        }
    }
}
