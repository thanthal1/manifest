//! **Will this Windows app run under Wine?** — the compatibility oracle behind
//! the `windows` block (`docs/strata-design.md` §14, Phase 6a).
//!
//! Wine's failure modes are not random: they cluster around a handful of things
//! Wine structurally cannot do — load a Windows **kernel driver**, satisfy
//! **kernel-level anti-cheat**, run **Store (MSIX/APPX)** packages, talk to a
//! **hardware licence dongle**, or provide the deep GPU/driver stack that heavy
//! **CAD** wants. Those are knowable *before* you spend twenty minutes on an
//! install that was never going to work, which is the point of this module: tell
//! the user up front, and route the app to the tier that can actually run it.
//!
//! Two independent signals, both pure functions over data:
//!
//! 1. **Name/knowledge-base matching** — a curated table of app families with a
//!    known verdict (SolidWorks needs a VM; Notepad++ is fine).
//! 2. **Installer marker scanning** — strings in the actual installer binary
//!    (`EasyAntiCheat`, `vgk.sys`, `HASP`) that betray a blocker regardless of
//!    what the app calls itself.
//!
//! The oracle never blocks by itself: [`WindowsApp::force`] overrides it, and the
//! reasons are always printed so the verdict is auditable rather than magic.
//!
//! [`recommend`] turns that into which tier to try first. It also counts how the app
//! went before: on this computer ([`crate::outcomes`]), and for the people who share that.

use serde::{Deserialize, Serialize};

/// What can run a Windows app, lightest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Wine,
    /// Valve's Wine, in the environment Steam runs it in ([`crate::proton`]).
    Proton,
    /// A real Windows ([`crate::winapps`]).
    Vm,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Wine, Tier::Proton, Tier::Vm];

    /// A manifest's `tier`. `None` for one there isn't.
    pub fn named(name: &str) -> Option<Tier> {
        Some(match name {
            "wine" => Tier::Wine,
            "proton" => Tier::Proton,
            // With its own graphics card isn't built, so that's a VM like any other.
            "vm" | "vm-rdp" | "vm-vfio" => Tier::Vm,
            _ => return None,
        })
    }

    pub fn id(self) -> &'static str {
        match self {
            Tier::Wine => "wine",
            Tier::Proton => "proton",
            Tier::Vm => "vm",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Tier::Wine => "Wine",
            Tier::Proton => "Proton",
            Tier::Vm => "the Windows VM",
        }
    }
}

/// How well an app is expected to run under Wine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    /// Known-good under Wine.
    Works,
    /// No red flags found, but unverified — most apps land here.
    Likely,
    /// Something suspicious (heavy .NET, DRM, GPU-hungry) — may need work.
    Risky,
    /// Structurally can't work under Wine; needs a real Windows VM.
    Blocked,
}

impl Verdict {
    pub fn label(&self) -> &'static str {
        match self {
            Verdict::Works => "works",
            Verdict::Likely => "likely works",
            Verdict::Risky => "risky",
            Verdict::Blocked => "won't work under Wine",
        }
    }
}

/// The oracle's answer: a verdict, the reasons behind it, and any winetricks
/// verbs the app is known to need.
#[derive(Debug, Clone)]
pub struct Assessment {
    pub verdict: Verdict,
    pub reasons: Vec<String>,
    pub suggest_winetricks: Vec<String>,
    /// It's a game, or what installs games: Proton has more for those than Wine.
    pub game: bool,
}

impl Assessment {
    /// A one-line summary for the CLI/logs.
    pub fn summary(&self, name: &str) -> String {
        format!("{name}: {} — {}", self.verdict.label(), self.reasons.join("; "))
    }
}

/// (keyword, verdict, reason, winetricks) — matched case-insensitively against
/// the app name and installer filename. Order matters only for readability; the
/// worst verdict always wins.
type Rule = (&'static str, Verdict, &'static str, &'static [&'static str]);

const EAC: &str = "EasyAntiCheat works under Proton only in games whose developer allows it";
const BATTLEYE: &str = "BattlEye works under Proton only in games whose developer allows it";

/// Names of games' shops and launchers, and of what comes with games.
const GAMES: &[&str] = &[
    "easyanticheat", "battleye", "steamsetup", "epic games", "epicinstaller", "epicgameslauncher", "gog galaxy", "gog_galaxy", "battle.net",
    "ubisoft connect", "ubisoftconnect", "ea app", "eaappinstaller", "rockstar games", "rockstar-games",
];

/// The same inside a file. `d3d11.dll` isn't here: browsers have that too.
const GAME_MARKERS: &[&str] = &["EasyAntiCheat", "BEService", "UnityPlayer.dll", "steam_api64.dll", "steam_api.dll", "UnrealEngine", "GOG.com"];

/// The knowledge base. Deliberately small and honest: entries are things with a
/// well-known, stable Wine story, not a guess at every app in existence.
const RULES: &[Rule] = &[
    // ---- anti-cheat that each game's developer can allow under Proton ----
    ("easyanticheat", Verdict::Risky, EAC, &[]),
    ("battleye", Verdict::Risky, BATTLEYE, &[]),
    // ---- structurally blocked: kernel anti-cheat ----
    ("vanguard", Verdict::Blocked, "Riot Vanguard is a kernel driver — impossible under Wine", &[]),
    ("valorant", Verdict::Blocked, "ships Riot Vanguard, a kernel anti-cheat driver", &[]),
    ("gameguard", Verdict::Blocked, "nProtect GameGuard is a kernel driver", &[]),
    ("xigncode", Verdict::Blocked, "XIGNCODE3 anti-cheat operates at kernel level", &[]),
    ("faceit", Verdict::Blocked, "FACEIT anti-cheat is a kernel driver", &[]),
    // ---- structurally blocked: CAD / engineering (the anchor use case) ----
    ("solidworks", Verdict::Blocked, "SolidWorks needs a real Windows driver stack — the VM+GPU path", &[]),
    ("autocad", Verdict::Blocked, "AutoCAD's installer and licensing don't work under Wine", &[]),
    ("inventor", Verdict::Blocked, "Autodesk Inventor requires a real Windows environment", &[]),
    ("revit", Verdict::Blocked, "Autodesk Revit requires a real Windows environment", &[]),
    ("fusion 360", Verdict::Risky, "Fusion 360 partly runs under Wine but the installer/updater fight it", &[]),
    ("catia", Verdict::Blocked, "CATIA requires a real Windows environment", &[]),
    ("altium", Verdict::Blocked, "Altium Designer requires a real Windows environment", &[]),
    // ---- structurally blocked: drivers, dongles, security software ----
    ("hasp", Verdict::Blocked, "HASP/Sentinel hardware licence dongle needs a Windows kernel driver", &[]),
    ("sentinel", Verdict::Blocked, "Sentinel licence dongle needs a Windows kernel driver", &[]),
    ("codemeter", Verdict::Blocked, "CodeMeter licensing needs a Windows kernel driver", &[]),
    ("antivirus", Verdict::Blocked, "antivirus hooks the Windows kernel — no Wine equivalent", &[]),
    ("virtualbox", Verdict::Blocked, "a hypervisor needs kernel drivers; use the Linux build", &[]),
    // ---- store packaging ----
    (".msix", Verdict::Blocked, "MSIX/Store packaging isn't supported by Wine", &[]),
    (".appx", Verdict::Blocked, "APPX/Store packaging isn't supported by Wine", &[]),
    // ---- risky: known to need work ----
    ("office 365", Verdict::Risky, "Microsoft 365's installer (Click-to-Run) rarely completes under Wine", &[]),
    ("microsoft office", Verdict::Risky, "recent Office versions are unreliable under Wine", &["corefonts"]),
    ("onedrive", Verdict::Risky, "OneDrive's sync engine is poorly supported", &[]),
    ("adobe", Verdict::Risky, "recent Adobe CC apps generally fail; older versions vary", &["corefonts", "atmlib"]),
    ("photoshop", Verdict::Risky, "only older Photoshop releases are reliable under Wine", &["corefonts", "atmlib"]),
    ("itunes", Verdict::Risky, "iTunes installs but device sync (USB) usually doesn't work", &[]),
    ("visual studio", Verdict::Risky, "full Visual Studio is not usable under Wine (VS Code is native)", &[]),
    // ---- known good ----
    ("notepad++", Verdict::Works, "well-supported under Wine", &[]),
    ("7-zip", Verdict::Works, "well-supported under Wine", &[]),
    ("winrar", Verdict::Works, "well-supported under Wine", &[]),
    ("irfanview", Verdict::Works, "well-supported under Wine", &[]),
    ("foobar2000", Verdict::Works, "well-supported under Wine", &[]),
    ("paint.net", Verdict::Likely, "runs with the .NET runtime installed", &["dotnet48"]),
    ("steam", Verdict::Likely, "Steam itself runs; individual games vary (and Proton is native)", &[]),
];

/// Binary markers found *inside* an installer that betray a blocker whatever the
/// app is called. Scanned as raw bytes so no decoding is needed.
const MARKERS: &[(&str, Verdict, &str)] = &[
    ("EasyAntiCheat", Verdict::Risky, EAC),
    ("BEService", Verdict::Risky, BATTLEYE),
    ("vgk.sys", Verdict::Blocked, "installer bundles Riot Vanguard (kernel driver)"),
    ("GameGuard", Verdict::Blocked, "installer bundles nProtect GameGuard (kernel driver)"),
    ("hasplms", Verdict::Blocked, "installer bundles a HASP/Sentinel dongle driver"),
    ("CodeMeter", Verdict::Blocked, "installer bundles CodeMeter licensing (kernel driver)"),
    (".sys", Verdict::Risky, "installer appears to ship a kernel driver (.sys)"),
    ("SecuROM", Verdict::Blocked, "SecuROM DRM uses a kernel driver"),
    ("StarForce", Verdict::Blocked, "StarForce DRM uses a kernel driver"),
];

/// Assess an app by **name** (and optionally its installer filename). Pure.
pub fn assess(name: &str, installer: Option<&str>) -> Assessment {
    let hay = format!("{} {}", name, installer.unwrap_or("")).to_lowercase();
    // The worst *matched* rule wins. Tracked as an Option so a known-good match
    // (`Works`, which sorts below `Likely`) isn't masked by the default.
    let mut matched: Option<Verdict> = None;
    let mut reasons = Vec::new();
    let mut tricks: Vec<String> = Vec::new();

    for (needle, v, why, verbs) in RULES {
        if hay.contains(needle) {
            matched = Some(matched.map_or(*v, |m: Verdict| m.max(*v)));
            reasons.push((*why).to_string());
            tricks.extend(verbs.iter().map(|s| (*s).to_string()));
        }
    }
    // An app we can't identify is the normal case — say so plainly rather than
    // implying knowledge we don't have.
    if reasons.is_empty() {
        reasons.push("no known blockers, but this app isn't in the compatibility list".into());
    }
    tricks.sort();
    tricks.dedup();
    Assessment { verdict: matched.unwrap_or(Verdict::Likely), reasons, suggest_winetricks: tricks, game: GAMES.iter().any(|g| hay.contains(g)) }
}

/// Refine an assessment by scanning the installer's bytes for blocker markers.
/// Only reads the first `limit` bytes — installers are big and the interesting
/// strings live in the header/resources. Pure over the supplied bytes.
pub fn assess_bytes(base: &Assessment, bytes: &[u8]) -> Assessment {
    let mut out = base.clone();
    out.game |= GAME_MARKERS.iter().any(|m| find_ascii(bytes, m.as_bytes()));
    for (marker, v, why) in MARKERS {
        if find_ascii(bytes, marker.as_bytes()) {
            if *v > out.verdict {
                out.verdict = *v;
            }
            let why = (*why).to_string();
            if !out.reasons.contains(&why) {
                out.reasons.push(why);
            }
        }
    }
    // A real finding supersedes the "not in the list" placeholder.
    if out.reasons.len() > 1 {
        out.reasons.retain(|r| !r.starts_with("no known blockers"));
    }
    out
}

/// How an app went in one tier.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub tier: Tier,
    pub worked: bool,
    /// Someone said so. Otherwise it's from how the program ended.
    pub said: bool,
    /// This very file. Otherwise another version of the app.
    pub same_file: bool,
    /// It wanted a Windows driver, which no kind of Wine can load.
    pub driver: bool,
}

/// How often an app worked for others, and how often it didn't.
#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct Tally {
    #[serde(default)]
    pub worked: u32,
    #[serde(default)]
    pub failed: u32,
}

/// Which tier to try.
#[derive(Debug, Clone, PartialEq)]
pub struct Recommendation {
    /// All of them, best first.
    pub order: Vec<Tier>,
    /// This very file has worked in the first one, and nothing since says otherwise.
    /// There's no need to ask then.
    pub proven: bool,
    pub why: Vec<String>,
}

impl Recommendation {
    pub fn tier(&self) -> Tier {
        self.order[0]
    }
}

/// Which tier an app should be tried in. `seen` is how it went on this computer, oldest
/// first, and `others` how it went for people who share that. Pure — unit-tested.
///
/// What happened here counts for the most, then what others say, then what the app
/// looks like. Others can't do more than change an order: they never make it `proven`.
pub fn recommend(a: &Assessment, seen: &[Seen], others: &dyn Fn(Tier) -> Tally) -> Recommendation {
    // Wine, Proton, VM.
    let mut score = match a.verdict {
        Verdict::Works => [3.0, 1.0, 0.0],
        Verdict::Likely => [1.0, 0.5, 0.0],
        Verdict::Risky => [0.5, 0.4, 1.0],
        Verdict::Blocked => [-3.0, -3.0, 3.0],
    };
    if a.game && a.verdict != Verdict::Blocked {
        score[Tier::Proton as usize] += 2.0;
    }
    let mut why = Vec::new();
    for tier in Tier::ALL {
        let Tally { worked, failed } = others(tier);
        let all = worked.saturating_add(failed);
        if all == 0 {
            continue;
        }
        // Between -2 and 2, and few reports say little.
        score[tier as usize] += (f64::from(worked) - f64::from(failed)) / (f64::from(all) + 4.0) * 2.0;
        why.push(format!("{} worked for {worked} of {all} who shared how it went", capital(tier.label())));
    }
    for s in seen {
        let mut by = if s.said { 4.0 } else { 2.5 };
        if !s.same_file {
            by /= 2.0;
        }
        score[s.tier as usize] += if s.worked { by } else { -by };
        if s.driver {
            score[Tier::Wine as usize] -= 4.0;
            score[Tier::Proton as usize] -= 4.0;
        }
    }
    for tier in Tier::ALL {
        if let Some(last) = seen.iter().rfind(|s| s.tier == tier) {
            let how = if last.worked { "worked" } else { "didn't work" };
            let which = if last.same_file { "it" } else { "another version of it" };
            why.push(format!("{which} {how} here with {}", tier.label()));
        }
    }
    let mut order = Tier::ALL.to_vec();
    // Stable, so the lighter one goes first where they're even.
    order.sort_by(|x, y| score[*y as usize].total_cmp(&score[*x as usize]));
    let last = seen.iter().rfind(|s| s.tier == order[0]);
    let proven = last.is_some_and(|s| s.worked && s.same_file);
    Recommendation { order, proven, why }
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|first| first.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// What an installer or program says it's called, from its version information. Unlike the
/// name of a file, that's from who made it and says nothing about who has it. Pure.
pub fn product_name(bytes: &[u8]) -> Option<String> {
    let key: Vec<u8> = "ProductName\0".bytes().flat_map(|b| [b, 0]).collect();
    let at = bytes.windows(key.len()).position(|w| w == key)? + key.len();
    let mut units = bytes[at..].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).peekable();
    // It starts at a multiple of 4 bytes.
    while units.next_if_eq(&0).is_some() {}
    let name: Vec<u16> = units.take(65).take_while(|u| *u != 0).collect();
    let name = String::from_utf16(&name).ok()?;
    let name = name.trim();
    let fine = !name.is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control);
    fine.then(|| name.to_string())
}

/// A name without its version and the words every installer has, so that the next version
/// is the same app. Pure — unit-tested.
pub fn app_key(name: &str) -> String {
    let lower = name.to_lowercase();
    let words: Vec<&str> = lower.split(|c: char| c.is_whitespace() || "_()[],".contains(c)).filter(|w| !w.is_empty()).collect();
    let said = |w: &&&str| {
        let number = w.strip_prefix('v').unwrap_or(w);
        let version = number.starts_with(|c: char| c.is_ascii_digit()) && number.contains('.') && !number.contains(|c: char| c.is_alphabetic());
        !version && !["setup", "installer", "install", "x64", "x86", "x86_64", "amd64", "win32", "win64", "64-bit", "32-bit", "version", "for", "windows"].contains(*w)
    };
    let kept: Vec<&str> = words.iter().filter(said).copied().collect();
    if kept.is_empty() { words.join(" ") } else { kept.join(" ") }
}

/// Case-sensitive substring search over raw bytes (installer strings are ASCII;
/// UTF-16 shows up too, so also try the naive wide form).
fn find_ascii(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return false;
    }
    if hay.windows(needle.len()).any(|w| w == needle) {
        return true;
    }
    // UTF-16LE: each ASCII byte followed by 0x00.
    let wide: Vec<u8> = needle.iter().flat_map(|b| [*b, 0]).collect();
    hay.len() >= wide.len() && hay.windows(wide.len()).any(|w| w == wide)
}

/// Read the head of a local installer for [`assess_bytes`]. Returns `None` when
/// the path isn't readable (a URL, or not downloaded yet).
pub fn read_head(path: &str, limit: usize) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut f = std::fs::File::open(path).ok()?;
    let mut buf = vec![0u8; limit];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nobody(_: Tier) -> Tally {
        Tally::default()
    }

    fn seen(tier: Tier, worked: bool) -> Seen {
        Seen { tier, worked, said: true, same_file: true, driver: false }
    }

    #[test]
    fn games_go_to_proton_and_tools_to_wine() {
        let tier = |name| recommend(&assess(name, None), &[], &nobody).tier();
        assert_eq!(tier("Notepad++"), Tier::Wine);
        assert_eq!(tier("Epic Games Launcher"), Tier::Proton);
        assert_eq!(tier("Valorant"), Tier::Vm);
        let unity = assess_bytes(&assess("Fun", None), b"..UnityPlayer.dll..");
        assert_eq!(recommend(&unity, &[], &nobody).tier(), Tier::Proton);
        // Which anti-cheat allows Proton is up to each game, so it's worth a try.
        let eac = assess_bytes(&assess("Fun", None), b"..EasyAntiCheat..");
        assert_eq!((eac.verdict, recommend(&eac, &[], &nobody).tier()), (Verdict::Risky, Tier::Proton));
    }

    #[test]
    fn what_failed_here_isnt_recommended_again() {
        let a = assess("SomeTool", None);
        let once = recommend(&a, &[seen(Tier::Wine, false)], &nobody);
        assert_eq!((once.tier(), once.proven), (Tier::Proton, false));
        let twice = recommend(&a, &[seen(Tier::Wine, false), seen(Tier::Proton, false)], &nobody);
        assert_eq!(twice.tier(), Tier::Vm);
        // Proton can't load a driver either.
        let driver = recommend(&a, &[Seen { driver: true, ..seen(Tier::Wine, false) }], &nobody);
        assert_eq!(driver.order, [Tier::Vm, Tier::Proton, Tier::Wine]);
    }

    #[test]
    fn only_the_same_file_working_here_is_proof() {
        let a = assess("SomeTool", None);
        assert!(recommend(&a, &[seen(Tier::Proton, true)], &nobody).proven);
        assert!(!recommend(&a, &[Seen { same_file: false, ..seen(Tier::Proton, true) }], &nobody).proven);
        // It did once, and then it didn't.
        assert!(!recommend(&a, &[seen(Tier::Wine, true), seen(Tier::Wine, false)], &nobody).proven);
        let everyone = |_| Tally { worked: 1_000_000, failed: 0 };
        assert!(!recommend(&a, &[], &everyone).proven);
    }

    #[test]
    fn others_change_a_guess_but_not_what_happened_here() {
        let a = assess("SomeTool", None);
        let others = |t| if t == Tier::Proton { Tally { worked: 40, failed: 2 } } else { Tally { worked: 1, failed: 30 } };
        assert_eq!(recommend(&a, &[], &others).tier(), Tier::Proton);
        assert_eq!(recommend(&a, &[seen(Tier::Wine, true)], &others).tier(), Tier::Wine);
        // One report is not much.
        let one = |t| if t == Tier::Vm { Tally { worked: 1, failed: 0 } } else { Tally::default() };
        assert_eq!(recommend(&a, &[], &one).tier(), Tier::Wine);
        let huge = |_| Tally { worked: u32::MAX, failed: u32::MAX };
        recommend(&a, &[], &huge);
    }

    #[test]
    fn the_products_name_is_read_from_the_file() {
        let wide = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let file = [b"MZ..".to_vec(), wide("ProductName\0\0"), wide("7-Zip \0"), wide("ProductVersion\0")].concat();
        assert_eq!(product_name(&file).as_deref(), Some("7-Zip"));
        assert_eq!(product_name(b"MZ"), None);
        assert_eq!(product_name(&wide("ProductName\0\0\0")), None);
        assert_eq!(product_name(&wide(&format!("ProductName\0{}", "a".repeat(200)))), None);
    }

    #[test]
    fn versions_of_an_app_are_one_app() {
        // manifestengine.org has the same function and the same list: server/compat.py there.
        for (name, key) in [
            ("7-Zip 24.08 (x64)", "7-zip"),
            ("Notepad++ v8.6.9 Setup", "notepad++"),
            ("Paint.NET", "paint.net"),
            ("Office 2019", "office 2019"),
            ("Setup", "setup"),
            ("Some_Tool-Setup v2.0.1 (x64)", "some tool-setup"),
            ("1.2.3", "1.2.3"),
            ("Notepad++ v8.6b", "notepad++ v8.6b"),
        ] {
            assert_eq!(app_key(name), key);
        }
    }

    #[test]
    fn kernel_anticheat_is_blocked() {
        let a = assess("Valorant", None);
        assert_eq!(a.verdict, Verdict::Blocked);
        assert!(a.reasons.iter().any(|r| r.contains("Vanguard")), "{a:?}");
        assert_eq!(recommend(&a, &[], &nobody).tier(), Tier::Vm);
    }

    #[test]
    fn cad_is_blocked_and_routed_to_a_vm() {
        let a = assess("SolidWorks 2024", Some("sldworks_setup.exe"));
        assert_eq!(a.verdict, Verdict::Blocked);
        assert_eq!(recommend(&a, &[], &nobody).tier(), Tier::Vm);
        assert!(a.reasons.iter().any(|r| r.contains("VM")), "{a:?}");
    }

    #[test]
    fn known_good_apps_pass_as_works() {
        assert_eq!(assess("Notepad++", None).verdict, Verdict::Works);
        assert_eq!(assess("7-Zip 23.01", Some("7z2301-x64.exe")).verdict, Verdict::Works);
    }

    #[test]
    fn unknown_apps_are_likely_and_say_so() {
        let a = assess("SomeInternalTool", Some("setup.exe"));
        assert_eq!(a.verdict, Verdict::Likely);
        assert!(a.reasons[0].contains("isn't in the compatibility list"), "{a:?}");
        assert_eq!(recommend(&a, &[], &nobody).tier(), Tier::Wine);
    }

    #[test]
    fn store_packaging_is_blocked() {
        assert_eq!(assess("Some App", Some("app.msix")).verdict, Verdict::Blocked);
        assert_eq!(assess("Some App", Some("app.appx")).verdict, Verdict::Blocked);
    }

    #[test]
    fn winetricks_hints_come_through() {
        let a = assess("Paint.NET", None);
        assert!(a.suggest_winetricks.contains(&"dotnet48".to_string()), "{a:?}");
    }

    #[test]
    fn installer_markers_override_an_innocent_name() {
        // Name looks harmless; the bytes say kernel driver.
        let base = assess("Fun Game", Some("setup.exe"));
        assert_eq!(base.verdict, Verdict::Likely);
        let scanned = assess_bytes(&base, b"....vgk.sys....");
        assert_eq!(scanned.verdict, Verdict::Blocked);
        assert!(scanned.reasons.iter().any(|r| r.contains("Vanguard")), "{scanned:?}");
        // The "unknown app" placeholder is dropped once we have a real finding.
        assert!(!scanned.reasons.iter().any(|r| r.starts_with("no known blockers")), "{scanned:?}");
    }

    #[test]
    fn markers_are_found_in_utf16_too() {
        let base = assess("Fun Game", None);
        // "vgk.sys" as UTF-16LE.
        let wide: Vec<u8> = b"vgk.sys".iter().flat_map(|b| [*b, 0]).collect();
        let scanned = assess_bytes(&base, &wide);
        assert_eq!(scanned.verdict, Verdict::Blocked, "{scanned:?}");
    }

    #[test]
    fn worst_verdict_wins_over_multiple_matches() {
        // Matches both "adobe" (Risky) and a blocked anti-cheat via the name.
        let a = assess("Adobe Photoshop with XIGNCODE", None);
        assert_eq!(a.verdict, Verdict::Blocked, "{a:?}");
    }

    #[test]
    fn verdict_ordering_is_worst_last() {
        assert!(Verdict::Blocked > Verdict::Risky);
        assert!(Verdict::Risky > Verdict::Likely);
        assert!(Verdict::Likely > Verdict::Works);
    }
}
