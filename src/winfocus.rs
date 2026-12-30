//! Tells Windows which of its windows the pointer is over, which one the keyboard is for,
//! and what size each has here.
//!
//! FreeRDP shows each Windows window as an X window but doesn't say when the desktop here
//! switches between them, and a click only says where on the screen it was. Under a Wayland
//! compositor every X window is at the same place, so without this it'd go to whichever
//! window Windows happens to have on top.
//!
//! The size is for when both sides change it at once, as when a window opens: FreeRDP can
//! then show it in a size Windows has already given up, with an empty part or a cut off one.
//!
//! It also keeps Windows' own marker off the screen, a window without anything in it that's
//! there before anything inside Windows runs that could hide it.
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::protocol::Event;

/// The number Windows knows a window by. FreeRDP puts it in the class: `RAIL\0RAIL:000200E6\0`.
fn handle_of(class: &[u8]) -> Option<u32> {
    let name = class.split(|b| *b == 0).nth(1)?;
    let hex = std::str::from_utf8(name).ok()?.strip_prefix("RAIL:")?;
    u32::from_str_radix(hex, 16).ok()
}

/// What Windows calls the one it marks such a connection with.
const MARKER: &[u8] = b"RemoteApp Marker Window";

fn listen(conn: &impl Connection, window: Window) {
    let events = EventMask::ENTER_WINDOW | EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
    let _ = conn.change_window_attributes(window, &ChangeWindowAttributesAux::new().event_mask(events));
}

fn listen_below(conn: &impl Connection, window: Window, depth: u8) {
    let Some(tree) = conn.query_tree(window).ok().and_then(|c| c.reply().ok()) else { return };
    for child in tree.children {
        listen(conn, child);
        if depth > 0 {
            listen_below(conn, child, depth - 1);
        }
    }
}

/// Takes the window off the screen if it's the marker. FreeRDP names it before or after
/// it shows it.
fn hide_marker(conn: &impl Connection, window: Window) -> Result<()> {
    let name = conn.get_property(false, window, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 64)?;
    if name.reply().is_ok_and(|n| n.value == MARKER) {
        conn.unmap_window(window)?;
        conn.flush()?;
    }
    Ok(())
}

/// How much larger than usual the desktop here wants things, in percent. Windows draws at
/// that size itself then. At 100% its text is tiny on a sharp screen.
pub fn scale() -> Option<u32> {
    let niri = |what: &str| {
        std::env::var_os("NIRI_SOCKET")?;
        let out = std::process::Command::new("niri").args(["msg", "--json", what]).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    };
    settle_scale(published_scale(), niri("outputs").as_ref(), niri("focused-output").as_ref())
}

/// Until the first X window opens, what's published under niri is a whole number, 200% for
/// 175%. A screen has to have that scale to believe it, otherwise it's the one of the
/// screen in use. Pure.
fn settle_scale(published: Option<u32>, outputs: Option<&serde_json::Value>, focused: Option<&serde_json::Value>) -> Option<u32> {
    let of = |output: &serde_json::Value| Some((output["logical"]["scale"].as_f64()? * 100.0).round() as u32);
    let real: Vec<u32> = outputs.and_then(|o| o.as_object()).into_iter().flat_map(|o| o.values().filter_map(of)).collect();
    if published.is_some_and(|p| real.contains(&p)) {
        return published;
    }
    focused.and_then(of).or(real.first().copied()).or(published)
}

fn published_scale() -> Option<u32> {
    let (conn, screen) = x11rb::connect(None).ok()?;
    let atom = |name: &str| Some(conn.intern_atom(false, name.as_bytes()).ok()?.reply().ok()?.atom);
    let read = |window: Window, what: u32| {
        Some(conn.get_property(false, window, what, AtomEnum::ANY, 0, 1 << 16).ok()?.reply().ok()?.value)
    };
    let owner = conn.get_selection_owner(atom(&format!("_XSETTINGS_S{screen}"))?).ok()?.reply().ok()?.owner;
    let settings = if owner == x11rb::NONE { None } else { read(owner, atom("_XSETTINGS_SETTINGS")?) };
    let dpi = settings.and_then(|s| dpi_of_settings(&s)).or_else(|| {
        let resources = read(conn.setup().roots[screen].root, AtomEnum::RESOURCE_MANAGER.into())?;
        dpi_of_resources(&String::from_utf8_lossy(&resources))
    })?;
    Some((dpi / 96.0 * 100.0).round() as u32)
}

/// `Xft/DPI` out of what a settings daemon publishes (the XSETTINGS format). Pure.
fn dpi_of_settings(data: &[u8]) -> Option<f64> {
    let little = *data.first()? == 0;
    let short = |at: usize| Some(<[u8; 2]>::try_from(data.get(at..at + 2)?).ok()?).map(|b| if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) });
    let long = |at: usize| Some(<[u8; 4]>::try_from(data.get(at..at + 4)?).ok()?).map(|b| if little { u32::from_le_bytes(b) } else { u32::from_be_bytes(b) });
    let mut at = 12;
    for _ in 0..long(8)? {
        let (kind, length) = (*data.get(at)?, short(at + 2)? as usize);
        let name = data.get(at + 4..at + 4 + length)?;
        let value = at + 4 + length.next_multiple_of(4) + 4;
        at = match kind {
            0 if name == b"Xft/DPI" => return Some(long(value)? as f64 / 1024.0).filter(|d| *d > 0.0),
            0 => value + 4,
            1 => value + 4 + (long(value)? as usize).next_multiple_of(4),
            _ => value + 8,
        };
    }
    None
}

/// `Xft.dpi` out of the X resources. Pure.
fn dpi_of_resources(text: &str) -> Option<f64> {
    text.lines().find_map(|l| l.strip_prefix("Xft.dpi:"))?.trim().parse().ok().filter(|d| *d > 0.0)
}

/// How long a window keeps a size before Windows is told.
const SETTLED: Duration = Duration::from_millis(250);

/// The next event, or nothing when there's none for that long.
fn next_event(conn: &x11rb::rust_connection::RustConnection, wait: Duration) -> Result<Option<Event>> {
    if let Some(event) = conn.poll_for_event()? {
        return Ok(Some(event));
    }
    let mut fd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut fd, 1, wait.as_millis() as i32) };
    Ok(conn.poll_for_event()?)
}

/// Runs until the display goes away.
pub fn follow(requests: &Path) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("no X display")?;
    let root = conn.setup().roots[screen].root;
    let new = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
    conn.change_window_attributes(root, &new)?;
    listen_below(&conn, root, 2);
    conn.flush()?;
    let mut count = 0u64;
    let mut sizes: HashMap<Window, (Instant, u16, u16)> = HashMap::new();
    loop {
        let settled: Vec<_> = sizes.iter().filter(|(_, s)| s.0.elapsed() >= SETTLED).map(|(w, s)| (*w, s.1, s.2)).collect();
        for (window, width, height) in settled {
            sizes.remove(&window);
            tell(&conn, requests, "size", window, &format!("-{width}-{height}"), &mut count)?;
        }
        let wait = if sizes.is_empty() { Duration::from_secs(3600) } else { SETTLED / 5 };
        match next_event(&conn, wait)? {
            Some(Event::CreateNotify(e)) if !e.override_redirect => {
                listen(&conn, e.window);
                conn.flush()?;
            }
            Some(Event::MapNotify(e)) => hide_marker(&conn, e.window)?,
            Some(Event::PropertyNotify(e)) if e.atom == u32::from(AtomEnum::WM_NAME) => hide_marker(&conn, e.window)?,
            Some(Event::ConfigureNotify(e)) if !e.override_redirect => {
                sizes.insert(e.window, (Instant::now(), e.width, e.height));
            }
            Some(Event::DestroyNotify(e)) => {
                sizes.remove(&e.window);
            }
            Some(Event::EnterNotify(e)) if e.mode != NotifyMode::GRAB && e.detail != NotifyDetail::INFERIOR => {
                tell(&conn, requests, "over", e.event, "", &mut count)?
            }
            Some(Event::FocusIn(e))
                if e.mode != NotifyMode::GRAB
                    && !matches!(e.detail, NotifyDetail::INFERIOR | NotifyDetail::POINTER) =>
            {
                tell(&conn, requests, "focus", e.event, "", &mut count)?
            }
            _ => (),
        }
    }
}

/// Leaves a note about a window for Windows, if it's one of its own.
fn tell(conn: &impl Connection, requests: &Path, what: &str, window: Window, more: &str, count: &mut u64) -> Result<()> {
    let class = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)?;
    // The window can be gone by now.
    let Some(handle) = class.reply().ok().and_then(|p| handle_of(&p.value)) else { return Ok(()) };
    *count += 1;
    let _ = std::fs::write(requests.join(format!("{what}-{handle}-{}-{count}{more}", std::process::id())), b"");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scale_no_screen_has_isnt_believed() {
        let screen = |scale: f64| serde_json::json!({ "logical": { "scale": scale } });
        let (one, two) = (serde_json::json!({ "a": screen(1.75) }), serde_json::json!({ "a": screen(1.75), "b": screen(2.0) }));
        let off = serde_json::json!({ "a": { "logical": null } });
        assert_eq!(settle_scale(Some(200), Some(&one), Some(&screen(1.75))), Some(175));
        assert_eq!(settle_scale(Some(200), Some(&two), Some(&screen(1.75))), Some(200));
        assert_eq!(settle_scale(None, Some(&one), None), Some(175));
        assert_eq!(settle_scale(Some(125), Some(&off), None), Some(125));
        assert_eq!(settle_scale(Some(125), None, None), Some(125));
    }

    #[test]
    fn the_scale_comes_from_where_desktops_say_it() {
        // Little endian, serial 1, three settings: a text, a colour and the one that matters.
        let mut data = vec![0, 0, 0, 0, 1, 0, 0, 0, 3, 0, 0, 0];
        data.extend(b"\x01\0\x05\0Theme\0\0\0\0\0\0\0\x05\0\0\0Adwai\0\0\0");
        data.extend(b"\x02\0\x03\0Red\0\0\0\0\0\x01\x02\x03\x04\x05\x06\x07\x08");
        data.extend(b"\0\0\x07\0Xft/DPI\0\0\0\0\0");
        data.extend((168 * 1024u32).to_le_bytes());
        assert_eq!(dpi_of_settings(&data), Some(168.0));
        for cut in 0..data.len() {
            assert_eq!(dpi_of_settings(&data[..cut]), None, "cut off at {cut}");
        }
        assert_eq!(dpi_of_resources("Xcursor.size:\t24\nXft.dpi:\t144\n"), Some(144.0));
        assert_eq!(dpi_of_resources("Xft.dpi: 0\n"), None);
    }

    #[test]
    fn a_window_is_known_by_its_class() {
        assert_eq!(handle_of(b"RAIL\0RAIL:000200E6\0"), Some(0x200E6));
        for other in [&b"firefox\0firefox\0"[..], b"RAIL\0RAIL:\0", b"RAIL:000200E6\0", b""] {
            assert_eq!(handle_of(other), None);
        }
    }
}
