//! Opening Windows programs, with stand-ins for Wine, umu and zenity: what's asked, what's
//! offered when something fails, and what's kept and sent about it.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const PREPARES: &str = "mkdir -p \"$WINEPREFIX/drive_c\"; : > \"$WINEPREFIX/system.reg\"";

impl Home {
    /// `wine` and `proton` are what those do with a program. `clicks` are the answers, in
    /// order: the name of a button, or nothing for Close.
    fn new(name: &str, wine: &str, proton: &str, clicks: &[&str]) -> Home {
        let home = Home(std::env::temp_dir().join(format!("manifest-windows-{name}-{}", std::process::id())));
        let _ = fs::remove_dir_all(&home.0);
        fs::create_dir_all(home.0.join("bin")).unwrap();
        home.program("wine", &format!("case $1 in --version) echo wine-10.0; exit ;; wineboot) {PREPARES}; exit ;; esac\necho \"wine $*\" >> \"$HOME/ran\"\n{wine}"));
        home.program("winetricks", "echo \"winetricks $*\" >> \"$HOME/ran\"");
        home.program("umu-run", &format!("if [ -z \"$1\" ]; then {PREPARES}; exit 1; fi\necho \"proton $*\" >> \"$HOME/ran\"\n{proton}"));
        // Like the real one: the first button ends with 0, and another says its name.
        home.program("zenity", r#"
case $1 in --question) ;; *) echo "$*" >> "$HOME/shown"; exit ;; esac
echo "$*" >> "$HOME/asked"
click=$(head -n 1 "$HOME/clicks"); sed -i 1d "$HOME/clicks"
for a in "$@"; do case $a in --ok-label=*) [ "${a#*=}" != "$click" ] || exit 0 ;; --extra-button=*) [ "${a#*=}" != "$click" ] || { echo "$click"; exit 1; } ;; esac; done
[ -z "$click" ] || echo "NO BUTTON $click" >> "$HOME/asked"
exit 1"#);
        fs::write(home.0.join("clicks"), clicks.iter().map(|c| format!("{c}\n")).collect::<String>()).unwrap();
        home
    }

    fn program(&self, name: &str, text: &str) {
        let path = self.0.join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn file(&self, name: &str, product: &str) -> PathBuf {
        let wide = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let path = self.0.join(name);
        fs::write(&path, [b"MZ".to_vec(), wide("ProductName\0\0"), wide(&format!("{product}\0"))].concat()).unwrap();
        path
    }

    fn manifest(&self, args: &[&str], site: &str) -> Output {
        let path = format!("{}:/usr/bin:/bin", self.0.join("bin").display());
        Command::new(env!("CARGO_BIN_EXE_manifest")).args(args)
            .env_clear().env("HOME", &self.0).env("PATH", path).env("DISPLAY", ":9").env("USER", "ada").env("MANIFEST_COMPAT_SITE", site)
            .output().unwrap()
    }

    fn open(&self, file: &std::path::Path) -> Option<i32> {
        self.manifest(&["__winopen", file.to_str().unwrap()], "http://127.0.0.1:9").status.code()
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.0.join(name)).unwrap_or_default()
    }

    fn outcomes(&self) -> String {
        self.read(".local/state/manifest-os/windows/outcomes.jsonl")
    }
}

const MISSING: &str = "echo 'err:module:import_dll Library VCRUNTIME140.dll (which is needed by L\"C:\\\\a.exe\") not found' >&2; exit 53";

#[test]
fn what_failed_in_wine_is_tried_in_proton_and_remembered() {
    let home = Home::new("next", "echo 'wine: Unhandled page fault on read' >&2; exit 5", "exit 0", &["Use Wine", "Don't share", "Use Proton", "It worked"]);
    let file = home.file("tool.exe", "Some Tool 1.2");
    assert_eq!(home.open(&file), Some(0), "{}", home.read("shown"));
    let ran = home.read("ran");
    assert_eq!(ran.lines().map(|l| l.split(' ').next().unwrap()).collect::<Vec<_>>(), ["wine", "proton"], "{ran}");
    let asked = home.read("asked");
    assert!(asked.contains("Recommended: Wine") && asked.contains("It crashed.") && !asked.contains("NO BUTTON"), "{asked}");
    let kept = home.outcomes();
    assert!(kept.contains(r#""tier":"wine","runner":"wine-10.0","worked":false"#) && kept.contains(r#""tier":"proton","runner":"proton","worked":true,"said":true"#), "{kept}");
    // Their prefixes are apart.
    assert!(home.0.join(".local/share/manifest-os/wine/tool/system.reg").exists() && home.0.join(".local/share/manifest-os/proton/tool/system.reg").exists());

    // The same file opens in what worked, and nobody is asked how.
    fs::write(home.0.join("asked"), "").unwrap();
    home.open(&file);
    assert!(home.read("ran").ends_with(&format!("proton {}\n", file.display())), "{}", home.read("ran"));
    assert!(!home.read("asked").contains("How do you want"), "{}", home.read("asked"));

    // For the next version it's only advice.
    let next = home.file("tool-2.exe", "Some Tool 1.3");
    let check = home.manifest(&["compat", "check", next.to_str().unwrap()], "http://127.0.0.1:9");
    let said = String::from_utf8(check.stdout).unwrap();
    assert!(said.starts_with("Some Tool 1.3: try Proton") && said.contains("another version of it didn't work here with Wine"), "{said}");
}

#[test]
fn whats_missing_is_added_in_one_click() {
    let wine = format!("[ ! -e \"$HOME/fixed\" ] || exit 0\n{MISSING}");
    let home = Home::new("fix", &wine, "", &["Use Wine", "Don't share", "Add it and try again", "It worked"]);
    home.program("winetricks", "echo \"winetricks $*\" >> \"$HOME/ran\"; : > \"$HOME/fixed\"");
    assert_eq!(home.open(&home.file("a.exe", "A")), Some(0));
    let ran = home.read("ran");
    assert!(ran.contains("winetricks -q vcrun2022") && ran.matches("wine /").count() == 2, "{ran}");
    assert!(home.read("asked").contains("It needs vcruntime140.dll"), "{}", home.read("asked"));
}

#[test]
fn what_stops_umu_itself_says_nothing_about_the_app() {
    // As umu does it: the reason, and then an end that looks fine.
    let umu = "printf 'Traceback (most recent call last):\\n  File \"/x/umu/umu_run.py\", line 1, in f\\nOSError: no network\\n' >&2; exit 0";
    let home = Home::new("umu", "", umu, &["Use Proton"]);
    assert_eq!(home.open(&home.file("a.exe", "A")), Some(75));
    assert!(home.read("shown").contains("OSError: no network"), "{}", home.read("shown"));
    assert_eq!(home.outcomes(), "");
}

#[test]
fn closing_a_question_runs_nothing() {
    let home = Home::new("close", "", "", &[""]);
    assert_eq!(home.open(&home.file("a.exe", "A")), Some(75));
    assert_eq!((home.read("ran"), home.outcomes()), (String::new(), String::new()));
}

#[test]
fn a_file_with_an_odd_name_is_one_argument() {
    let home = Home::new("name", "printf '%s\\n' \"$1\" > \"$HOME/got\"", "", &["Use Wine", "It worked"]);
    let file = home.file("it's $(touch hacked) & <b>.exe", "A");
    assert_eq!(home.open(&file), Some(0));
    assert_eq!(home.read("got").trim_end(), file.to_str().unwrap());
    assert!(!home.0.join("hacked").exists());
}

/// One request: all of it, and answered with `status`.
fn server(status: &'static str, answers: usize) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let site = format!("http://{}", listener.local_addr().unwrap());
    let all = std::thread::spawn(move || {
        (0..answers).map(|_| {
            let (mut c, _) = listener.accept().unwrap();
            c.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let (mut got, mut part) = (Vec::new(), [0; 4096]);
            loop {
                let n = c.read(&mut part).unwrap_or(0);
                got.extend(&part[..n]);
                let text = String::from_utf8_lossy(&got);
                let length = text.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length: ").and_then(|n| n.trim().parse::<usize>().ok())).unwrap_or(0);
                if n == 0 || text.find("\r\n\r\n").is_some_and(|at| got.len() >= at + 4 + length) {
                    break;
                }
            }
            c.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
            String::from_utf8_lossy(&got).into_owned()
        }).collect()
    });
    (site, all)
}

#[test]
fn nothing_is_sent_until_someone_says_so() {
    let home = Home::new("share", "echo 'wine: Unhandled page fault' >&2; exit 5", "", &["Use Wine", "", ""]);
    let secret = home.file("Ada Lovelace taxes.exe", "Tax Tool");
    let queue = ".local/state/manifest-os/windows/to-share.jsonl";
    home.open(&secret);
    assert!(home.read("asked").contains("Do you want to help others"), "{}", home.read("asked"));
    // Closing it is a no, and it isn't asked again.
    assert_eq!((home.read(".config/manifest-os/share-windows-apps").as_str(), home.read(queue).as_str()), ("off\n", ""));
    fs::write(home.0.join("clicks"), "Use Wine\n\n").unwrap();
    fs::write(home.0.join("asked"), "").unwrap();
    home.open(&secret);
    assert!(!home.read("asked").contains("Do you want to help others"), "{}", home.read("asked"));

    // On: the list of what others found, and then the report. What happened before stays.
    let (site, got) = server("200 OK", 3);
    home.manifest(&["compat", "share", "on"], &site);
    fs::write(home.0.join("clicks"), "Use Wine\n\n").unwrap();
    home.manifest(&["__winopen", secret.to_str().unwrap()], &site);
    let got = got.join().unwrap();
    let sent = got.iter().find(|r| r.starts_with("POST /api/compat")).expect("a report");
    assert!(sent.contains(r#""app":"Tax Tool""#) && sent.matches(r#""day""#).count() == 1, "{sent}");
    for never in ["Ada", "ada", home.0.to_str().unwrap()] {
        assert!(!sent.contains(never), "{never}: {sent}");
    }
    assert_eq!(home.read(queue), "", "it's sent once");

    // Without a connection it waits, and off throws it away.
    fs::write(home.0.join("clicks"), "Use Wine\n\n").unwrap();
    home.open(&secret);
    assert_eq!(home.read(queue).lines().count(), 1);
    home.manifest(&["compat", "share", "off"], &site);
    assert_eq!(home.read(queue), "");
}

#[test]
fn the_menu_opens_apps_in_their_own_prefix() {
    let home = Home::new("menu", "printf '%s\\n' \"$WINEPREFIX\" \"$@\" > \"$HOME/got\"", "printf '%s\\n' \"$PROTONPATH $GAMEID $WINEPREFIX\" \"$@\" > \"$HOME/got\"", &[]);
    let share = home.0.join(".local/share/manifest-os");
    for tier in ["wine", "proton"] {
        fs::create_dir_all(share.join(tier).join("fun/drive_c/Fun")).unwrap();
        fs::write(share.join(tier).join("fun/drive_c/Fun/fun.exe"), "MZ").unwrap();
    }
    // As older menu entries have it.
    let out = home.manifest(&["__winrun", "fun", "Fun/fun.exe", "--full-screen"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(home.read("got"), format!("{0}\n{0}/drive_c/Fun/fun.exe\n--full-screen\n", share.join("wine/fun").display()));
    let out = home.manifest(&["__winrun", "--tier", "proton", "--game-id", "umu-1", "fun", "Fun/fun.exe"], "");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(home.read("got").starts_with(&format!("GE-Proton umu-1 {}\n", share.join("proton/fun").display())), "{}", home.read("got"));
    // Whoever closed an app isn't asked how it was.
    assert_eq!(home.read("asked"), "");
    assert_eq!(home.manifest(&["__winrun", "gone", "x.exe"], "").status.code(), Some(1));
}

#[test]
fn a_second_app_in_a_prefix_doesnt_wait_for_the_first() {
    let proton = format!("echo \"$PROTON_VERB $WINEDLLOVERRIDES\" >> \"$HOME/how\"; [ ! -e \"$HOME/missing\" ] || {{ {MISSING}; }}; exit 3");
    let home = Home::new("second", "", &proton, &["Don't share", "Add it"]);
    let prefix = home.0.join(".local/share/manifest-os/proton/fun");
    fs::create_dir_all(prefix.join("drive_c")).unwrap();
    for made in ["system.reg", "drive_c/a.exe"] {
        fs::write(prefix.join(made), "MZ").unwrap();
    }
    let run = || home.manifest(&["__winrun", "--tier", "proton", "fun", "a.exe"], "").status.code();
    assert_eq!(run(), Some(3));
    // As Proton's own looks from outside: a name, and the prefix with one folder more.
    home.program("wineserver", "read line");
    let mut first = Command::new(home.0.join("bin/wineserver")).env("WINEPREFIX", prefix.join("pfx/")).stdin(std::process::Stdio::piped()).spawn().unwrap();
    let named = format!("/proc/{}/comm", first.id());
    while fs::read_to_string(&named).unwrap().trim() != "wineserver" {
        std::thread::yield_now();
    }
    assert_eq!(run(), Some(3));
    // What's missing can't be added now, and that's said.
    fs::write(home.0.join("missing"), "").unwrap();
    assert_eq!(run(), Some(53));
    assert!(home.read("shown").contains("still open") && !home.read("ran").contains("winetricks"), "{}", home.read("shown"));
    first.kill().unwrap();
    first.wait().unwrap();
    assert_eq!(home.read("how"), " \nruninprefix lsteamclient=d\nruninprefix lsteamclient=d\n");
}

#[test]
fn the_big_download_is_only_announced_when_there_is_one() {
    let home = Home::new("announce", "", "exit 0", &[]);
    let fun = home.0.join(".local/share/manifest-os/proton/fun");
    fs::create_dir_all(fun.join("drive_c")).unwrap();
    fs::write(fun.join("drive_c/a.exe"), "MZ").unwrap();
    let said = |more: &[&str]| {
        let _ = fs::remove_file(fun.join("system.reg"));
        let args = [&["__winrun", "--tier", "proton"], more, &["fun", "a.exe"]].concat();
        String::from_utf8(home.manifest(&args, "").stdout).unwrap()
    };
    assert!(said(&[]).contains("1 GB"));
    let there = home.0.join(".local/share/Steam/compatibilitytools.d/GE-Proton11-20-x86_64");
    fs::create_dir_all(&there).unwrap();
    fs::write(there.join("proton"), "").unwrap();
    for how in [&[][..], &["--proton-version", "GE-Proton11-20"]] {
        let said = said(how);
        assert!(said.contains("Getting Proton ready for this app") && !said.contains("1 GB"), "{said}");
    }
}
