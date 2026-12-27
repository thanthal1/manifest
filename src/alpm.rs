//! What pacman has installed, from its own files.
//!
//! Each `pacman` that's asked takes 40 ms or more, most of it before it looks at
//! anything: it starts GnuPG first, three programs, whether signatures matter or not. A
//! capture had four of them, after every change of packages. The files are a few
//! lines of text for each package, and reading all of them takes 3 ms.
//!
//! Where they aren't as expected (another folder or another format) there's no
//! answer here, and pacman is asked as before.

use std::path::Path;
use std::sync::mpsc;

const DB: &str = "/var/lib/pacman/local";
/// The format of the folder that this reads.
const FORMAT: &str = "9";

/// An installed package.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Package {
    pub name: String,
    pub version: String,
    /// Someone asked for it, and it didn't come along with another.
    pub asked: bool,
    /// What else it can be asked for as.
    pub provides: Vec<String>,
    /// Nobody vouched for the file it came in, as for one that was built here.
    pub unsigned: bool,
}

/// Every installed package by name, or `None` if pacman has to be asked.
pub(crate) fn installed() -> Option<Vec<Package>> {
    // Set only by someone who moved it.
    let moved = |c: String| c.lines().any(|l| l.trim_start().starts_with("DBPath") || l.trim_start().starts_with("RootDir"));
    if std::fs::read_to_string("/etc/pacman.conf").map_or(true, moved) {
        return None;
    }
    read(Path::new(DB))
}

fn read(dir: &Path) -> Option<Vec<Package>> {
    if std::fs::read_to_string(dir.join("ALPM_DB_VERSION")).ok()?.trim() != FORMAT {
        return None;
    }
    let folders: Vec<_> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    // On a cold start the disk is what's waited for, and it answers many at once.
    let (tell, told) = mpsc::channel();
    std::thread::scope(|s| {
        for part in folders.chunks(folders.len().div_ceil(4).max(1)) {
            let tell = tell.clone();
            s.spawn(move || {
                let texts = part.iter().map(|f| std::fs::read_to_string(f.join("desc")).ok().as_deref().and_then(package));
                let _ = tell.send(texts.collect::<Option<Vec<_>>>());
            });
        }
    });
    drop(tell);
    let mut all = Vec::with_capacity(folders.len());
    // One that can't be read could be the one that matters.
    for part in told {
        all.extend(part?);
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    (!all.is_empty()).then_some(all)
}

/// A package's `desc`: a heading between `%`, its values, and an empty line.
fn package(desc: &str) -> Option<Package> {
    let mut out = Package { asked: true, unsigned: true, ..Package::default() };
    let mut heading = "";
    for line in desc.lines() {
        if line.is_empty() {
            heading = "";
        } else if heading.is_empty() {
            heading = line;
        } else {
            match heading {
                "%NAME%" => out.name = line.into(),
                "%VERSION%" => out.version = line.into(),
                "%REASON%" => out.asked = line == "0",
                "%PROVIDES%" => out.provides.push(line.split('=').next().unwrap_or(line).into()),
                "%VALIDATION%" => out.unsigned = line == "none",
                _ => {}
            }
        }
    }
    (!out.name.is_empty() && !out.version.is_empty()).then_some(out)
}

/// Whether one of `packages` is `name`, or is as good as it: what `pacman -T` and
/// `pacman -Q` go by.
pub(crate) fn has(packages: &[Package], name: &str) -> bool {
    packages.iter().any(|p| p.name == name || p.provides.iter().any(|n| n == name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DESC: &str = "%NAME%\nniri-git\n\n%VERSION%\n1:25.1-2\n\n%DESC%\n%NAME%\n\n%VALIDATION%\npgp\n\n%PROVIDES%\nniri=25.1\nxdg-desktop-portal-impl\n\n";

    #[test]
    fn a_package_is_read() {
        let p = package(DESC).unwrap();
        let provides = vec!["niri".to_string(), "xdg-desktop-portal-impl".into()];
        assert_eq!(p, Package { name: "niri-git".into(), version: "1:25.1-2".into(), asked: true, provides, unsigned: false });
        let along = package("%NAME%\na\n\n%VERSION%\n1\n\n%REASON%\n1\n\n%VALIDATION%\nnone\n").unwrap();
        assert!(!along.asked && along.unsigned);
        assert!(package("%NAME%\na\n").is_none());
        let all = [p, along];
        assert!(has(&all, "niri") && has(&all, "niri-git") && has(&all, "a") && !has(&all, "ni"));
    }

    #[test]
    fn a_folder_that_isnt_as_expected_has_no_answer() {
        let dir = std::env::temp_dir().join(format!("manifest-alpm-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            std::fs::create_dir_all(dir.join(path).parent().unwrap()).unwrap();
            std::fs::write(dir.join(path), text).unwrap();
        };
        write("ALPM_DB_VERSION", "9\n");
        assert!(read(&dir).is_none(), "empty");
        write("niri-git-1/desc", DESC);
        write("a-1/desc", "%NAME%\na\n\n%VERSION%\n1\n");
        assert_eq!(read(&dir).unwrap().iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["a", "niri-git"]);
        write("b-1/desc", "");
        assert!(read(&dir).is_none(), "one is cut off");
        std::fs::remove_dir_all(dir.join("b-1")).unwrap();
        write("ALPM_DB_VERSION", "10\n");
        assert!(read(&dir).is_none(), "another format");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Where there's a pacman, it's the judge.
    #[test]
    fn it_says_what_pacman_says() {
        let ask = |args: &[&str]| std::process::Command::new("pacman").args(args).output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        let (Some(all), Some(said), Some(asked)) = (installed(), ask(&["-Q"]), ask(&["-Qqe"])) else { return };
        assert_eq!(all.iter().map(|p| format!("{} {}\n", p.name, p.version)).collect::<String>().lines().collect::<std::collections::BTreeSet<_>>(), said.lines().collect());
        assert_eq!(all.iter().filter(|p| p.asked).map(|p| p.name.as_str()).collect::<std::collections::BTreeSet<_>>(), asked.lines().collect());
        let names: Vec<&str> = ["dkms", "sh", "niri", "libfoo-nobody-has"].into_iter().chain(crate::desktop::signatures()).collect();
        let missing = ask(&[&["-T"], &names[..]].concat()).unwrap();
        assert_eq!(names.iter().copied().filter(|n| !has(&all, n)).collect::<Vec<_>>(), missing.lines().collect::<Vec<_>>());
    }
}
