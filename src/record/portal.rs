//! The screen-cast portal (org.freedesktop.portal.ScreenCast): a PipeWire
//! stream of a monitor, or of the whole desktop, shared with the user's
//! consent. One session per recording, on a D-Bus connection of its own
//! (the session lasts as long as the connection that asked for it).

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::process::Stdio;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use zbus::{OwnedObjectPath, OwnedVariant, Variant};

use super::Target;
use crate::config;
use crate::desktop::portal::{self, Answer};
use crate::geom::IRect;
use crate::util;

const SCREENCAST: &str = "org.freedesktop.portal.ScreenCast";
// SelectSources: source types and cursor modes
const MONITOR: u32 = 1;
const CURSOR_HIDDEN: u32 = 1;
const CURSOR_EMBEDDED: u32 = 2;
const PERSIST_UNTIL_REVOKED: u32 = 2;
/// The restore token for sharing all the monitors (an area across them).
const WORKSPACE: &str = "workspace";
/// How long the desktop may take to ask the user which screen to share.
const START_WAIT: Duration = Duration::from_secs(600);
const CALL_WAIT: Duration = Duration::from_secs(10);

/// Why there is no stream.
#[derive(Debug)]
pub enum Failure {
    /// the user said no in the desktop's dialog
    Cancelled,
    Failed(String),
}

impl From<String> for Failure {
    fn from(s: String) -> Failure {
        Failure::Failed(s)
    }
}

/// A screen cast: what it shows, and how to read it.
pub struct ScreenCast {
    conn: crate::dbus::Bus,
    session: Mutex<Option<OwnedObjectPath>>,
    /// GStreamer property for this stream (prefer the non-reused PipeWire serial).
    pub(super) pipewire_target: String,
    /// Pending until the event loop accepts this result for a still-current selection.
    restore: Option<(String, String)>,
    /// what it shows (global logical pixels), if known
    pub stream_rect: Option<IRect>,
    /// the portal's own position and size, for the log
    pub reported: String,
    /// the stream's pixels, as measured
    pub frame_size: Option<(u32, u32)>,
}

fn answer(a: Answer) -> Result<HashMap<String, OwnedVariant>, Failure> {
    match a {
        Answer::Done(r) => Ok(r),
        Answer::Cancelled => Err(Failure::Cancelled),
    }
}

fn token() -> String {
    format!("flatshot{}", util::random_hex(6))
}

/// Resolve the stream independently of the requested region. A rectangle
/// belonging to another output isn't permission to use it, even if both
/// rectangles contain the requested pixels. A whole-desktop stream cannot
/// distinguish layered outputs where their cropped pixels overlap.
fn verified_screen(target: &Target, position: Option<(i32, i32)>, size: Option<(i32, i32)>, frame: Option<(u32, u32)>) -> Option<(IRect, &str)> {
    let screens: Vec<_> = target.monitors.iter().map(|m| m.1).collect();
    let shown = super::stream_geometry(position, size, frame, &screens)?;
    let mut named = target.monitors.iter().filter(|(name, _)| name == &target.monitor_name);
    if named.next()?.1 != target.monitor || named.next().is_some() || target.rect.is_empty() || !shown.contains_rect(&target.rect) {
        return None;
    }
    if shown == target.monitor && !target.spans() {
        return Some((shown, &target.monitor_name));
    }
    if screens.len() < 2 || shown != super::workspace(&target.monitors) {
        return None;
    }
    for (i, r) in screens.iter().enumerate() {
        let part = r.intersected(&target.rect);
        if screens[i + 1..].iter().any(|other| other.intersects(&part)) {
            return None;
        }
    }
    Some((shown, WORKSPACE))
}

impl ScreenCast {
    /// Ask for a stream with `target`'s area in it. Blocks while the desktop
    /// asks the user (call it from a thread of its own), until `cancelled`.
    pub fn open(target: &Target, cursor: bool, cancelled: &AtomicBool) -> Result<ScreenCast, Failure> {
        let conn = crate::dbus::Bus::connect(CALL_WAIT)?;
        let property = |name: &str| -> Option<u32> {
            let reply = conn.call_method(Some(portal::DESKTOP), portal::PATH, Some("org.freedesktop.DBus.Properties"), "Get", &(SCREENCAST, name)).ok()?;
            let v: OwnedVariant = reply.body().deserialize().ok()?;
            u32::try_from(&v).ok()
        };
        let version = property("version").ok_or_else(|| Failure::Failed("the desktop has no screen-cast portal".into()))?;
        let cursors = property("AvailableCursorModes").unwrap_or(CURSOR_HIDDEN);

        let mut options: HashMap<&'static str, Variant<'static>> = HashMap::new();
        options.insert("session_handle_token", Variant::from(token()));
        let results = answer(portal::request_on(&conn, SCREENCAST, "CreateSession", options, |o| (o,), CALL_WAIT, Some(cancelled))?)?;
        let session = results
            .get("session_handle")
            .and_then(|v| {
                let v = v.try_clone().ok()?;
                String::try_from(v.try_clone().ok()?).ok().or_else(|| OwnedObjectPath::try_from(v).ok().map(|p| p.to_string()))
            })
            .and_then(|s| OwnedObjectPath::try_from(s).ok())
            .ok_or_else(|| Failure::Failed("the screen-cast portal made no session".into()))?;
        let mut cast = ScreenCast {
            conn,
            session: Mutex::new(Some(session.clone())),
            pipewire_target: String::new(),
            restore: None,
            stream_rect: None,
            reported: String::new(),
            frame_size: None,
        };

        // Which monitor: the restore token remembers what was shared last
        // time for this kind of area (its monitor, or all of them).
        let key = if target.spans() { WORKSPACE.to_string() } else { target.monitor_name.clone() };
        let mut options: HashMap<&'static str, Variant<'static>> = HashMap::new();
        options.insert("types", Variant::U32(MONITOR));
        options.insert("multiple", Variant::Bool(false));
        let wanted = if cursor { CURSOR_EMBEDDED } else { CURSOR_HIDDEN };
        if cursors & wanted != 0 {
            options.insert("cursor_mode", Variant::U32(wanted));
        }
        if version >= 4 {
            options.insert("persist_mode", Variant::U32(PERSIST_UNTIL_REVOKED));
            let tokens = config::load_state().get("screencast_tokens").cloned();
            if let Some(t) = tokens.as_ref().and_then(|t| t.get(&key)).and_then(|t| t.as_str()).filter(|t| !t.is_empty()) {
                options.insert("restore_token", Variant::from(t.to_string()));
            }
        }
        let path = session.clone();
        answer(portal::request_on(&cast.conn, SCREENCAST, "SelectSources", options, move |o| (path, o), CALL_WAIT, Some(cancelled))?)?;
        // This waits for the user when the desktop asks which screen to share.
        let path = session.clone();
        let results = answer(portal::request_on(&cast.conn, SCREENCAST, "Start", HashMap::new(), move |o| (path, "", o), START_WAIT, Some(cancelled))?)?;
        type Stream = (u32, HashMap<String, OwnedVariant>);
        let streams: Vec<Stream> = results.get("streams").and_then(|v| v.try_clone().ok()).and_then(|v| Vec::<Stream>::try_from(v).ok()).unwrap_or_default();
        let [(node, props)] = streams.as_slice() else {
            return Err(Failure::Failed("Expected exactly one shared screen.".into()));
        };
        if props.get("source_type").is_some_and(|v| u32::try_from(v).ok() != Some(MONITOR)) {
            return Err(Failure::Failed("The portal did not share a monitor.".into()));
        }
        cast.pipewire_target = match props.get("pipewire-serial") {
            Some(v) => format!("target-object={}", u64::try_from(v).map_err(|_| Failure::Failed("Invalid shared stream serial.".into()))?),
            None => format!("path={node}"),
        };
        let pair = |name: &str| -> Result<Option<(i32, i32)>, Failure> {
            props.get(name).map(|v| <(i32, i32)>::try_from(v.try_clone().map_err(|e| e.to_string())?).map_err(|e| Failure::Failed(e.to_string()))).transpose()
        };
        let position = pair("position")?;
        let size = pair("size")?;
        cast.reported = format!("position {position:?}, size {size:?}");
        cast.frame_size = cast.measure();
        let (shown, key) = verified_screen(target, position, size, cast.frame_size).ok_or_else(|| {
            Failure::Failed(format!(
                "Could not match the shared screen to the selected area on {}. Select the area and share its screen again.",
                target.monitor_name
            ))
        })?;
        cast.stream_rect = Some(shown);
        if let Some(t) = results.get("restore_token").and_then(|v| v.try_clone().ok()).and_then(|v| String::try_from(v).ok()) {
            cast.restore = Some((key.to_owned(), t));
        }
        Ok(cast)
    }

    pub(crate) fn remember_restore_token(&mut self) {
        if let Some((key, token)) = self.restore.take() {
            let mut tokens = config::load_state().get("screencast_tokens").and_then(|t| t.as_object().cloned()).unwrap_or_default();
            tokens.insert(key, serde_json::Value::from(token));
            config::update_state(vec![("screencast_tokens", serde_json::Value::Object(tokens))]);
        }
    }

    /// A new PipeWire connection for the stream (one per segment).
    pub fn pipewire_fd(&self) -> Result<OwnedFd, String> {
        let session = self.session.lock().map_err(|_| "the screen cast is gone")?.clone().ok_or("the screen cast is over")?;
        let options: HashMap<&str, Variant<'_>> = HashMap::new();
        let reply = self
            .conn
            .call_method(Some(portal::DESKTOP), portal::PATH, Some(SCREENCAST), "OpenPipeWireRemote", &(session, options))
            .map_err(|e| format!("the screen cast's stream: {e}"))?;
        let fd: zbus::OwnedFd = reply.body().deserialize().map_err(|e| format!("the screen cast's stream: {e}"))?;
        let fd: OwnedFd = fd.into();
        // (D-Bus hands descriptors over without close-on-exec: no program
        // started but the recorder may have this one)
        let _ = rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC);
        Ok(fd)
    }

    /// The stream's size in pixels, from GStreamer's own negotiation (a
    /// moment's work: it connects, reads the format and stops). It asks for
    /// raw video, as the recorder does: offered anything, the stream may
    /// not be linked at all.
    fn measure(&self) -> Option<(u32, u32)> {
        if !util::have("gst-launch-1.0") {
            return None;
        }
        let fd = self.pipewire_fd().ok()?;
        let argv: Vec<String> =
            ["gst-launch-1.0", "-v", "pipewiresrc", "fd=3", self.pipewire_target.as_str(), "num-buffers=1", "!", "videoconvert", "!", "fakesink"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        let mut child = super::spawn(&argv, Some(&fd), Stdio::piped(), Stdio::null()).ok()?;
        drop(fd);
        let mut out = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            let mut text = Vec::new();
            let _ = (&mut out).take(1 << 20).read_to_end(&mut text);
            text
        });
        super::wait_for(&mut child, Duration::from_secs(4));
        let text = String::from_utf8_lossy(&reader.join().ok()?).into_owned();
        caps_size(&text)
    }

    /// Done with the stream.
    pub fn close(&self) {
        let Ok(mut session) = self.session.lock() else { return };
        if let Some(path) = session.take() {
            let _ = self.conn.call_method(Some(portal::DESKTOP), path.as_str(), Some("org.freedesktop.portal.Session"), "Close", &());
        }
    }
}

impl Drop for ScreenCast {
    fn drop(&mut self) {
        self.close();
    }
}

/// The stream's size in gst-launch's verbose output: the caps of
/// pipewiresrc's source pad.
fn caps_size(text: &str) -> Option<(u32, u32)> {
    let number = |line: &str, key: &str| -> Option<u32> {
        let at = line.find(key)? + key.len();
        line[at..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
    };
    text.lines()
        .filter(|l| l.contains("pipewiresrc") && l.contains(".GstPad:src: caps = video/x-raw"))
        .find_map(|l| Some((number(l, "width=(int)")?, number(l, "height=(int)")?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_selected_output_can_supply_its_pixels() {
        let a = IRect::new(0, 0, 100, 100);
        let b = IRect::new(70, 20, 110, 80);
        let mut t = Target {
            rect: IRect::new(80, 30, 10, 10),
            monitor: a,
            monitor_name: "A".into(),
            scale: 1.0,
            monitors: vec![("A".into(), a), ("B".into(), b)],
            refresh: None,
        };
        let verify = |t: &Target, r: IRect| verified_screen(t, Some((r.x, r.y)), Some((r.w, r.h)), None).map(|(r, key)| (r, key.to_owned()));
        assert_eq!(verify(&t, a), Some((a, "A".into())));
        assert_eq!(verify(&t, b), None);
        let whole = super::super::workspace(&t.monitors);
        assert_eq!(verify(&t, whole), None); // this desktop crop includes overlapping pixels
        t.rect = IRect::new(20, 0, 100, 10);
        assert_eq!(verify(&t, whole), Some((whole, WORKSPACE.into())));
        t.monitors.pop();
        t.rect = a;
        assert_eq!(verified_screen(&t, None, None, None), Some((a, "A")));
        t.monitors[0].0 = "replacement".into();
        assert_eq!(verified_screen(&t, None, None, None), None);
    }

    #[test]
    fn stream_size_from_gst_output() {
        let out = "Setting pipeline to PAUSED ...\n/GstPipeline:pipeline0/GstPipeWireSrc:pipewiresrc0.GstPad:src: caps = video/x-raw, format=(string)BGRx, width=(int)2560, height=(int)1440, framerate=(fraction)0/1\n";
        assert_eq!(caps_size(out), Some((2560, 1440)));
        assert_eq!(caps_size("nothing"), None);
    }
}
