//! wgpu renderer for nuntio: glyph atlas and instanced quad pipeline.

mod atlas;
mod box_drawing;
#[cfg(windows)]
mod dcomp;
mod decoration;
mod error;
mod font;
mod frame;
mod gpu;
mod images;
mod mask;
mod rebuild;
mod renderer;
mod surface_state;

pub use error::RenderError;
pub use font::{CellMetrics, preload_fonts};
pub use frame::{Frame, PaneView, Rect, UiRect, UiText};
pub use gpu::{FrameStatus, GpuOptions};
pub use rebuild::{NO_SOFTWARE_RENDERER, Rebuilt, RendererSpec, software_warning};
#[cfg(feature = "capture")]
pub use renderer::Capture;
pub use renderer::Renderer;
