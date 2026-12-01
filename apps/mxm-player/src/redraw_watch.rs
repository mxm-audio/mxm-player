//! **A redraw the compositor withholds must not spin the player** (the owner, 2026-11-30: its main
//! thread at a full core while the window sat on a workspace nobody was looking at; "The player
//! dont usually use any relevant CPU").
//!
//! When a frame is due, eframe asks winit for a redraw and switches the event loop to
//! [`ControlFlow::Poll`] until the redraw arrives (eframe 0.36's `check_redraw_requests`). On
//! Wayland winit delivers a redraw only on the compositor's frame callback, and a compositor sends
//! none to a surface it is not showing (Hyprland: a window on a hidden workspace). winit reports
//! no occlusion there either, so eframe's own throttle for invisible and minimised windows never
//! applies, and the loop polls with nothing to draw. Measured on Hyprland and Vulkan (NVIDIA),
//! with the player empty: hidden, its main thread at 99 % of a core and not one egui pass; shown,
//! 3 % and the frames it asks for. Every present mode spun alike: the loop, not the swap chain.
//!
//! [`RedrawWatch`] reads eframe's control flow at the end of every turn. Polling for longer than
//! [`WITHHELD_AFTER`] with no redraw means the redraw is withheld, and from then until one arrives
//! the loop waits [`HIDDEN_WAKE`] between turns instead of polling; the redraw, when the window is
//! shown again, comes as a compositor event and wakes the loop at once. A redraw that comes
//! promptly — a shown window, and Windows and macOS, which deliver one at once — never meets it.
//!
//! **And the app keeps working while it is hidden** (2026-12-01): `PlayerApp::logic` — the CLI,
//! the engine's polling, the plugin editors' requests, MIDI and the sequencer's publishing — ran
//! only inside a frame, so a window the compositor stopped drawing stopped answering too. GNOME
//! maximises a plugin's editor bigger than its screen over the player, and from then `mxm-cli`
//! had no answer for minutes (newdawn-workspace's platform check, MXM Thanks EG on the Linux VM).
//! eframe has a path for exactly this: an occluded window's turn runs `App::logic` alone, with no
//! egui pass and nothing painted or presented (eframe 0.36's `update_logic_only`). winit cannot
//! report the occlusion on Wayland, so once a redraw is withheld [`Guarded`] tells eframe the window
//! is occluded and hands it a redraw every [`UNSEEN_EVERY`], which it answers with `logic`; the
//! compositor's own redraw, when the window is shown again, takes the occlusion back first, so it
//! paints as before.
//!
//! [`Guarded`] is eframe's application handler on the player's own event loop
//! ([`eframe::create_native`]), every call passed through, the watch applied after each turn.

use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::WindowId;

/// How long eframe may poll for a redraw before it counts as withheld: three frames at 60 Hz, past
/// any frame callback a shown window waits for.
pub const WITHHELD_AFTER: Duration = Duration::from_millis(50);

/// How often the loop turns while a redraw is withheld: eframe's own interval for an invisible
/// window (`INVISIBLE_WINDOW_REPAINT_INTERVAL`).
pub const HIDDEN_WAKE: Duration = Duration::from_millis(100);

/// The least time between two turns of `logic` while a redraw is withheld: half of [`HIDDEN_WAKE`],
/// so a wake that comes a little early still runs it, and the app is serviced about as often as
/// eframe services an invisible window of its own.
pub const UNSEEN_EVERY: Duration = Duration::from_millis(50);

/// Whether eframe is polling for a redraw the compositor withholds, and the control flow to wait
/// with instead.
#[derive(Debug, Default)]
pub struct RedrawWatch {
    polling_since: Option<Instant>,
    withheld: bool,
    /// eframe has been told the window is occluded, and has not been told otherwise since.
    told_occluded: bool,
    /// When `logic` last ran with no frame.
    last_unseen: Option<Instant>,
}

/// A turn that runs the app's logic with no frame (`RedrawWatch::unseen_turn`).
#[derive(Debug, PartialEq, Eq)]
pub struct UnseenTurn {
    /// eframe has not yet been told the window is occluded: tell it first.
    pub tell_occluded: bool,
}

impl RedrawWatch {
    /// A redraw reached the window: nothing is withheld any more. True when eframe had been told the
    /// window is occluded, which must be taken back before this redraw, or eframe would tick the
    /// app's logic alone instead of painting.
    pub fn redrawn(&mut self) -> bool {
        let told = self.told_occluded;
        *self = Self::default();
        told
    }

    /// Whether the turn at `now` runs the app's logic with no frame: while a redraw is withheld, at
    /// most once every [`UNSEEN_EVERY`].
    pub fn unseen_turn(&mut self, now: Instant) -> Option<UnseenTurn> {
        if !self.withheld
            || self
                .last_unseen
                .is_some_and(|at| now.saturating_duration_since(at) < UNSEEN_EVERY)
        {
            return None;
        }
        self.last_unseen = Some(now);
        Some(UnseenTurn {
            tell_occluded: !std::mem::replace(&mut self.told_occluded, true),
        })
    }

    /// Whether a redraw is withheld now.
    pub fn withheld(&self) -> bool {
        self.withheld
    }

    /// eframe's control flow at the end of a turn at `now`, and the one to set instead, if any.
    pub fn after_turn(&mut self, flow: ControlFlow, now: Instant) -> Option<ControlFlow> {
        if flow == ControlFlow::Poll {
            let since = *self.polling_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= WITHHELD_AFTER {
                self.withheld = true;
            }
        } else {
            self.polling_since = None;
        }
        if !self.withheld {
            return None;
        }
        match flow {
            // Polling for the redraw, or a wait already over: the next turn in `HIDDEN_WAKE`.
            ControlFlow::Poll => Some(ControlFlow::WaitUntil(now + HIDDEN_WAKE)),
            ControlFlow::WaitUntil(at) if at <= now => {
                Some(ControlFlow::WaitUntil(now + HIDDEN_WAKE))
            }
            // eframe's next frame is still ahead, or it waits for an event: as it asks.
            ControlFlow::WaitUntil(_) | ControlFlow::Wait => None,
        }
    }
}

/// An application handler with a [`RedrawWatch`] after every turn of the loop.
pub struct Guarded<A> {
    app: A,
    watch: RedrawWatch,
    /// The window the compositor last drew: the player's one window, whose logic runs unseen.
    window: Option<WindowId>,
}

impl<A> Guarded<A> {
    pub fn new(app: A) -> Self {
        Self {
            app,
            watch: RedrawWatch::default(),
            window: None,
        }
    }
}

impl<A: ApplicationHandler<eframe::UserEvent>> Guarded<A> {
    /// The watch's control flow for the end of this turn, if it differs from eframe's.
    fn watch_turn(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(flow) = self
            .watch
            .after_turn(event_loop.control_flow(), Instant::now())
        {
            event_loop.set_control_flow(flow);
        }
    }
}

impl<A: ApplicationHandler<eframe::UserEvent>> ApplicationHandler<eframe::UserEvent>
    for Guarded<A>
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.app.resumed(event_loop);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        if matches!(event, WindowEvent::RedrawRequested) {
            self.window = Some(window_id);
            // Shown again: eframe paints this redraw rather than ticking the logic alone.
            if self.watch.redrawn() {
                self.app
                    .window_event(event_loop, window_id, WindowEvent::Occluded(false));
            }
        }
        self.app.window_event(event_loop, window_id, event);
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        self.app.new_events(event_loop, cause);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: eframe::UserEvent) {
        self.app.user_event(event_loop, event);
    }

    fn device_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        device_id: DeviceId,
        event: DeviceEvent,
    ) {
        self.app.device_event(event_loop, device_id, event);
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.app.about_to_wait(event_loop);
        self.watch_turn(event_loop);
        // A withheld redraw: the app's logic still runs, through eframe's path for an occluded
        // window, which runs `App::logic` alone and paints nothing. eframe sets a control flow of
        // its own when it answers, so the watch looks again after it.
        if let Some(window) = self.window
            && let Some(turn) = self.watch.unseen_turn(Instant::now())
        {
            if turn.tell_occluded {
                self.app
                    .window_event(event_loop, window, WindowEvent::Occluded(true));
            }
            self.app
                .window_event(event_loop, window, WindowEvent::RedrawRequested);
            self.watch_turn(event_loop);
        }
    }

    fn suspended(&mut self, event_loop: &ActiveEventLoop) {
        self.app.suspended(event_loop);
    }

    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        self.app.exiting(event_loop);
    }

    fn memory_warning(&mut self, event_loop: &ActiveEventLoop) {
        self.app.memory_warning(event_loop);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// A redraw that comes within a frame or two is never touched: the shown window, and every
    /// platform that delivers one at once.
    #[test]
    fn a_prompt_redraw_is_left_alone() {
        let mut watch = RedrawWatch::default();
        let t = Instant::now();
        assert_eq!(watch.after_turn(ControlFlow::Poll, t), None);
        assert_eq!(watch.after_turn(ControlFlow::Poll, t + 16 * MS), None);
        watch.redrawn();
        assert_eq!(
            watch.after_turn(ControlFlow::WaitUntil(t + 66 * MS), t + 17 * MS),
            None
        );
        assert_eq!(watch.after_turn(ControlFlow::Poll, t + 70 * MS), None);
        assert!(!watch.withheld());
    }

    /// Polling past `WITHHELD_AFTER` turns into a wait, and stays one, a turn every `HIDDEN_WAKE`,
    /// until a redraw arrives; eframe's own waits are kept.
    #[test]
    fn a_withheld_redraw_waits_instead_of_polling() {
        let mut watch = RedrawWatch::default();
        let t = Instant::now();
        assert_eq!(watch.after_turn(ControlFlow::Poll, t), None);
        let late = t + WITHHELD_AFTER;
        assert_eq!(
            watch.after_turn(ControlFlow::Poll, late),
            Some(ControlFlow::WaitUntil(late + HIDDEN_WAKE))
        );
        assert!(watch.withheld());
        // The wait is over and nothing came: wait again, never poll.
        let woke = late + HIDDEN_WAKE;
        assert_eq!(
            watch.after_turn(ControlFlow::WaitUntil(late + HIDDEN_WAKE), woke),
            Some(ControlFlow::WaitUntil(woke + HIDDEN_WAKE))
        );
        // eframe asks for its next frame: still no polling, from the first turn.
        assert_eq!(
            watch.after_turn(ControlFlow::Poll, woke + MS),
            Some(ControlFlow::WaitUntil(woke + MS + HIDDEN_WAKE))
        );
        // A frame of eframe's own still ahead, and a plain wait, stand.
        assert_eq!(
            watch.after_turn(ControlFlow::WaitUntil(woke + 50 * MS), woke + 2 * MS),
            None
        );
        assert_eq!(watch.after_turn(ControlFlow::Wait, woke + 3 * MS), None);
        // Shown again: the redraw arrives and the watch lets go.
        watch.redrawn();
        assert!(!watch.withheld());
        assert_eq!(watch.after_turn(ControlFlow::Poll, woke + 4 * MS), None);
    }

    /// While a redraw is withheld the app's logic runs anyway, at most every `UNSEEN_EVERY`, eframe
    /// told once that the window is occluded; the redraw that comes when it is shown again says the
    /// occlusion must be taken back. A prompt redraw never runs a turn of its own.
    #[test]
    fn a_withheld_redraw_still_runs_the_logic_and_the_redraw_takes_the_occlusion_back() {
        let mut watch = RedrawWatch::default();
        let t = Instant::now();
        // Shown: no unseen turn, and a redraw has nothing to take back.
        assert_eq!(watch.after_turn(ControlFlow::Poll, t), None);
        assert_eq!(watch.unseen_turn(t), None);
        assert!(!watch.redrawn());

        let late = t + WITHHELD_AFTER;
        assert_eq!(watch.after_turn(ControlFlow::Poll, t), None);
        watch.after_turn(ControlFlow::Poll, late);
        assert_eq!(
            watch.unseen_turn(late),
            Some(UnseenTurn {
                tell_occluded: true
            })
        );
        // Too soon for another; then the next, eframe already told.
        assert_eq!(watch.unseen_turn(late + UNSEEN_EVERY - MS), None);
        assert_eq!(
            watch.unseen_turn(late + UNSEEN_EVERY),
            Some(UnseenTurn {
                tell_occluded: false
            })
        );
        assert_eq!(
            watch.unseen_turn(late + UNSEEN_EVERY + HIDDEN_WAKE),
            Some(UnseenTurn {
                tell_occluded: false
            })
        );
        // Shown again: the occlusion is taken back once, and the watch starts afresh.
        assert!(watch.redrawn());
        assert!(!watch.redrawn());
        assert_eq!(watch.unseen_turn(late + 2 * HIDDEN_WAKE), None);
    }
}
