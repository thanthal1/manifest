//! Which distribution each package comes from.
//!
//! `"htop"` is the host's. `"debian:htop"` is Debian's: it goes into the stratum
//! called `debian`, or the declared one of that distro, or one made for it. That
//! works wherever a manifest lists packages, conditions included, since it's
//! part of the name. No distro the engine knows has a `:` in the names pacman
//! takes, and only the first counts (`debian:libc6:i386`).
//!
//! The manifest itself is left as it was written: what a diff, the history or a
//! front-end shows is what someone put there.

use crate::base::Base;
use crate::manifest::{Manifest, Stratum};
use crate::strata;
use anyhow::{bail, Result};

/// The distribution `packages` without a prefix come from, on this system.
pub fn host() -> &'static str {
    Base::here().key()
}

/// The manifest's own packages that the host's package manager installs.
pub fn on_host(manifest: &Manifest) -> Vec<String> {
    manifest
        .packages
        .iter()
        .filter_map(|p| match p.split_once(':') {
            None => Some(p.clone()),
            Some((from, name)) if is_host(manifest, from) => Some(name.trim().to_string()),
            Some(_) => None,
        })
        .collect()
}

fn is_host(manifest: &Manifest, from: &str) -> bool {
    same(from, manifest.base.distro.key()) && !manifest.strata.iter().any(|s| same(&s.name, from))
}

fn same(a: &str, b: &str) -> bool {
    a.trim().eq_ignore_ascii_case(b.trim())
}

/// The declared strata and those the packages need, each with the packages that
/// go into it.
pub fn strata(manifest: &Manifest) -> Result<Vec<Stratum>> {
    let mut out: Vec<Stratum> = manifest.strata.iter().filter(|s| !s.is_empty()).cloned().collect();
    for package in &manifest.packages {
        let Some((from, name)) = package.split_once(':') else { continue };
        let (from, name) = (from.trim().to_ascii_lowercase(), name.trim());
        if from.is_empty() || name.is_empty() {
            bail!("package `{package}`: a distro goes before the `:` and a package after it, as in `debian:htop`");
        }
        if is_host(manifest, &from) {
            continue;
        }
        let place = out
            .iter()
            .position(|s| same(&s.name, &from))
            .or_else(|| out.iter().position(|s| same(&s.distro, &from)));
        let place = match place {
            Some(i) => i,
            None if strata::known(&from) => {
                out.push(Stratum::of(&from));
                out.len() - 1
            }
            None => bail!("package `{package}`: there is no stratum or distro called `{from}`"),
        };
        let stratum = &mut out[place];
        if !stratum.packages.iter().any(|p| p == name) {
            stratum.packages.push(name.to_string());
        }
        stratum.named.push(name.to_string());
    }
    Ok(out)
}

/// The names of [`strata`], or of the declared ones where a package names a
/// distro there isn't.
pub fn names(manifest: &Manifest) -> Vec<String> {
    strata(manifest).unwrap_or_else(|_| manifest.strata.clone()).into_iter().map(|s| s.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(rest: &str) -> Manifest {
        Manifest::from_str(&format!(r#"{{"schema_version":"1.0.0",{rest}}}"#)).unwrap()
    }

    fn placed(m: &Manifest) -> Vec<(String, String, Vec<String>)> {
        strata(m).unwrap().into_iter().map(|s| (s.name, s.distro, s.packages)).collect()
    }

    #[test]
    fn a_package_goes_where_it_says() {
        let m = manifest(r#""packages":["htop","debian:cowsay","Fedora: sl","arch:vim","debian:libc6:i386","debian:cowsay"]"#);
        assert_eq!(on_host(&m), ["htop", "vim"]);
        assert_eq!(
            placed(&m),
            [
                ("debian".into(), "debian".into(), vec!["cowsay".into(), "libc6:i386".into()]),
                ("fedora".into(), "fedora".into(), vec!["sl".into()]),
            ]
        );
    }

    #[test]
    fn a_declared_stratum_is_used_by_name_and_then_by_distro() {
        let m = manifest(
            r#""packages":["debian:a","sid:b","sid:git"],
               "strata":[{"name":"old","distro":"debian"},{"name":"sid","distro":"debian","suite":"sid","packages":["git"]}]"#,
        );
        assert_eq!(
            placed(&m),
            [
                ("old".into(), "debian".into(), vec!["a".into()]),
                ("sid".into(), "debian".into(), vec!["git".into(), "b".into()]),
            ]
        );
    }

    #[test]
    fn a_prefix_nobody_knows_is_refused() {
        for (bad, why) in [("debain:htop", "`debain`"), (":htop", "before the `:`"), ("debian:", "after it")] {
            let e = strata(&manifest(&format!(r#""packages":["{bad}"]"#))).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(strata(&manifest(r#""packages":["htop"]"#)).unwrap().is_empty());
    }
}
