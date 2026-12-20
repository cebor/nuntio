//! When the surface is configured and what a frame does about the texture it
//! got (or didn't), without wgpu: `GpuContext` carries the decisions out.

use crate::gpu::FrameStatus;

/// How `get_current_texture` ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Acquired {
    Success,
    Suboptimal,
    Outdated,
    Timeout,
    Occluded,
    Lost,
    Validation,
}

/// What to do with the outcome of acquiring a texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A texture came: draw into it.
    Draw,
    /// No texture: configure again at the current size (result ignored),
    /// report `Skipped`.
    Reconfigure,
    /// No texture: report this status.
    Skip(FrameStatus),
}

/// The surface's size and whether it needs configuring before the next frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SurfaceState {
    /// The size the surface is configured with.
    size: (u32, u32),
    /// The window's new size, applied right before the next frame: several
    /// resizes between two frames cost one configure.
    pending: Option<(u32, u32)>,
    /// The last frame was suboptimal; reconfigure once it has been presented.
    reconfigure: bool,
    /// The size before the pending resize `begin_frame` handed out, until
    /// its configure is known to have worked.
    trying: Option<(u32, u32)>,
}

impl SurfaceState {
    pub(crate) fn new(size: (u32, u32)) -> Self {
        Self {
            size,
            pending: None,
            reconfigure: false,
            trying: None,
        }
    }

    /// The window has `width`×`height`. Zero sides are ignored; each side is
    /// clamped to `max` (the largest texture); the configured size cancels a
    /// pending one.
    pub(crate) fn resize(&mut self, width: u32, height: u32, max: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let size = (width.min(max), height.min(max));
        self.pending = (size != self.size).then_some(size);
    }

    /// The pending size, else the configured one.
    pub(crate) fn size(&self) -> (u32, u32) {
        self.pending.unwrap_or(self.size)
    }

    pub(crate) fn configured_size(&self) -> (u32, u32) {
        self.size
    }

    /// Before acquiring: the size to configure the surface with now, if any.
    /// A pending size includes any reconfigure a suboptimal frame asked for.
    pub(crate) fn begin_frame(&mut self) -> Option<(u32, u32)> {
        if let Some(size) = self.pending.take() {
            self.reconfigure = false;
            self.trying = Some(self.size);
            self.size = size;
            Some(size)
        } else if std::mem::take(&mut self.reconfigure) {
            self.trying = None;
            Some(self.size)
        } else {
            None
        }
    }

    /// How the configure `begin_frame` asked for went. A refused new size
    /// goes back to the old one; it isn't tried again.
    pub(crate) fn configured(&mut self, ok: bool) {
        if let Some(previous) = self.trying.take()
            && !ok
        {
            self.size = previous;
        }
    }

    /// What to do about the outcome of acquiring a texture.
    pub(crate) fn acquired(&mut self, outcome: Acquired) -> Verdict {
        match outcome {
            Acquired::Success => Verdict::Draw,
            Acquired::Suboptimal => {
                // Configuring while the frame is alive panics; do it next time.
                self.reconfigure = true;
                Verdict::Draw
            }
            Acquired::Outdated => Verdict::Reconfigure,
            Acquired::Timeout => Verdict::Skip(FrameStatus::TimedOut),
            Acquired::Occluded => Verdict::Skip(FrameStatus::Paused),
            Acquired::Lost | Acquired::Validation => Verdict::Skip(FrameStatus::Lost),
        }
    }

    /// The surface was created anew and configured.
    pub(crate) fn restored(&mut self) {
        self.reconfigure = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAX: u32 = 4096;

    #[test]
    fn resizes_between_frames_cost_one_configure() {
        let mut state = SurfaceState::new((80, 60));
        state.resize(100, 100, MAX);
        state.resize(120, 80, MAX);
        state.resize(130, 90, MAX);
        assert_eq!(state.begin_frame(), Some((130, 90)));
        state.configured(true);
        assert_eq!(state.begin_frame(), None);
        assert_eq!(state.size(), (130, 90));
    }

    #[test]
    fn resize_back_to_the_configured_size_cancels() {
        let mut state = SurfaceState::new((80, 60));
        state.resize(100, 100, MAX);
        state.resize(80, 60, MAX);
        assert_eq!(state.begin_frame(), None);
    }

    #[test]
    fn size_reports_the_pending_size() {
        let mut state = SurfaceState::new((80, 60));
        state.resize(100, 90, MAX);
        assert_eq!(state.size(), (100, 90));
        assert_eq!(state.configured_size(), (80, 60));
    }

    #[test]
    fn zero_and_oversized_sizes() {
        let mut state = SurfaceState::new((80, 60));
        state.resize(0, 5, MAX);
        assert_eq!(state.size(), (80, 60), "zero ignored");
        state.resize(9000, 9000, MAX);
        assert_eq!(state.size(), (MAX, MAX), "clamped");
        assert_eq!(state.begin_frame(), Some((MAX, MAX)));
    }

    #[test]
    fn refused_configure_keeps_the_old_size() {
        let mut state = SurfaceState::new((80, 60));
        state.resize(100, 90, MAX);
        assert_eq!(state.begin_frame(), Some((100, 90)));
        state.configured(false);
        assert_eq!(state.size(), (80, 60));
        assert_eq!(state.configured_size(), (80, 60));
        assert_eq!(state.begin_frame(), None, "not retried");
    }

    #[test]
    fn suboptimal_reconfigures_on_the_next_frame_only() {
        let mut state = SurfaceState::new((80, 60));
        assert_eq!(state.acquired(Acquired::Suboptimal), Verdict::Draw);
        assert_eq!(state.begin_frame(), Some((80, 60)));
        state.configured(false);
        assert_eq!(
            state.size(),
            (80, 60),
            "a failed reconfigure keeps the size"
        );
        assert_eq!(state.begin_frame(), None);
    }

    #[test]
    fn pending_resize_absorbs_suboptimal() {
        let mut state = SurfaceState::new((80, 60));
        state.acquired(Acquired::Suboptimal);
        state.resize(100, 90, MAX);
        assert_eq!(state.begin_frame(), Some((100, 90)));
        state.configured(true);
        assert_eq!(state.begin_frame(), None);
    }

    #[test]
    fn outcomes_map_to_verdicts() {
        let cases = [
            (Acquired::Success, Verdict::Draw),
            (Acquired::Suboptimal, Verdict::Draw),
            (Acquired::Outdated, Verdict::Reconfigure),
            (Acquired::Timeout, Verdict::Skip(FrameStatus::TimedOut)),
            (Acquired::Occluded, Verdict::Skip(FrameStatus::Paused)),
            (Acquired::Lost, Verdict::Skip(FrameStatus::Lost)),
            (Acquired::Validation, Verdict::Skip(FrameStatus::Lost)),
        ];
        for (outcome, verdict) in cases {
            let mut state = SurfaceState::new((80, 60));
            assert_eq!(state.acquired(outcome), verdict, "{outcome:?}");
        }
    }

    #[test]
    fn restored_clears_reconfigure() {
        let mut state = SurfaceState::new((80, 60));
        state.acquired(Acquired::Suboptimal);
        state.restored();
        assert_eq!(state.begin_frame(), None);
    }
}
