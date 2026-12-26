//! From the text of a manifest and the survey's answers to a [`Manifest`] ready
//! to apply: tokens filled in, plugins expanded, conditions settled.
//!
//! `install`, `sync` and the rest all come through here, and so does an
//! installer that wants to know, before it erases a disk, whether a manifest
//! will be accepted: [`load`] then [`crate::install::check`] is all that
//! `manifest install` does before it starts changing things.

use crate::manifest::Manifest;
use crate::survey::Open;
use crate::{conditions, plugins, survey};
use anyhow::{Context, Result};
use serde_json::{Map, Value};

pub struct Loaded {
    /// What to apply on this machine.
    pub manifest: Manifest,
    /// What to record: the manifest as it was written, with the answers beside it
    /// ([`crate::answers`]), and what only this machine could say filled in.
    pub recorded: String,
    /// What `manifest` goes without, since it needs these secrets.
    left: Vec<String>,
    missing: Vec<String>,
}

impl Loaded {
    /// What a person should know about what it goes without.
    pub fn note(&self) -> Option<String> {
        crate::answers::note(&self.left, &self.missing)
    }
}

/// Get a manifest ready to apply. `interactive` asks on the terminal what the
/// answers leave open; without it, a required question nobody answered is an
/// error.
pub fn load(raw: &str, answers: &Map<String, Value>, interactive: bool) -> Result<Loaded> {
    go(raw, answers, if interactive { Open::Ask } else { Open::Refuse })
}

/// [`load`] for a setup this system has already, in another version perhaps.
/// `before` are the answers it kept, which these `answers` go before.
pub fn load_again(raw: &str, before: Map<String, Value>, answers: &Map<String, Value>, interactive: bool) -> Result<Loaded> {
    let mut all = before;
    all.extend(answers.clone());
    go(raw, &all, Open::Before { ask: interactive })
}

/// A manifest that was recorded, ready to apply, with some answers changed.
pub fn again(recorded: &str, answers: &Map<String, Value>) -> Result<Loaded> {
    go(recorded, answers, Open::Recorded)
}

/// A recorded manifest with its answers filled in and nothing else done: every
/// value is where it is in the record.
pub(crate) fn filled(recorded: &str) -> Result<String> {
    Ok(survey::substitute(recorded, &survey::resolve(recorded, &Map::new(), Open::Recorded)?))
}

fn go(raw: &str, answers: &Map<String, Value>, open: Open) -> Result<Loaded> {
    let mut answered = survey::resolve(raw, answers, open)?;
    let mut written = raw.to_string();
    // A record has this in it.
    if open != Open::Recorded {
        // Let auto-detected hardware facts (`{{gpu}}`, `{{scale}}`, …) fill tokens
        // too, at lower priority than survey answers / variables. Detect without
        // manifest `detect` overrides here — those aren't parsed yet and only
        // matter to `when`, which re-detects below.
        answered.add_machine_facts(conditions::Facts::detect(&std::collections::BTreeMap::new()).pairs());
        // With no `users`, the main user is whoever is running this.
        answered.add_machine_facts(std::env::var("USER").ok().map(|u| (survey::USER.to_string(), u)));
        answered.settle_settings();
        written = survey::substitute_machine(&survey::fill_standard(raw, &answered)?, &answered);
    }

    // Plugin blocks (`docker`, `tailscale`, …) become core primitives, so nothing
    // downstream needs to know a plugin was ever involved.
    let first = survey::substitute(&written, &answered);
    plugins::expand(&first)?;
    let blocks: Vec<String> = Manifest::from_str(&first)?.extensions.into_keys().collect();
    let mut record: Value = serde_json::from_str(&written)?;
    plugins::settle(&mut record, &blocks)?;
    // A `when` on a secret is decided now, since nothing can later.
    let secrets = answered.secrets();
    if !secrets.is_empty() {
        conditions::settle(&mut record, &answered.facts(), &secrets);
    }
    if let Some(root) = record.as_object_mut() {
        let had = root.remove("answers").is_some();
        // Empty ones say that the answers aren't filled in, as they once were.
        if had || answered.asks || !answered.kept.is_empty() {
            root.insert("answers".into(), Value::Object(answered.kept.clone()));
        }
    }
    let recorded = serde_json::to_string_pretty(&record)? + "\n";

    // From the record on, so that it stands for exactly what's applied.
    let mut filled: Value = serde_json::from_str(&plugins::expand(&survey::substitute(&recorded, &answered))?)?;
    let mut left = crate::answers::leave_out(&mut filled, &answered.missing);
    let mut manifest = Manifest::from_str(&filled.to_string())?;
    manifest.packages.extend(survey::conditional_packages(&manifest.conditional_packages, &answered));

    // Resolve `when` conditions: fold matching `conditional` overlays in and
    // drop `when`-gated files that don't apply, evaluated against survey/
    // variable answers plus auto-detected hardware (gpu/cpu/virt/firmware).
    let mut facts = conditions::Facts::detect(&manifest.detect);
    facts.overlay([("base".to_string(), manifest.base.distro.key().to_string())]);
    facts.overlay(answered.own_pairs());
    facts.mark_lists(answered.lists());
    conditions::resolve(&mut manifest, &facts);
    left.extend(crate::answers::leave_files(&mut manifest, &answered.missing));

    Ok(Loaded { manifest, recorded, left, missing: answered.missing })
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

    fn given(answers: Value) -> Map<String, Value> {
        answers.as_object().unwrap().clone()
    }

    /// How a manifest would be applied, to compare. The record adds nothing to it
    /// but the answers.
    fn told(m: Manifest) -> String {
        format!("{:?}", Manifest { answers: Map::new(), ..m })
    }

    /// The record has the questions and the answers, and comes to the same again.
    #[test]
    fn the_record_is_what_was_written_with_the_answers() {
        let raw = r#"{"schema_version":"1.0.0",
              "detect": { "gpu": "nvidia" },
              "survey": [ { "id": "apps", "type": "multiselect", "label": "Apps", "options": ["obs", "gimp"] },
                          { "id": "color", "type": "text", "label": "Colour", "default": "red" } ],
              "files": [ { "path": "/etc/x", "content": "c={{color}} g={{gpu}}" } ],
              "conditional_packages": [ { "if": "color == red", "packages": ["cherry"] } ],
              "conditional": [
                { "when": { "apps": "obs" }, "packages": ["obs-studio"] },
                { "when": { "gpu": "nvidia", "apps": "obs" }, "packages": ["nvidia-utils"] }
              ]}"#;
        let first = load(raw, &given(serde_json::json!({"apps": ["obs"]})), false).unwrap();
        // `detect` pins the GPU, and no detected fact undoes that.
        assert_eq!(first.manifest.packages, ["cherry", "obs-studio", "nvidia-utils"]);
        let v: Value = serde_json::from_str(&first.recorded).unwrap();
        assert_eq!(v["answers"], serde_json::json!({"apps": ["obs"], "color": "red"}));
        assert_eq!(v["conditional"][0]["when"], serde_json::json!({"apps": "obs"}));
        // What only this machine can say is filled in.
        let content = v["files"][0]["content"].as_str().unwrap();
        assert!(content.starts_with("c={{color}} g=") && !content.contains("gpu"), "{content}");

        let again = super::again(&first.recorded, &Map::new()).unwrap();
        assert_eq!(told(again.manifest), told(first.manifest));
        assert_eq!(again.recorded, first.recorded);

        // And another answer changes all of it.
        let other = super::again(&first.recorded, &given(serde_json::json!({"apps": ["gimp"], "color": "blue"}))).unwrap();
        assert!(other.manifest.packages.is_empty());
        assert!(other.manifest.files[0].content.starts_with("c=blue "));
    }

    #[test]
    fn every_example_comes_to_the_same_from_its_record() {
        let mut seen = 0;
        for dir in ["examples", "examples/reference"] {
            for file in std::fs::read_dir(dir).unwrap().flatten().map(|f| f.path()) {
                if file.extension().is_none_or(|e| e != "json") {
                    continue;
                }
                let raw = std::fs::read_to_string(&file).unwrap();
                let questions = survey::questions(&raw).unwrap();
                let open = questions.iter().filter(|q| q.required && q.default.is_none());
                let answers = open.map(|q| (q.id.clone(), q.options.first().cloned().unwrap_or("ada".into()).into())).collect();
                let Ok(first) = load(&raw, &answers, false) else { continue };
                let again = super::again(&first.recorded, &Map::new()).unwrap();
                assert_eq!(again.recorded, first.recorded, "{}", file.display());
                if again.missing.is_empty() {
                    assert_eq!(told(again.manifest), told(first.manifest), "{}", file.display());
                }
                seen += 1;
            }
        }
        assert!(seen > 8, "only {seen} could be loaded");
    }

    /// A record from before answers were kept has them filled in.
    #[test]
    fn an_older_record_can_still_be_read() {
        let old = r#"{"schema_version":"1.0.0","desktop":"sway",
            "survey":[{"id":"wm","type":"text","label":"WM","required":true}, {"id":"key","type":"secret","label":"Key","required":true}],
            "files":[{"path":"/etc/k","content":"abc"}]}"#;
        let loaded = again(old, &Map::new()).unwrap();
        assert_eq!(loaded.manifest.desktop.as_deref(), Some("sway"));
        assert_eq!(loaded.manifest.files.len(), 1);
        assert!(loaded.note().is_none());
    }

    #[test]
    fn secrets_arent_recorded_and_what_needs_one_is_left_alone() {
        let raw = r#"{"schema_version":"1.0.0","meta":{"name":"x"},
            "survey":[{"id":"key","type":"secret","label":"Key","default":"changeme"},
                      {"id":"net","type":"text","label":"Net","default":"home"}],
            "users":[{"name":"ada","sudo":true,"password":"{{key}}"}],
            "files":[{"path":"/etc/a","content":"{{net}}"},{"path":"/etc/k","content":"k={{key}} n={{net}}"}],
            "conditional":[{"when":{"key":"hunter22"},"packages":["vault"]}],
            "post_install":["login {{key}}","echo {{net}}"]}"#;
        let first = load(raw, &given(serde_json::json!({"key": "hunter22"})), false).unwrap();
        assert_eq!(first.manifest.files[1].content, "k=hunter22 n=home");
        assert!(!first.recorded.contains("hunter22"), "{}", first.recorded);
        assert_eq!(first.manifest.packages, ["vault"]);

        let again = super::again(&first.recorded, &given(serde_json::json!({"net": "work"}))).unwrap();
        let m = &again.manifest;
        assert_eq!(m.files.iter().map(|f| f.content.as_str()).collect::<Vec<_>>(), ["work"]);
        assert_eq!(m.post_install, ["echo work"]);
        assert_eq!(m.packages, ["vault"]);
        assert!(m.users[0].sudo && m.users[0].password.is_none());
        assert!(again.note().unwrap().contains("/etc/k"));
        // Given again, all of it is there.
        let whole = super::again(&again.recorded, &given(serde_json::json!({"key": "s3cret"}))).unwrap();
        assert_eq!(whole.manifest.files[1].content, "k=s3cret n=work");
        assert!(whole.note().is_none() && !whole.recorded.contains("s3cret"));
        // Dropping the file is still noticed, and not having the secret isn't dropping it.
        let files = |new: &Manifest, old: &Manifest| -> Vec<_> {
            crate::diff::compute(new, Some(old)).into_iter().filter(|c| c.category == "Files" && c.detail == "/etc/k").map(|c| c.kind).collect()
        };
        use crate::diff::ChangeKind::*;
        let mut without = super::again(&first.recorded, &Map::new()).unwrap().manifest;
        without.unwritten.clear();
        assert_eq!(files(&without, m), [Removed]);
        assert_eq!(files(m, &first.manifest), []);
        assert_eq!(files(&whole.manifest, m), [Changed]);
        // Its place in the password stays when passwords are blanked out.
        let blanked = crate::history::scrub_secrets(&first.recorded).unwrap();
        assert!(blanked.contains(r#""password": "{{key}}""#), "{blanked}");
        // The same setup from its file: the secret isn't reset to its default.
        let file = load_again(raw, given(serde_json::json!({"net": "work"})), &Map::new(), false).unwrap();
        assert_eq!(file.manifest.files.len(), 1);
    }

    #[test]
    fn a_password_asked_for_as_text_isnt_recorded() {
        let raw = r#"{"schema_version":"1.0.0","survey":[{"id":"pw","type":"text","label":"Password"}],
            "users":[{"name":"ada","password":"{{pw}}"}]}"#;
        let loaded = load(raw, &given(serde_json::json!({"pw": "hunter22"})), false).unwrap();
        assert_eq!(loaded.manifest.users[0].password.as_deref(), Some("hunter22"));
        assert!(!loaded.recorded.contains("hunter22"), "{}", loaded.recorded);
    }

    #[test]
    fn an_answer_in_a_plugins_block_can_be_changed_too() {
        let raw = r#"{"schema_version":"1.0.0",
            "plugins":[{"plugin":"web","expands":{"files":[{"path":"/etc/web","content":"port {{port}}"}]}},
                       {"plugin":"plain","expands":{"packages":["plain"]}}],
            "survey":[{"id":"p","type":"number","label":"Port","default":80}],
            "web":{"port":"{{p}}"}, "plain":{}}"#;
        let first = load(raw, &Map::new(), false).unwrap();
        assert_eq!(first.manifest.files[0].content, "port 80");
        let v: Value = serde_json::from_str(&first.recorded).unwrap();
        // One that's done with is expanded, the other brings its plugin.
        assert_eq!((v["packages"][0].as_str(), v["plugins"].as_array().unwrap().len()), (Some("plain"), 1));
        let other = again(&first.recorded, &given(serde_json::json!({"p": 81}))).unwrap();
        assert_eq!(other.manifest.files[0].content, "port 81");
        assert_eq!(other.manifest.packages, ["plain"]);
    }

    #[test]
    fn a_setting_goes_before_its_variable() {
        let raw = r##"{"schema_version":"1.0.0","variables":{"accent":"#111111"},
            "settings":[{"id":"accent","type":"color","label":"Accent"}],"files":[{"path":"/etc/a","content":"{{accent}}"}]}"##;
        let first = load(raw, &Map::new(), false).unwrap();
        assert_eq!(first.manifest.files[0].content, "#111111");
        let other = again(&first.recorded, &given(serde_json::json!({"accent": "#222222"}))).unwrap();
        assert_eq!(again(&other.recorded, &Map::new()).unwrap().manifest.files[0].content, "#222222");

        // With no variable it starts as what the machine says, or its default.
        let raw = r##"{"schema_version":"1.0.0","settings":[{"id":"scale","type":"number","label":"Scale","default":1},
            {"id":"accent","type":"color","label":"Accent","default":"#111111"}],"files":[{"path":"/etc/a","content":"{{scale}} {{accent}}"}]}"##;
        let first = load(raw, &Map::new(), false).unwrap();
        assert!(first.recorded.contains("{{scale}} {{accent}}"), "{}", first.recorded);
        let other = again(&first.recorded, &given(serde_json::json!({"scale": 3}))).unwrap();
        assert_eq!(other.manifest.files[0].content, "3 #111111");
    }
}
