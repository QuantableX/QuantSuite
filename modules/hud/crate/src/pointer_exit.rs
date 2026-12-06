//! Linux, Wayland session: notice a pointer that left an overlay without the
//! X server saying so.
//!
//! The overlays run through XWayland. XWayland 24.1 sends no LeaveNotify when
//! an *absolute* pointer — a remote desktop session, a tablet, a VM — moves
//! from an X11 window onto a Wayland surface (the GNOME top bar, a native
//! Wayland app, the desktop): its lost-focus check only accepts motion from
//! its relative-pointer device (fixed in XWayland 25). The X pointer then
//! stays frozen at the last point inside the window, GTK's leave-notify (see
//! `forward_pointer_leave`) never comes, and a panel opened by hovering stays
//! open. A relative pointer (a mouse at the machine) does get its leave.
//!
//! Once X has delivered no input to the overlay for 300 ms while it
//! still reports the pointer over it, the pointer left when either
//!
//! - its last step was heading out of the window through an edge with more
//!   desktop behind it (a screen edge does not count: a pointer pushed against
//!   one is still inside), or
//! - Mutter saw input since (its IdleMonitor), which X did not deliver here:
//!   the pointer is moving somewhere X cannot see. This also catches a pointer
//!   thrown through the 20px top tab into the top bar, which leaves a single
//!   point inside and so no direction. Keys and clicks in the overlay count as
//!   input X delivered, so typing into the HUD never closes it. Typing into
//!   another app while the pointer rests on the open panel does close it: X
//!   cannot tell that from a pointer that moved away.
//!
//! The page then gets the same `hud:pointer-left` as from a real leave. When
//! the panel tucks, X reports the frozen pointer entering the tab; that enter
//! is kept from the page, or the tab's hover would reopen the panel at once.

/// A rectangle in GDK root coordinates.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[cfg(any(target_os = "linux", test))]
impl Rect {
    fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

#[cfg(any(target_os = "linux", test))]
/// How far the last step is carried on past the frozen point. Above 1, so a
/// pointer that slowed down a little on its way out still counts.
const CARRY: f64 = 1.5;

#[cfg(any(target_os = "linux", test))]
/// Whether a pointer that moved from `prev` to `last` (its last two motion
/// events inside `window`) and stopped there was on its way out: one more
/// step of the same kind lands outside the window but still on a monitor.
pub(crate) fn heading_out(prev: (f64, f64), last: (f64, f64), window: Rect, monitors: &[Rect]) -> bool {
    let (dx, dy) = (last.0 - prev.0, last.1 - prev.1);
    if dx == 0.0 && dy == 0.0 {
        return false;
    }
    let next = (last.0 + dx * CARRY, last.1 + dy * CARRY);
    !window.contains(next) && monitors.iter().any(|monitor| monitor.contains(next))
}

#[cfg(any(target_os = "linux", test))]
/// Clock slack between Mutter's input timestamps and when X's event reached us.
const SLACK_MS: u64 = 5;

#[cfg(any(target_os = "linux", test))]
/// Whether Mutter saw input (`idle_ms` ago) after the last input X delivered to
/// the window (`quiet_ms` ago). A pointer resting over the window gives an
/// idle time at least as long as the quiet time.
pub(crate) fn input_elsewhere(idle_ms: u64, quiet_ms: u64) -> bool {
    idle_ms + SLACK_MS < quiet_ms
}

#[cfg(target_os = "linux")]
pub(crate) use watch::watch;

#[cfg(target_os = "linux")]
mod watch {
    use super::{heading_out, input_elsewhere, Rect};
    use gtk::{gio, glib, prelude::*};
    use std::{
        cell::RefCell,
        rc::Rc,
        time::{Duration, Instant},
    };
    use tauri::{Emitter, WebviewWindow};

    /// No input from X for this long: look at where the pointer went.
    const STILL: Duration = Duration::from_millis(300);
    const TICK: Duration = Duration::from_millis(100);
    /// After resting this long, look less often (the pointer may rest there).
    const RESTING: Duration = Duration::from_secs(3);
    const RESTING_TICK: Duration = Duration::from_millis(500);
    /// Two samples further apart than this are no step: the pointer rested
    /// or was elsewhere in between.
    const STEP: Duration = Duration::from_millis(100);
    /// Report again in case the page was still opening the panel, a few times.
    const REPORT_EVERY: Duration = Duration::from_millis(400);
    const REPORTS: u8 = 3;
    const IDLE_FAILURES: u8 = 3;

    #[derive(Clone, Copy)]
    struct Sample {
        at: (f64, f64),
        time: Instant,
    }

    enum Idle {
        Unknown,
        Mutter(gio::DBusConnection, u8),
        /// Not GNOME, or no session bus: only the heading rule applies.
        Missing,
    }

    struct State {
        target: WebviewWindow,
        toplevel: glib::WeakRef<gtk::Widget>,
        prev: Option<Sample>,
        last: Option<Sample>,
        /// The last input X delivered to this window.
        quiet_since: Instant,
        ticking: bool,
        asking: bool,
        reports: u8,
        reported: Option<Instant>,
        /// Where X froze the pointer when it was reported gone.
        away: Option<(f64, f64)>,
        idle: Idle,
    }

    type Shared = Rc<RefCell<State>>;

    /// Start watching `window`. Only needed under XWayland (a Wayland session).
    pub fn watch(window: &WebviewWindow) {
        if !crate::wayland_session() {
            return;
        }
        let target = window.clone();
        let result = window.with_webview(move |platform| {
            let view = platform.inner();
            let Some(toplevel) = view.toplevel() else { return };
            let state: Shared = Rc::new(RefCell::new(State {
                target,
                toplevel: toplevel.downgrade(),
                prev: None,
                last: None,
                quiet_since: Instant::now(),
                ticking: false,
                asking: false,
                reports: 0,
                reported: None,
                away: None,
                idle: Idle::Unknown,
            }));
            // Connected handlers run before WebKit's own, which still gets every event.
            let s = state.clone();
            view.connect_motion_notify_event(move |_, event| {
                s.borrow_mut().away = None;
                input(&s, Some(event.root()), false);
                glib::Propagation::Proceed
            });
            let s = state.clone();
            view.connect_enter_notify_event(move |_, event| {
                // Tucking puts the tab under the frozen pointer and X reports
                // an enter there. The pointer is not back, and WebKit must not
                // see it: the tab's hover would open the panel again at once.
                let frozen = s.borrow().away.is_some_and(|(x, y)| {
                    let (ex, ey) = event.root();
                    (ex - x).abs() < 1.0 && (ey - y).abs() < 1.0
                });
                if frozen {
                    return glib::Propagation::Stop;
                }
                input(&s, Some(event.root()), true);
                glib::Propagation::Proceed
            });
            let s = state.clone();
            view.connect_scroll_event(move |_, _| {
                input(&s, None, false);
                glib::Propagation::Proceed
            });
            let s = state.clone();
            view.connect_button_press_event(move |_, _| {
                s.borrow_mut().away = None;
                input(&s, None, false);
                glib::Propagation::Proceed
            });
            let s = state.clone();
            view.connect_button_release_event(move |_, _| {
                input(&s, None, false);
                glib::Propagation::Proceed
            });
            let s = state.clone();
            view.connect_key_press_event(move |_, _| {
                input(&s, None, false);
                glib::Propagation::Proceed
            });
            let s = state;
            view.connect_key_release_event(move |_, _| {
                input(&s, None, false);
                glib::Propagation::Proceed
            });
        });
        if let Err(e) = result {
            log::warn!("hud: watching for a silent pointer exit of '{}' failed: {e}", window.label());
        }
    }

    /// X delivered input to the window: a pointer position (from motion, or
    /// `entered` from outside) or input in place (keys, clicks, scrolling).
    fn input(state: &Shared, at: Option<(f64, f64)>, entered: bool) {
        let now = Instant::now();
        let start = {
            let mut s = state.borrow_mut();
            s.quiet_since = now;
            s.reports = 0;
            s.reported = None;
            if let Some(at) = at {
                s.prev = if entered { None } else { s.last };
                s.last = Some(Sample { at, time: now });
            }
            !std::mem::replace(&mut s.ticking, true)
        };
        if start {
            schedule(state.clone(), STILL);
        }
    }

    fn schedule(state: Shared, delay: Duration) {
        glib::timeout_add_local_once(delay, move || match check(&state) {
            Some(next) => schedule(state, next),
            None => state.borrow_mut().ticking = false,
        });
    }

    /// One look while X delivers nothing. `None` ends the watch until X
    /// delivers input to the window again.
    fn check(state: &Shared) -> Option<Duration> {
        let now = Instant::now();
        let (toplevel, quiet) = {
            let s = state.borrow();
            (s.toplevel.upgrade()?, now.duration_since(s.quiet_since))
        };
        if quiet < STILL {
            return Some(STILL - quiet);
        }
        // Hidden, a real leave, or X sees the pointer elsewhere: nothing to do.
        if !toplevel.is_visible() || !crate::pointer_over(&toplevel) {
            return None;
        }
        let surface = toplevel.window()?;
        {
            let s = state.borrow();
            if s.reports >= REPORTS {
                return None;
            }
            if s.reported.is_some_and(|at| now.duration_since(at) < REPORT_EVERY) {
                return Some(TICK);
            }
        }
        let heading = {
            let s = state.borrow();
            match (s.prev, s.last) {
                (Some(prev), Some(last)) if last.time.duration_since(prev.time) <= STEP => {
                    heading_out(prev.at, last.at, frame(&surface), &monitors())
                }
                _ => false,
            }
        };
        if heading {
            report(state, "it was heading out");
        } else {
            ask_idle(state.clone());
        }
        Some(if quiet < RESTING { TICK } else { RESTING_TICK })
    }

    /// Ask Mutter how long ago the last input was; report if it came after
    /// the last input X delivered here.
    fn ask_idle(state: Shared) {
        let connection = {
            let mut s = state.borrow_mut();
            if s.asking {
                return;
            }
            if matches!(s.idle, Idle::Unknown) {
                s.idle = match gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) {
                    Ok(connection) => Idle::Mutter(connection, 0),
                    Err(_) => Idle::Missing,
                };
            }
            let Idle::Mutter(connection, _) = &s.idle else { return };
            let connection = connection.clone();
            s.asking = true;
            connection
        };
        connection.call(
            Some("org.gnome.Mutter.IdleMonitor"),
            "/org/gnome/Mutter/IdleMonitor/Core",
            "org.gnome.Mutter.IdleMonitor",
            "GetIdletime",
            None,
            Some(glib::VariantTy::new("(t)").expect("valid type string")),
            gio::DBusCallFlags::NONE,
            1000,
            gio::Cancellable::NONE,
            move |reply| {
                let elsewhere = {
                    let mut s = state.borrow_mut();
                    s.asking = false;
                    match reply.map(|value| value.get::<(u64,)>()) {
                        Ok(Some((idle_ms,))) => {
                            if let Idle::Mutter(_, failures) = &mut s.idle {
                                *failures = 0;
                            }
                            let quiet_ms = u64::try_from(s.quiet_since.elapsed().as_millis()).unwrap_or(u64::MAX);
                            input_elsewhere(idle_ms, quiet_ms)
                        }
                        _ => {
                            if let Idle::Mutter(_, failures) = &mut s.idle {
                                *failures += 1;
                                if *failures >= IDLE_FAILURES {
                                    log::info!("hud: no Mutter IdleMonitor, watching pointer exits by direction only");
                                    s.idle = Idle::Missing;
                                }
                            }
                            false
                        }
                    }
                };
                if elsewhere {
                    report(&state, "input went elsewhere");
                }
            },
        );
    }

    fn report(state: &Shared, why: &str) {
        let away = gtk::gdk::Display::default()
            .and_then(|display| display.default_seat())
            .and_then(|seat| seat.pointer())
            .map(|pointer| {
                let (_, x, y) = pointer.position_double();
                (x, y)
            });
        let target = {
            let mut s = state.borrow_mut();
            s.reports += 1;
            s.reported = Some(Instant::now());
            s.away = away;
            s.target.clone()
        };
        log::debug!("hud: pointer left '{}' without a leave event ({why})", target.label());
        if let Err(e) = target.emit_to(target.label(), "hud:pointer-left", ()) {
            log::warn!("hud: pointer-left for '{}' failed: {e}", target.label());
        }
    }

    fn frame(surface: &gtk::gdk::Window) -> Rect {
        let (_, x, y) = surface.origin();
        Rect {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(surface.width()),
            height: f64::from(surface.height()),
        }
    }

    fn monitors() -> Vec<Rect> {
        use gtk::gdk::prelude::MonitorExt;
        let Some(display) = gtk::gdk::Display::default() else { return Vec::new() };
        (0..display.n_monitors())
            .filter_map(|index| display.monitor(index))
            .map(|monitor| {
                let area = monitor.geometry();
                Rect {
                    x: f64::from(area.x()),
                    y: f64::from(area.y()),
                    width: f64::from(area.width()),
                    height: f64::from(area.height()),
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect { x: 0.0, y: 0.0, width: 1920.0, height: 1080.0 };
    // The open top panel below GNOME's top bar, and its tucked tab.
    const TOP_PANEL: Rect = Rect { x: 0.0, y: 32.0, width: 1920.0, height: 232.0 };
    const TOP_TAB: Rect = Rect { x: 916.0, y: 32.0, width: 88.0, height: 20.0 };
    const LEFT_PANEL: Rect = Rect { x: 0.0, y: 32.0, width: 340.0, height: 995.0 };

    #[test]
    fn leaving_the_top_panel_up_into_the_top_bar_or_down_counts() {
        // Frozen at y=35 after moving up 12px per poll: the top bar is next.
        assert!(heading_out((700.0, 47.0), (700.0, 35.0), TOP_PANEL, &[SCREEN]));
        // Frozen 8px above the bottom edge, moving down.
        assert!(heading_out((960.0, 240.0), (960.0, 255.0), TOP_PANEL, &[SCREEN]));
    }

    #[test]
    fn overshooting_the_top_tab_into_the_top_bar_counts() {
        assert!(heading_out((960.0, 52.0), (960.0, 40.0), TOP_TAB, &[SCREEN]));
    }

    #[test]
    fn resting_inside_or_moving_inward_does_not() {
        assert!(!heading_out((700.0, 150.0), (700.0, 150.0), TOP_PANEL, &[SCREEN]));
        // Slowed down well inside.
        assert!(!heading_out((700.0, 140.0), (700.0, 150.0), TOP_PANEL, &[SCREEN]));
        // Moving up but far from the edge.
        assert!(!heading_out((700.0, 160.0), (700.0, 150.0), TOP_PANEL, &[SCREEN]));
        // Stopped on the tab after a slow last step.
        assert!(!heading_out((960.0, 44.0), (960.0, 42.0), TOP_TAB, &[SCREEN]));
    }

    #[test]
    fn a_screen_edge_is_not_an_exit() {
        // The top panel spans the screen: pushed against the left edge.
        assert!(!heading_out((20.0, 150.0), (0.0, 150.0), TOP_PANEL, &[SCREEN]));
        // The left panel's left edge is the screen's.
        assert!(!heading_out((15.0, 500.0), (2.0, 500.0), LEFT_PANEL, &[SCREEN]));
        // Its right edge borders the desktop.
        assert!(heading_out((320.0, 500.0), (335.0, 500.0), LEFT_PANEL, &[SCREEN]));
    }

    #[test]
    fn a_second_monitor_behind_the_edge_counts() {
        let right = Rect { x: 1920.0, y: 0.0, width: 1920.0, height: 1080.0 };
        let panel = Rect { x: 1580.0, y: 32.0, width: 340.0, height: 995.0 };
        assert!(!heading_out((1900.0, 500.0), (1915.0, 500.0), panel, &[SCREEN]));
        assert!(heading_out((1900.0, 500.0), (1915.0, 500.0), panel, &[SCREEN, right]));
    }

    #[test]
    fn input_after_the_last_x_event_means_the_pointer_is_elsewhere() {
        // Resting over the window: Mutter's last input is X's last event.
        assert!(!input_elsewhere(300, 300));
        assert!(!input_elsewhere(302, 300));
        // The throw went on 15ms after X's last event inside the tab.
        assert!(input_elsewhere(285, 300));
        // Moving elsewhere right now.
        assert!(input_elsewhere(20, 900));
    }
}
