//! On a system that's kept at a day ([`crate::snapshot`]): the packages that
//! aren't Arch's of that day.
//!
//! - `repos.rolling`: those that stay at their newest anyway.
//! - CachyOS's, such as its kernel. It has no repository of earlier days, but
//!   keeps the last few versions of each package, with their dates: the newest
//!   that was there on the day is taken. Its plain builds, that is. What Arch
//!   has too comes from Arch.
//!
//! They're put in a repository on this computer ([`DIR`]) that pacman reads
//! ahead of Arch's. So one upgrade moves the whole system, each package to the
//! version it's meant to have, and pacman checks that they fit together before
//! anything changes. Where a rolling package needs something newer than the day
//! has, that joins it. A package that's no longer rolling goes back by itself.

use crate::exec::{as_root, quote, Ctx};
use crate::manifest::Manifest;
use crate::{install, kernel, lookup, pacman, snapshot};
use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub const NAME: &str = "manifest-beside";
pub const DIR: &str = "/var/lib/manifest-os/beside";
/// Earlier versions, and today's. Both are pages that list files with dates.
const CACHYOS: [&str; 2] = ["https://archive.cachyos.org/archive/cachyos", "https://mirror.cachyos.org/repo/x86_64/cachyos"];
/// Newer programs need these, without saying so, and older ones work with them:
/// with as many numbers of the version as change when something is added.
const RUNTIME: [(&str, usize); 6] =
    [("glibc", 2), ("lib32-glibc", 2), ("libstdc++", 1), ("libgcc", 1), ("gcc-libs", 1), ("lib32-gcc-libs", 1)];
/// How often to look again for what's missing beside a rolling package.
const ROUNDS: usize = 40;

/// Its part of pacman.conf.
pub fn section() -> String {
    format!("[{NAME}]\nSigLevel = Required DatabaseOptional\nServer = file://{DIR}\n")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Rolling,
    /// Kept at the day, from CachyOS.
    Held,
}

struct Pick {
    kind: Kind,
    file: String,
    /// Where to get it: the first that works.
    urls: Vec<String>,
}

/// Fill the repository for `manifest`, whose packages are of `date`, and say
/// whether there's anything in it. pacman's own configuration is left alone.
pub fn gather(manifest: &Manifest, date: &str, ctx: &Ctx) -> Result<bool> {
    let kernel = kernel::resolve(manifest.system.kernel.as_deref())?;
    let cachyos = pacman::extra_repos(manifest, kernel).contains(&"cachyos");
    if manifest.repos.rolling.is_empty() && !cachyos {
        return clear(ctx);
    }
    if ctx.dry_run {
        let mut what = manifest.repos.rolling.clone();
        what.extend(cachyos.then(|| "what comes from CachyOS".to_string()));
        println!("  · would get what isn't Arch's of that day: {}", what.join(", "));
        return Ok(false);
    }
    if cachyos {
        pacman::trust_cachyos(ctx)?;
    }
    let work = std::env::temp_dir().join(format!("manifest-beside-{}", std::process::id()));
    std::fs::create_dir(&work).with_context(|| format!("creating {}", work.display()))?;
    let done = Gathering::new(manifest, date, kernel, &work, ctx).and_then(|mut g| g.run(ctx));
    let _ = ctx.output(true, "rm", &["-rf", "--", &work.to_string_lossy()]);
    done
}

fn clear(ctx: &Ctx) -> Result<bool> {
    if !ctx.dry_run && Path::new(DIR).is_dir() {
        ctx.sudo("rm", &["-rf", DIR])?;
    }
    Ok(false)
}

struct Gathering<'a> {
    date: &'a str,
    rolling: Vec<String>,
    wanted: Vec<String>,
    /// Arch's packages of the day, and everyone's newest.
    day: Lists,
    newest: Lists,
    /// Read when they're first needed.
    kept: Option<Vec<(Kept, &'static str)>>,
    picks: BTreeMap<String, Pick>,
}

impl<'a> Gathering<'a> {
    fn new(manifest: &Manifest, date: &'a str, kernel: &kernel::Kernel, work: &Path, ctx: &Ctx) -> Result<Self> {
        println!("  · looking up what isn't of that day");
        let conf = std::fs::read_to_string("/etc/pacman.conf").context("reading /etc/pacman.conf")?;
        let conf = lookup::with_repos(&snapshot::without(&conf), &pacman::extra_repos(manifest, kernel));
        let newest = Lists::new(work.join("newest"), &conf, ctx)?;
        let day = work.join("day");
        std::fs::create_dir(&day)?;
        let day = Lists::new(day.clone(), &snapshot::conf_for(&conf, Some(date), &day)?, ctx)?;

        let (mut wanted, _) = install::packages(manifest)?;
        let installed = installed();
        if installed.contains("dkms") && !wanted.iter().any(|w| w == kernel.headers) {
            wanted.push(kernel.headers.into());
        }
        let here = |p: &String| wanted.contains(p) || installed.contains(p.as_str());
        let (rolling, absent): (Vec<_>, Vec<_>) = manifest.repos.rolling.iter().cloned().partition(here);
        if !absent.is_empty() {
            println!("  · note: repos.rolling names what this system doesn't have: {}", absent.join(", "));
        }
        Ok(Self { date, rolling, wanted, day, newest, kept: None, picks: BTreeMap::new() })
    }

    fn run(&mut self, ctx: &Ctx) -> Result<bool> {
        let (of_day, newest, cachyos) = (self.day.names(None)?, self.newest.names(None)?, self.newest.names(Some("cachyos"))?);
        for name in self.rolling.clone() {
            // One of the AUR's rolls anyway.
            if newest.contains(&name) {
                self.roll(&name)?;
            }
        }
        if !self.picks.is_empty() {
            let installed = installed();
            for (name, numbers) in RUNTIME.iter().filter(|(p, _)| installed.contains(*p)) {
                let of = |lists: &Lists| lists.version(name).map(|v| first(&v, *numbers));
                let newest = of(&self.newest);
                if newest.is_some() && newest != of(&self.day) {
                    self.roll(name)?;
                }
            }
        }
        for name in self.wanted.clone() {
            if !of_day.contains(&name) && cachyos.contains(&name) && !self.picks.contains_key(&name) {
                self.hold(&name)?;
            }
        }
        if self.picks.is_empty() {
            return clear(ctx);
        }

        let mut had = 0;
        for _ in 0..ROUNDS {
            if self.picks.len() == had {
                break;
            }
            had = self.picks.len();
            self.fill(ctx)?;
            self.day.beside(ctx)?;
            for (needs, by) in self.day.missing(&self.wanted) {
                self.join(&needs, &by)?;
            }
        }
        self.prune(ctx)?;
        let of = |kind| self.picks.iter().filter(|(_, p)| p.kind == kind).map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", ");
        for (what, names) in [("rolling", of(Kind::Rolling)), ("from CachyOS, as of that day", of(Kind::Held))] {
            if !names.is_empty() {
                println!("  · {what}: {names}");
            }
        }
        Ok(true)
    }

    /// Get what turned out to be missing, as new or as old as what it goes with.
    fn join(&mut self, needs: &Need, by: &str) -> Result<()> {
        let (name, with) = joins(needs, by, |p| self.picks.contains_key(p), |d| self.newest.provider(d));
        if self.picks.contains_key(&name) || !self.newest.names(None)?.contains(&name) {
            return Ok(()); // pacman says what's wrong better, later
        }
        let held = self.picks.get(&with).is_some_and(|p| p.kind == Kind::Held);
        if held && self.newest.names(Some("cachyos"))?.contains(&name) {
            return self.hold(&name);
        }
        println!("  · {with} needs a newer {name}");
        self.roll(&name)
    }

    /// The newest `name`.
    fn roll(&mut self, name: &str) -> Result<()> {
        let Some((file, urls)) = self.newest.address(name) else { bail!("couldn't find where to get {name}") };
        self.picks.insert(name.into(), Pick { kind: Kind::Rolling, file, urls });
        Ok(())
    }

    /// CachyOS's `name` of the day, or the closest it still has.
    fn hold(&mut self, name: &str) -> Result<()> {
        if self.kept.is_none() {
            let mut all = Vec::new();
            for place in CACHYOS {
                let page = Command::new("curl")
                    .args(["-fsSL", "--retry", "4", "--retry-delay", "2", "--connect-timeout", "20", "--max-time", "120", &format!("{place}/")])
                    .output()
                    .context("running curl")?;
                let found = kept(&String::from_utf8_lossy(&page.stdout));
                if !page.status.success() || found.is_empty() {
                    bail!("couldn't read which packages CachyOS has at {place}: {}", String::from_utf8_lossy(&page.stderr).trim());
                }
                all.extend(found.into_iter().map(|k| (k, place)));
            }
            self.kept = Some(all);
        }
        let day = snapshot::day(self.date).context("not a day")?;
        let of_name: Vec<&(Kept, &str)> = self.kept.iter().flatten().filter(|(k, _)| k.name == name).collect();
        let Some(((k, place), exact)) = choose(&of_name, day) else { bail!("CachyOS has no {name}") };
        // One that was got for this day while CachyOS still had it.
        if !exact && snapshot::current().as_deref() == Some(self.date) {
            if let Some(file) = files_here().into_iter().find(|f| split(f).is_some_and(|(n, _)| n == name)) {
                self.picks.insert(name.into(), Pick { kind: Kind::Held, urls: vec![format!("file://{DIR}/{file}")], file });
                return Ok(());
            }
        }
        if !exact {
            println!(
                "  · note: CachyOS no longer has the {name} of {}. This is the oldest it still has: {}",
                self.date, k.version
            );
        }
        let pick = Pick { kind: Kind::Held, file: k.file.clone(), urls: vec![format!("{place}/{}", k.file)] };
        self.picks.insert(name.into(), pick);
        Ok(())
    }

    /// Download what's missing and list it all. pacman checks the signatures
    /// when it installs them.
    fn fill(&self, ctx: &Ctx) -> Result<()> {
        let mut script = format!("set -e\ninstall -d -m755 {DIR}\ncd {DIR}\n");
        script.push_str(
            r#"get() {
    file=$1; shift
    for f in "$file" "$file.sig"; do
        [ -s "$f" ] && continue
        if [ -s "/var/cache/pacman/pkg/$f" ]; then
            cp "/var/cache/pacman/pkg/$f" "$f.part" && mv "$f.part" "$f"
            continue
        fi
        [ "$f" != "$file" ] || echo "  · downloading $f"
        for url in "$@" "$@" "$@"; do
            if curl -fsSL -C - --retry 2 --connect-timeout 20 --speed-limit 1 --speed-time 60 -o "$f.part" "$url${f#"$file"}"; then
                mv "$f.part" "$f"
                break
            fi
        done
        [ -s "$f" ] || return 1
    done
}
"#,
        );
        let mut files = String::new();
        for p in self.picks.values() {
            script.push_str(&format!("get {} {}\n", quote(&p.file), p.urls.iter().map(|u| quote(u)).collect::<Vec<_>>().join(" ")));
            files.push_str(&format!(" {}", quote(&p.file)));
        }
        script.push_str(&format!("rm -f {NAME}.db* {NAME}.files*\nrepo-add --quiet {NAME}.db.tar.gz{files} >/dev/null\nchmod 644 -- *\n"));
        ctx.check_cancelled()?;
        // Not `ctx.shell`: the script is long, and says itself what it does.
        let done = as_root("sh").args(["-c", &script]).status().context("running sh")?;
        if !done.success() {
            bail!("couldn't get the packages that aren't of that day");
        }
        Ok(())
    }

    fn prune(&self, ctx: &Ctx) -> Result<()> {
        let keep: BTreeSet<&str> = self.picks.values().map(|p| p.file.as_str()).collect();
        for file in files_here().iter().filter(|f| !keep.contains(f.as_str())) {
            ctx.sudo("rm", &["-f", &format!("{DIR}/{file}"), &format!("{DIR}/{file}.sig")])?;
        }
        Ok(())
    }
}

/// The first `numbers` numbers of a version: `2.44` of `2.44+r95+ga19-1`.
fn first(version: &str, numbers: usize) -> String {
    version.split(|c: char| !c.is_ascii_digit()).take(numbers).collect::<Vec<_>>().join(".")
}

fn installed() -> BTreeSet<String> {
    let out = Command::new("pacman").arg("-Qq").output().map(|o| o.stdout).unwrap_or_default();
    String::from_utf8_lossy(&out).lines().map(String::from).collect()
}

/// The packages in [`DIR`].
fn files_here() -> Vec<String> {
    let all = std::fs::read_dir(DIR).into_iter().flatten().flatten();
    all.filter_map(|e| e.file_name().into_string().ok()).filter(|f| split(f).is_some()).collect()
}

// ---------------------------------------------------------------------------
// what CachyOS keeps
// ---------------------------------------------------------------------------

/// A package file on one of its pages.
#[derive(Debug, PartialEq)]
struct Kept {
    name: String,
    version: String,
    file: String,
    /// When it was built, in days since 1970.
    day: i64,
}

/// The package files a page lists: `title="FILE">` and, after it,
/// `class="date">2026-Dec-03 14:19`.
fn kept(page: &str) -> Vec<Kept> {
    let mut out = Vec::new();
    for row in page.split("title=\"").skip(1) {
        let file = row.split('"').next().unwrap_or_default();
        let date = row.split("class=\"date\">").nth(1).and_then(|d| d.split('<').next()).unwrap_or_default();
        if let (Some((name, version)), Some(day)) = (split(file), listed(date)) {
            out.push(Kept { name: name.into(), version: version.into(), file: file.into(), day });
        }
    }
    out
}

/// `2026-Dec-03 14:19` in days since 1970.
fn listed(date: &str) -> Option<i64> {
    const MONTHS: &str = "JanFebMarAprMayJunJulAugSepOctNovDec";
    let mut parts = date.split(' ').next()?.split('-');
    let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
    let month = (month.len() == 3).then(|| MONTHS.find(month)).flatten()? / 3 + 1;
    snapshot::day(&format!("{year}-{month:02}-{day}"))
}

/// The name and version in a package's file name.
fn split(file: &str) -> Option<(&str, &str)> {
    let stem = file.strip_suffix(".pkg.tar.zst").or_else(|| file.strip_suffix(".pkg.tar.xz"))?;
    let (rest, _arch) = stem.rsplit_once('-')?;
    let (at, _) = rest.rmatch_indices('-').nth(1)?;
    Some((&rest[..at], &rest[at + 1..]))
}

/// The newest of `all` that was there on `day`, or else the oldest, and which of
/// the two it is.
fn choose<'k>(all: &[&'k (Kept, &'static str)], day: i64) -> Option<(&'k (Kept, &'static str), bool)> {
    // Of two of one day, the page has the later version later.
    let then = all.iter().filter(|(k, _)| k.day <= day).max_by_key(|(k, _)| k.day);
    then.map(|k| (*k, true)).or_else(|| all.iter().min_by_key(|(k, _)| k.day).map(|k| (*k, false)))
}

// ---------------------------------------------------------------------------
// pacman, with lists of its own
// ---------------------------------------------------------------------------

/// Something that's missing next to a package.
#[derive(Debug, PartialEq)]
enum Need {
    /// As pacman writes it: `nss>=3.110`.
    Dependency(String),
    Package(String),
}

/// Package lists apart from the system's, compared with what's installed on it.
struct Lists {
    dir: PathBuf,
}

impl Lists {
    fn new(dir: PathBuf, conf: &str, ctx: &Ctx) -> Result<Lists> {
        std::fs::create_dir_all(dir.join("db"))?;
        std::fs::create_dir_all(dir.join("cache"))?;
        std::os::unix::fs::symlink("/var/lib/pacman/local", dir.join("db/local"))?;
        std::fs::write(dir.join("pacman.conf"), conf)?;
        let lists = Lists { dir };
        lists.refresh("-Syy", ctx)?;
        Ok(lists)
    }

    fn place(&self) -> Vec<String> {
        let at = |p: &str| self.dir.join(p).to_string_lossy().into_owned();
        // An empty cache, so an address is never one on this computer.
        vec!["--config".into(), at("pacman.conf"), "--dbpath".into(), at("db"), "--cachedir".into(), at("cache"), "--logfile".into(), "/dev/null".into()]
    }

    fn refresh(&self, how: &str, ctx: &Ctx) -> Result<()> {
        let place = self.place();
        let mut args = vec![how, "--disable-download-timeout"];
        args.extend(place.iter().map(String::as_str));
        ctx.sudo("pacman", &args).context("couldn't download the package lists")
    }

    /// Read [`DIR`] too, ahead of the rest.
    fn beside(&self, ctx: &Ctx) -> Result<()> {
        let conf = self.dir.join("pacman.conf");
        let text = std::fs::read_to_string(&conf)?;
        std::fs::write(&conf, snapshot::with_beside(&text))?;
        self.refresh("-Sy", ctx)
    }

    fn ask(&self, args: &[&str]) -> Result<Output> {
        Command::new("pacman").env("LC_ALL", "C").args(args).args(self.place()).output().context("running pacman")
    }

    fn line(&self, args: &[&str]) -> Option<String> {
        let out = self.ask(args).ok().filter(|o| o.status.success())?;
        String::from_utf8_lossy(&out.stdout).lines().next().map(|l| l.trim().to_string())
    }

    fn names(&self, repo: Option<&str>) -> Result<BTreeSet<String>> {
        let mut args = vec!["-Slq"];
        args.extend(repo);
        let out = self.ask(&args)?;
        // One it doesn't have has nothing in it.
        Ok(String::from_utf8_lossy(&out.stdout).lines().map(String::from).collect())
    }

    fn version(&self, name: &str) -> Option<String> {
        self.line(&["-Sddp", "--print-format", "%v", name])
    }

    fn provider(&self, dependency: &str) -> Option<String> {
        self.line(&["-Sddp", "--print-format", "%n", dependency])
    }

    /// Its file, and where that is on every mirror.
    fn address(&self, name: &str) -> Option<(String, Vec<String>)> {
        let said = self.line(&["-Sddp", "--print-format", "%r %l", name])?;
        let (repo, url) = said.split_once(' ')?;
        let end = url.rsplit('/').next()?;
        let file = end.replace("%3A", ":").replace("%2B", "+");
        split(&file)?;
        let conf = self.dir.join("pacman.conf");
        let servers = Command::new("pacman-conf").arg("--config").arg(conf).args(["--repo", repo, "Server"]).output().ok()?;
        let mut urls: Vec<String> =
            String::from_utf8_lossy(&servers.stdout).lines().map(|s| format!("{}/{end}", s.trim_end_matches('/'))).collect();
        if urls.is_empty() {
            urls.push(url.into());
        }
        Some((file, urls))
    }

    /// What an upgrade that also installs `wanted` lacks, and for which package.
    fn missing(&self, wanted: &[String]) -> Vec<(Need, String)> {
        let there = self.names(None).unwrap_or_default();
        let mut args = vec!["-Suup", "--noconfirm"];
        args.extend(wanted.iter().filter(|w| there.contains(*w)).map(String::as_str));
        self.ask(&args).map(|o| missing_in(&(String::from_utf8_lossy(&o.stdout) + String::from_utf8_lossy(&o.stderr)))).unwrap_or_default()
    }
}

/// Which package has to be got for `by` to have what it `needs`, and what it
/// goes with. If that's there already, only not as `by` wants it, `by` is the one
/// that's too old.
fn joins(needs: &Need, by: &str, picked: impl Fn(&str) -> bool, newest: impl Fn(&str) -> Option<String>) -> (String, String) {
    match needs {
        Need::Package(name) => (name.clone(), by.into()),
        Need::Dependency(d) => {
            let what = d.split(['<', '>', '=']).next().unwrap_or_default();
            match newest(d).filter(|name| !picked(what) && !picked(name)) {
                Some(name) => (name, by.into()),
                None => (by.into(), what.into()),
            }
        }
    }
}

/// Read what pacman says: `unable to satisfy dependency 'nss>=3.110' required by
/// firefox`, and `installing nss (3.110-1) breaks dependency 'nss=3.100'
/// required by lib32-nss`.
fn missing_in(said: &str) -> Vec<(Need, String)> {
    let mut out = Vec::new();
    for line in said.lines() {
        let Some((before, by)) = line.rsplit_once("' required by ") else { continue };
        let Some((what, dependency)) = before.split_once('\'') else { continue };
        let by = by.trim().to_string();
        if what.contains("unable to satisfy dependency") {
            out.push((Need::Dependency(dependency.into()), by));
        } else if what.contains("breaks dependency") {
            let new = what.split("installing ").nth(1).and_then(|w| w.split(' ').next()).unwrap_or_default();
            out.push((Need::Package(by), new.into()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<tr><td colspan="2" class="link"><a href="../" title="Parent">Parent</a></td><td class="size">-</td><td class="date">-</td></tr>
<tr><td colspan="2" class="link"><a href="linux-cachyos-7.3.5-2-x86_64.pkg.tar.zst" title="linux-cachyos-7.3.5-2-x86_64.pkg.tar.zst">linux-cachyos-7.3.5-2-x86_64.pkg.tar.zst</a></td><td class="size">150.4 MiB</td><td class="date">2026-Nov-21 10:50</td></tr>
<tr><td colspan="2" class="link"><a href="x.sig" title="linux-cachyos-7.3.5-2-x86_64.pkg.tar.zst.sig">x</a></td><td class="size">438 B</td><td class="date">2026-Nov-21 10:52</td></tr>
<tr><td colspan="2" class="link"><a href="y" title="linux-cachyos-7.3.7-2-x86_64.pkg.tar.zst">y</a></td><td class="size">150.7 MiB</td><td class="date">2026-Dec-03 14:19</td></tr>
<tr><td colspan="2" class="link"><a href="z" title="cachyos-settings-1:1.4.8-1-any.pkg.tar.zst">z</a></td><td class="size">1 MiB</td><td class="date">2026-Dec-04 00:01</td></tr>"#;

    #[test]
    fn cachyos_package_of_a_day() {
        let all: Vec<(Kept, &'static str)> = kept(PAGE).into_iter().map(|k| (k, "https://x")).collect();
        assert_eq!(all.len(), 3);
        assert_eq!((all[2].0.name.as_str(), all[2].0.version.as_str()), ("cachyos-settings", "1:1.4.8-1"));
        let kernels: Vec<_> = all.iter().filter(|(k, _)| k.name == "linux-cachyos").collect();
        let on = |date: &str| choose(&kernels, snapshot::day(date).unwrap()).map(|((k, _), exact)| (k.version.as_str(), exact));
        assert_eq!(on("2026-12-22"), Some(("7.3.7-2", true)));
        assert_eq!(on("2026-12-03"), Some(("7.3.7-2", true)));
        assert_eq!(on("2026-12-02"), Some(("7.3.5-2", true)));
        assert_eq!(on("2026-10-01"), Some(("7.3.5-2", false)));
        assert!(choose(&[], 0).is_none());
    }

    #[test]
    fn versions_that_add_something() {
        assert_eq!(first("2.44+r95+ga19add984c22-1", 2), "2.44");
        assert_eq!(first("2.44-3", 2), "2.44");
        assert_eq!(first("16.2.1+r23+gd564253eb6c8-1", 1), "16");
    }

    #[test]
    fn what_pacman_says_is_missing() {
        let said = "resolving dependencies...\nwarning: cannot resolve \"nss>=3.110\", a dependency of \"firefox\"\n\
                    :: unable to satisfy dependency 'nss>=3.110' required by firefox\n\
                    :: installing gcc-libs (16-1) breaks dependency 'gcc-libs=15-1' required by gcc\n\
                    error: failed to prepare transaction (could not satisfy dependencies)\n";
        assert_eq!(
            missing_in(said),
            [
                (Need::Dependency("nss>=3.110".into()), "firefox".into()),
                (Need::Package("gcc".into()), "gcc-libs".into())
            ]
        );
        assert!(missing_in("there is nothing to do\n").is_empty());
    }

    #[test]
    fn what_goes_with_a_rolling_package() {
        let of = |dependency: &str, by: &str, newest: Option<&str>| {
            joins(&Need::Dependency(dependency.into()), by, |p| p == "systemd", |_| newest.map(String::from))
        };
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(of("nss>=3.110", "firefox", Some("nss")), pair("nss", "firefox"));
        // The day's one wants the day's systemd, which isn't what's installed.
        assert_eq!(of("systemd=262.2", "systemd-sysvcompat", None), pair("systemd-sysvcompat", "systemd"));
        assert_eq!(of("libx.so=5-64", "app", None), pair("app", "libx.so"));
        let broken = Need::Package("gcc".into());
        assert_eq!(joins(&broken, "libgcc", |_| true, |_| None), pair("gcc", "libgcc"));
    }
}
