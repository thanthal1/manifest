//! The survey system: author-defined first-run questions.
//!
//! A manifest can declare a `survey` of typed questions (text / secret /
//! boolean / select / multiselect / number / path). Their answers are injected
//! anywhere `{{id}}` appears in the manifest and drive `conditional_packages`.
//!
//! Substitution happens on the *raw* manifest text before the manifest is
//! parsed. Tokens live inside JSON strings (`"{{hostname}}"`, a command like
//! `"nmcli ... '{{wifi_ssid}}'"`) so the file stays valid JSON. Number/boolean
//! answers are still usable — in conditions (`swap_gb == 8`) and string fields.
//!
//! Answer precedence: `--answers` file > question `default` > interactive
//! prompt (only on a TTY) > error if `required`.
//!
//! A question can sit under a `section` heading, and can be asked only `when`
//! earlier answers match. [`check_survey`] holds a survey to the rules for
//! both, [`sections`] groups it for display, and [`asked`] says which
//! questions are asked given the answers so far.

use crate::conditions::Facts;
use crate::manifest::{Condition, ConditionalPackages, Question};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::io::Write;
use std::path::Path;

/// Collected answers, plus which ids were `secret` (so values can be kept out
/// of logs by callers).
pub struct Answers {
    values: HashMap<String, String>,
    secrets: Vec<String>,
    /// The multiselect questions' ids: their answers are lists.
    lists: Vec<String>,
    /// The survey's and `variables`' ids: what the manifest's author or the
    /// person decided, as opposed to the detected facts added later.
    own: std::collections::BTreeSet<String>,
    /// The ids that say something about this machine and not the manifest.
    machine: std::collections::BTreeSet<String>,
    /// What goes into the manifest's `answers`: the person's, but no secrets.
    pub(crate) kept: serde_json::Map<String, serde_json::Value>,
    /// Whether anything is asked whose answer could be kept.
    pub(crate) asks: bool,
    /// `settings` that nothing has a value for yet.
    open: Vec<Question>,
    /// The secrets that would be needed and aren't there.
    pub(crate) missing: Vec<String>,
}

/// What to do about a question nobody answered.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Open {
    /// Ask on the terminal.
    Ask,
    /// It's an error if it's required.
    Refuse,
    /// The same setup was applied before: ask or refuse, but a secret stays what
    /// it is.
    Before { ask: bool },
    /// It's a manifest that was recorded. An older one has its answers filled in.
    Recorded,
}

impl Answers {
    pub fn is_secret(&self, id: &str) -> bool {
        self.secrets.iter().any(|s| s == id)
    }

    /// Every resolved (id, value) — survey answers and variables — as owned
    /// pairs, for seeding the [`crate::conditions::Facts`] a `when` evaluates
    /// against.
    pub fn pairs(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.values.iter().map(|(k, v)| (k.clone(), v.clone()))
    }

    /// The answers as the facts a condition holds against, with the
    /// multiselect answers marked as lists of picked items.
    pub fn facts(&self) -> Facts {
        let mut facts = Facts::default();
        facts.overlay(self.pairs());
        facts.mark_lists(self.lists.iter().cloned());
        facts
    }

    /// The survey answers and variables only, without the detected facts
    /// [`Answers::add_base_facts`] adds: what conditions are given on top of
    /// detection, so a survey answer can shadow a detected fact but a
    /// detected fact never undoes a manifest's `detect` override.
    pub fn own_pairs(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.own.iter().filter_map(|k| self.values.get(k).map(|v| (k.clone(), v.clone())))
    }

    /// The survey's and `variables`' ids.
    pub fn own_ids(&self) -> &std::collections::BTreeSet<String> {
        &self.own
    }

    /// The ids whose answers are lists of picked items (multiselect), for
    /// [`Facts::mark_lists`].
    pub fn lists(&self) -> impl Iterator<Item = String> + '_ {
        self.lists.iter().cloned()
    }

    /// Seed lower-priority facts (auto-detected hardware: `gpu`, `scale`, …) so
    /// they fill `{{id}}` tokens too — but only where a survey answer or
    /// variable hasn't already set that id (those always win).
    pub fn add_base_facts(&mut self, facts: impl IntoIterator<Item = (String, String)>) {
        for (k, v) in facts {
            self.values.entry(k).or_insert(v);
        }
    }

    /// [`Answers::add_base_facts`], for what's so on this machine only.
    pub(crate) fn add_machine_facts(&mut self, facts: impl IntoIterator<Item = (String, String)>) {
        for (k, v) in facts {
            if !self.values.contains_key(&k) && !self.missing.contains(&k) {
                self.machine.insert(k.clone());
                self.values.insert(k, v);
            }
        }
    }

    /// Answer the `settings` nothing has a value for: what the machine says, or
    /// their default. It's an answer like any other, so it can be changed.
    pub(crate) fn settle_settings(&mut self) {
        for q in std::mem::take(&mut self.open) {
            let said = self.values.get(&q.id).map(|v| typed(&q, v));
            if let Some(v) = said.or_else(|| q.default.clone()) {
                self.machine.remove(&q.id);
                self.values.insert(q.id.clone(), value_to_string(&v));
                self.kept.insert(q.id, v);
            }
        }
    }

    /// The secrets that were given.
    pub(crate) fn secrets(&self) -> std::collections::BTreeSet<String> {
        self.secrets.iter().filter(|s| self.values.contains_key(*s)).cloned().collect()
    }
}

/// Parse the `variables` and `survey` blocks out of the raw manifest (ignoring
/// everything else), then resolve every value.
///
/// `variables` are author-defined constants — a fixed accent colour, a
/// username — that fill the same `{{id}}` slots as survey answers but need no
/// prompting. They seed the substitution map first; a survey answer with the
/// same id overrides its variable (interactive input beats a static default).
pub fn answer(raw: &str, answers: &serde_json::Map<String, serde_json::Value>, interactive: bool) -> Result<Answers> {
    resolve(raw, answers, if interactive { Open::Ask } else { Open::Refuse })
}

/// Read an `--answers` file.
pub fn read_answers(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>> {
    let txt = std::fs::read_to_string(path).with_context(|| format!("reading answers file {}", path.display()))?;
    serde_json::from_str(&txt).context("answers file must be a JSON object")
}

/// The manifest as an install with these answers would apply it: every
/// `{{id}}` filled in, and the answers to the questions every install asks
/// written into `system`. Nothing is asked: an unanswered required question
/// without a default is an error. For a front-end's review page, so the
/// person sees the manifest the system will keep, not the one they picked.
pub fn render(raw: &str, answers: &serde_json::Map<String, serde_json::Value>) -> Result<String> {
    let resolved = answer(raw, answers, false)?;
    fill_standard(&substitute(raw, &resolved), &resolved)
}

pub(crate) fn resolve(raw: &str, given: &serde_json::Map<String, serde_json::Value>, open: Open) -> Result<Answers> {
    let interactive = matches!(open, Open::Ask | Open::Before { ask: true });
    #[derive(serde::Deserialize)]
    struct Blocks {
        #[serde(default)]
        users: serde_json::Value,
        #[serde(default)]
        network: serde_json::Value,
        #[serde(default)]
        survey: Vec<Question>,
        #[serde(default)]
        variables: std::collections::BTreeMap<String, serde_json::Value>,
        #[serde(default)]
        settings: Vec<Question>,
        #[serde(default)]
        answers: serde_json::Map<String, serde_json::Value>,
    }
    let blocks = serde_json::from_str::<Blocks>(raw).context("reading variables/survey blocks")?;
    // The manifest's own `answers` are from an earlier time.
    let mut provided = blocks.answers;
    provided.extend(given.iter().map(|(k, v)| (k.clone(), v.clone())));
    let mut survey = blocks.survey;
    check_survey(&survey)?;
    passwords_are_secrets(&mut survey, &blocks.users, &blocks.network);
    survey.extend(standard_questions(raw));

    let mut values = HashMap::new();
    let mut secrets = Vec::new();
    let (mut kept, mut missing) = (serde_json::Map::new(), Vec::new());
    let mut open_settings = Vec::new();

    // Variables first, so a like-named survey answer (resolved below) wins.
    for (id, v) in &blocks.variables {
        values.insert(id.clone(), value_to_string(v));
    }
    // Then what someone set them to.
    for q in blocks.settings.iter().filter(|q| q.qtype != "secret" && !survey.iter().any(|s| s.id == q.id)) {
        if let Some(v) = provided.get(&q.id) {
            let a = value_to_string(v);
            validate(q, &a).with_context(|| format!("answer for `{}`", q.id))?;
            values.insert(q.id.clone(), a);
            kept.insert(q.id.clone(), v.clone());
        } else if !values.contains_key(&q.id) {
            open_settings.push(q.clone());
        }
    }

    // Each question's answer so far, for the `when` of the ones after it.
    let mut so_far: HashMap<String, String> = HashMap::new();
    let mut heading: Option<&str> = None;
    for q in &survey {
        if q.qtype == "secret" {
            secrets.push(q.id.clone());
        }
        // A question every install asks is answered only when an answer is
        // given: its default is what a front-end suggests, and a sync with no
        // answer leaves the machine's own setting alone.
        if is_standard(&q.id) {
            if let Some(v) = provided.get(&q.id) {
                let a = value_to_string(v);
                validate(q, &a).with_context(|| format!("answer for `{}` (from --answers)", q.id))?;
                if !a.is_empty() {
                    values.insert(q.id.clone(), a);
                }
            }
            continue;
        }
        if !when_holds(q, &survey, &so_far) {
            // Not asked: its default (or nothing), never required.
            let answer = match &q.default {
                Some(d) => {
                    let a = value_to_string(d);
                    validate(q, &a).with_context(|| format!("default for `{}`", q.id))?;
                    a
                }
                None => String::new(),
            };
            so_far.insert(q.id.clone(), answer.clone());
            values.insert(q.id.clone(), answer);
            // For if it's asked again.
            if let Some(v) = provided.get(&q.id).filter(|v| q.qtype != "secret" && check_answer(q, v).is_none()) {
                kept.insert(q.id.clone(), v.clone());
            }
            continue;
        }
        if q.qtype == "secret" && !provided.contains_key(&q.id) && matches!(open, Open::Before { .. } | Open::Recorded) {
            // Not its default: someone may have given another.
            // Nor a variable of that name.
            values.remove(&q.id);
            missing.push(q.id.clone());
            continue;
        }
        let answer = if let Some(v) = provided.get(&q.id) {
            let a = value_to_string(v);
            validate(q, &a).with_context(|| format!("answer for `{}` (from --answers)", q.id))?;
            a
        } else if let Some(d) = &q.default {
            let a = value_to_string(d);
            validate(q, &a).with_context(|| format!("default for `{}`", q.id))?;
            a
        } else if interactive {
            if q.section.is_some() && q.section.as_deref() != heading {
                heading = q.section.as_deref();
                println!("\n== {}", heading.unwrap_or_default());
            }
            prompt_valid(q)?
        } else if q.required && open != Open::Recorded {
            bail!(
                "survey question `{}` is required but unanswered (provide --answers or a default)",
                q.id
            );
        } else {
            String::new()
        };
        // An older record says nothing of its answers, but one that was emptied is
        // an answer.
        if q.qtype != "secret" && (open != Open::Recorded || !answer.is_empty() || provided.contains_key(&q.id)) {
            let given = provided.get(&q.id).or(q.default.as_ref()).cloned();
            kept.insert(q.id.clone(), given.unwrap_or_else(|| typed(q, &answer)));
        }
        so_far.insert(q.id.clone(), answer.clone());
        values.insert(q.id.clone(), answer);
    }
    let lists = survey.iter().filter(|q| q.qtype == "multiselect").map(|q| q.id.clone()).collect();
    let own = values.keys().cloned().collect();
    let asks = open != Open::Recorded && (!blocks.settings.is_empty() || survey.iter().any(|q| !is_standard(&q.id)));
    let mut answers = Answers { values, secrets, lists, own, machine: Default::default(), kept, asks, open: open_settings, missing };
    if let Some(user) = main_user(raw, &answers) {
        answers.add_base_facts([(USER.to_string(), user)]);
    }
    match keyboard(raw, &answers) {
        Some(layout) => answers.add_base_facts([(KEYBOARD.to_string(), layout)]),
        None => answers.add_machine_facts([(KEYBOARD.to_string(), crate::export::xkb_layout().unwrap_or_else(|| "us".into()))]),
    }
    Ok(answers)
}

/// The token for the main user's name, so a manifest needn't hardcode one
/// that the person installing it will change.
pub const USER: &str = "user";

/// The token for the desktop's keyboard layout, `system.keyboard`, for a window
/// manager whose config must name one (Hyprland, niri).
pub const KEYBOARD: &str = "keyboard";

/// The layout the manifest sets, which may itself be an answer, or else the
/// answer to the question every install asks. With neither, the token is the
/// layout this machine already has.
fn keyboard(raw: &str, answers: &Answers) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(raw).ok()?;
    let set = doc.get("system").and_then(|s| s.get("keyboard")).and_then(|k| k.as_str());
    let layout = match set {
        Some(layout) => fill(layout, answers),
        None => answers.values.get("system.keyboard")?.clone(),
    };
    Some(layout).filter(|k| !k.is_empty() && !k.contains("{{"))
}

/// `text` with every answer so far in place of its `{{id}}`.
fn fill(text: &str, answers: &Answers) -> String {
    answers.values.iter().fold(text.to_string(), |t, (id, val)| t.replace(&format!("{{{{{id}}}}}"), val))
}

/// The first of the manifest's `users`, whose name may itself be an answer.
fn main_user(raw: &str, answers: &Answers) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(raw).ok()?;
    let name = doc.get("users")?.get(0)?.get("name")?.as_str()?;
    Some(fill(name, answers)).filter(|n| !n.is_empty() && !n.contains("{{"))
}

/// A manifest's survey questions, in order, without resolving or asking
/// anything. What a front-end draws its questions page from. In a manifest that has
/// `answers`, as a system's own does, those are the defaults.
pub fn questions(raw: &str) -> Result<Vec<Question>> {
    #[derive(serde::Deserialize)]
    struct SurveyOnly {
        #[serde(default)]
        users: serde_json::Value,
        #[serde(default)]
        network: serde_json::Value,
        #[serde(default)]
        survey: Vec<Question>,
        #[serde(default)]
        answers: serde_json::Map<String, serde_json::Value>,
    }
    let SurveyOnly { users, network, mut survey, answers } = serde_json::from_str(raw).context("reading the survey block")?;
    check_survey(&survey)?;
    passwords_are_secrets(&mut survey, &users, &network);
    for q in &mut survey {
        if let Some(a) = answers.get(&q.id).filter(|a| check_answer(q, a).is_none()) {
            q.default = Some(a.clone());
        }
    }
    survey.extend(standard_questions(raw));
    Ok(survey)
}

/// A question that's asked as text and gives a user's or a network's password is a
/// secret too.
fn passwords_are_secrets(questions: &mut [Question], users: &serde_json::Value, network: &serde_json::Value) {
    let lists = [users, &network["wifi"]].into_iter().filter_map(|l| l.as_array()).flatten();
    let given: Vec<&str> = lists.filter_map(|u| u["password"].as_str()).collect();
    for q in questions.iter_mut().filter(|q| q.qtype == "text") {
        if given.iter().any(|p| p.contains(&format!("{{{{{}}}}}", q.id))) {
            q.qtype = "secret".into();
        }
    }
}

/// The questions whose answers a system's manifest keeps, and that can be answered
/// again: its survey's and its `settings`. A setting that's a secret can't be: with
/// none kept, there's no telling that someone changed it.
pub(crate) fn changeable(root: &serde_json::Value) -> Result<Vec<Question>> {
    let read = |key: &str| -> Result<Vec<Question>> {
        match root.get(key).filter(|v| !v.is_null()) {
            Some(v) => serde_json::from_value(v.clone()).with_context(|| format!("reading the {key} block")),
            None => Ok(Vec::new()),
        }
    };
    let mut all = read("survey")?;
    passwords_are_secrets(&mut all, &root["users"], &root["network"]);
    let settings = read("settings")?;
    all.extend(settings.into_iter().filter(|s| s.qtype != "secret" && !all.iter().any(|q| q.id == s.id)).collect::<Vec<_>>());
    Ok(all)
}

/// What someone typed, as the JSON a question's answer is.
pub(crate) fn typed(q: &Question, answer: &str) -> serde_json::Value {
    use serde_json::Value;
    let answer = answer.trim();
    match q.qtype.as_str() {
        "boolean" => answer.parse().map_or_else(|_| answer.into(), Value::Bool),
        "number" => serde_json::from_str::<serde_json::Number>(answer).map_or_else(|_| answer.into(), Value::Number),
        "multiselect" => answer.split_whitespace().collect(),
        _ => answer.into(),
    }
}

// ---------------------------------------------------------------------------
// Questions every install asks
// ---------------------------------------------------------------------------

/// The heading the questions every install asks are shown under.
pub const STANDARD_SECTION: &str = "Language and region";

/// Whether `id` is one of the questions every install asks (`system.…`).
pub fn is_standard(id: &str) -> bool {
    id.starts_with("system.")
}

/// The questions every install asks, after the manifest's own: the time
/// zone, the language and the keyboard layout, each as `system.<field>`,
/// unless the manifest sets that field itself. Their choices come from this
/// machine (its time zone, locale and keyboard lists), so a front-end on the
/// live system offers what the installed one will have; where a list is
/// missing, the question takes any text.
///
/// An answer is written into the manifest's `system` block
/// ([`fill_standard`]). Without one, nothing is: the `default` is only what a
/// front-end suggests, so a `manifest sync` never resets a machine's time zone.
pub fn standard_questions(raw: &str) -> Vec<Question> {
    let doc: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
    let set = |field: &str| doc.get("system").and_then(|s| s.get(field)).is_some_and(|v| !v.is_null());
    let mut out = Vec::new();
    /// A field, its label, description and suggested answer, and its choices.
    type Standard = (&'static str, &'static str, &'static str, &'static str, fn() -> Vec<String>);
    let fields: [Standard; 3] = [
        ("timezone", "Time zone", "Sets the clock.", "UTC", timezones),
        ("locale", "Language and formats", "The language of menus, and how dates and numbers are written.", "en_US.UTF-8", locales),
        ("keyboard", "Keyboard layout", "For the desktop and the console.", "us", keyboard_layouts),
    ];
    for (field, label, description, default, list) in fields {
        if set(field) {
            continue;
        }
        let options = list();
        out.push(Question {
            id: format!("system.{field}"),
            qtype: if options.is_empty() { "text" } else { "select" }.to_string(),
            label: label.to_string(),
            description: Some(description.to_string()),
            required: false,
            default: Some(serde_json::Value::String(default.to_string())),
            options,
            pattern: None,
            min: None,
            max: None,
            section: Some(STANDARD_SECTION.to_string()),
            when: None,
        });
    }
    out
}

/// The `system` field a question every install asks is about.
pub(crate) fn standard_field(id: &str) -> Option<&str> {
    id.strip_prefix("system.")
}

/// The questions every install asks, for a system that's running, each with what
/// the answer is: the manifest's, or what the `machine` has. One that's decided by
/// a question of the manifest's own is left out.
pub(crate) fn standard_now(root: &serde_json::Value, machine: impl Fn(&str) -> Option<String>) -> Vec<(Question, String)> {
    standard_questions("{}")
        .into_iter()
        .filter_map(|mut q| {
            let field = standard_field(&q.id)?;
            let now = root["system"][field].as_str().map(String::from).or_else(|| machine(field))?;
            if now.contains("{{") {
                return None;
            }
            // What it is now is always a choice.
            if !q.options.is_empty() && !q.options.contains(&now) {
                q.options.insert(0, now.clone());
            }
            q.default = Some(now.clone().into());
            Some((q, now))
        })
        .collect()
}

/// Write the answers to the questions every install asks into the raw
/// manifest's `system` block, where the manifest doesn't set the field
/// itself. A field nobody answered is left out.
pub fn fill_standard(raw: &str, answers: &Answers) -> Result<String> {
    let mut doc: serde_json::Value = serde_json::from_str(raw).context("reading the manifest")?;
    let Some(root) = doc.as_object_mut() else { return Ok(raw.to_string()) };
    let mut changed = false;
    for field in ["timezone", "locale", "keyboard"] {
        let Some(answer) = answers.values.get(&format!("system.{field}")).filter(|a| !a.is_empty()) else { continue };
        let system = root.entry("system").or_insert_with(|| serde_json::json!({}));
        if let Some(system) = system.as_object_mut() {
            if system.get(field).is_none_or(|v| v.is_null()) {
                system.insert(field.to_string(), serde_json::Value::String(answer.clone()));
                changed = true;
            }
        }
    }
    if !changed {
        return Ok(raw.to_string());
    }
    Ok(serde_json::to_string_pretty(&doc)? + "\n")
}

/// Every time zone this machine knows, `UTC` included.
fn timezones() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/usr/share/zoneinfo/tzdata.zi") else { return Vec::new() };
    let mut zones: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("Z "))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect();
    zones.push("UTC".to_string());
    zones.sort();
    zones.dedup();
    zones
}

/// Every UTF-8 locale this machine can generate.
fn locales() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/usr/share/i18n/SUPPORTED") else { return Vec::new() };
    text.lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let (name, charset) = (words.next()?, words.next()?);
            (charset == "UTF-8").then(|| name.to_string())
        })
        .collect()
}

/// Every XKB keyboard layout this machine has, by code (`us`, `gb`, `de`).
fn keyboard_layouts() -> Vec<String> {
    let Ok(text) = std::fs::read_to_string("/usr/share/X11/xkb/rules/base.lst") else { return Vec::new() };
    text.lines()
        .skip_while(|l| l.trim() != "! layout")
        .skip(1)
        .take_while(|l| !l.starts_with('!'))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect()
}

/// The rules a survey's structure must follow, beyond each question's own:
/// ids are unique; a `section`'s questions are consecutive; a `when` names
/// only earlier questions, each with a value that question accepts (which
/// catches a misspelt option).
pub fn check_survey(questions: &[Question]) -> Result<()> {
    let mut seen_sections: Vec<&str> = Vec::new();
    let mut current: Option<&str> = None;
    for (i, q) in questions.iter().enumerate() {
        if questions[..i].iter().any(|o| o.id == q.id) {
            bail!("the survey asks `{}` twice", q.id);
        }
        if is_standard(&q.id) {
            bail!("`{}`: ids starting with `system.` are the questions every install asks; set `system` in the manifest instead", q.id);
        }
        if let Some(o) = q.options.iter().find(|o| q.qtype == "multiselect" && o.contains(char::is_whitespace)) {
            bail!("`{}`: an option of a multiselect can't have a space in it (`{o}`), since the picked ones are joined with spaces", q.id);
        }
        let section = q.section.as_deref();
        if section != current {
            if let Some(title) = section {
                if seen_sections.contains(&title) {
                    bail!("section `{title}` is split: keep its questions together (at `{}`)", q.id);
                }
                seen_sections.push(title);
            }
            current = section;
        }
        let earlier = |id: &str| questions[..i].iter().find(|o| o.id == id);
        match &q.when {
            None => {}
            Some(Condition::Match(map)) => {
                for (key, want) in map {
                    let Some(dep) = earlier(key) else {
                        bail!("`{}` is asked `when` `{key}` matches, but `{key}` isn't an earlier question", q.id);
                    };
                    let wants = match want {
                        serde_json::Value::Array(items) => items.clone(),
                        other => vec![other.clone()],
                    };
                    for w in wants {
                        let w = value_to_string(&w);
                        validate(dep, &w).map_err(|e| {
                            anyhow::anyhow!("`{}`'s `when` wants `{key}` to be `{w}`, which it can't be: {e}", q.id)
                        })?;
                    }
                }
            }
            Some(Condition::Expr(expr)) => {
                let key = expr.split(['=', '!']).next().unwrap_or("").trim();
                if earlier(key).is_none() {
                    bail!("`{}` is asked `when` `{expr}`, but `{key}` isn't an earlier question", q.id);
                }
            }
        }
    }
    Ok(())
}

/// The types a question can have. `scale`, for `display.scale`, is asked as text is.
const TYPES: [&str; 9] = ["text", "secret", "boolean", "select", "multiselect", "number", "path", "color", "scale"];

/// A question of a type that doesn't exist is asked as text, so nobody notices.
/// Only for `verify`: a system can have one in the manifest it was set up with, and
/// that has to stay of use.
pub fn check_types(questions: &[Question]) -> Result<()> {
    if let Some(q) = questions.iter().find(|q| !TYPES.contains(&q.qtype.as_str())) {
        bail!("`{}`: there's no question type `{}`. The types are {}", q.id, q.qtype, TYPES.join(", "));
    }
    Ok(())
}

/// A run of consecutive questions under one heading. `title` is `None` for
/// questions with no `section`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Section<'a> {
    pub title: Option<&'a str>,
    pub questions: Vec<&'a Question>,
}

/// The survey grouped for display: each run of consecutive questions with the
/// same `section` under its heading, in the manifest's order.
pub fn sections(questions: &[Question]) -> Vec<Section<'_>> {
    let mut out: Vec<Section<'_>> = Vec::new();
    for q in questions {
        match out.last_mut() {
            Some(last) if last.title == q.section.as_deref() => last.questions.push(q),
            _ => out.push(Section { title: q.section.as_deref(), questions: vec![q] }),
        }
    }
    out
}

/// Which questions are asked, given the answers so far: one flag per
/// question, in order. A front-end shows the asked ones and hides the rest,
/// recomputing as answers change. A question's answer counts only while it's
/// asked; otherwise its default does.
pub fn asked(questions: &[Question], answers: &serde_json::Map<String, serde_json::Value>) -> Vec<bool> {
    let mut so_far: HashMap<String, String> = HashMap::new();
    questions
        .iter()
        .map(|q| {
            let shown = when_holds(q, questions, &so_far);
            let given = if shown { answers.get(&q.id) } else { None };
            let value = given.or(q.default.as_ref()).map(value_to_string).unwrap_or_default();
            so_far.insert(q.id.clone(), value);
            shown
        })
        .collect()
}

/// Whether `q`'s `when` holds, given the earlier answers in `so_far`: the
/// same test as every other `when` (`Condition::holds`).
fn when_holds(q: &Question, questions: &[Question], so_far: &HashMap<String, String>) -> bool {
    let Some(when) = &q.when else { return true };
    let mut facts = Facts::default();
    facts.overlay(so_far.iter().map(|(k, v)| (k.clone(), v.clone())));
    facts.mark_lists(questions.iter().filter(|o| o.qtype == "multiselect").map(|o| o.id.clone()));
    when.holds(&facts)
}

/// Check one answer by its question's rules, as a front-end does while the
/// person fills a row in. `None` means it's fine; otherwise what's wrong, as
/// a person would read it. [`check_answers`] checks a whole survey.
pub fn check_answer(question: &Question, answer: &serde_json::Value) -> Option<String> {
    validate(question, &value_to_string(answer)).err().map(|e| e.to_string())
}

/// One answer that an install would reject.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct AnswerProblem {
    /// The question's id.
    pub id: String,
    /// What's wrong, as a person would read it: "must be at most 65535".
    pub message: String,
}

/// Check answers the way an install will, without installing: every given
/// answer against its question's rules, every required question that has
/// neither an answer nor a default, and every answer to a question the survey
/// doesn't have (an install would silently ignore it). Questions that aren't
/// asked (their `when` doesn't hold) are skipped, answers to them included.
/// Empty means an install would accept them.
pub fn check_answers(
    questions: &[Question],
    answers: &serde_json::Map<String, serde_json::Value>,
) -> Vec<AnswerProblem> {
    let mut problems = Vec::new();
    for (q, shown) in questions.iter().zip(asked(questions, answers)) {
        if !shown {
            continue;
        }
        let problem = match answers.get(&q.id) {
            Some(v) if q.required && value_to_string(v).is_empty() => Some("this one is required".to_string()),
            Some(v) => validate(q, &value_to_string(v)).err().map(|e| e.to_string()),
            None if q.required && q.default.is_none() => Some("this one is required".to_string()),
            None => None,
        };
        if let Some(message) = problem {
            problems.push(AnswerProblem { id: q.id.clone(), message });
        }
    }
    for id in answers.keys() {
        if !questions.iter().any(|q| &q.id == id) {
            problems.push(AnswerProblem { id: id.clone(), message: "the survey has no such question".to_string() });
        }
    }
    problems
}

/// Replace every `{{id}}` in the raw manifest with its (JSON-escaped) answer.
///
/// In one pass, so what someone typed is never itself taken for a token.
pub fn substitute(raw: &str, answers: &Answers) -> String {
    put_in(raw, |id| answers.values.get(id))
}

/// [`substitute`] what's so on this machine only, and leave the answers' `{{id}}`s.
pub(crate) fn substitute_machine(raw: &str, answers: &Answers) -> String {
    put_in(raw, |id| answers.values.get(id).filter(|_| answers.machine.contains(id)))
}

fn put_in<'a>(raw: &str, value: impl Fn(&str) -> Option<&'a String>) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(at) = rest.find("{{") {
        let (before, token) = rest.split_at(at);
        out.push_str(before);
        let known = token[2..].split_once("}}").and_then(|(id, after)| Some((value(id)?, after)));
        match known {
            Some((val, after)) => {
                out.push_str(&json_escape_inner(val));
                rest = after;
            }
            // Not one of ours. The next brace may still start one (`{{{user}}`).
            None => {
                out.push('{');
                rest = &token[1..];
            }
        }
    }
    out + rest
}

/// Packages contributed by conditions that hold given the answers.
pub fn conditional_packages(conds: &[ConditionalPackages], answers: &Answers) -> Vec<String> {
    let facts = answers.facts();
    let mut out = Vec::new();
    for c in conds {
        if Condition::Expr(c.condition.clone()).holds(&facts) {
            out.extend(c.packages.iter().cloned());
        }
    }
    out
}

fn prompt(q: &Question) -> Result<String> {
    let hint = match q.qtype.as_str() {
        "boolean" => " [true/false]".to_string(),
        "select" | "multiselect" => format!(" [{}]", q.options.join("/")),
        _ => String::new(),
    };
    print!("{}{hint}: ", q.label);
    std::io::stdout().flush().ok();
    let mut line = String::new();
    // read_line returning 0 means EOF — bail rather than loop forever on a
    // closed stdin (a required question with no more input).
    if std::io::stdin().read_line(&mut line)? == 0 {
        bail!("input closed before `{}` was answered", q.id);
    }
    Ok(line.trim().to_string())
}

/// Prompt until the answer validates (or is an accepted empty for an optional
/// question). Re-prompts with the reason on invalid input.
pub(crate) fn prompt_valid(q: &Question) -> Result<String> {
    loop {
        let a = prompt(q)?;
        if a.is_empty() {
            if q.required {
                println!("  · this one is required — please enter a value");
                continue;
            }
            return Ok(a);
        }
        match validate(q, &a) {
            Ok(()) => return Ok(a),
            Err(e) => println!("  · {e}"),
        }
    }
}

/// Check an answer against the question's declared validation — type, `min`/
/// `max` (numeric range or text length), `options` (enum) and `pattern`
/// (anchored regex). An empty answer to an optional question is fine.
fn validate(q: &Question, answer: &str) -> Result<()> {
    if answer.is_empty() {
        return Ok(());
    }
    match q.qtype.as_str() {
        "number" => {
            let n: f64 = answer
                .parse()
                .map_err(|_| anyhow::anyhow!("`{answer}` is not a number"))?;
            if let Some(min) = q.min {
                if n < min {
                    bail!("must be at least {min}");
                }
            }
            if let Some(max) = q.max {
                if n > max {
                    bail!("must be at most {max}");
                }
            }
        }
        "boolean" => {
            if answer != "true" && answer != "false" {
                bail!("`{answer}` must be true or false");
            }
        }
        "select" => enum_check(q, answer)?,
        "multiselect" => {
            for item in answer.split_whitespace() {
                enum_check(q, item)?;
            }
        }
        _ => {
            // text / secret / path / color — bound the length.
            let len = answer.chars().count() as f64;
            if let Some(min) = q.min {
                if len < min {
                    bail!("must be at least {} character(s)", min as u64);
                }
            }
            if let Some(max) = q.max {
                if len > max {
                    bail!("must be at most {} character(s)", max as u64);
                }
            }
        }
    }
    if let Some(pat) = &q.pattern {
        let re = regex::Regex::new(&format!("^(?:{pat})$"))
            .map_err(|e| anyhow::anyhow!("invalid pattern for `{}`: {e}", q.id))?;
        if !re.is_match(answer) {
            bail!("doesn't match the required format ({pat})");
        }
    }
    Ok(())
}

fn enum_check(q: &Question, item: &str) -> Result<()> {
    if !q.options.is_empty() && !q.options.iter().any(|o| o == item) {
        bail!("`{item}` must be one of: {}", q.options.join(", "));
    }
    Ok(())
}

/// Render a JSON value as the string to inject (bool/number → bare literal,
/// string → its text, array → space-joined).
pub(crate) fn value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Array(a) => a
            .iter()
            .map(value_to_string)
            .collect::<Vec<_>>()
            .join(" "),
        serde_json::Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Escape a value for substitution *inside* an existing JSON context. Plain
/// numbers/booleans pass through unchanged; strings get quotes/backslashes
/// escaped so they stay valid JSON.
fn json_escape_inner(s: &str) -> String {
    let quoted = serde_json::Value::String(s.to_string()).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::ConditionalPackages;

    #[test]
    fn user_is_the_first_user_unless_the_manifest_says_otherwise() {
        let none = serde_json::Map::new();
        let hook = |raw: &str| {
            let m: serde_json::Value = serde_json::from_str(&render(raw, &none).unwrap()).unwrap();
            m["post_install"][0].as_str().unwrap().to_string()
        };
        assert_eq!(hook(r#"{"users":[{"name":"ada"},{"name":"root"}],"post_install":["sudo -u {{user}} x"]}"#), "sudo -u ada x");
        // The name can be an answer or a variable.
        assert_eq!(
            hook(r#"{"variables":{"login":"bob"},"users":[{"name":"{{login}}"}],"post_install":["{{user}}"]}"#),
            "bob"
        );
        // A manifest that already uses the id for something keeps its meaning.
        assert_eq!(hook(r#"{"variables":{"user":"mine"},"users":[{"name":"ada"}],"post_install":["{{user}}"]}"#), "mine");
    }

    #[test]
    fn variables_fill_substitution_tokens() {
        let raw = r##"{"schema_version":"1.0.0",
            "variables":{"accent":"#ff5d5d","username":"matt"},
            "meta":{"name":"{{username}}'s rice"},
            "files":[{"path":"~/.config/x","content":"color={{accent}}"}]}"##;
        let ans = answer(raw, &Default::default(), false).unwrap();
        let out = substitute(raw, &ans);
        assert!(out.contains("matt's rice"), "{out}");
        assert!(out.contains("color=#ff5d5d"), "{out}");
        assert!(!out.contains("{{accent}}") && !out.contains("{{username}}"));
        // The substituted manifest still parses.
        assert!(crate::manifest::Manifest::from_str(&out).is_ok());
    }

    #[test]
    fn survey_answer_overrides_like_named_variable() {
        // variable user=matt, but a survey default resolves the same id — the
        // survey answer (interactive/default) wins over the static variable.
        let raw = r#"{"schema_version":"1.0.0",
            "variables":{"user":"matt"},
            "survey":[{"id":"user","type":"text","label":"User","default":"alice"}]}"#;
        let ans = answer(raw, &Default::default(), false).unwrap();
        assert_eq!(substitute("{{user}}", &ans), "alice");
    }

    #[test]
    fn variables_drive_conditional_packages() {
        // A variable can gate conditional packages just like a survey answer.
        let raw = r#"{"schema_version":"1.0.0","variables":{"gpu":"nvidia"}}"#;
        let ans = answer(raw, &Default::default(), false).unwrap();
        let conds = vec![ConditionalPackages {
            condition: "gpu == nvidia".into(),
            packages: vec!["nvidia-dkms".into()],
        }];
        assert_eq!(conditional_packages(&conds, &ans), vec!["nvidia-dkms".to_string()]);
    }

    #[test]
    fn number_and_bool_variables_inject_as_bare_literals() {
        let raw = r#"{"schema_version":"1.0.0","variables":{"gaps":8,"blur":true}}"#;
        let ans = answer(raw, &Default::default(), false).unwrap();
        // Bare (unquoted) in a JSON numeric/boolean slot.
        assert_eq!(substitute(r#"{"n":{{gaps}},"b":{{blur}}}"#, &ans), r#"{"n":8,"b":true}"#);
    }

    #[test]
    fn no_variables_block_is_fine() {
        let ans = answer(r#"{"schema_version":"1.0.0"}"#, &Default::default(), false).unwrap();
        assert_eq!(substitute("nothing to do", &ans), "nothing to do");
    }

    fn q(json: &str) -> Question {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn number_range_is_enforced() {
        let port = q(r#"{"id":"port","type":"number","label":"Port","min":1,"max":65535}"#);
        assert!(validate(&port, "8080").is_ok());
        assert!(validate(&port, "0").is_err());
        assert!(validate(&port, "70000").is_err());
        assert!(validate(&port, "notnum").is_err());
    }

    #[test]
    fn text_length_and_pattern_are_enforced() {
        let user = q(r#"{"id":"user","type":"text","label":"User","min":2,"max":32,"pattern":"[a-z_][a-z0-9_-]*"}"#);
        assert!(validate(&user, "matt").is_ok());
        assert!(validate(&user, "a").is_err()); // too short
        assert!(validate(&user, "1bad").is_err()); // pattern (must start lowercase/_)
        assert!(validate(&user, "has space").is_err()); // anchored: space not allowed
    }

    #[test]
    fn select_answer_must_be_an_option() {
        let de = q(r#"{"id":"de","type":"select","label":"DE","options":["gnome","plasma","niri"]}"#);
        assert!(validate(&de, "plasma").is_ok());
        assert!(validate(&de, "xfce").is_err());
        let multi = q(r#"{"id":"apps","type":"multiselect","label":"Apps","options":["firefox","kitty"]}"#);
        assert!(validate(&multi, "firefox kitty").is_ok());
        assert!(validate(&multi, "firefox chrome").is_err());
    }

    #[test]
    fn empty_optional_answer_skips_validation() {
        let opt = q(r#"{"id":"x","type":"text","label":"X","min":5}"#);
        assert!(validate(&opt, "").is_ok());
    }

    #[test]
    fn collect_rejects_an_invalid_default() {
        // A default that violates its own validation fails fast at load time.
        let raw = r#"{"schema_version":"1.0.0","survey":[
            {"id":"port","type":"number","label":"Port","default":99999,"max":65535}]}"#;
        assert!(answer(raw, &Default::default(), false).is_err());
    }

    fn survey(json: &str) -> Vec<Question> {
        serde_json::from_str(json).unwrap()
    }

    fn answers(json: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_str(json).unwrap()
    }

    const GAMING: &str = r#"[
        {"id":"name","type":"text","label":"Name"},
        {"id":"gaming","type":"boolean","label":"Gaming?","section":"Extras","default":false},
        {"id":"launcher","type":"select","label":"Launcher","section":"Extras","options":["steam","lutris"],
         "required":true,"when":{"gaming":true}},
        {"id":"extras","type":"multiselect","label":"Extras","section":"Extras","options":["obs","discord"]},
        {"id":"obs_scene","type":"text","label":"Scene","section":"Extras","when":{"extras":"obs"}},
        {"id":"theme","type":"select","label":"Theme","section":"Look","options":["dark","light"],
         "when":{"launcher":["steam","lutris"]}}
    ]"#;

    #[test]
    fn sections_are_runs_in_order() {
        let qs = survey(GAMING);
        let got: Vec<(Option<&str>, usize)> = sections(&qs).iter().map(|s| (s.title, s.questions.len())).collect();
        assert_eq!(got, vec![(None, 1), (Some("Extras"), 4), (Some("Look"), 1)]);
    }

    #[test]
    fn questions_are_asked_when_earlier_answers_match() {
        let qs = survey(GAMING);
        // Defaults only: gaming is false, so the launcher (and the theme,
        // which depends on it) aren't asked.
        assert_eq!(asked(&qs, &answers("{}")), [true, true, false, true, false, false]);
        assert_eq!(
            asked(&qs, &answers(r#"{"gaming":true,"launcher":"steam","extras":["obs"]}"#)),
            [true, true, true, true, true, true]
        );
        // A launcher answer counts only while the launcher is asked.
        assert!(!asked(&qs, &answers(r#"{"gaming":false,"launcher":"steam"}"#))[5]);
    }

    #[test]
    fn answers_to_questions_not_asked_are_ignored() {
        let qs = survey(GAMING);
        // The launcher is required, but not asked here, so not missing; its
        // stale answer isn't checked either.
        assert!(check_answers(&qs, &answers(r#"{"gaming":false,"launcher":"origin"}"#)).is_empty());
        let p = check_answers(&qs, &answers(r#"{"gaming":true}"#));
        assert_eq!(p, vec![AnswerProblem { id: "launcher".into(), message: "this one is required".into() }]);
    }

    #[test]
    fn a_survey_breaking_the_layout_rules_is_an_error() {
        let bad = [
            (r#"[{"id":"a","type":"text","label":"A"},{"id":"a","type":"text","label":"A"}]"#, "twice"),
            (r#"[{"id":"a","type":"text","label":"A","section":"X"},{"id":"b","type":"text","label":"B","section":"Y"},
                {"id":"c","type":"text","label":"C","section":"X"}]"#, "is split"),
            (r#"[{"id":"a","type":"text","label":"A","when":{"b":"x"}},{"id":"b","type":"text","label":"B"}]"#, "isn't an earlier question"),
            (r#"[{"id":"a","type":"select","label":"A","options":["x","y"]},
                {"id":"b","type":"text","label":"B","when":{"a":"z"}}]"#, "which it can't be"),
            (r#"[{"id":"a","type":"boolean","label":"A"},{"id":"b","type":"text","label":"B","when":"c == true"}]"#, "isn't an earlier question"),
        ];
        for (json, why) in bad {
            let err = check_survey(&survey(json)).unwrap_err().to_string();
            assert!(err.contains(why), "{json}: {err}");
        }
        assert!(check_survey(&survey(GAMING)).is_ok());
    }

    #[test]
    fn a_type_that_does_not_exist_is_told() {
        let err = check_types(&survey(r#"[{"id":"laptop","type":"bool","label":"A laptop?"}]"#)).unwrap_err().to_string();
        assert!(err.contains("`laptop`") && err.contains("`bool`") && err.contains("boolean"), "{err}");
        assert!(check_types(&survey(GAMING)).is_ok());
    }

    #[test]
    fn a_question_not_asked_takes_its_default_when_installing() {
        let raw = r#"{"schema_version":"1.0.0","survey":[
            {"id":"gaming","type":"boolean","label":"Gaming?","default":false},
            {"id":"launcher","type":"select","label":"L","options":["steam","lutris"],"default":"steam",
             "required":true,"when":{"gaming":true}},
            {"id":"fps","type":"number","label":"FPS","required":true,"when":"gaming == true"}]}"#;
        let a = answer(raw, &Default::default(), false).unwrap();
        let got: HashMap<_, _> = a.pairs().collect();
        assert_eq!(got["launcher"], "steam");
        assert_eq!(got["fps"], "");
    }

    #[test]
    fn one_answer_is_checked_on_its_own() {
        let q: Question = serde_json::from_str(r#"{"id":"n","type":"number","label":"N","max":10}"#).unwrap();
        assert_eq!(check_answer(&q, &serde_json::json!(5)), None);
        assert_eq!(check_answer(&q, &serde_json::json!(50)).as_deref(), Some("must be at most 10"));
    }

    #[test]
    fn every_install_asks_what_the_manifest_leaves_unset() {
        let raw = r#"{"schema_version":"1.0.0","system":{"timezone":"Europe/Dublin"},
            "survey":[{"id":"name","type":"text","label":"Name"}]}"#;
        let ids: Vec<String> = questions(raw).unwrap().into_iter().map(|q| q.id).collect();
        assert_eq!(ids, ["name", "system.locale", "system.keyboard"]);
        let bad = r#"{"schema_version":"1.0.0","survey":[{"id":"system.locale","type":"text","label":"L"}]}"#;
        assert!(questions(bad).is_err());
    }

    #[test]
    fn standard_answers_go_into_system_and_no_answer_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("manifest-standard-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = r#"{"schema_version":"1.0.0","system":{"locale":"de_DE.UTF-8"}}"#;
        // No answers: nothing is filled in, defaults or not.
        let none = answer(raw, &Default::default(), false).unwrap();
        assert_eq!(fill_standard(raw, &none).unwrap(), raw);

        let file = dir.join("a.json");
        std::fs::write(&file, r#"{"system.timezone":"UTC","system.keyboard":"us"}"#).unwrap();
        let some = answer(raw, &read_answers(&file).unwrap(), false).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let filled: serde_json::Value = serde_json::from_str(&fill_standard(raw, &some).unwrap()).unwrap();
        assert_eq!(filled["system"], serde_json::json!({"locale":"de_DE.UTF-8","timezone":"UTC","keyboard":"us"}));
    }

    #[test]
    fn render_fills_in_what_an_install_would() {
        let raw = r#"{"schema_version":"1.0.0","system":{"hostname":"{{name}}"},
            "survey":[{"id":"name","type":"text","label":"Name","required":true}]}"#;
        let answers = serde_json::json!({"name": "box", "system.timezone": "UTC"});
        let out: serde_json::Value = serde_json::from_str(&render(raw, answers.as_object().unwrap()).unwrap()).unwrap();
        assert_eq!(out["system"]["hostname"], "box");
        assert_eq!(out["system"]["timezone"], "UTC");
        assert!(render(raw, &serde_json::Map::new()).unwrap_err().to_string().contains("required"));
    }

    #[test]
    fn the_keyboard_token_is_the_systems_layout() {
        let token = |raw: &str, answers: serde_json::Value| {
            substitute("{{keyboard}}", &answer(raw, answers.as_object().unwrap(), false).unwrap())
        };
        let picked = serde_json::json!({"system.keyboard": "gb"});
        assert_eq!(token(r#"{"system":{"keyboard":"de"}}"#, serde_json::json!({})), "de");
        // Picked in the installer, where the manifest leaves it open...
        assert_eq!(token("{}", picked.clone()), "gb");
        // ...and not where it doesn't.
        assert_eq!(token(r#"{"system":{"keyboard":"de"}}"#, picked), "de");
        assert_eq!(token(r#"{"system":{"keyboard":"{{kb}}"},"variables":{"kb":"fr"}}"#, serde_json::json!({})), "fr");
        // Nobody said: whatever this machine has, never an empty layout.
        assert!(!token("{}", serde_json::json!({})).is_empty());
    }
}
