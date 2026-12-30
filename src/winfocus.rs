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
    fn a_window_is_known_by_its_class() {
        assert_eq!(handle_of(b"RAIL\0RAIL:000200E6\0"), Some(0x200E6));
        for other in [&b"firefox\0firefox\0"[..], b"RAIL\0RAIL:\0", b"RAIL:000200E6\0", b""] {
            assert_eq!(handle_of(other), None);
        }
    }
}
