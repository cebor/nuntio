//! Creating a window's renderer, and swapping it for one of the other kind
//! without leaving the window without one.

use std::fmt::Debug;

use wgpu::rwh::{HasDisplayHandle, HasWindowHandle};

use crate::{GpuOptions, RenderError, Renderer};

/// Shown when `window.gpu_acceleration` is off but the system has no software renderer.
pub const NO_SOFTWARE_RENDERER: &str = "no software renderer available, nuntio keeps using the GPU";

/// Everything needed to create a renderer for a window.
#[derive(Debug, Clone)]
pub struct RendererSpec<W> {
    pub window: W,
    /// Physical pixels.
    pub width: u32,
    pub height: u32,
    pub scale_factor: f64,
    pub font_family: Option<String>,
    pub font_size: f32,
    /// The window was created transparent.
    pub transparent: bool,
}

/// How a `Renderer::rebuild` went.
#[derive(Debug)]
pub struct Rebuilt {
    /// About the new renderer, or why the old one stays.
    pub warnings: Vec<String>,
    /// A new renderer took over; false: the old one kept its surface.
    pub replaced: bool,
}

/// A warning if `software` was wanted but the renderer runs on the GPU.
pub fn software_warning(software: bool, renderer: &Renderer) -> Option<String> {
    (software && !renderer.software()).then(|| NO_SOFTWARE_RENDERER.into())
}

impl Renderer {
    /// A renderer for `spec`; `software`: prefer a software adapter.
    pub fn create<W>(spec: &RendererSpec<W>, software: bool) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Clone + Send + Sync + 'static,
    {
        Renderer::new(
            spec.window.clone(),
            spec.width,
            spec.height,
            spec.scale_factor,
            spec.font_family.clone(),
            spec.font_size,
            GpuOptions {
                transparent: spec.transparent,
                software,
            },
        )
    }

    /// Swap this renderer for a new one on the same window. It gives up the
    /// window's surface first, as a window takes only one swapchain. If the
    /// renderer for `software` can't be created, the other kind is tried, so
    /// the window doesn't end up without one. If neither can be created,
    /// this renderer takes the surface back and keeps drawing, with a
    /// warning that says so. An error only if the window is left without a
    /// renderer. `quiet`: leave out the warnings that only repeat the setup
    /// (the font, no software renderer), for a renderer that replaces a lost
    /// one.
    pub fn rebuild<W>(
        &mut self,
        spec: &RendererSpec<W>,
        software: bool,
        quiet: bool,
    ) -> Result<Rebuilt, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Clone + Send + Sync + 'static,
    {
        let kind = |software| if software { "software" } else { "GPU" };
        self.gpu.release_surface();
        let mut warnings = Vec::new();
        let mut renderer = match Self::create(spec, software) {
            Ok(renderer) => {
                if !quiet {
                    warnings.extend(software_warning(software, &renderer));
                }
                renderer
            }
            Err(err) => match Self::create(spec, !software) {
                Ok(renderer) => {
                    warnings.push(format!(
                        "failed to create the {} renderer, using the {} one instead: {err}",
                        kind(software),
                        kind(!software),
                    ));
                    renderer
                }
                Err(fallback) => {
                    let failure = format!(
                        "{} renderer: {err}; {} renderer: {fallback}",
                        kind(software),
                        kind(!software),
                    );
                    if let Err(restore) = self.gpu.restore_surface(spec.window.clone()) {
                        return Err(RenderError::NoRenderer {
                            failure,
                            source: Box::new(restore),
                        });
                    }
                    warnings.push(format!(
                        "failed to switch the renderer, keeping the current one ({failure})"
                    ));
                    return Ok(Rebuilt {
                        warnings,
                        replaced: false,
                    });
                }
            },
        };
        if !quiet {
            warnings.extend(renderer.take_font_warning());
        }
        *self = renderer;
        Ok(Rebuilt {
            warnings,
            replaced: true,
        })
    }
}
