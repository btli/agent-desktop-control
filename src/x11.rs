#![forbid(unsafe_code)]

//! Pure-Rust X11 inspection, occlusion detection, temporary raise/restack,
//! and optional tiling for multi-agent window visibility on Openbox/TigerVNC.

use anyhow::{Context, Result, ensure};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    AtomEnum, CLIENT_MESSAGE_EVENT, ClientMessageData, ClientMessageEvent, ConfigureWindowAux,
    ConnectionExt as _, EventMask, MapState, StackMode, Window,
};
use x11rb::rust_connection::{DefaultStream, RustConnection};

/// Bottom clearance reserved for the tint2 taskbar when tiling windows.
const TASKBAR_MARGIN: u32 = 36;
/// Brief settle after raising an occluded window so the X framebuffer repaints.
const RAISE_SETTLE: Duration = Duration::from_millis(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn intersects(self, other: Rect) -> bool {
        if self.width == 0 || self.height == 0 || other.width == 0 || other.height == 0 {
            return false;
        }
        let ax2 = i64::from(self.x) + i64::from(self.width);
        let ay2 = i64::from(self.y) + i64::from(self.height);
        let bx2 = i64::from(other.x) + i64::from(other.width);
        let by2 = i64::from(other.y) + i64::from(other.height);
        i64::from(self.x) < bx2
            && ax2 > i64::from(other.x)
            && i64::from(self.y) < by2
            && ay2 > i64::from(other.y)
    }

    pub fn intersection_area(self, other: Rect) -> u64 {
        if !self.intersects(other) {
            return 0;
        }
        let x1 = i64::from(self.x).max(i64::from(other.x));
        let y1 = i64::from(self.y).max(i64::from(other.y));
        let x2 = (i64::from(self.x) + i64::from(self.width))
            .min(i64::from(other.x) + i64::from(other.width));
        let y2 = (i64::from(self.y) + i64::from(self.height))
            .min(i64::from(other.y) + i64::from(other.height));
        ((x2 - x1).max(0) as u64) * ((y2 - y1).max(0) as u64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TileSlot {
    Left,
    Right,
    Auto,
}

impl TileSlot {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestackRestore {
    pub window_id: u32,
    pub prev_above: u32,
}

/// Abstract display operations so proxy unit tests require no X11 server.
pub trait DisplayOps: Send {
    /// Returns `Some(true)` if another non-same-PID mapped window is stacked
    /// above and intersects `window_id`, `Some(false)` if unoccluded, or `None`
    /// if X11 is unavailable or the window is not found.
    fn is_occluded(&self, window_id: u64, target_pid: Option<u32>) -> Option<bool>;

    /// Raise `window_id` to the top of the X11 stack without activating it,
    /// returning a handle to restore its prior stacking position afterward.
    fn raise_temporarily(&self, window_id: u64) -> Option<RestackRestore>;

    /// Restore a window raised by [`Self::raise_temporarily`].
    fn restore_stack(&self, restore: RestackRestore);

    /// Tile `window_id` into a non-overlapping screen half via EWMH.
    fn tile_window(&self, window_id: u64, slot: TileSlot) -> Result<()>;
}

pub struct X11Display {
    runtime: PathBuf,
    display_num: u16,
}

impl X11Display {
    pub fn new(runtime: &Path) -> Self {
        Self {
            runtime: runtime.to_owned(),
            display_num: 1,
        }
    }

    fn connect(&self) -> Result<(RustConnection, usize)> {
        let socket = format!("/tmp/.X11-unix/X{}", self.display_num);
        let unix = UnixStream::connect(&socket)
            .with_context(|| format!("connect to X11 socket {socket}"))?;
        let io_timeout = Some(Duration::from_millis(500));
        let _ = unix.set_read_timeout(io_timeout);
        let _ = unix.set_write_timeout(io_timeout);
        let (stream, _peer) =
            DefaultStream::from_unix_stream(unix).context("wrap X11 UnixStream")?;
        let (auth_name, auth_data) =
            read_xauth_cookie(&self.runtime.join("Xauthority"), self.display_num)
                .unwrap_or_else(|| (Vec::new(), Vec::new()));
        let conn =
            RustConnection::connect_to_stream_with_auth_info(stream, 0, auth_name, auth_data)
                .context("X11 handshake")?;
        Ok((conn, 0))
    }
}

fn read_u16_be(reader: &mut impl Read) -> io::Result<Option<u16>> {
    let mut buf = [0u8; 2];
    let mut read = 0;
    while read < 2 {
        match reader.read(&mut buf[read..])? {
            0 if read == 0 => return Ok(None),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated xauth",
                ));
            }
            n => read += n,
        }
    }
    Ok(Some(u16::from_be_bytes(buf)))
}

fn read_counted(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_u16_be(reader)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "truncated xauth length"))?;
    let mut out = vec![0u8; usize::from(len)];
    reader.read_exact(&mut out)?;
    Ok(out)
}

/// Read the first matching MIT-MAGIC-COOKIE-1 (or any auth entry) for `display_num`
/// directly from an Xauthority file without mutating process environment variables.
fn read_xauth_cookie(path: &Path, display_num: u16) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut file = File::open(path).ok()?;
    let target_num = display_num.to_string().into_bytes();
    let mut fallback = None;
    while let Ok(Some(_family)) = read_u16_be(&mut file) {
        let _addr = read_counted(&mut file).ok()?;
        let number = read_counted(&mut file).ok()?;
        let name = read_counted(&mut file).ok()?;
        let data = read_counted(&mut file).ok()?;
        if number == target_num || number.is_empty() {
            return Some((name, data));
        }
        if fallback.is_none() {
            fallback = Some((name, data));
        }
    }
    fallback
}

struct X11Atoms {
    net_client_list_stacking: u32,
    net_active_window: u32,
    net_wm_pid: u32,
    net_wm_state: u32,
    net_wm_state_hidden: u32,
    net_wm_state_max_vert: u32,
    net_wm_state_max_horz: u32,
    net_moveresize_window: u32,
}

impl X11Atoms {
    fn intern(conn: &RustConnection) -> Result<Self> {
        let get = |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
        Ok(Self {
            net_client_list_stacking: get(b"_NET_CLIENT_LIST_STACKING")?,
            net_active_window: get(b"_NET_ACTIVE_WINDOW")?,
            net_wm_pid: get(b"_NET_WM_PID")?,
            net_wm_state: get(b"_NET_WM_STATE")?,
            net_wm_state_hidden: get(b"_NET_WM_STATE_HIDDEN")?,
            net_wm_state_max_vert: get(b"_NET_WM_STATE_MAXIMIZED_VERT")?,
            net_wm_state_max_horz: get(b"_NET_WM_STATE_MAXIMIZED_HORZ")?,
            net_moveresize_window: get(b"_NET_MOVERESIZE_WINDOW")?,
        })
    }
}

fn prop_u32_vec(conn: &RustConnection, window: Window, atom: u32, len: u32) -> Vec<u32> {
    conn.get_property(false, window, atom, AtomEnum::ANY, 0, len)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(Iterator::collect))
        .unwrap_or_default()
}

fn window_rect(conn: &RustConnection, root: Window, window: Window) -> Option<Rect> {
    let attrs = conn.get_window_attributes(window).ok()?.reply().ok()?;
    if attrs.map_state != MapState::VIEWABLE {
        return None;
    }
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let coords = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some(Rect {
        x: i32::from(coords.dst_x),
        y: i32::from(coords.dst_y),
        width: u32::from(geom.width),
        height: u32::from(geom.height),
    })
}

fn window_pid(conn: &RustConnection, atoms: &X11Atoms, window: Window) -> Option<u32> {
    prop_u32_vec(conn, window, atoms.net_wm_pid, 1)
        .into_iter()
        .next()
}

fn window_is_hidden(conn: &RustConnection, atoms: &X11Atoms, window: Window) -> bool {
    prop_u32_vec(conn, window, atoms.net_wm_state, 32).contains(&atoms.net_wm_state_hidden)
}

/// Pure helper for computing occlusion given bottom-to-top stacking entries.
pub fn compute_occluded(
    target: u32,
    target_pid: Option<u32>,
    stacking: &[(u32, Option<u32>, Rect)],
) -> Option<bool> {
    let pos = stacking.iter().position(|(id, _, _)| *id == target)?;
    let (_, inferred_pid, target_rect) = stacking[pos];
    let effective_pid = target_pid.or(inferred_pid);
    for &(other_id, other_pid, other_rect) in &stacking[pos + 1..] {
        if other_id == target {
            continue;
        }
        // Same-PID transient dialogs/popups are handled by cua-driver's own
        // `screenshot_composited` screen capture, not treated as cross-agent occlusion.
        if effective_pid.is_some() && other_pid == effective_pid {
            continue;
        }
        if target_rect.intersects(other_rect) {
            return Some(true);
        }
    }
    Some(false)
}

/// Pure helper choosing the tile rectangle for `(screen_w, screen_h)` and `slot`.
pub fn choose_tile_rect(
    screen_w: u32,
    screen_h: u32,
    slot: TileSlot,
    other_windows: &[Rect],
) -> Rect {
    let usable_h = screen_h.saturating_sub(TASKBAR_MARGIN).max(200);
    let left_w = screen_w / 2;
    let right_w = screen_w.saturating_sub(left_w);
    let left = Rect {
        x: 0,
        y: 0,
        width: left_w,
        height: usable_h,
    };
    let right = Rect {
        x: left_w as i32,
        y: 0,
        width: right_w,
        height: usable_h,
    };
    match slot {
        TileSlot::Left => left,
        TileSlot::Right => right,
        TileSlot::Auto => {
            let left_overlap: u64 = other_windows
                .iter()
                .map(|r| left.intersection_area(*r))
                .sum();
            let right_overlap: u64 = other_windows
                .iter()
                .map(|r| right.intersection_area(*r))
                .sum();
            if left_overlap <= right_overlap {
                left
            } else {
                right
            }
        }
    }
}

impl DisplayOps for X11Display {
    fn is_occluded(&self, window_id: u64, target_pid: Option<u32>) -> Option<bool> {
        let target = u32::try_from(window_id).ok()?;
        let (conn, screen) = self.connect().ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let atoms = X11Atoms::intern(&conn).ok()?;
        let list = prop_u32_vec(&conn, root, atoms.net_client_list_stacking, 256);
        let pos = list.iter().position(|&id| id == target)?;
        let target_rect = window_rect(&conn, root, target)?;
        let mut stacking = Vec::with_capacity(list.len() - pos);
        stacking.push((target, window_pid(&conn, &atoms, target), target_rect));
        for &other in &list[pos + 1..] {
            if window_is_hidden(&conn, &atoms, other) {
                continue;
            }
            if let Some(other_rect) = window_rect(&conn, root, other) {
                stacking.push((other, window_pid(&conn, &atoms, other), other_rect));
            }
        }
        compute_occluded(target, target_pid, &stacking)
    }

    fn raise_temporarily(&self, window_id: u64) -> Option<RestackRestore> {
        let target = u32::try_from(window_id).ok()?;
        let (conn, screen) = self.connect().ok()?;
        let root = conn.setup().roots.get(screen)?.root;
        let atoms = X11Atoms::intern(&conn).ok()?;
        let list = prop_u32_vec(&conn, root, atoms.net_client_list_stacking, 256);
        let pos = list.iter().position(|&id| id == target)?;
        let prev_above = *list.get(pos + 1)?;
        conn.configure_window(
            target,
            &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        )
        .ok()?;
        conn.flush().ok()?;
        let _ = conn.get_input_focus().ok().and_then(|c| c.reply().ok());
        thread::sleep(RAISE_SETTLE);
        Some(RestackRestore {
            window_id: target,
            prev_above,
        })
    }

    fn restore_stack(&self, restore: RestackRestore) {
        let Ok((conn, screen)) = self.connect() else {
            return;
        };
        let Some(root) = conn.setup().roots.get(screen).map(|s| s.root) else {
            return;
        };
        if let Ok(atoms) = X11Atoms::intern(&conn) {
            let active = prop_u32_vec(&conn, root, atoms.net_active_window, 1)
                .into_iter()
                .next();
            if active == Some(restore.window_id) {
                return;
            }
        }
        let _ = conn.configure_window(
            restore.window_id,
            &ConfigureWindowAux::new()
                .sibling(restore.prev_above)
                .stack_mode(StackMode::BELOW),
        );
        let _ = conn.flush();
    }

    fn tile_window(&self, window_id: u64, slot: TileSlot) -> Result<()> {
        let target = u32::try_from(window_id).context("invalid X11 window_id")?;
        let (conn, screen_idx) = self.connect().context("cannot connect to X11 display")?;
        let screen = conn
            .setup()
            .roots
            .get(screen_idx)
            .context("missing X11 screen")?;
        let root = screen.root;
        let screen_w = u32::from(screen.width_in_pixels);
        let screen_h = u32::from(screen.height_in_pixels);
        let atoms = X11Atoms::intern(&conn)?;

        let list = prop_u32_vec(&conn, root, atoms.net_client_list_stacking, 256);
        ensure!(
            list.contains(&target) || window_rect(&conn, root, target).is_some(),
            "Window {window_id} not found on display."
        );
        let mut others = Vec::new();
        for &other in &list {
            if other == target || window_is_hidden(&conn, &atoms, other) {
                continue;
            }
            if let Some(rect) = window_rect(&conn, root, other) {
                others.push(rect);
            }
        }
        let rect = choose_tile_rect(screen_w, screen_h, slot, &others);

        // Clear maximized flags first so Openbox honors _NET_MOVERESIZE_WINDOW.
        let unmax = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: target,
            type_: atoms.net_wm_state,
            data: ClientMessageData::from([
                0, // _NET_WM_STATE_REMOVE
                atoms.net_wm_state_max_vert,
                atoms.net_wm_state_max_horz,
                1, // normal client source indication
                0,
            ]),
        };
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            unmax,
        )?;

        // NorthWest gravity (1) | x/y/width/height present (0x0f00) | normal source (0x1000).
        let flags: u32 = 1 | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12);
        let moveresize = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: target,
            type_: atoms.net_moveresize_window,
            data: ClientMessageData::from([
                flags,
                rect.x.max(0) as u32,
                rect.y.max(0) as u32,
                rect.width,
                rect.height,
            ]),
        };
        conn.send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            moveresize,
        )?;
        conn.flush()?;
        let _ = conn.get_input_focus()?.reply();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn occlusion_detects_overlapping_higher_window_and_ignores_same_pid_or_disjoint() {
        let a = Rect {
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        };
        let disjoint = Rect {
            x: 900,
            y: 0,
            width: 800,
            height: 600,
        };
        let overlap = Rect {
            x: 400,
            y: 100,
            width: 600,
            height: 400,
        };
        // Disjoint window above -> not occluded.
        assert_eq!(
            compute_occluded(1, Some(10), &[(1, Some(10), a), (2, Some(20), disjoint)]),
            Some(false)
        );
        // Same-PID popup above -> not cross-agent occluded.
        assert_eq!(
            compute_occluded(1, Some(10), &[(1, Some(10), a), (2, Some(10), overlap)]),
            Some(false)
        );
        // Other-PID overlapping window above -> occluded.
        assert_eq!(
            compute_occluded(1, Some(10), &[(1, Some(10), a), (2, Some(20), overlap)]),
            Some(true)
        );
        // Overlapping window BELOW target -> not occluded.
        assert_eq!(
            compute_occluded(1, Some(10), &[(2, Some(20), overlap), (1, Some(10), a)]),
            Some(false)
        );
    }

    #[test]
    fn auto_tiling_picks_less_occupied_half() {
        let left_occupied = Rect {
            x: 0,
            y: 0,
            width: 1200,
            height: 1400,
        };
        let chosen = choose_tile_rect(2560, 1440, TileSlot::Auto, &[left_occupied]);
        assert_eq!(
            chosen,
            Rect {
                x: 1280,
                y: 0,
                width: 1280,
                height: 1404
            }
        );
        let right_occupied = Rect {
            x: 1280,
            y: 0,
            width: 1280,
            height: 1400,
        };
        let chosen = choose_tile_rect(2560, 1440, TileSlot::Auto, &[right_occupied]);
        assert_eq!(chosen.x, 0);
        assert_eq!(chosen.width, 1280);
    }

    #[test]
    fn parses_xauthority_cookie_for_matching_display() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("Xauthority");
        let data = [
            0x01, 0x00, 0x00, 0x04, b'h', b'o', b's', b't', 0x00, 0x01, b'1', 0x00, 0x12, b'M',
            b'I', b'T', b'-', b'M', b'A', b'G', b'I', b'C', b'-', b'C', b'O', b'O', b'K', b'I',
            b'E', b'-', b'1', 0x00, 0x04, 0xde, 0xad, 0xbe, 0xef,
        ];
        std::fs::write(&path, data)?;
        let (name, cookie) = read_xauth_cookie(&path, 1).expect("cookie");
        assert_eq!(name, b"MIT-MAGIC-COOKIE-1");
        assert_eq!(cookie, [0xde, 0xad, 0xbe, 0xef]);
        Ok(())
    }
}
