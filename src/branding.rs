//! What the installed system calls itself: `/etc/os-release`, its icon, and the
//! logo fastfetch shows.
//!
//! `/etc/os-release` becomes a file of its own. It normally links to
//! `/usr/lib/os-release`, which belongs to the `filesystem` package, so writing
//! there would last until that package's next upgrade. os-release(5) gives the
//! `/etc` one precedence.
//!
//! Bedrock Linux has a second os-release, its own, which fastfetch reads in
//! place of the usual one. It only exists once a system is converted, which can
//! be after this runs, and `brl update` replaces it. So a small unit copies the
//! declared one over it at each boot; on a system without Bedrock it's skipped.
//! `/etc/bedrock-release`, where Bedrock keeps its version, is left alone.

use crate::exec::Ctx;
use crate::files;
use crate::manifest::{Branding, FileSpec};
use anyhow::{bail, Result};

const OS_RELEASE: &str = "/etc/os-release";
const BEDROCK_OS_RELEASE: &str = "/bedrock/etc/os-release";
const LOGO: &str = "/usr/share/manifest/logo.txt";
const FASTFETCH: &str = "/etc/xdg/fastfetch/config.jsonc";
const UNIT: &str = "manifest-branding.service";

pub fn apply(b: &Branding, ctx: &Ctx) -> Result<()> {
    let content = os_release(b)?;

    // Written beside it, then moved over it: writing to the path itself would
    // follow the link into the package's file.
    let new = format!("{OS_RELEASE}.manifest-new");
    ctx.write_root(&new, &content)?;
    ctx.sudo("chmod", &["644", &new])?;
    ctx.sudo("mv", &["-Tf", &new, OS_RELEASE])?;

    ctx.write_root(&format!("/etc/systemd/system/{UNIT}"), &unit())?;
    ctx.sudo("systemctl", &["enable", UNIT])?;
    name_bedrock(ctx)?;

    if let Some(icon) = &b.icon {
        let inline = icon.trim_start().starts_with('<');
        let spec = |path: String| FileSpec {
            path,
            content: if inline { icon.clone() } else { String::new() },
            source: (!inline).then(|| icon.clone()),
            mode: Some("644".into()),
            owner: None,
            when: None,
        };
        // Where icon themes look, and where direct lookups by name do.
        let id = b.id();
        files::apply(
            &[
                spec(format!("/usr/share/icons/hicolor/scalable/apps/{id}.svg")),
                spec(format!("/usr/share/pixmaps/{id}.svg")),
            ],
            ctx,
        )?;
    }

    if let Some(logo) = &b.logo {
        ctx.write_root(LOGO, &format!("{}\n", logo.trim_end()))?;
        ctx.write_root(FASTFETCH, &fastfetch_config())?;
    }
    println!("  · this system is \"{}\"", b.name);
    Ok(())
}

/// Copy our os-release over Bedrock's, if this is a Bedrock system: what the
/// unit does at boot, but now.
pub fn name_bedrock(ctx: &Ctx) -> Result<()> {
    if ctx.check("test", &["-f", BEDROCK_OS_RELEASE]) {
        ctx.sudo("cp", &[OS_RELEASE, BEDROCK_OS_RELEASE])?;
    }
    Ok(())
}

/// fastfetch's config: our logo, and the lines it shows by default. Those have
/// to be listed, because with a config that has no `modules` it shows none.
fn fastfetch_config() -> String {
    let config = serde_json::json!({
        "logo": { "type": "file", "source": LOGO },
        "modules": [
            "title", "separator", "os", "host", "kernel", "uptime", "packages", "shell", "display", "de", "wm",
            "wmtheme", "theme", "icons", "font", "cursor", "terminal", "terminalfont", "cpu", "gpu", "memory",
            "swap", "disk", "localip", "battery", "poweradapter", "locale", "break", "colors"
        ]
    });
    format!("{config:#}\n")
}

/// Whether an os-release file can hold this, without writing one.
pub fn check(b: &Branding) -> Result<()> {
    os_release(b).map(|_| ())
}

/// The os-release file for `b`.
fn os_release(b: &Branding) -> Result<String> {
    let id = b.id();
    let word = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._-".contains(c))
    };
    if !word(&id) {
        bail!("branding: `{id}` can't be an os-release ID; set `id` using only a-z, 0-9, `.`, `_` and `-`");
    }
    if !b.id_like.split_whitespace().all(word) {
        bail!("branding: `id_like` is a list of os-release IDs separated by spaces, not `{}`", b.id_like);
    }
    let pretty = match &b.version {
        Some(v) => format!("{} {v}", b.name),
        None => b.name.clone(),
    };
    let mut lines = vec![
        ("NAME", Some(b.name.clone())),
        ("PRETTY_NAME", Some(pretty)),
        ("ID", Some(id.clone())),
        ("ID_LIKE", Some(b.id_like.clone()).filter(|s| !s.is_empty())),
        ("VERSION_ID", b.version.clone()),
        // os-release's own word for a system with no versions.
        ("BUILD_ID", b.version.is_none().then(|| "rolling".into())),
        ("HOME_URL", b.home_url.clone()),
        ("SUPPORT_URL", b.support_url.clone()),
    ];
    if b.icon.is_some() {
        lines.push(("LOGO", Some(id)));
    }
    let mut out = String::new();
    for (key, value) in lines {
        let Some(value) = value else { continue };
        if value.chars().any(char::is_control) {
            bail!("branding: the value for {key} has a line break or control character in it");
        }
        out.push_str(&format!("{key}={}\n", quote(&value)));
    }
    Ok(out)
}

/// os-release is read by shells too, so what a shell expands is escaped.
fn quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

fn unit() -> String {
    format!(
        "# Written by manifest: Bedrock's own os-release, which `brl update` replaces.\n\
         [Unit]\n\
         Description=Give Bedrock's os-release this system's name\n\
         ConditionPathExists={BEDROCK_OS_RELEASE}\n\n\
         [Service]\n\
         Type=oneshot\n\
         ExecStart=/usr/bin/cp {OS_RELEASE} {BEDROCK_OS_RELEASE}\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn branding(json: &str) -> Branding {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_name_is_enough() {
        let text = os_release(&branding(r#"{"name":"My OS"}"#)).unwrap();
        assert_eq!(
            text,
            "NAME=\"My OS\"\nPRETTY_NAME=\"My OS\"\nID=\"myos\"\nID_LIKE=\"arch\"\nBUILD_ID=\"rolling\"\n"
        );
    }

    #[test]
    fn a_version_and_an_icon_show_up() {
        let text = os_release(&branding(
            r#"{"name":"My OS","id":"mine","version":"2","icon":"<svg/>","home_url":"https://example.org"}"#,
        ))
        .unwrap();
        for line in ["PRETTY_NAME=\"My OS 2\"", "VERSION_ID=\"2\"", "LOGO=\"mine\"", "HOME_URL=\"https://example.org\""] {
            assert!(text.lines().any(|l| l == line), "{line} missing from:\n{text}");
        }
        assert!(!text.contains("BUILD_ID"));
    }

    #[test]
    fn values_cant_run_or_add_lines() {
        assert_eq!(quote(r#"a"b$(c)`d`\"#), r#""a\"b\$(c)\`d\`\\""#);
        assert!(os_release(&branding(r#"{"name":"x\nID=arch"}"#)).is_err());
        assert!(os_release(&branding(r#"{"name":"x","id":"../x"}"#)).is_err());
        assert!(os_release(&branding(r#"{"name":"!!"}"#)).is_err());
    }

    #[test]
    fn fastfetch_keeps_its_lines() {
        let config: serde_json::Value = serde_json::from_str(&fastfetch_config()).unwrap();
        assert_eq!(config["logo"]["source"], LOGO);
        assert!(config["modules"].as_array().unwrap().iter().any(|m| m == "os"));
    }

    #[test]
    fn a_dry_run_changes_nothing() {
        apply(&branding(r#"{"name":"My OS","logo":"{ }","icon":"<svg/>"}"#), &Ctx::new(true)).unwrap();
    }
}
