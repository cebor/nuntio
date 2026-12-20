//! Whether a frame is drawn now: held back while a new pane starts
//! (`Reveal`), while output is still arriving (`OutputHold`) and while the
//! GPU is busy (`RenderHealth`), and when the held frames are due.

use std::time::{Duration, Instant};

use crate::event::PaneId;
use crate::render_health::RenderHealth;

/// A new pane is shown once its output has paused this long, so the shell's
/// startup output (a greeting, the prompt) appears in one frame.
const REVEAL_QUIET: Duration = Duration::from_millis(20);
/// Output is drawn once it has paused this long, so a line a program writes
/// in pieces (curl's progress bar) appears whole instead of half-written with
/// the cursor inside it.
const OUTPUT_QUIET: Duration = Duration::from_millis(4);
/// Latest time output is drawn after its first wakeup, however long the
/// program keeps writing: about one frame at 60 Hz.
const OUTPUT_MAX: Duration = Duration::from_millis(16);
/// Latest time a new pane is shown, however busy or silent its shell is.
const REVEAL_MAX: Duration = Duration::from_millis(300);

/// Whether a frame may be drawn now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Draw,
    Hold(Hold),
}

/// What holds a frame back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// A new pane hasn't drawn its first screen yet.
    Reveal,
    /// Output of the active tab is still arriving.
    Output,
    /// The GPU is busy or stuck.
    Gpu,
}

/// The holds of one window. The GPU's hold lives in `RenderHealth`, which
/// the window keeps for its other duties; it is lent to each call.
#[derive(Debug, Default)]
pub struct FramePacing {
    reveal: Option<Reveal>,
    output: OutputHold,
}

impl FramePacing {
    /// A new focused pane holds frames until its first screen.
    pub fn hold_reveal(&mut self, pane: PaneId, now: Instant) {
        self.reveal = Some(Reveal::new(pane, now));
    }

    /// Output of the active tab. True if `pane` is the revealed pane: its
    /// output only pushes the reveal back (the caller acks the wakeup).
    /// False: call `output_arrived`.
    pub fn reveal_output(&mut self, pane: PaneId, now: Instant) -> bool {
        match &mut self.reveal {
            Some(reveal) if reveal.pane == pane => {
                reveal.output(now);
                true
            }
            _ => false,
        }
    }

    /// Output arrived in the active tab, whose output generation is now
    /// `generation`: hold frames until it pauses. A running hold keeps its
    /// deadline.
    pub fn output_arrived(&mut self, now: Instant, generation: u64) {
        self.output.output_arrived(now, generation);
    }

    /// The window changed size: drop the reveal; the next frame is drawn
    /// although output is held, so the content follows a drag of the edge.
    pub fn resized(&mut self) {
        self.reveal = None;
        self.output.resized();
    }

    /// Scale factor change: drop the reveal.
    pub fn cancel_reveal(&mut self) {
        self.reveal = None;
    }

    /// A frame reached the screen: it showed the current size.
    pub fn presented(&mut self) {
        self.output.presented();
    }

    /// Whether a frame may be drawn at `now`. Order: reveal, held output,
    /// GPU health. Ends a reveal that is due or whose pane isn't `focused`
    /// any more.
    pub fn gate(&mut self, now: Instant, focused: PaneId, health: &RenderHealth) -> Gate {
        if self.reveal_holds(now, focused) {
            Gate::Hold(Hold::Reveal)
        } else if self.output.holds() {
            Gate::Hold(Hold::Output)
        } else if health.holds(now) {
            Gate::Hold(Hold::Gpu)
        } else {
            Gate::Draw
        }
    }

    /// Run the due pacing timers; true if a redraw is needed. `generation`
    /// (the active tab's output generation) is asked only when held output
    /// is due for a look.
    pub fn tick(
        &mut self,
        now: Instant,
        focused: PaneId,
        generation: impl FnOnce() -> u64,
        health: &mut RenderHealth,
    ) -> bool {
        let revealed = self.reveal.is_some() && !self.reveal_holds(now, focused);
        let settled = self.output.due().is_some_and(|due| now >= due)
            && self.output.settled(now, generation());
        let gpu = health.redraw_due(now);
        revealed || settled || gpu
    }

    /// When a held frame is looked at next.
    pub fn next_deadline(&self, health: &RenderHealth) -> Option<Instant> {
        [
            self.reveal.map(|reveal| reveal.due()),
            self.output.due(),
            health.next_wakeup(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether the reveal still holds frames; ends it once it is due or its
    /// pane is no longer focused.
    fn reveal_holds(&mut self, now: Instant, focused: PaneId) -> bool {
        let Some(reveal) = self.reveal else {
            return false;
        };
        let holds = now < reveal.due() && focused == reveal.pane;
        if !holds {
            self.reveal = None;
        }
        holds
    }
}

/// Holds back frames after a new tab or split opens, until its shell has
/// drawn its first screen. Otherwise the window flashes the empty pane and
/// then the startup output line by line, as each read of the pty is drawn.
#[derive(Debug, Clone, Copy)]
struct Reveal {
    pane: PaneId,
    /// Show the pane by then even if the shell is still busy.
    deadline: Instant,
    /// Output has arrived; show the pane unless more comes before then.
    settle: Option<Instant>,
}

impl Reveal {
    fn new(pane: PaneId, now: Instant) -> Self {
        Self {
            pane,
            deadline: now + REVEAL_MAX,
            settle: None,
        }
    }

    /// Output from the held pane pushes the reveal back.
    fn output(&mut self, now: Instant) {
        self.settle = Some(now + REVEAL_QUIET);
    }

    /// When the pane is shown.
    fn due(&self) -> Instant {
        self.settle.map_or(self.deadline, |s| s.min(self.deadline))
    }
}

/// Output of the active tab that has no frame yet. The frame waits until no
/// output arrived for `OUTPUT_QUIET`, at most until `deadline`.
#[derive(Debug, Clone, Copy)]
struct HeldOutput {
    /// Drawn by then however long the output goes on.
    deadline: Instant,
    /// When to look again whether more output arrived.
    check: Instant,
    /// The active tab's output generation at the last look.
    generation: u64,
}

impl HeldOutput {
    fn new(now: Instant, generation: u64) -> Self {
        Self {
            deadline: now + OUTPUT_MAX,
            check: now + OUTPUT_QUIET,
            generation,
        }
    }

    /// When the hold is looked at next.
    fn due(&self) -> Instant {
        self.check
    }

    /// Look at the hold at its check time: true if the output paused (the
    /// generation didn't change) or the deadline passed; otherwise wait
    /// another `OUTPUT_QUIET`, never past the deadline.
    fn settled(&mut self, now: Instant, generation: u64) -> bool {
        if generation == self.generation || now >= self.deadline {
            return true;
        }
        self.generation = generation;
        self.check = (now + OUTPUT_QUIET).min(self.deadline);
        false
    }
}

/// Holds frames back while the active tab's output is still arriving
/// (`HeldOutput`), except the first frame after the window was resized.
#[derive(Debug, Default)]
struct OutputHold {
    output: Option<HeldOutput>,
    /// The window changed size and no frame has shown it yet. The frame on
    /// screen is stretched or cut off and a drag must be followed live, so
    /// the next frame is drawn even with output held.
    resize_unshown: bool,
}

impl OutputHold {
    /// Output arrived: hold frames until it pauses. A running hold keeps
    /// its deadline.
    fn output_arrived(&mut self, now: Instant, generation: u64) {
        if self.output.is_none() {
            self.output = Some(HeldOutput::new(now, generation));
        }
    }

    /// The window changed size: draw its next frame at once.
    fn resized(&mut self) {
        self.resize_unshown = true;
    }

    /// A frame was presented: it showed the current size.
    fn presented(&mut self) {
        self.resize_unshown = false;
    }

    /// Frames wait for the held output to pause.
    fn holds(&self) -> bool {
        self.output.is_some() && !self.resize_unshown
    }

    /// When held output is looked at next.
    fn due(&self) -> Option<Instant> {
        self.output.map(|held| held.due())
    }

    /// Look at held output at `now`: true once it paused or hit its
    /// deadline; then it gets its frame. Unrelated to `resize_unshown`.
    fn settled(&mut self, now: Instant, generation: u64) -> bool {
        let settled = self
            .output
            .as_mut()
            .is_some_and(|held| held.settled(now, generation));
        if settled {
            self.output = None;
        }
        settled
    }
}

#[cfg(test)]
mod tests {
    use nuntio_render::FrameStatus;

    use super::*;

    const P1: PaneId = PaneId(1);
    const P2: PaneId = PaneId(2);

    #[test]
    fn reveal_waits_for_output_to_pause_but_not_forever() {
        let now = Instant::now();
        let mut reveal = Reveal::new(PaneId(1), now);
        assert_eq!(reveal.due(), now + REVEAL_MAX, "silent shell");

        let ms = Duration::from_millis;
        reveal.output(now + ms(50));
        assert_eq!(reveal.due(), now + ms(50) + REVEAL_QUIET);
        reveal.output(now + ms(60));
        assert_eq!(reveal.due(), now + ms(60) + REVEAL_QUIET, "more output");

        reveal.output(now + REVEAL_MAX - ms(1));
        assert_eq!(reveal.due(), now + REVEAL_MAX, "busy shell");
    }

    #[test]
    fn held_output_waits_for_a_pause_but_not_past_its_deadline() {
        let now = Instant::now();
        let mut held = HeldOutput::new(now, 1);
        assert_eq!(held.due(), now + OUTPUT_QUIET);
        assert!(held.settled(now + OUTPUT_QUIET, 1), "output paused");

        let mut held = HeldOutput::new(now, 1);
        assert!(!held.settled(now + OUTPUT_QUIET, 2), "more output");
        assert_eq!(held.due(), now + 2 * OUTPUT_QUIET);
        assert!(held.settled(held.due(), 2), "then a pause");

        let mut held = HeldOutput::new(now, 1);
        let mut generation = 1;
        let mut checks = 0;
        loop {
            generation += 1;
            checks += 1;
            let due = held.due();
            if held.settled(due, generation) {
                assert_eq!(due, now + OUTPUT_MAX, "endless output");
                break;
            }
            assert!(checks < 4, "never drawn");
        }
    }

    #[test]
    fn a_resized_window_is_drawn_while_output_is_held() {
        let now = Instant::now();
        let mut hold = OutputHold::default();
        hold.output_arrived(now, 1);
        assert!(hold.holds(), "output still arriving");
        hold.resized();
        assert!(!hold.holds(), "the new size is drawn at once");
        hold.output_arrived(now, 2);
        assert!(
            !hold.holds(),
            "the shell's redraw for the new size doesn't hold it back"
        );
        hold.presented();
        assert!(hold.holds(), "once shown, output holds frames again");
        assert!(
            hold.settled(now + OUTPUT_MAX, 3),
            "held output still gets its frame"
        );
        assert!(!hold.holds());
    }

    #[test]
    fn resize_during_reveal_draws_at_once() {
        let base = Instant::now();
        let health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.hold_reveal(P1, base);
        pacing.output_arrived(base, 1);
        assert_eq!(pacing.gate(base, P1, &health), Gate::Hold(Hold::Reveal));
        pacing.resized();
        assert_eq!(pacing.gate(base, P1, &health), Gate::Draw);
        pacing.presented();
        assert_eq!(pacing.gate(base, P1, &health), Gate::Hold(Hold::Output));
    }

    #[test]
    fn reveal_ends_when_focus_moves() {
        let base = Instant::now();
        let health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.hold_reveal(P1, base);
        assert_eq!(pacing.gate(base, P2, &health), Gate::Draw);
        assert_eq!(pacing.gate(base, P1, &health), Gate::Draw, "ended for good");
    }

    #[test]
    fn output_of_another_pane_does_not_push_the_reveal_back() {
        let base = Instant::now();
        let health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.hold_reveal(P1, base);
        let t = base + Duration::from_millis(10);
        assert!(!pacing.reveal_output(P2, t));
        assert_eq!(pacing.next_deadline(&health), Some(base + REVEAL_MAX));
        assert!(pacing.reveal_output(P1, t));
        assert_eq!(pacing.next_deadline(&health), Some(t + REVEAL_QUIET));
    }

    #[test]
    fn held_output_with_a_stalled_gpu_waits_for_both() {
        let base = Instant::now();
        let mut health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.output_arrived(base, 1);
        health.on_frame(FrameStatus::TimedOut, base);
        assert_eq!(pacing.gate(base, P1, &health), Gate::Hold(Hold::Output));

        let quiet = base + OUTPUT_QUIET;
        assert!(pacing.tick(quiet, P1, || 1, &mut health), "output settled");
        assert_eq!(pacing.gate(quiet, P1, &health), Gate::Hold(Hold::Gpu));
        let due = pacing.next_deadline(&health).expect("the GPU's hold");
        assert!(due > quiet);
        assert_eq!(
            pacing.gate(due - Duration::from_millis(1), P1, &health),
            Gate::Hold(Hold::Gpu)
        );

        assert!(pacing.tick(due, P1, || 1, &mut health));
        assert_eq!(pacing.gate(due, P1, &health), Gate::Draw);
    }

    #[test]
    fn tick_asks_for_one_redraw_per_settled_output() {
        let base = Instant::now();
        let mut health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.output_arrived(base, 1);
        let quiet = base + OUTPUT_QUIET;
        assert!(pacing.tick(quiet, P1, || 1, &mut health));
        assert!(!pacing.tick(quiet, P1, || 1, &mut health));
        assert_eq!(pacing.next_deadline(&health), None);
    }

    #[test]
    fn tick_reads_the_generation_only_when_output_is_due() {
        let base = Instant::now();
        let mut health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.output_arrived(base, 1);
        assert!(!pacing.tick(base, P1, || panic!("not due yet"), &mut health));
    }

    #[test]
    fn gate_order_is_reveal_then_output_then_gpu() {
        let base = Instant::now();
        let mut health = RenderHealth::default();
        let mut pacing = FramePacing::default();
        pacing.hold_reveal(P1, base);
        pacing.output_arrived(base, 1);
        health.on_frame(FrameStatus::TimedOut, base);
        assert_eq!(pacing.gate(base, P1, &health), Gate::Hold(Hold::Reveal));
        pacing.cancel_reveal();
        assert_eq!(pacing.gate(base, P1, &health), Gate::Hold(Hold::Output));
        let quiet = base + OUTPUT_QUIET;
        pacing.tick(quiet, P1, || 1, &mut health);
        assert_eq!(pacing.gate(quiet, P1, &health), Gate::Hold(Hold::Gpu));
    }
}
