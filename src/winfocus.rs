//! Tells Windows which of its windows the pointer is over, which one the keyboard is for,
//! what size each has here, and where it is.
//!
//! FreeRDP shows each Windows window as an X window but doesn't say when the desktop here
//! switches between them, and a click only says where on the screen it was. Under a Wayland
//! compositor every X window is at the same place, so without this it'd go to whichever
//! window Windows happens to have on top.
//!
//! The size is for when both sides change it at once, as when a window opens: FreeRDP can
//! then show it in a size Windows has already given up, with an empty part or a cut off one.
//!
//! It also has what is a window in Windows shown as one here. The desktop takes some of them for
//! menus, which can't be moved and don't get the keyboard.
//!
//! And it keeps Windows' own marker off the screen, a window without anything in it that's
//! there before anything inside Windows runs that could hide it.
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _, XIEventMask};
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
    let events = EventMask::ENTER_WINDOW | EventMask::LEAVE_WINDOW | EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE | EventMask::STRUCTURE_NOTIFY;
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

/// The parts of X that say what kind of window something is.
struct Kinds {
    kind: Atom,
    dialog: Atom,
    normal: Atom,
    actions: Atom,
    close: Atom,
    /// xwayland-satellite takes a dialog of another window for a menu if it has no frame and
    /// a fixed size. FreeRDP's never have a frame, so none could be moved.
    satellite: bool,
}

impl Kinds {
    fn new(conn: &impl Connection, root: Window) -> Result<Self> {
        let atom = |name: &str| -> Result<Atom> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let check = conn.get_property(false, root, atom("_NET_SUPPORTING_WM_CHECK")?, AtomEnum::WINDOW, 0, 1)?.reply()?;
        let manager = check.value32().and_then(|mut v| v.next());
        let name = match manager {
            Some(w) => conn.get_property(false, w, atom("_NET_WM_NAME")?, AtomEnum::ANY, 0, 64)?.reply().map(|n| n.value).unwrap_or_default(),
            None => Vec::new(),
        };
        Ok(Self {
            kind: atom("_NET_WM_WINDOW_TYPE")?,
            dialog: atom("_NET_WM_WINDOW_TYPE_DIALOG")?,
            normal: atom("_NET_WM_WINDOW_TYPE_NORMAL")?,
            actions: atom("_NET_WM_ALLOWED_ACTIONS")?,
            close: atom("_NET_WM_ACTION_CLOSE")?,
            satellite: name == b"xwayland-satellite",
        })
    }

    fn atoms(&self, conn: &impl Connection, window: Window, what: Atom) -> Vec<Atom> {
        let read = conn.get_property(false, window, what, AtomEnum::ATOM, 0, 32).ok().and_then(|c| c.reply().ok());
        read.and_then(|p| p.value32().map(|v| v.collect())).unwrap_or_default()
    }

    /// Whether the desktop would take it for a menu though it's a window. What has something
    /// to close it with is one.
    fn mistaken(&self, conn: &impl Connection, window: Window) -> bool {
        self.satellite && self.atoms(conn, window, self.kind).contains(&self.dialog) && self.atoms(conn, window, self.actions).contains(&self.close)
    }

    /// Whether the desktop takes it for a menu as it is now, rightly or not. FreeRDP can show a
    /// window before it knows that there's something to close it with.
    fn menulike(&self, conn: &impl Connection, window: Window) -> bool {
        let owner = || conn.get_property(false, window, AtomEnum::WM_TRANSIENT_FOR, AtomEnum::WINDOW, 0, 1).ok().and_then(|c| c.reply().ok());
        self.satellite && self.atoms(conn, window, self.kind).contains(&self.dialog) && owner().is_some_and(|o| o.value_len > 0)
    }
}

/// How a window came onto the screen.
#[derive(Default)]
struct Shown {
    /// Shown as a menu. The desktop only looks at that when it appears.
    menu: bool,
    /// When it was last said to be a window: the desktop may have looked just before.
    corrected: Option<Instant>,
    /// A menu that came when there was no window for it to belong to. The desktop then makes it
    /// a window of its own, which floats about and gets the keyboard.
    stray: bool,
}

/// Shows the stray menus anew, now that there's a window for them to belong to.
fn take_in(conn: &impl Connection, shown: &mut HashMap<Window, Shown>) -> Result<()> {
    for (window, how) in shown.iter_mut().filter(|(_, how)| how.stray) {
        how.stray = false;
        let now = conn.get_window_attributes(*window)?.reply();
        if now.is_ok_and(|n| n.override_redirect && n.map_state != MapState::UNMAPPED) {
            conn.unmap_window(*window)?;
            conn.map_window(*window)?;
        }
    }
    conn.flush()?;
    Ok(())
}

/// Sees to it that a window of Windows is one here too, not a menu. FreeRDP says what it is
/// whenever its style changes.
fn as_window(conn: &impl Connection, kinds: &Kinds, shown: &mut HashMap<Window, Shown>, window: Window) -> Result<()> {
    let Ok(now) = conn.get_window_attributes(window)?.reply() else { return Ok(()) };
    let class = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)?;
    if now.override_redirect || class.reply().ok().and_then(|p| handle_of(&p.value)).is_none() {
        return Ok(());
    }
    let how = shown.entry(window).or_default();
    if kinds.mistaken(conn, window) {
        let kind = kinds.normal.to_ne_bytes();
        conn.change_property(PropMode::REPLACE, window, kinds.kind, AtomEnum::ATOM, 32, 1, &kind)?;
        how.corrected = Some(Instant::now());
    }
    if how.menu && now.map_state != MapState::UNMAPPED && !kinds.menulike(conn, window) {
        *how = Shown::default();
        conn.unmap_window(window)?;
        conn.map_window(window)?;
    }
    conn.flush()?;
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

/// Asks to hear of mouse buttons wherever they're pressed and let go. Without that a lost one
/// stays lost.
fn listen_buttons(conn: &impl Connection, root: Window) -> Result<()> {
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let all = xinput::EventMask { deviceid: xinput::Device::ALL_MASTER.into(), mask: vec![XIEventMask::RAW_BUTTON_PRESS | XIEventMask::RAW_BUTTON_RELEASE] };
    conn.xinput_xi_select_events(root, &[all])?.check()?;
    Ok(())
}

/// Whether the window the pointer left never heard that the button was let go. If a menu is in
/// front of it by then, as while a panel is pulled out, X can have the pointer leave first and
/// tell no window. It leaves at that very moment then, and a while later otherwise. Pure.
fn unheard(let_go: Option<Timestamp>, left: &LeaveNotifyEvent) -> bool {
    let at_once = let_go.is_some_and(|t| left.time.wrapping_sub(t) <= 2);
    at_once && left.mode == NotifyMode::NORMAL && left.detail == NotifyDetail::ANCESTOR && !left.state.contains(KeyButMask::BUTTON1)
}

/// Tells the window that the button was let go. Windows would keep it held until the next click.
fn let_go(conn: &impl Connection, left: &LeaveNotifyEvent) -> Result<()> {
    if handle(conn, left.event)?.is_none() {
        return Ok(());
    }
    let event = ButtonReleaseEvent { response_type: BUTTON_RELEASE_EVENT, detail: 1, child: x11rb::NONE, state: left.state | KeyButMask::BUTTON1, sequence: 0, time: left.time, root: left.root, event: left.event, root_x: left.root_x, root_y: left.root_y, event_x: left.event_x, event_y: left.event_y, same_screen: true };
    conn.send_event(false, left.event, EventMask::BUTTON_RELEASE, event)?;
    conn.flush()?;
    Ok(())
}

/// Has the desktop drag a window from here on, as it would by a title bar. Windows doesn't get to
/// see where the button is let go then. It's told that that was in the far corner, so that it
/// isn't a click on the window.
fn drag(conn: &impl Connection, root: Window, moveresize: Atom, window: Window) -> Result<()> {
    let (at, size) = (conn.query_pointer(root)?.reply()?, conn.get_geometry(root)?.reply()?);
    let (x, y) = (size.width as i16 - 1, size.height as i16 - 1);
    let_go(conn, &LeaveNotifyEvent { time: x11rb::CURRENT_TIME, root, event: window, root_x: x, root_y: y, event_x: x, event_y: y, ..Default::default() })?;
    const MOVE: u32 = 8;
    let ask = ClientMessageEvent::new(32, window, moveresize, [at.root_x as u32, at.root_y as u32, MOVE, 1, 1]);
    conn.send_event(false, root, EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY, ask)?;
    conn.flush()?;
    Ok(())
}

/// How long a window keeps a size before Windows is told.
const SETTLED: Duration = Duration::from_millis(250);

/// Which window Windows wants dragged: `131372 639028...\n`, the number and when. It's there for a
/// moment before all of that is in it. Pure.
fn dragged_of(note: &str) -> Option<u32> {
    note.strip_suffix('\n')?.split_once(' ')?.0.parse().ok()
}

/// How often to look whether Windows wants a window dragged, while the button is held.
const DRAGGING: Duration = Duration::from_millis(15);

/// How soon after a correction the desktop may still have seen what was there before.
const JUST_NOW: Duration = Duration::from_millis(100);

/// The next event, or nothing when there's none for that long.
fn next_event(conn: &x11rb::rust_connection::RustConnection, wait: Duration) -> Result<Option<Event>> {
    if let Some(event) = conn.poll_for_event()? {
        return Ok(Some(event));
    }
    let mut fd = libc::pollfd { fd: conn.stream().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut fd, 1, wait.as_millis() as i32) };
    Ok(conn.poll_for_event()?)
}

/// Size and place as they go into a note's name, where a minus has a meaning already. Pure.
fn place(width: u16, height: u16, x: i16, y: i16) -> String {
    format!("-{width}-{height}-{x}-{y}").replace("--", "-n")
}

/// Runs until the display goes away.
pub fn follow(requests: &Path) -> Result<()> {
    let (conn, screen) = x11rb::connect(None).context("no X display")?;
    let root = conn.setup().roots[screen].root;
    let new = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
    conn.change_window_attributes(root, &new)?;
    listen_below(&conn, root, 2);
    conn.flush()?;
    let kinds = Kinds::new(&conn, root)?;
    if kinds.satellite {
        let _ = listen_buttons(&conn, root);
    }
    let mut released: Option<Timestamp> = None;
    let moveresize = conn.intern_atom(false, b"_NET_WM_MOVERESIZE")?.reply()?.atom;
    // Where Windows says which window is being dragged by a part with nothing in it.
    let dragged = requests.with_file_name("drag");
    // What that said when the button was pressed, so what's about an earlier time.
    let mut noted = String::new();
    // The window the pointer is over, and the one the button is held on.
    let (mut under, mut held): (Option<Window>, Option<Window>) = (None, None);
    let mut shown: HashMap<Window, Shown> = HashMap::new();
    let mut count = 0u64;
    let mut sizes: HashMap<Window, Instant> = HashMap::new();
    // The window a menu belongs to for xwayland-satellite: the one that had the keyboard last, for
    // as long as it's there. One the pointer is over will do as well, but X says that before
    // xwayland-satellite knows.
    let mut owner: Option<Window> = None;
    loop {
        let settled: Vec<_> = sizes.iter().filter(|(_, since)| since.elapsed() >= SETTLED).map(|(w, _)| *w).collect();
        for window in settled {
            sizes.remove(&window);
            let (size, at) = (conn.get_geometry(window)?, conn.translate_coordinates(window, root, 0, 0)?);
            // The window can be gone by now.
            let (Ok(size), Ok(at)) = (size.reply(), at.reply()) else { continue };
            tell(&conn, requests, "size", window, &place(size.width, size.height, at.dst_x, at.dst_y), &mut count)?;
        }
        if let (Some(window), Ok(note)) = (held, std::fs::read_to_string(&dragged)) {
            if note != noted && dragged_of(&note).is_some() && dragged_of(&note) == handle(&conn, window)? {
                held = None;
                // It can be gone by now.
                let _ = drag(&conn, root, moveresize, window);
            }
        }
        let wait = if held.is_some() { DRAGGING } else if sizes.is_empty() { Duration::from_secs(3600) } else { SETTLED / 5 };
        match next_event(&conn, wait)? {
            Some(Event::CreateNotify(e)) if !e.override_redirect => {
                listen(&conn, e.window);
                conn.flush()?;
                as_window(&conn, &kinds, &mut shown, e.window)?;
            }
            Some(Event::MapNotify(e)) => {
                hide_marker(&conn, e.window)?;
                // The window itself says so as well.
                if e.event == root {
                    let late = shown.get(&e.window).and_then(|s| s.corrected).is_some_and(|c| c.elapsed() < JUST_NOW);
                    let menu = e.override_redirect || late || kinds.menulike(&conn, e.window);
                    let ours = || conn.get_property(false, e.window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64).ok().and_then(|c| c.reply().ok());
                    let how = shown.entry(e.window).or_default();
                    how.menu = menu;
                    how.stray = kinds.satellite && e.override_redirect && owner.is_none() && ours().is_some_and(|p| handle_of(&p.value).is_some());
                    if !e.override_redirect {
                        sizes.insert(e.window, Instant::now());
                    }
                    if menu && !e.override_redirect {
                        as_window(&conn, &kinds, &mut shown, e.window)?;
                    }
                }
            }
            Some(Event::PropertyNotify(e)) if e.atom == kinds.kind => as_window(&conn, &kinds, &mut shown, e.window)?,
            Some(Event::PropertyNotify(e)) if e.atom == u32::from(AtomEnum::WM_NAME) => hide_marker(&conn, e.window)?,
            Some(Event::ConfigureNotify(e)) if !e.override_redirect => {
                sizes.insert(e.window, Instant::now());
            }
            Some(Event::UnmapNotify(e)) => {
                owner = owner.filter(|w| *w != e.window);
                if let Some(how) = shown.get_mut(&e.window) {
                    how.stray = false;
                }
            }
            Some(Event::DestroyNotify(e)) => {
                owner = owner.filter(|w| *w != e.window);
                under = under.filter(|w| *w != e.window);
                sizes.remove(&e.window);
                shown.remove(&e.window);
            }
            Some(Event::XinputRawButtonPress(e)) if e.detail == 1 => {
                noted = std::fs::read_to_string(&dragged).unwrap_or_default();
                held = under;
            }
            Some(Event::XinputRawButtonRelease(e)) if e.detail == 1 => {
                released = Some(e.time);
                held = None;
            }
            Some(Event::LeaveNotify(e)) if unheard(released, &e) => {
                released = None;
                let_go(&conn, &e)?
            }
            Some(Event::EnterNotify(e)) if e.mode != NotifyMode::GRAB && e.detail != NotifyDetail::INFERIOR => {
                under = Some(e.event);
                tell(&conn, requests, "over", e.event, "", &mut count)?
            }
            Some(Event::FocusIn(e))
                if e.mode != NotifyMode::GRAB
                    && !matches!(e.detail, NotifyDetail::INFERIOR | NotifyDetail::POINTER) =>
            {
                if !shown.get(&e.event).is_some_and(|s| s.menu) {
                    owner = Some(e.event);
                    take_in(&conn, &mut shown)?;
                }
                tell(&conn, requests, "focus", e.event, "", &mut count)?
            }
            _ => (),
        }
    }
}

/// The number Windows knows it by, if it's one of its own and still there.
fn handle(conn: &impl Connection, window: Window) -> Result<Option<u32>> {
    let class = conn.get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 64)?;
    Ok(class.reply().ok().and_then(|p| handle_of(&p.value)))
}

/// Leaves a note about a window for Windows, if it's one of its own.
fn tell(conn: &impl Connection, requests: &Path, what: &str, window: Window, more: &str, count: &mut u64) -> Result<()> {
    let Some(handle) = handle(conn, window)? else { return Ok(()) };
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
    fn a_place_left_of_the_screen_stays_one_word() {
        assert_eq!(place(1505, 875, 0, 40), "-1505-875-0-40");
        assert_eq!(place(640, 480, -12, -3), "-640-480-n12-n3");
    }

    #[test]
    fn a_button_let_go_unheard_is_told_from_one_that_wasnt() {
        let left = |time, detail, state| LeaveNotifyEvent { time, detail, state, ..Default::default() };
        let (none, held) = (KeyButMask::default(), KeyButMask::BUTTON1);
        assert!(unheard(Some(500), &left(500, NotifyDetail::ANCESTOR, none)));
        assert!(unheard(Some(u32::MAX), &left(1, NotifyDetail::ANCESTOR, none)));
        for (at, other) in [(Some(500), left(514, NotifyDetail::ANCESTOR, none)), (Some(500), left(499, NotifyDetail::ANCESTOR, none)), (Some(500), left(500, NotifyDetail::ANCESTOR, held)), (Some(500), left(500, NotifyDetail::NONLINEAR, none)), (None, left(500, NotifyDetail::ANCESTOR, none))] {
            assert!(!unheard(at, &other));
        }
    }

    #[test]
    fn a_note_about_a_drag_counts_once_its_whole() {
        assert_eq!(dragged_of("131372 639028\n"), Some(131372));
        for part in ["", "1313", "131372 639028", "131372\n", "x 1\n"] {
            assert_eq!(dragged_of(part), None);
        }
    }

    #[test]
    fn a_window_is_known_by_its_class() {
        assert_eq!(handle_of(b"RAIL\0RAIL:000200E6\0"), Some(0x200E6));
        for other in [&b"firefox\0firefox\0"[..], b"RAIL\0RAIL:\0", b"RAIL:000200E6\0", b""] {
            assert_eq!(handle_of(other), None);
        }
    }
}
