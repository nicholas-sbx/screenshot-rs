//! Taking the screen for a capture: the overlay's pictures, or an instant
//! capture's (all screens, a monitor, the active window, an exact area).

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::recording::Recorder;
use super::{App, layer_namespace, names_window};
use crate::capture::{self, Grabbed, Plan};
use crate::desktop::notify;
use crate::geom::{IPoint, IRect};
use crate::image::Image;
use crate::platform::{Monitor, Owner};
use crate::template::Shot;
use crate::timing::Clock;
use crate::ui::overlay::Output;
use crate::ui::session::{Request, Screen, Session, Setup};

/// How long an instant capture waits for the compositor to describe the
/// desktop (the active window, where the pointer is).
const DESKTOP_WAIT: Duration = Duration::from_millis(1500);

/// How long the overlay waits for them (it shows meanwhile, and the windows
/// light up under the pointer once they're known: KWin can take seconds).
const OVERLAY_DESKTOP_WAIT: Duration = Duration::from_secs(15);

/// What to capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    /// the overlay: drag a region, click a window
    Region,
    /// all screens
    Screens,
    /// the monitor under the pointer
    Monitor,
    /// the active window
    Window,
    /// the last region captured (the overlay if there's none yet)
    Last,
    /// an exact area, global logical pixels
    Rect(IRect),
}

impl Mode {
    /// A mode by name (as on the command line and in tray commands).
    pub fn parse(name: &str, geometry: Option<IRect>) -> Option<Mode> {
        Some(match name {
            "region" => Mode::Region,
            "screens" => Mode::Screens,
            "monitor" => Mode::Monitor,
            "window" => Mode::Window,
            "last" => Mode::Last,
            "rect" => match geometry {
                Some(r) => Mode::Rect(r),
                None => Mode::Region,
            },
            _ => return None,
        })
    }

    fn name(&self) -> &'static str {
        match self {
            Mode::Region => "region",
            Mode::Screens => "screens",
            Mode::Monitor => "monitor",
            Mode::Window => "window",
            Mode::Last => "last",
            Mode::Rect(_) => "rect",
        }
    }
}

/// A capture asked for.
#[derive(Clone, Debug)]
pub struct Job {
    pub mode: Mode,
    /// pin the result instead of saving / copying it
    pub pin: bool,
    /// open with the record tool
    pub record: bool,
    /// open with the tool that copies text
    pub ocr: bool,
    /// look for codes
    pub scan: bool,
    /// when it was asked for (the clock starts there)
    pub asked: Instant,
}

impl Job {
    pub fn new(mode: Mode) -> Job {
        Job { mode, pin: false, record: false, ocr: false, scan: true, asked: Instant::now() }
    }
}

/// The region captured last, if any.
pub fn last_region() -> Option<IRect> {
    let state = crate::config::load_state();
    let v: Vec<i64> = state.get("last_region")?.as_array()?.iter().filter_map(|n| n.as_i64()).collect();
    match v[..] {
        [x, y, w, h] if w > 0 && h > 0 && [x, y, w, h].iter().all(|n| n.unsigned_abs() < 1 << 20) => Some(IRect::new(x as i32, y as i32, w as i32, h as i32)),
        _ => None,
    }
}

/// Where a capture's pictures will come from.
pub(super) enum Source {
    /// the Wayland connection (wlr-screencopy)
    Screencopy,
    /// a worker thread (KWin, the portal, a program)
    Worker(mpsc::Receiver<Result<Vec<Grabbed>, String>>),
    /// KWin's picture of the active window on its own
    Window(mpsc::Receiver<Result<Image, String>>),
}

/// A capture being taken.
pub(super) struct Pending {
    job: Job,
    /// (resolved: never Last)
    mode: Mode,
    monitors: Vec<Monitor>,
    plan: Plan,
    /// the way meant to take it (the first to try)
    intended: &'static str,
    /// the way trying now
    backend: &'static str,
    pub(super) source: Source,
    /// the backends left to try if this one fails, and why the others did
    rest: Vec<&'static str>,
    errors: Vec<String>,
}

/// An instant capture's pictures, waiting for the desktop's description.
pub(super) struct Taken {
    job: Job,
    mode: Mode,
    screens: Vec<(Monitor, Image)>,
    /// the active window on its own (KWin), and the monitors then
    alone: Option<(Image, Vec<Monitor>)>,
    pub(super) wait_until: Instant,
}

impl App {
    /// Is a capture on (being taken, or its overlay up)?
    pub(super) fn busy(&self) -> bool {
        self.session.is_some() || self.pending.is_some() || self.taken.is_some()
    }

    /// Take the screens for `job`.
    pub(super) fn start_capture(&mut self, job: Job) {
        if self.busy() {
            return; // one capture at a time
        }
        let mode = match job.mode {
            Mode::Last => last_region().map(Mode::Rect).unwrap_or(Mode::Region),
            m => m,
        };
        let instant = mode != Mode::Region;
        let what = if job.record { "recording".to_string() } else { format!("{} capture", mode.name()) };
        self.clock = Clock::since(what, job.asked);
        let monitors = self.dpy.monitors();
        if monitors.is_empty() {
            return self.fail("no monitors found");
        }
        // The pointer can be shown or not in the overlay: both are taken
        // (unless the settings say always or never).
        let plan = Plan {
            monitors: monitors.iter().map(|m| (m.name.clone(), m.rect)).collect(),
            each_screen: self.cfg.screenshot_method == "screens",
            cursor: if instant { self.cfg.include_pointer } else { self.cfg.region_pointer == "shown" },
            both: !instant && self.cfg.region_pointer == "toggle",
        };
        let order = capture::backend_order(&self.cfg.backend, self.dpy.has_screencopy());
        self.fallback_note = None;
        // Ask the compositor about its windows now, while they are as captured.
        self.desktop = None;
        self.desktop_rx = None;
        if matches!(mode, Mode::Monitor | Mode::Window) || names_window(&self.cfg) || (!instant && self.cfg.detect_windows) {
            let (tx, rx) = mpsc::channel();
            let waker = self.waker.clone();
            let all = self.cfg.detect_all_windows;
            let wait = if instant { DESKTOP_WAIT } else { OVERLAY_DESKTOP_WAIT };
            let _ = std::thread::Builder::new().name("flatshot-windows".into()).spawn(move || {
                let _ = tx.send(crate::desktop::windows::query(wait, all));
                waker();
            });
            self.desktop_rx = Some(rx);
        }
        if !instant {
            // The overlay's surfaces are made now and configured while the
            // screen is taken: the first frame can go up as the pixels arrive.
            let namespace = layer_namespace();
            for (o, mon) in monitors.iter().enumerate() {
                if let Err(e) = self.dpy.add_overlay(Owner::Overlay(o), mon, &namespace) {
                    return self.fail(&e);
                }
            }
            self.monitors = monitors.clone();
        }
        let intended = order.first().copied().unwrap_or("none");
        let mut pending = Pending { job, mode, monitors, plan, intended, backend: "none", source: Source::Screencopy, rest: order, errors: Vec::new() };
        if mode == Mode::Window && !pending.job.record && pending.rest.first() == Some(&"kwin") && capture::kwin::available() {
            // KWin's picture of the window itself, where it gives one (else
            // it's cut from the desktop, as elsewhere).
            let want = capture::kwin::WindowWant { cursor: self.cfg.include_pointer, decoration: self.cfg.window_frame, shadow: self.cfg.window_shadow };
            let (tx, rx) = mpsc::channel();
            let waker = self.waker.clone();
            let started = std::thread::Builder::new().name("flatshot-capture".into()).spawn(move || {
                let _ = tx.send(capture::kwin::capture_window(want));
                waker();
            });
            if started.is_ok() {
                pending.backend = "kwin";
                pending.source = Source::Window(rx);
                self.pending = Some(pending);
                return;
            }
        }
        if self.next_backend(&mut pending) {
            self.pending = Some(pending);
        }
    }

    /// Start the next backend of `p`; false (and the capture failed) if none is left.
    fn next_backend(&mut self, p: &mut Pending) -> bool {
        while !p.rest.is_empty() {
            let backend = p.rest.remove(0);
            p.backend = backend;
            if backend == "screencopy" {
                match self.dpy.start_screencopy(&p.monitors, p.plan.cursor, p.plan.both) {
                    Ok(()) => {
                        p.source = Source::Screencopy;
                        return true;
                    }
                    Err(e) => {
                        p.errors.push(format!("screencopy: {e}"));
                        continue;
                    }
                }
            }
            let (tx, rx) = mpsc::channel();
            let (plan, waker) = (p.plan.clone(), self.waker.clone());
            let started = std::thread::Builder::new().name("flatshot-capture".into()).spawn(move || {
                let _ = tx.send(capture::grab(backend, &plan));
                waker();
            });
            match started {
                Ok(_) => {
                    p.source = Source::Worker(rx);
                    return true;
                }
                Err(e) => p.errors.push(format!("{backend}: {e}")),
            }
        }
        let why = if p.errors.is_empty() { "no way to capture the screen here".to_string() } else { p.errors.join("\n  ") };
        self.fail(&format!("could not capture the screen\n  {why}"));
        false
    }

    /// The capture in progress, if its pictures are in (or it failed).
    pub(super) fn poll_capture(&mut self) {
        let Some(p) = &mut self.pending else { return };
        let result = match &p.source {
            Source::Screencopy if self.dpy.screencopy_done() => {
                let mut out = Vec::new();
                let mut err = None;
                for (monitor, cursor, r) in self.dpy.take_screencopy() {
                    match r {
                        Ok(picture) => out.push(Grabbed { monitor, cursor, picture }),
                        Err(e) => err = Some(e),
                    }
                }
                match err {
                    Some(e) => Err(e),
                    None => Ok(out),
                }
            }
            Source::Worker(rx) => match rx.try_recv() {
                Ok(r) => r,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("the capture stopped".into()),
            },
            Source::Window(rx) => {
                let r = match rx.try_recv() {
                    Ok(r) => r,
                    Err(mpsc::TryRecvError::Empty) => return,
                    Err(mpsc::TryRecvError::Disconnected) => Err("the capture stopped".into()),
                };
                let Some(mut p) = self.pending.take() else { return };
                match r {
                    Ok(image) => return self.window_alone(p, image),
                    Err(e) => {
                        crate::timing::log(format!("the active window on its own failed ({e}): cutting it from the desktop"));
                        if self.next_backend(&mut p) {
                            self.pending = Some(p);
                        }
                        return;
                    }
                }
            }
            _ => return,
        };
        let Some(mut p) = self.pending.take() else { return };
        if !crate::platform::same_layout(&p.monitors, &self.dpy.monitors()) {
            return self.fail("The display layout changed. Select the area again.");
        }
        match result {
            Ok(grabbed) => self.captured(p, grabbed),
            Err(e) => {
                p.errors.push(format!("{}: {e}", p.backend));
                if self.next_backend(&mut p) {
                    self.pending = Some(p);
                }
            }
        }
    }

    /// The screens are in: show the overlays (or finish an instant capture).
    fn captured(&mut self, p: Pending, grabbed: Vec<Grabbed>) {
        let n = p.monitors.len();
        let mut plain: Vec<Option<Image>> = (0..n).map(|_| None).collect();
        let mut with: Vec<Option<Image>> = (0..n).map(|_| None).collect();
        let mut both = false;
        for g in grabbed {
            if g.monitor >= n {
                continue;
            }
            if g.cursor && p.plan.both {
                with[g.monitor] = Some(g.picture);
                both = true;
            } else {
                plain[g.monitor] = Some(g.picture);
            }
        }
        let mut pictures = Vec::with_capacity(n);
        for (m, mon) in p.monitors.iter().enumerate() {
            let (picture, pointer) = match (plain[m].take(), with[m].take()) {
                (Some(a), Some(b)) => {
                    let patch = capture::pointer_patch(&a, &b);
                    (a, patch)
                }
                (Some(a), None) | (None, Some(a)) => (a, None),
                (None, None) => return self.fail(&format!("nothing captured on {}", mon.name)),
            };
            pictures.push((picture, pointer));
        }
        let detail = pictures.iter().map(|(p, _)| format!("{} × {}", p.width(), p.height())).collect::<Vec<_>>().join(", ");
        self.clock.step("screenshot", format!("{detail} via {}", p.backend));
        // On KDE, KWin's screenshot API should have taken it: when it
        // couldn't, the user is told (once the capture is over), unless
        // they'd rather not be.
        if p.intended == "kwin" && p.backend != "kwin" {
            crate::timing::log(format!("KWin's screenshot API didn't take it: {}", p.errors.join("; ")));
            if self.cfg.notify_fallback {
                // (upgraded while running: KWin doesn't know the old program)
                let replaced = std::env::current_exe().is_ok_and(|e| e.to_string_lossy().ends_with(" (deleted)"));
                self.fallback_note = Some(fallback_note(p.backend, &p.errors, replaced));
            }
        }
        if p.mode != Mode::Region {
            let screens = p.monitors.into_iter().zip(pictures.into_iter().map(|(pic, _)| pic)).collect();
            self.taken = Some(Taken { job: p.job, mode: p.mode, screens, alone: None, wait_until: Instant::now() + DESKTOP_WAIT });
            return self.finish_instant(false);
        }
        let screens = p
            .monitors
            .iter()
            .zip(pictures)
            .map(|(mon, (picture, pointer))| Screen {
                output: Output { name: mon.name.clone(), rect: mon.rect, scale: mon.scale },
                picture: Arc::new(picture),
                pointer,
            })
            .collect();
        let request = Request { pin: p.job.pin, scan: p.job.scan, record: p.job.record, ocr: p.job.ocr, image: false };
        let can_record = !self.is_recording();
        let setup = Setup { cfg: self.cfg.clone(), request, screens, pointer_taken: both, cursor: None, primary: 0, can_record };
        let mut session = Session::new(setup, Box::new(Recorder { how: crate::record::method() }), self.waker.clone());
        session.clock = self.clock.clone();
        if let Some(d) = &self.desktop {
            session.desktop_found(d.clone());
        }
        self.session = Some(session);
        self.first_frame = true;
    }

    /// KWin's picture of the active window is in: delivered as it is, once
    /// the desktop says which window it is (its name, and where).
    fn window_alone(&mut self, p: Pending, image: Image) {
        self.clock.step("window on its own", format!("{} × {} via KWin", image.width(), image.height()));
        self.taken = Some(Taken { job: p.job, mode: p.mode, screens: Vec::new(), alone: Some((image, p.monitors)), wait_until: Instant::now() + DESKTOP_WAIT });
        self.finish_instant(false);
    }

    /// Crop an instant capture to its mode's area and deliver it, once the
    /// desktop is known (or `force`: it won't be).
    pub(super) fn finish_instant(&mut self, force: bool) {
        let waiting = self.desktop_rx.is_some() && self.taken.as_ref().is_some_and(|t| Instant::now() < t.wait_until);
        if waiting && !force {
            return;
        }
        let Some(t) = self.taken.take() else { return };
        self.desktop_rx = None;
        let desktop = self.desktop.clone().unwrap_or_default();
        let mut shot = Shot::new("desktop");
        if let Some(a) = &desktop.active {
            shot.app = a.app.clone();
            shot.title = a.title.clone();
        }
        if let Some((image, monitors)) = t.alone {
            shot.mode = "window".into();
            // Its logical size from its pixels (the frame and shadow make it
            // bigger than the window), centred where the window is.
            let at = desktop.active.as_ref().map(|w| {
                let c = w.rect.center();
                let scale = monitors.iter().find(|m| m.rect.contains(c)).or(monitors.first()).map_or(1.0, |m| m.scale as f64).max(0.1);
                let (lw, lh) = ((image.width() as f64 / scale).round() as i32, (image.height() as f64 / scale).round() as i32);
                IRect::new(c.x - lw / 2, c.y - lh / 2, lw, lh)
            });
            let code = self.deliver_image(image, shot, at, false, t.job.pin, None);
            crate::mem::trim();
            return self.ended(code);
        }
        let virt = t.screens.iter().fold(IRect::default(), |acc, (m, _)| acc.united(&m.rect));
        if t.mode == Mode::Monitor {
            let at = desktop.cursor.map(|c| IPoint::new(c.x.floor() as i32, c.y.floor() as i32));
            let Some(index) = pointer_monitor(at, t.screens.iter().map(|(m, _)| m.rect)) else {
                return self.fail("Could not locate the pointer's monitor. Select a region to capture instead.");
            };
            let (mon, image) = t.screens.into_iter().nth(index).expect("index from these screens");
            shot.mode = "monitor".into();
            shot.monitor = mon.name;
            let code = self.deliver_image(image, shot, Some(mon.rect), false, t.job.pin, None);
            crate::mem::trim();
            return self.ended(code);
        }
        let area = match t.mode {
            Mode::Rect(r) => {
                shot.mode = "region".into();
                r
            }
            Mode::Window => match &desktop.active {
                Some(w) => {
                    shot.mode = "window".into();
                    w.rect
                }
                None => return self.fail("No active window to capture. Active-window capture needs KDE Plasma, Sway, Hyprland or an X11 window manager."),
            },
            _ => virt,
        };
        let parts: Vec<(IRect, &Image)> = t.screens.iter().map(|(m, img)| (m.rect, img)).collect();
        let image = match capture::compose(&parts, area) {
            Ok(img) => img,
            Err(e) => return self.fail(&e),
        };
        self.clock.step("cropped", format!("{} × {}", image.width(), image.height()));
        drop(parts);
        drop(t.screens);
        let remember = matches!(t.mode, Mode::Rect(_));
        let code = self.deliver_image(image, shot, Some(area), remember, t.job.pin, None);
        crate::mem::trim();
        self.ended(code);
    }
}

/// A known pointer must lie on exactly one output. Without a pointer,
/// only a desktop with one output has a definite monitor to capture.
fn pointer_monitor(at: Option<IPoint>, screens: impl Iterator<Item = IRect>) -> Option<usize> {
    let mut matches = screens.enumerate().filter(|(_, rect)| at.is_none_or(|point| rect.contains(point)));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

/// The notice that KWin's screenshot API couldn't take the screen on KDE,
/// so `used` did (`errors`: why the ways before it failed; `replaced`:
/// this program's file has been replaced since it started), what to do
/// about it, and how not to be told again.
fn fallback_note(used: &str, errors: &[String], replaced: bool) -> notify::Note {
    let how = match used {
        "screencopy" => "the compositor's screen copy",
        "portal" => "the desktop's screenshot portal",
        "spectacle" => "Spectacle",
        other => other,
    };
    let (why, fix) = match errors.iter().find_map(|e| e.strip_prefix("kwin: ")) {
        Some(e) if e.contains("refused") && replaced => {
            ("KWin doesn't recognise this Flatshot RS since it was upgraded".to_string(), " Restart it (tray menu → Restart Flatshot RS) to fix this.")
        }
        Some(e) if e.contains("refused") => {
            ("KWin lets only /usr/bin/flatshot-rs (with flatshot-rs-kwin.desktop installed) use its screenshot API".to_string(), "")
        }
        Some(e) if e.contains("isn't there") => ("KWin's screenshot API isn't there".to_string(), ""),
        Some(e) => (format!("KWin's screenshot API failed ({})", crate::util::elide(e, 160)), ""),
        None => ("KWin's screenshot API couldn't take it".to_string(), ""),
    };
    notify::Note {
        summary: "Screenshot taken without KWin".into(),
        body: format!("{why}, so {how} took it instead, which is slower.{fix} You can turn this off in Settings → Capture → Notify when KWin isn't used."),
        event: "fallback",
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_capture_requires_one_match() {
        let left = IRect::new(-100, 0, 100, 100);
        let right = IRect::new(0, 0, 100, 100);
        let at = Some(IPoint::new(0, 20));
        assert_eq!(pointer_monitor(at, [left, right].into_iter()), Some(1));
        assert_eq!(pointer_monitor(at, [right, right].into_iter()), None);
        assert_eq!(pointer_monitor(at, [left].into_iter()), None);
        assert_eq!(pointer_monitor(None, [left, right].into_iter()), None);
        assert_eq!(pointer_monitor(None, [left].into_iter()), Some(0));
    }

    #[test]
    fn the_fallback_notice_says_why() {
        let refusal = ["kwin: KWin refused the screenshot (AccessDenied): is its desktop file installed?".to_string()];
        let refused = fallback_note("portal", &refusal, false);
        assert_eq!(refused.event, "fallback");
        assert!(
            refused.body.starts_with("KWin lets only /usr/bin/flatshot-rs") && refused.body.contains("so the desktop's screenshot portal took it"),
            "{}",
            refused.body
        );
        assert!(refused.body.ends_with("Settings → Capture → Notify when KWin isn't used."), "{}", refused.body);
        // Upgraded while running: KWin refuses the old program; restarting fixes it.
        let upgraded = fallback_note("portal", &refusal, true);
        assert!(upgraded.body.starts_with("KWin doesn't recognise this Flatshot RS since it was upgraded, so the desktop's"), "{}", upgraded.body);
        assert!(upgraded.body.contains("slower. Restart it (tray menu → Restart Flatshot RS) to fix this. You can turn"), "{}", upgraded.body);
        let gone = fallback_note("spectacle", &["kwin: KWin's screenshot API isn't there: ServiceUnknown".into(), "portal: no portal".into()], true);
        assert!(gone.body.starts_with("KWin's screenshot API isn't there, so Spectacle took it"), "{}", gone.body);
        let other = fallback_note("screencopy", &["kwin: short picture from KWin (3 of 4 bytes)".into()], false);
        assert!(other.body.starts_with("KWin's screenshot API failed (short picture from KWin (3 of 4 bytes)), so the compositor's"), "{}", other.body);
    }
}
