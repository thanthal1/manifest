//! What a manifest builds, as a front-end shows it before anything is
//! installed: its name and description, desktop, kernel, strata, how many
//! packages, and the survey questions it will ask.
//!
//! Front-ends (Manifest OS's installer, a catalog page) use this instead of
//! reading manifests themselves, so they always agree with what an install
//! will do. `manifest describe` prints the same thing as JSON.

use crate::manifest::{Manifest, Question};
use anyhow::Result;
use serde::Serialize;

/// A manifest at a glance.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub name: String,
    pub description: String,
    pub author: String,
    pub version: String,
    pub tags: Vec<String>,
    /// The desktop, if the manifest sets one up.
    pub desktop: Option<Desktop>,
    /// The display manager, if one is named (otherwise the desktop's default).
    pub display_manager: Option<String>,
    /// The kernel package; `None` means the default kernel.
    pub kernel: Option<String>,
    /// The computer's name, if the manifest sets a fixed one (not a
    /// `{{token}}` the survey fills in).
    pub hostname: Option<String>,
    /// How many packages the manifest lists itself. Desktop and kernel
    /// packages come on top.
    pub packages: usize,
    /// Foreign-distro strata, by name and distro.
    pub strata: Vec<Stratum>,
    /// Which optional app platforms it sets up.
    pub android: bool,
    pub windows: bool,
    pub flatpak: bool,
    /// What to tell the person before they install it. See [`crate::advice`].
    pub warnings: Vec<String>,
    /// How it does on each base a system can be built on, those it can't be
    /// installed on included, with why. See [`crate::port`].
    pub bases: Vec<crate::port::Fit>,
    /// The survey questions an install will ask, in order: the manifest's
    /// own, then the ones every install asks that it leaves unset
    /// (`system.timezone`, `system.locale`, `system.keyboard`).
    pub survey: Vec<Question>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Desktop {
    /// The manifest's `desktop` key, e.g. `niri`.
    pub key: String,
    /// Its display name from the engine's catalog, e.g. `Niri`, or the key
    /// itself if the catalog doesn't know it.
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stratum {
    pub name: String,
    pub distro: String,
}

/// Summarise a raw manifest. Plugin blocks are expanded first, the same way
/// `manifest verify` and an install read it, so the package count includes
/// what plugins add and an unknown plugin block is an error here too.
pub fn summary(raw: &str) -> Result<Summary> {
    let expanded = crate::plugins::expand(raw)?;
    let m = Manifest::from_str(&expanded)?;
    let mut s = summarise(&m);
    // The questions an install asks: the manifest's own, checked, and the
    // ones every install asks that it leaves unset.
    s.survey = crate::survey::questions(&expanded)?;
    s.bases = crate::port::fits(raw);
    Ok(s)
}

fn summarise(m: &Manifest) -> Summary {
    Summary {
        name: m.meta.name.clone(),
        description: m.meta.description.clone(),
        author: m.meta.author.clone(),
        version: m.meta.version.clone(),
        tags: m.meta.tags.clone(),
        desktop: m.desktop.as_ref().map(|key| Desktop {
            key: key.clone(),
            name: crate::desktop::recipe(key).map(|r| r.display_name.to_string()).unwrap_or_else(|| key.clone()),
        }),
        display_manager: m.display_manager.clone(),
        kernel: m.system.kernel.clone(),
        hostname: m.system.hostname.clone().filter(|h| !h.contains("{{") && !h.trim().is_empty()),
        packages: m.packages.len(),
        // Those its packages need too, unless one of them can't be placed.
        strata: crate::placement::strata(m)
            .unwrap_or_else(|_| m.strata.clone())
            .into_iter()
            .map(|s| Stratum { name: s.name, distro: s.distro })
            .collect(),
        android: m.android.is_some(),
        windows: m.windows.is_some(),
        flatpak: m.flatpak.is_some(),
        warnings: crate::advice::warnings(m),
        bases: Vec::new(),
        survey: m.survey.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarises_what_a_manifest_builds() {
        let raw = r#"{
            "schema_version": "1.0.0",
            "meta": { "name": "demo", "description": "A demo.", "tags": ["test"] },
            "desktop": "niri",
            "packages": ["htop", "git"],
            "strata": [{ "name": "debian", "distro": "debian" }],
            "survey": [{ "id": "tz", "type": "text", "label": "Time zone", "default": "UTC" }]
        }"#;
        let s = summary(raw).unwrap();
        assert_eq!(s.name, "demo");
        assert_eq!(s.desktop.as_ref().unwrap().name, "Niri");
        assert_eq!(s.packages, 2);
        assert_eq!(s.strata[0].distro, "debian");
        assert!(!s.android && !s.windows);
        assert_eq!(s.survey[0].id, "tz");
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["survey"][0]["type"], "text");
    }

    #[test]
    fn answers_are_checked_by_the_install_rules() {
        use crate::survey::check_answers;
        let qs = crate::survey::questions(
            r#"{"survey":[
                {"id":"port","type":"number","label":"Port","min":1,"max":65535},
                {"id":"name","type":"text","label":"Name","required":true},
                {"id":"tz","type":"text","label":"Zone","required":true,"default":"UTC"},
                {"id":"auto","type":"boolean","label":"Autologin"},
                {"id":"de","type":"select","label":"DE","options":["gnome","niri"]}
            ]}"#,
        )
        .unwrap();
        let answers = serde_json::json!({ "port": 99999, "auto": "yes", "de": "kde", "typo": 1 });
        let problems = check_answers(&qs, answers.as_object().unwrap());
        let ids: Vec<&str> = problems.iter().map(|p| p.id.as_str()).collect();
        // `tz` is required but has a default, so it's fine unanswered.
        assert_eq!(ids, ["port", "name", "auto", "de", "typo"]);
        assert_eq!(problems[0].message, "must be at most 65535");

        let good = serde_json::json!({ "port": 8080, "name": "ada", "auto": true, "de": "niri" });
        assert!(check_answers(&qs, good.as_object().unwrap()).is_empty());
    }
}
