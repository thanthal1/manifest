//! The answers in a system's own manifest, and changing one later.
//!
//! What gets recorded is the manifest as it was written, `{{id}}`s and all, with
//! an `answers` block beside its `survey`. It's filled in each time it's read
//! ([`crate::load::again`]). So `manifest answers theme=dark` changes every place
//! that answer went, and does only what that needs.
//!
//! * **Secrets aren't kept.** What needs one can't be made again without it, so
//!   it's left as it is on the system until someone gives it once more
//!   ([`leave_out`]).
//! * **Edits by hand meet the manifest filled in**, since that's what the system
//!   has. [`write_back`] takes them into the one with the `{{id}}`s, and keeps
//!   those wherever nothing was edited. Where an edit replaced nothing but an
//!   answer, the answer changes.

use crate::exec::Ctx;
use crate::manifest::{FileSpec, Manifest, Question};
use crate::{history, load, survey};
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use std::collections::HashMap;

/// The parts of a manifest where a thing that can't be made whole isn't made.
const WHOLE: [&str; 6] = ["snippets", "dotfiles", "keybindings", "gestures", "pre_install", "post_install"];
/// Those that say what's in the others, and those seen to by themselves.
const NOT_HERE: [&str; 8] = ["survey", "settings", "variables", "answers", "plugins", "meta", "files", "conditional"];

fn token(id: &str) -> String {
    format!("{{{{{id}}}}}")
}

fn has(v: &Value, tokens: &[String]) -> bool {
    match v {
        Value::String(s) => tokens.iter().any(|t| s.contains(t)),
        Value::Array(a) => a.iter().any(|v| has(v, tokens)),
        Value::Object(o) => o.iter().any(|(k, v)| tokens.iter().any(|t| k.contains(t)) || has(v, tokens)),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// secrets
// ---------------------------------------------------------------------------

/// Take what needs the secrets `missing` out of a filled-in manifest, so applying
/// it leaves that alone. Returns what it was, for a person. Its files are for
/// [`leave_files`].
pub(crate) fn leave_out(root: &mut Value, missing: &[String]) -> Vec<String> {
    let tokens: Vec<String> = missing.iter().map(|id| token(id)).collect();
    let mut left = Vec::new();
    if let Some(root) = root.as_object_mut().filter(|_| !tokens.is_empty()) {
        leave_out_of(root, &tokens, &mut left);
        for overlay in root.get_mut("conditional").and_then(Value::as_array_mut).into_iter().flatten() {
            overlay.as_object_mut().into_iter().for_each(|o| leave_out_of(o, &tokens, &mut left));
        }
    }
    left.dedup();
    left
}

fn leave_out_of(block: &mut Map<String, Value>, tokens: &[String], left: &mut Vec<String>) {
    for (key, part) in block.iter_mut().filter(|(k, _)| !NOT_HERE.contains(&k.as_str())) {
        if !has(part, tokens) {
            continue;
        }
        left.push(if key == "users" { "a password".into() } else if key == "network" { "a Wi-Fi password".into() } else { format!("something in `{key}`") });
        match part {
            Value::Array(list) if WHOLE.contains(&key.as_str()) => list.retain(|item| !has(item, tokens)),
            Value::String(_) => *part = Value::Null,
            _ => strip(part, tokens),
        }
    }
    block.retain(|_, v| !v.is_null());
}

/// Set the files aside that need the secrets `missing`. The manifest still has
/// them, so they aren't cleaned up, but they can't be written.
pub(crate) fn leave_files(m: &mut Manifest, missing: &[String]) -> Vec<String> {
    let tokens: Vec<String> = missing.iter().map(|id| token(id)).collect();
    let needs = |f: &FileSpec| {
        let texts = [Some(&f.path), Some(&f.content), f.source.as_ref()];
        texts.into_iter().flatten().any(|s| tokens.iter().any(|t| s.contains(t)))
    };
    let (aside, whole) = std::mem::take(&mut m.files).into_iter().partition(needs);
    m.files = whole;
    m.unwritten = aside;
    m.unwritten.iter().map(|f| f.path.clone()).collect()
}

/// Whether an edit that made `now` of `text` put something else where a secret
/// goes. That isn't for the manifest to keep.
pub(crate) fn replaces_a_secret(root: &Value, text: &str, now: &str) -> bool {
    let secrets = survey::changeable(root).unwrap_or_default().into_iter().filter(|q| q.qtype == "secret");
    secrets.map(|q| token(&q.id)).any(|t| text.matches(&t).count() > now.matches(&t).count())
}

fn strip(v: &mut Value, tokens: &[String]) {
    let gone = |v: &Value| v.is_string() && has(v, tokens);
    match v {
        Value::Array(a) => {
            a.retain(|v| !gone(v));
            a.iter_mut().for_each(|v| strip(v, tokens));
        }
        Value::Object(o) => {
            o.retain(|_, v| !gone(v));
            o.values_mut().for_each(|v| strip(v, tokens));
        }
        _ => {}
    }
}

/// What to say about what was left out.
pub fn note(left: &[String], missing: &[String]) -> Option<String> {
    (!left.is_empty()).then(|| {
        format!(
            "left as it is on this system: {}. It needs {}, and secrets aren't kept. To set it, run `manifest answers {}`",
            left.join(", "),
            missing.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(" and "),
            missing.join(" ")
        )
    })
}

// ---------------------------------------------------------------------------
// edits made by hand
// ---------------------------------------------------------------------------

/// `written`, the manifest as it's recorded, with the edits that made `edited` of
/// `filled`, which is `written` with its answers filled in.
pub(crate) fn write_back(written: &Value, filled: &Value, edited: &Value) -> Value {
    let mut out = merge(written, filled, edited);
    let Ok(questions) = survey::changeable(written) else { return out };
    // Where nothing but an answer was replaced, it's the answer that changed. Not
    // if it's also used elsewhere: that wasn't edited.
    for q in questions.iter().filter(|q| q.qtype != "secret") {
        let Some(path) = only_use(written, &q.id) else { continue };
        let (Some(was), Some(is)) = (filled.pointer(&path), edited.pointer(&path).and_then(Value::as_str)) else { continue };
        if was.as_str() == Some(is) || out.pointer(&path).and_then(Value::as_str) != Some(is) {
            continue;
        }
        let answer = survey::typed(q, is);
        if is.is_empty() || survey::check_answer(q, &answer).is_some() {
            continue;
        }
        *out.pointer_mut(&path).expect("it was just read") = token(&q.id).into();
        if !out["answers"].is_object() {
            out["answers"] = Value::Object(Map::new());
        }
        out["answers"][&q.id] = answer;
    }
    out
}

/// Where an answer goes, if that's a value of its own and the only place.
fn only_use(written: &Value, id: &str) -> Option<String> {
    fn find(v: &Value, at: &str, id: &str, uses: &mut Vec<Option<String>>) {
        match v {
            Value::String(s) if *s == token(id) => uses.push(Some(at.to_string())),
            Value::String(s) => {
                // An older `when` is an expression: `id == value`.
                let named = s.contains(&token(id)) || s.split(['=', '!']).next().is_some_and(|k| k.trim() == id && k != s);
                if named {
                    uses.push(None);
                }
            }
            Value::Array(a) => a.iter().enumerate().for_each(|(i, v)| find(v, &format!("{at}/{i}"), id, uses)),
            Value::Object(o) => {
                for (k, v) in o {
                    if k.contains(&token(id)) || (at.ends_with("/when") && k == id) {
                        uses.push(None);
                    }
                    find(v, &format!("{at}/{}", k.replace('~', "~0").replace('/', "~1")), id, uses);
                }
            }
            _ => {}
        }
    }
    let mut uses = Vec::new();
    for (k, v) in written.as_object()?.iter().filter(|(k, _)| *k != "answers") {
        find(v, &format!("/{k}"), id, &mut uses);
    }
    match &uses[..] {
        [Some(path)] => Some(path.clone()),
        _ => None,
    }
}

fn merge(written: &Value, filled: &Value, edited: &Value) -> Value {
    if edited == filled {
        return written.clone();
    }
    match (written, filled, edited) {
        (Value::Object(w), Value::Object(f), Value::Object(e)) => Value::Object(
            e.iter()
                .map(|(k, e)| {
                    let v = match (w.get(k), f.get(k)) {
                        (Some(w), Some(f)) => merge(w, f, e),
                        _ => e.clone(),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        (Value::Array(w), Value::Array(f), Value::Array(e)) if w.len() == f.len() => {
            let as_long = e.len() == f.len();
            let mut used = vec![false; f.len()];
            let same: Vec<Option<usize>> = e
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let free = |j: &usize| !used[*j] && f[*j] == *e;
                    let at = Some(i).filter(|i| *i < f.len()).filter(free).or_else(|| (0..f.len()).find(free));
                    if let Some(j) = at {
                        used[j] = true;
                    }
                    at
                })
                .collect();
            let each = e.iter().zip(same).enumerate().map(|(i, (e, same))| match same {
                Some(j) => w[j].clone(),
                // The one that was at its place, if the list is as long as it was.
                None if as_long && !used[i] => merge(&w[i], &f[i], e),
                None => e.clone(),
            });
            Value::Array(each.collect())
        }
        (Value::String(w), Value::String(f), Value::String(e)) => Value::String(relined(w, f, e)),
        _ => edited.clone(),
    }
}

/// `written` with the edits that made `now` of `was`, line by line: `was` is
/// `written` filled in, so a line of `now` that's in `was` too is still that line
/// of `written`. Answers with lines of their own break that, and then it's `now`.
pub(crate) fn relined(written: &str, was: &str, now: &str) -> String {
    let (w, before): (Vec<&str>, Vec<&str>) = (written.split('\n').collect(), was.split('\n').collect());
    if w.len() != before.len() {
        return now.to_string();
    }
    let mut at: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, line) in before.iter().enumerate() {
        at.entry(line).or_default().push(i);
    }
    let mut next = 0;
    let lines: Vec<&str> = now
        .split('\n')
        .map(|line| {
            let Some(places) = at.get(line) else { return line };
            // The first from here on. All of them read the same.
            let i = places.get(places.partition_point(|p| *p < next)).unwrap_or(&places[places.len() - 1]);
            next = i + 1;
            w[*i]
        })
        .collect();
    lines.join("\n")
}

// ---------------------------------------------------------------------------
// `manifest answers`
// ---------------------------------------------------------------------------

/// The answers to give a manifest from outside, from this system's own: those to
/// the same questions, when it's the same setup by name. `None` if it isn't.
pub fn from_before(raw: &str, given: &Map<String, Value>) -> Option<Map<String, Value>> {
    kept_for(raw, given, &history::current_json()?)
}

fn kept_for(raw: &str, given: &Map<String, Value>, record: &str) -> Option<Map<String, Value>> {
    let (new, old): (Value, Value) = (serde_json::from_str(raw).ok()?, serde_json::from_str(record).ok()?);
    let name = |m: &Value| m["meta"]["name"].as_str().filter(|n| !n.is_empty()).map(String::from);
    if name(&new)? != name(&old)? {
        return None;
    }
    carried(raw, given, &old)
}

/// The answers in the record `old` that `raw`, another version of it, can use.
pub(crate) fn carried(raw: &str, given: &Map<String, Value>, old: &Value) -> Option<Map<String, Value>> {
    let new: Value = serde_json::from_str(raw).ok()?;
    let mut out = Map::new();
    for q in survey::changeable(&new).ok()? {
        let Some(answer) = old["answers"].get(&q.id) else { continue };
        let said = given.contains_key(&q.id) || new["answers"].get(&q.id).is_some();
        if !said && survey::check_answer(&q, answer).is_none() {
            out.insert(q.id, answer.clone());
        }
    }
    Some(out)
}

/// An answer as someone reads it.
fn shown(v: Option<&Value>) -> String {
    match v.map(survey::value_to_string).filter(|s| !s.is_empty()) {
        Some(s) => s,
        None => "(none)".into(),
    }
}

/// A system's questions and their answers.
pub(crate) struct Asked {
    /// The manifest they're in, as it's recorded.
    record: String,
    pub questions: Vec<Question>,
    /// What each answer is now. Secrets aren't known.
    pub answers: Map<String, Value>,
}

/// Those of this system, in the manifest `record`.
pub(crate) fn of(record: String) -> Result<Asked> {
    let root: Value = serde_json::from_str(&record).context("reading the recorded manifest")?;
    let mut questions = survey::changeable(&root)?;
    // Before answers were kept, they were filled in where they went, and answering
    // again would change nothing.
    if !root["answers"].is_object() {
        questions.clear();
    }
    let answers = current(&root, &questions);
    // Under a heading of their own, after the survey's.
    let settings: Vec<&str> = root["settings"].as_array().into_iter().flatten().filter_map(|q| q["id"].as_str()).collect();
    for q in questions.iter_mut().filter(|q| q.section.is_none() && settings.contains(&q.id.as_str())) {
        q.section = Some("Settings".into());
    }
    // A secret that isn't given stays what it is.
    questions.iter_mut().filter(|q| q.qtype == "secret").for_each(|q| (q.required, q.default) = (false, None));
    let mut asked = Asked { record, questions, answers };
    // Reading what the machine has takes a moment, and is seldom needed.
    let machine = std::cell::LazyCell::new(crate::export::capture_value);
    for (q, now) in survey::standard_now(&root, |field| machine["system"][field].as_str().map(String::from)) {
        asked.answers.insert(q.id.clone(), now.into());
        asked.questions.push(q);
    }
    Ok(asked)
}

/// What a manifest comes to with other answers.
pub(crate) struct Changed {
    pub loaded: load::Loaded,
    /// The answers that are new, by id.
    pub new: Map<String, Value>,
}

impl Asked {
    /// Answer some questions again. `None` if that's what the answers are.
    pub fn change(&self, mut new: Map<String, Value>) -> Result<Option<Changed>> {
        let mut all = self.answers.clone();
        for (id, answer) in &new {
            let q = question(&self.questions, id)?;
            if let Some(problem) = survey::check_answer(q, answer) {
                bail!("`{id}`: {problem}");
            }
            all.insert(id.clone(), answer.clone());
        }
        let asked = survey::asked(&self.questions, &all);
        if let Some((q, _)) = self.questions.iter().zip(asked).find(|(q, asked)| !asked && new.contains_key(&q.id)) {
            bail!("`{}` isn't asked with the other answers as they are, so it would change nothing", q.id);
        }
        // An answer can lead to a question that wasn't asked before.
        let before = survey::check_answers(&self.questions, &self.answers);
        if let Some(p) = survey::check_answers(&self.questions, &all).into_iter().find(|p| !before.contains(p)) {
            bail!("`{}`: {}", p.id, p.message);
        }
        new.retain(|id, answer| self.answers.get(id) != Some(answer));
        if new.is_empty() {
            return Ok(None);
        }
        let mut root: Value = serde_json::from_str(&self.record)?;
        let mut own = new.clone();
        own.retain(|id, answer| {
            let Some(field) = survey::standard_field(id) else { return true };
            if !root["system"].is_object() {
                root["system"] = Value::Object(Map::new());
            }
            root["system"][field] = answer.clone();
            false
        });
        Ok(Some(Changed { loaded: load::again(&root.to_string(), &own)?, new }))
    }
}

/// How `manifest answers` was called.
pub struct Request<'a> {
    /// `id=value`, or just `id` to be asked for it, as a secret has to be.
    pub changes: &'a [String],
    /// A JSON file with answers by id, or `-` for one on standard input, which a
    /// front-end can hand a secret through.
    pub from: Option<&'a str>,
    pub json: bool,
    pub dry_run: bool,
}

/// List this system's questions and their answers, or change some.
pub fn run(request: &Request) -> Result<()> {
    history::current_json().context("no manifest has been applied to this system yet")?;
    // What was changed by hand stays: nobody asked to undo it.
    let asked = of(history::with_changes()?.0)?;
    if request.changes.is_empty() && request.from.is_none() {
        return list(&asked.questions, &asked.answers, request.json);
    }
    let mut new = match request.from {
        Some("-") => {
            serde_json::from_reader(std::io::stdin().lock()).context("reading the answers from standard input")?
        }
        Some(file) => survey::read_answers(std::path::Path::new(file))?,
        None => Map::new(),
    };
    for change in request.changes {
        let (id, value) = change.split_once('=').map_or((change.as_str(), None), |(id, v)| (id.trim(), Some(v)));
        let q = question(&asked.questions, id)?;
        let answer = match value {
            Some(_) if q.qtype == "secret" => {
                bail!("`{id}` is a secret, and a command stays in the shell's history. Run `manifest answers {id}`, and it asks")
            }
            Some(v) => survey::typed(q, v),
            None => survey::typed(q, &survey::prompt_valid(q)?),
        };
        new.insert(id.to_string(), answer);
    }
    let Some(Changed { loaded, new }) = asked.change(new)? else {
        println!("Nothing to change: that's what the answers are.");
        return Ok(());
    };
    let mut labels = Vec::new();
    for (id, answer) in &new {
        let q = question(&asked.questions, id)?;
        if q.qtype == "secret" {
            println!("  ~ {}: given again", q.label);
        } else {
            println!("  ~ {}: {} → {}", q.label, shown(asked.answers.get(id)), shown(Some(answer)));
        }
        labels.push(q.label.as_str());
    }
    if let Some(note) = loaded.note() {
        println!("  · note: {note}");
    }
    history::apply_answers(&loaded.manifest, &loaded.recorded, &labels.join(", "), &Ctx::new(request.dry_run))
}

fn question<'a>(questions: &'a [Question], id: &str) -> Result<&'a Question> {
    questions.iter().find(|q| q.id == id).with_context(|| {
        let ids: Vec<&str> = questions.iter().map(|q| q.id.as_str()).collect();
        match ids.is_empty() {
            true => "this system's manifest asks nothing, so there are no answers to change".to_string(),
            false => format!("this system's manifest doesn't ask `{id}` (it asks: {})", ids.join(", ")),
        }
    })
}

/// What each question's answer is now: the person's, or what the manifest says
/// without one.
fn current(root: &Value, questions: &[Question]) -> Map<String, Value> {
    let of = |q: &Question| {
        let given = root["answers"].get(&q.id).or_else(|| root["variables"].get(&q.id));
        given.or(q.default.as_ref()).filter(|_| q.qtype != "secret").cloned()
    };
    questions.iter().filter_map(|q| Some((q.id.clone(), of(q)?))).collect()
}

fn list(questions: &[Question], answers: &Map<String, Value>, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({ "questions": questions, "answers": answers }))?);
        return Ok(());
    }
    if questions.is_empty() {
        println!("This system's manifest asks nothing, so there are no answers to change.");
        return Ok(());
    }
    let mut example = None;
    for (q, asked) in questions.iter().zip(survey::asked(questions, answers)) {
        if !asked {
            continue;
        }
        let answer = if q.qtype == "secret" { "(a secret, which isn't kept)".into() } else { shown(answers.get(&q.id)) };
        println!("  {:<16} {}\n                   {}", q.id, answer, q.label);
        // Not every time zone there is.
        if (1..=12).contains(&q.options.len()) {
            println!("                   one of: {}", q.options.join(", "));
        }
        example = example.or(Some(&q.id));
    }
    if let Some(id) = example {
        println!("\nChange one with `manifest answers {id}=…`, and everything that uses it follows.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn answering_again() {
        let mut root = setup();
        root["system"] = json!({ "timezone": "{{tz}}", "locale": "en_GB.UTF-8", "keyboard": "gb" });
        root["survey"].as_array_mut().unwrap().extend([
            json!({ "id": "games", "type": "boolean", "label": "Games", "default": false }),
            json!({ "id": "launcher", "type": "text", "label": "Launcher", "required": true, "when": { "games": true } }),
            json!({ "id": "key", "type": "secret", "label": "Key", "required": true, "default": "x" }),
        ]);
        let asked = of(root.to_string()).unwrap();
        // The time zone is the setup's own question here, so it isn't asked twice.
        let ids: Vec<&str> = asked.questions.iter().map(|q| q.id.as_str()).collect();
        assert_eq!(ids, ["tz", "color", "app", "games", "launcher", "key", "system.locale", "system.keyboard"]);
        assert_eq!(asked.answers["system.keyboard"], json!("gb"));
        assert!(!asked.answers.contains_key("key"));

        let change = |v: Value| asked.change(map(v)).map(|c| c.map(|c| serde_json::from_str::<Value>(&c.loaded.recorded).unwrap()));
        let now = change(json!({ "system.keyboard": "de", "color": "blue" })).unwrap().unwrap();
        assert_eq!((&now["system"]["keyboard"], &now["answers"]["color"]), (&json!("de"), &json!("blue")));
        assert!(now["answers"].get("system.keyboard").is_none());
        assert!(change(json!({ "color": "red", "system.keyboard": "gb" })).unwrap().is_none());
        let wrong = |v: Value| change(v).unwrap_err().to_string();
        assert!(wrong(json!({ "launcher": "steam" })).contains("isn't asked"));
        assert!(wrong(json!({ "games": true })).contains("`launcher`: this one is required"));
        assert!(change(json!({ "games": true, "launcher": "steam" })).unwrap().is_some());

        // One that's emptied stays that way.
        root["survey"][2]["default"] = json!("vim");
        let emptied = of(root.to_string()).unwrap().change(map(json!({ "app": "" }))).unwrap().unwrap();
        assert_eq!(of(emptied.loaded.recorded).unwrap().answers["app"], json!(""));

        // Before answers were kept, only the system's own could be changed.
        root.as_object_mut().unwrap().remove("answers");
        assert!(of(root.to_string()).unwrap().questions.iter().all(|q| survey::is_standard(&q.id)));
    }

    fn after(written: &Value, edit: impl Fn(&mut Value)) -> Value {
        let filled: Value = serde_json::from_str(&load::filled(&written.to_string()).unwrap()).unwrap();
        let mut edited = filled.clone();
        edit(&mut edited);
        write_back(written, &filled, &edited)
    }

    fn setup() -> Value {
        json!({
            "schema_version": "1.0.0",
            "survey": [
                { "id": "tz", "type": "text", "label": "Time zone" },
                { "id": "color", "type": "select", "label": "Colour", "options": ["red", "blue"] },
                { "id": "app", "type": "text", "label": "Editor" }
            ],
            "answers": { "tz": "UTC", "color": "red", "app": "vim" },
            "system": { "timezone": "{{tz}}" },
            "packages": ["git", "{{app}}", "htop"],
            "files": [
                { "path": "/etc/a", "content": "one\nbg={{color}}\nfg=red\nred\n" },
                { "path": "/etc/{{app}}rc", "content": "editor={{app}}" }
            ]
        })
    }

    #[test]
    fn edits_by_hand_leave_the_answers_in_place() {
        let written = setup();
        assert_eq!(after(&written, |_| {}), written);

        let now = after(&written, |m| {
            m["packages"] = json!(["git", "vim", "ripgrep"]);
            m["files"][0]["content"] = json!("zero\none\nbg=red\nfg=green\nred\n");
        });
        assert_eq!(now["packages"], json!(["git", "{{app}}", "ripgrep"]));
        assert_eq!(now["files"][0]["content"], json!("zero\none\nbg={{color}}\nfg=green\nred\n"));
        assert_eq!(now["files"][1], written["files"][1]);
        assert_eq!(now["answers"], written["answers"]);
        // A longer list, and a shorter one.
        assert_eq!(after(&written, |m| m["packages"] = json!(["git", "vim", "htop", "fd"]))["packages"], json!(["git", "{{app}}", "htop", "fd"]));
        assert_eq!(after(&written, |m| m["packages"] = json!(["vim", "htop"]))["packages"], json!(["{{app}}", "htop"]));
    }

    #[test]
    fn replacing_an_answer_by_hand_answers_it_again() {
        let written = setup();
        let now = after(&written, |m| m["system"]["timezone"] = json!("Europe/Dublin"));
        assert_eq!((&now["system"], &now["answers"]["tz"]), (&json!({"timezone": "{{tz}}"}), &json!("Europe/Dublin")));
        // One that's used in other places keeps its say there.
        let now = after(&written, |m| m["packages"][1] = json!("helix"));
        assert_eq!((&now["packages"][1], &now["answers"]["app"]), (&json!("helix"), &json!("vim")));
        // So does one that decides something, or that couldn't be this.
        let mut decides = setup();
        decides["conditional"] = json!([{ "when": { "tz": "UTC" }, "packages": ["x"] }]);
        let now = after(&decides, |m| m["system"]["timezone"] = json!("Europe/Dublin"));
        assert_eq!((&now["system"]["timezone"], &now["answers"]["tz"]), (&json!("Europe/Dublin"), &json!("UTC")));
        let mut only = json!({"survey": [{"id": "wm", "type": "select", "label": "WM", "options": ["sway"]}], "answers": {"wm": "sway"}});
        only["desktop"] = json!("{{wm}}");
        assert_eq!(after(&only, |m| m["desktop"] = json!("niri"))["answers"]["wm"], json!("sway"));
    }

    #[test]
    fn a_secret_stays_out_of_an_edited_file() {
        // What's in the file has the secret in it, and the manifest doesn't.
        assert_eq!(relined("a=1\nkey={{key}}\n", "a=1\nkey=hunter22\n", "a=2\nkey=hunter22\n"), "a=2\nkey={{key}}\n");
        let root = json!({"survey": [{"id": "key", "type": "secret", "label": "Key"}]});
        assert!(!replaces_a_secret(&root, "key={{key}}", "a\nkey={{key}}"));
        assert!(replaces_a_secret(&root, "key={{key}}", "key=other"));
    }

    #[test]
    fn the_same_setup_gets_the_same_answers() {
        let mut record = setup();
        record["meta"] = json!({"name": "Mine"});
        let mut newer = record.clone();
        newer["answers"] = Value::Null;
        newer.as_object_mut().unwrap().remove("answers");
        newer["survey"][1]["options"] = json!(["blue", "green"]);
        let given = json!({"app": "emacs"}).as_object().unwrap().clone();
        let before = |new: &Value| kept_for(&new.to_string(), &given, &record.to_string());
        // Not what's given now, nor what the question doesn't take any more.
        assert_eq!(Value::Object(before(&newer).unwrap()), json!({"tz": "UTC"}));
        newer["meta"]["name"] = json!("Someone else's");
        assert!(before(&newer).is_none());
    }
}
