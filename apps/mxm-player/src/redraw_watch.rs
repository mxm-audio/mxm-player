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
//! While the window is hidden it draws nothing, so `PlayerApp::service` (which runs inside a
//! frame) waits for it as it did before; the audio thread plays on.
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

/// Whether eframe is polling for a redraw the compositor withholds, and the control flow to wait
/// with instead.
#[derive(Debug, Default)]
pub struct RedrawWatch {
    polling_since: Option<Instant>,
    withheld: bool,
}

impl RedrawWatch {
    /// A redraw reached the window: nothing is withheld any more.
    pub fn redrawn(&mut self) {
        *self = Self::default();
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
}

impl<A> Guarded<A> {
    pub fn new(app: A) -> Self {
        Self {
            app,
            watch: RedrawWatch::default(),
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
            self.watch.redrawn();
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
        if let Some(flow) = self
            .watch
            .after_turn(event_loop.control_flow(), Instant::now())
        {
            event_loop.set_control_flow(flow);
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
}
