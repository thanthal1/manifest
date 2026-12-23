//! Default applications and MIME associations.
//!
//! Instead of running `xdg-settings`/`xdg-mime` inside a login session, write the
//! freedesktop `mimeapps.list` file directly for the manifest's primary user.

use crate::exec::Ctx;
use crate::manifest::Defaults;
use anyhow::Result;
use std::collections::BTreeMap;

impl Defaults {
    /// Each kind of default, with the MIME types it stands for: the formats
    /// people meet, since `mimeapps.list` has no wildcards.
    pub fn kinds(&self) -> [(&Option<String>, &'static [&'static str]); 8] {
        [
            (
                &self.browser,
                &[
                    "text/html",
                    "x-scheme-handler/http",
                    "x-scheme-handler/https",
                    "x-scheme-handler/about",
                    "x-scheme-handler/unknown",
                ],
            ),
            (&self.files, &["inode/directory"]),
            (
                &self.images,
                &[
                    "image/png", "image/jpeg", "image/gif", "image/webp", "image/avif", "image/heic", "image/jxl",
                    "image/bmp", "image/tiff", "image/svg+xml",
                ],
            ),
            (
                &self.video,
                &[
                    "video/mp4", "video/x-matroska", "video/webm", "video/quicktime", "video/x-msvideo", "video/mpeg",
                    "video/ogg",
                ],
            ),
            (
                &self.audio,
                &["audio/mpeg", "audio/flac", "audio/ogg", "audio/x-wav", "audio/mp4", "audio/aac", "audio/x-opus+ogg"],
            ),
            (&self.pdf, &["application/pdf"]),
            (
                &self.text,
                &["text/plain", "text/markdown", "text/x-log", "text/csv", "application/json", "application/x-shellscript"],
            ),
            (
                &self.archives,
                &[
                    "application/zip", "application/x-7z-compressed", "application/vnd.rar", "application/x-tar",
                    "application/x-compressed-tar", "application/x-xz-compressed-tar", "application/x-zstd-compressed-tar",
                ],
            ),
        ]
    }
}

pub fn apply(defaults: &Defaults, primary_user: Option<&str>, ctx: &Ctx) -> Result<()> {
    if defaults.is_empty() {
        return Ok(());
    }

    let content = mimeapps_list(defaults);
    match primary_user {
        Some(user) => {
            let path = format!("/home/{user}/.config/mimeapps.list");
            ctx.write_root(&path, &content)?;
            ctx.sudo(
                "chown",
                &[
                    "-R",
                    &format!("{user}:{user}"),
                    &format!("/home/{user}/.config"),
                ],
            )?;
        }
        None => {
            let home = if ctx.dry_run {
                "$HOME".to_string()
            } else {
                std::env::var("HOME").unwrap_or_else(|_| "/root".to_string())
            };
            ctx.write_user(&format!("{home}/.config/mimeapps.list"), &content)?;
        }
    }
    Ok(())
}

fn mimeapps_list(defaults: &Defaults) -> String {
    let mut entries = BTreeMap::new();
    for (app, mimes) in defaults.kinds() {
        let Some(app) = app.as_ref().filter(|a| !a.trim().is_empty()) else { continue };
        entries.extend(mimes.iter().map(|m| (m.to_string(), app.clone())));
    }
    for (mime, app) in &defaults.mime {
        if !mime.trim().is_empty() && !app.trim().is_empty() {
            entries.insert(mime.clone(), app.clone());
        }
    }

    let mut out = String::from("# Managed by Manifest OS\n[Default Applications]\n");
    for (mime, app) in entries {
        out.push_str(&mime);
        out.push('=');
        out.push_str(&app);
        out.push_str(";\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_expands_to_standard_handlers() {
        let d = Defaults {
            browser: Some("firefox.desktop".into()),
            images: Some("org.gnome.Loupe.desktop".into()),
            ..Default::default()
        };
        let out = mimeapps_list(&d);
        assert!(out.contains("text/html=firefox.desktop;\n"));
        assert!(out.contains("image/webp=org.gnome.Loupe.desktop;\n"));
        assert!(!out.contains("application/pdf"), "only what was chosen");
        assert!(out.contains("x-scheme-handler/http=firefox.desktop;\n"));
        assert!(out.contains("x-scheme-handler/https=firefox.desktop;\n"));
    }

    #[test]
    fn explicit_mime_overrides_browser_default() {
        let mut mime = BTreeMap::new();
        mime.insert("text/html".into(), "org.gnome.Epiphany.desktop".into());
        let d = Defaults {
            browser: Some("firefox.desktop".into()),
            mime,
            ..Default::default()
        };
        let out = mimeapps_list(&d);
        assert!(out.contains("text/html=org.gnome.Epiphany.desktop;\n"));
        assert!(!out.contains("text/html=firefox.desktop;\n"));
    }
}
