use std::fmt::Debug;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use wgpu::rwh::{HasDisplayHandle, HasWindowHandle};

use crate::RenderError;
use crate::surface_state::{Acquired, SurfaceState, Verdict};

/// How long giving up a surface waits for the GPU to finish the last frame.
const RELEASE_WAIT: Duration = Duration::from_secs(2);

/// Outcome of a frame, so the caller can decide whether to redraw again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameStatus {
    Presented,
    /// Frame skipped (surface reconfigured); try again right away.
    Skipped,
    /// The GPU hasn't finished the previous frame; draw again shortly instead
    /// of waiting for it.
    Busy,
    /// No surface texture within wgpu's one-second timeout: the GPU or the
    /// compositor is stuck. Draw again later, not right away, which would
    /// block once more.
    TimedOut,
    /// Nothing can be drawn now (window occluded); wait for the next event
    /// instead of retrying, which would spin the event loop.
    Paused,
    /// The surface is gone and the context must be rebuilt.
    Lost,
}

/// How the GPU context is set up.
#[derive(Debug, Clone, Copy)]
pub struct GpuOptions {
    /// Keep the alpha channel if the platform supports it (the window must
    /// be created transparent too).
    pub transparent: bool,
    /// Prefer a CPU adapter; without one the GPU is used anyway.
    pub software: bool,
}

pub(crate) struct GpuContext {
    /// Kept to create the surface anew (see `restore_surface`).
    instance: wgpu::Instance,
    /// The backends the instance was created with, for `offers_gpu`.
    backends: wgpu::Backends,
    /// `None` once released for a successor on the same window.
    surface: Option<wgpu::Surface<'static>>,
    pub(crate) device: wgpu::Device,
    pub(crate) queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    /// The surface blends with what is behind the window.
    transparent: bool,
    /// The configured size, a pending one and whether to reconfigure.
    state: SurfaceState,
    /// The adapter renders on the CPU.
    software: bool,
    /// The device was lost or reported an error nobody captured; the
    /// context must be rebuilt.
    lost: Arc<AtomicBool>,
    /// The visual the surface was created from, if it wasn't the HWND.
    #[cfg(windows)]
    layer: Option<crate::dcomp::Layer>,
}

impl GpuContext {
    /// Create a context for `window`. `width`/`height` are in physical pixels.
    /// With `transparent`, the surface keeps the alpha channel if the
    /// platform supports it (the window must be created transparent too).
    /// With `software`, a CPU adapter is preferred; without one, the GPU is
    /// used anyway (see `software()`).
    pub(crate) fn new<W>(
        window: W,
        width: u32,
        height: u32,
        options: GpuOptions,
    ) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Clone + Send + Sync + 'static,
    {
        let descriptor =
            || wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone()));
        if backend_forced() {
            return Self::create(window.clone(), width, height, options, descriptor());
        }
        // Probing GL initializes EGL, which makes Mesa print errors on
        // systems without a DRI driver (WSLg) even when Vulkan works. Only
        // machines without any other backend get to see them.
        let mut without_gl = descriptor();
        without_gl.backends.remove(wgpu::Backends::GL);
        Self::create(window.clone(), width, height, options, without_gl).or_else(|err| {
            tracing::debug!("no GPU without GL, trying it: {err}");
            let mut gl = descriptor();
            gl.backends = wgpu::Backends::GL;
            Self::create(window.clone(), width, height, options, gl).map_err(|_| err)
        })
    }

    fn create<W>(
        window: W,
        width: u32,
        height: u32,
        options: GpuOptions,
        descriptor: wgpu::InstanceDescriptor,
    ) -> Result<Self, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Clone + Send + Sync + 'static,
    {
        let backends = descriptor.backends;
        let instance = wgpu::Instance::new(descriptor);
        // On Windows, DX12 presents through a DirectComposition visual of
        // our own. A swap chain made from the HWND looks like a game to
        // overlays such as NVIDIA's, which then announce themselves on every
        // start; and the layer lets a successor replace this context without
        // the window going blank in between (see `dcomp`).
        #[cfg(windows)]
        if let Some(layer) = composition_layer(&window, options.transparent) {
            // SAFETY: the visual is valid; the surface keeps its own reference.
            let context = unsafe { instance.create_surface_unsafe(layer.surface_target()) }
                .map_err(RenderError::from)
                .and_then(|surface| {
                    Self::with_surface(instance.clone(), backends, surface, width, height, options)
                });
            match context {
                Ok(mut context) => {
                    context.layer = Some(layer);
                    context.configured();
                    return Ok(context);
                }
                Err(err) => tracing::warn!("no DirectComposition surface, using the HWND: {err}"),
            }
        }
        let surface = instance.create_surface(window)?;
        Self::with_surface(instance, backends, surface, width, height, options)
    }

    /// Create the context on `surface`, with the first adapter that works.
    fn with_surface(
        instance: wgpu::Instance,
        backends: wgpu::Backends,
        surface: wgpu::Surface<'static>,
        width: u32,
        height: u32,
        options: GpuOptions,
    ) -> Result<Self, RenderError> {
        let GpuOptions {
            transparent,
            software,
        } = options;
        let mut failure = None;
        // A system with several GPUs may offer an adapter that can't present
        // to the window after all; fall back to the next one.
        for adapter in adapters(&instance, &surface, transparent, software)? {
            let info = adapter.get_info();
            match setup(&adapter, &surface, width, height, transparent) {
                Ok((device, queue, config, transparent)) => {
                    tracing::info!(adapter = ?info, "selected GPU adapter");
                    let lost = watch_device(&device);
                    let context = Self {
                        instance,
                        backends,
                        surface: Some(surface),
                        device,
                        queue,
                        state: SurfaceState::new((config.width, config.height)),
                        config,
                        transparent,
                        software: info.device_type == wgpu::DeviceType::Cpu,
                        lost,
                        #[cfg(windows)]
                        layer: None,
                    };
                    #[cfg(target_os = "macos")]
                    context.match_srgb();
                    return Ok(context);
                }
                Err(err) => {
                    tracing::warn!(adapter = ?info, "GPU adapter unusable: {err}");
                    failure = Some(err);
                }
            }
        }
        Err(failure.unwrap_or(RenderError::UnsupportedSurface))
    }

    /// Configure the surface with `self.config`. `false` if it was refused;
    /// the surface then keeps its previous configuration.
    fn configure(&mut self) -> bool {
        let Some(surface) = &self.surface else {
            return true;
        };
        if let Err(err) = configure_checked(surface, &self.device, &self.config) {
            tracing::error!("failed to configure the surface: {err}");
            return false;
        }
        self.configured();
        true
    }

    /// The surface was (re)configured.
    fn configured(&mut self) {
        #[cfg(windows)]
        if let Some(layer) = &mut self.layer {
            layer.configured();
        }
        #[cfg(target_os = "macos")]
        self.match_srgb();
    }

    /// A frame was presented.
    pub(crate) fn presented(&mut self) {
        #[cfg(windows)]
        if let Some(layer) = &mut self.layer {
            layer.presented();
        }
    }

    /// Give up the window's surface. A window takes only one swapchain at a
    /// time (DX12, Vulkan), so a successor can only be created after this.
    /// Frames report `Lost` from now on, until `restore_surface`.
    pub(crate) fn release_surface(&mut self) {
        #[cfg(target_os = "macos")]
        let layer = self.metal_layer();
        self.surface = None;
        // The last frame's back buffer is kept by the device until its
        // submission is cleaned up, and with it the swapchain (on DX12 the
        // successor's configure fails with "Access is denied").
        if !self.lost()
            && let Err(err) = self.device.poll(wgpu::PollType::Wait {
                submission_index: None,
                timeout: Some(RELEASE_WAIT),
            })
        {
            tracing::warn!("the GPU didn't finish the last frame within {RELEASE_WAIT:?}: {err}");
        }
        // Every surface gets a new sublayer of the view's layer, which
        // neither wgpu nor raw-window-metal removes: it would stay under the
        // successor's with its last frame, showing through where the window
        // is transparent. winit's view has no `CAMetalLayer` of its own, so
        // this layer is always such a sublayer.
        #[cfg(target_os = "macos")]
        if let Some(layer) = layer {
            layer.removeFromSuperlayer();
        }
    }

    /// A software adapter could present to the window: `adapters` offers
    /// one to a successor. Without the surface, there's no telling.
    pub(crate) fn offers_software(&self) -> bool {
        let Some(surface) = &self.surface else {
            return true;
        };
        pollster::block_on(self.instance.enumerate_adapters(wgpu::Backends::all()))
            .iter()
            .any(|adapter| {
                adapter.get_info().device_type == wgpu::DeviceType::Cpu
                    && adapter.is_surface_supported(surface)
            })
    }

    /// A GPU (not a CPU adapter) could present to the window now. Asks a new
    /// instance: a DXGI factory keeps listing the adapters it saw when it was
    /// created, so a GPU that came back after a driver update would stay
    /// missing from `self.instance`.
    pub(crate) fn offers_gpu<W>(&self, window: W) -> bool
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Clone + Send + Sync + 'static,
    {
        let mut descriptor =
            wgpu::InstanceDescriptor::new_with_display_handle_from_env(Box::new(window.clone()));
        descriptor.backends = self.backends;
        let instance = wgpu::Instance::new(descriptor);
        // Never configured, so dropping it leaves the live swapchain alone.
        let surface = match self.new_surface(&instance, window) {
            Ok(surface) => surface,
            Err(err) => {
                tracing::debug!("no surface to look for a GPU with: {err}");
                return false;
            }
        };
        pollster::block_on(instance.enumerate_adapters(self.backends))
            .iter()
            .any(|adapter| {
                adapter.get_info().device_type != wgpu::DeviceType::Cpu
                    && adapter.is_surface_supported(&surface)
            })
    }

    /// Create the surface for `window` again after `release_surface`, with
    /// the same configuration, for when no successor could be created.
    pub(crate) fn restore_surface<W>(&mut self, window: W) -> Result<(), RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Send + Sync + 'static,
    {
        let surface = self.new_surface(&self.instance, window)?;
        configure_checked(&surface, &self.device, &self.config)?;
        self.surface = Some(surface);
        self.state.restored();
        self.configured();
        Ok(())
    }

    /// Create a surface for `window` on `instance`: on the DirectComposition
    /// visual if the context has one.
    fn new_surface<W>(
        &self,
        instance: &wgpu::Instance,
        window: W,
    ) -> Result<wgpu::Surface<'static>, RenderError>
    where
        W: HasWindowHandle + HasDisplayHandle + Debug + Send + Sync + 'static,
    {
        #[cfg(windows)]
        let surface = match &self.layer {
            // SAFETY: the visual is valid; the surface keeps its own reference.
            Some(layer) => unsafe { instance.create_surface_unsafe(layer.surface_target()) }?,
            None => instance.create_surface(window)?,
        };
        #[cfg(not(windows))]
        let surface = instance.create_surface(window)?;
        Ok(surface)
    }

    /// Have macOS convert the frames from sRGB, which the theme colors are,
    /// to the display's colors. wgpu leaves the Metal layer without a color
    /// space, and then the values go to the display unconverted: sRGB red
    /// shows as the more saturated Display P3 red on Mac displays.
    #[cfg(target_os = "macos")]
    fn match_srgb(&self) {
        use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};

        let Some(layer) = self.metal_layer() else {
            return;
        };
        // SAFETY: a constant CoreGraphics provides.
        let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        layer.setColorspace(srgb.as_deref());
    }

    /// The `CAMetalLayer` the surface draws into, if there is one.
    #[cfg(target_os = "macos")]
    fn metal_layer(
        &self,
    ) -> Option<impl std::ops::Deref<Target = objc2_quartz_core::CAMetalLayer> + use<>> {
        // SAFETY: the layer is only retained, and changed in ways wgpu
        // doesn't track; the surface stays owned by wgpu.
        let surface = unsafe { self.surface.as_ref()?.as_hal::<wgpu::hal::api::Metal>() }?;
        Some(surface.render_layer().lock().clone())
    }

    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        // The surface can't be larger than the largest texture.
        let max = self.device.limits().max_texture_dimension_2d;
        self.state.resize(width, height, max);
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        self.state.size()
    }

    /// Frames reach the window through a DirectComposition layer.
    #[cfg(windows)]
    pub(crate) fn composition_layer(&self) -> bool {
        self.layer.is_some()
    }

    /// The adapter in use renders on the CPU.
    pub(crate) fn software(&self) -> bool {
        self.software
    }

    pub(crate) fn transparent(&self) -> bool {
        self.transparent
    }

    /// The compositor expects color premultiplied by alpha.
    pub(crate) fn premultiplied(&self) -> bool {
        self.config.alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied
    }

    pub(crate) fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    /// The device was lost (or hit an error it can't recover from).
    pub(crate) fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Work submitted earlier hasn't finished yet. Doesn't block.
    fn busy(&self) -> bool {
        matches!(
            self.device.poll(wgpu::PollType::Poll),
            Ok(wgpu::PollStatus::Poll)
        )
    }

    /// Get the next surface texture, or the reason to skip this frame.
    pub(crate) fn acquire(&mut self) -> Result<wgpu::SurfaceTexture, FrameStatus> {
        if self.lost() {
            return Err(FrameStatus::Lost);
        }
        // Acquiring waits (up to a second, several times on Vulkan) for the
        // previous frame's work; with the GPU stuck that freezes the event loop.
        if self.busy() {
            return Err(FrameStatus::Busy);
        }
        if let Some(size) = self.state.begin_frame() {
            (self.config.width, self.config.height) = size;
            let ok = self.configure();
            self.state.configured(ok);
            if !ok {
                (self.config.width, self.config.height) = self.state.configured_size();
            }
        }
        let Some(surface) = &self.surface else {
            return Err(FrameStatus::Lost);
        };
        let result = surface.get_current_texture();
        match self.state.acquired(outcome(&result)) {
            Verdict::Draw => match result {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => Ok(frame),
                _ => unreachable!("only results with a texture are drawn"),
            },
            Verdict::Reconfigure => {
                let _ = self.configure();
                Err(FrameStatus::Skipped)
            }
            Verdict::Skip(status) => {
                if status == FrameStatus::TimedOut {
                    tracing::warn!(
                        "no surface texture within wgpu's 1 s timeout: the GPU or compositor is stuck"
                    );
                }
                Err(status)
            }
        }
    }
}

/// How acquiring a texture ended.
fn outcome(result: &wgpu::CurrentSurfaceTexture) -> Acquired {
    match result {
        wgpu::CurrentSurfaceTexture::Success(_) => Acquired::Success,
        wgpu::CurrentSurfaceTexture::Suboptimal(_) => Acquired::Suboptimal,
        wgpu::CurrentSurfaceTexture::Outdated => Acquired::Outdated,
        wgpu::CurrentSurfaceTexture::Timeout => Acquired::Timeout,
        wgpu::CurrentSurfaceTexture::Occluded => Acquired::Occluded,
        wgpu::CurrentSurfaceTexture::Lost => Acquired::Lost,
        wgpu::CurrentSurfaceTexture::Validation => Acquired::Validation,
    }
}

/// The adapters that claim to support `surface`, best first: those named by
/// `WGPU_ADAPTER_NAME`, then on Windows DX12 ones (see below), then with
/// `software` the CPU ones (without it they come last), then on Linux GPUs
/// with a monitor attached (see `display_gpus`), then the GPU wgpu picks for
/// the power preference (`WGPU_POWER_PREF`, low power by default), then the
/// rest.
fn adapters(
    instance: &wgpu::Instance,
    surface: &wgpu::Surface<'_>,
    transparent: bool,
    software: bool,
) -> Result<Vec<wgpu::Adapter>, RenderError> {
    let preferred = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference:
            wgpu::PowerPreference::from_env().unwrap_or(wgpu::PowerPreference::LowPower),
        compatible_surface: Some(surface),
        force_fallback_adapter: software,
        ..Default::default()
    }));
    let mut adapters: Vec<_> =
        pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()))
            .into_iter()
            .filter(|adapter| adapter.is_surface_supported(surface))
            .collect();
    for adapter in &adapters {
        tracing::debug!(adapter = ?adapter.get_info(), "GPU adapter available");
    }
    let preferred = match preferred {
        Ok(adapter) => Some(adapter.get_info()),
        // Nothing else to try either.
        Err(err) if adapters.is_empty() => return Err(err.into()),
        Err(_) => None,
    };
    let wanted = std::env::var("WGPU_ADAPTER_NAME")
        .ok()
        .map(|name| name.to_lowercase());
    // wgpu lists Vulkan before DX12 on Windows. Presenting a window through
    // Vulkan there flashes the whole desktop white now and then (seen on AMD
    // GPUs); DX12's flip-model swapchain is composed by DWM like any other
    // window. Its HWND swapchain has no alpha, though, and transparent
    // windows get no DirectComposition layer (see `composition_layer`), so
    // they keep Vulkan. `WGPU_BACKEND` limits the backends and decides by itself.
    let prefer_dx12 = cfg!(windows) && !transparent && !backend_forced();
    let displays = display_gpus();
    if !displays.is_empty() {
        tracing::debug!(?displays, "GPUs with a monitor");
    }
    let rank = |adapter: &wgpu::Adapter| {
        let info = adapter.get_info();
        let named = wanted
            .as_deref()
            .is_some_and(|name| info.name.to_lowercase().contains(name));
        let other_backend = prefer_dx12 && info.backend != wgpu::Backend::Dx12;
        // The same GPU under another backend counts as preferred too.
        let preferred = preferred.as_ref().is_some_and(|p| {
            (p.vendor, p.device, &p.name) == (info.vendor, info.device, &info.name)
        });
        let wrong_kind = (info.device_type == wgpu::DeviceType::Cpu) != software;
        let off_display = !displays.is_empty() && !displays.contains(&info.device_pci_bus_id);
        (!named, other_backend, wrong_kind, off_display, !preferred)
    };
    adapters.sort_by_key(rank);
    if let Some(name) = &wanted
        && adapters.first().is_none_or(|adapter| rank(adapter).0)
    {
        tracing::warn!("no GPU adapter matches WGPU_ADAPTER_NAME={name:?}");
    }
    Ok(adapters)
}

/// PCI addresses (`0000:01:00.0`) of the GPUs a monitor is connected to,
/// from `/sys/class/drm`. The compositor shows windows from those; one drawn
/// on another GPU has to be imported there, which fails with GNOME on an
/// NVIDIA card and an AMD iGPU without monitor (the low-power pick): the
/// compositor ends the Wayland connection. On a laptop the built-in display
/// hangs on the iGPU, so the low-power GPU stays the pick there. Empty where
/// unknown, which leaves the order alone.
#[cfg(target_os = "linux")]
fn display_gpus() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return Vec::new();
    };
    let mut gpus = Vec::new();
    for entry in entries.flatten() {
        // Connectors (`card2-DP-4`) sit next to their card (`card2`).
        let name = entry.file_name();
        let Some((card, _)) = name.to_str().and_then(|name| name.split_once('-')) else {
            continue;
        };
        let connected = std::fs::read_to_string(entry.path().join("status"))
            .is_ok_and(|status| status.trim() == "connected");
        if !connected {
            continue;
        }
        let device = std::fs::canonicalize(format!("/sys/class/drm/{card}/device"));
        if let Some(pci) = device
            .ok()
            .and_then(|path| Some(path.file_name()?.to_str()?.to_owned()))
            && !gpus.contains(&pci)
        {
            gpus.push(pci);
        }
    }
    gpus
}

#[cfg(not(target_os = "linux"))]
fn display_gpus() -> Vec<String> {
    Vec::new()
}

/// Whether `WGPU_BACKEND` limits the backends, in which case the choice of
/// backend is the user's and not ours.
fn backend_forced() -> bool {
    std::env::var_os("WGPU_BACKEND").is_some()
}

/// A DirectComposition layer for `window`, if DX12 is to present through
/// one: not for transparent windows, which keep Vulkan (see `adapters`), and
/// not when `WGPU_BACKEND` chooses the backends.
#[cfg(windows)]
fn composition_layer(
    window: &impl HasWindowHandle,
    transparent: bool,
) -> Option<crate::dcomp::Layer> {
    use wgpu::rwh::RawWindowHandle;

    if transparent || backend_forced() {
        return None;
    }
    let RawWindowHandle::Win32(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };
    crate::dcomp::Layer::new(handle.hwnd.get())
        .inspect_err(|err| tracing::warn!("no DirectComposition layer: {err}"))
        .ok()
}

/// Create a device on `adapter` and configure `surface` for it. Errors
/// instead of panicking if the surface turns out not to work with it.
fn setup(
    adapter: &wgpu::Adapter,
    surface: &wgpu::Surface<'_>,
    width: u32,
    height: u32,
    transparent: bool,
) -> Result<(wgpu::Device, wgpu::Queue, wgpu::SurfaceConfiguration, bool), RenderError> {
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nuntio"),
        required_limits:
            wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
        // A terminal allocates few, small resources; `Performance` reserves
        // memory blocks of 128 MiB and more.
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))?;

    // The surface can't be larger than the largest texture.
    let max = device.limits().max_texture_dimension_2d;
    let mut config = surface
        .get_default_config(adapter, width.clamp(1, max), height.clamp(1, max))
        .ok_or(RenderError::UnsupportedSurface)?;
    // Colors in the config/themes are sRGB values; blending in a non-sRGB
    // target keeps them exact, like other terminals do.
    // Only the plain 8-bit variant of the preferred format: the first
    // non-sRGB format offered may be a float or 10-bit HDR format,
    // which changes how colors come out.
    let caps = surface.get_capabilities(adapter);
    let linear = config.format.remove_srgb_suffix();
    if caps.formats.contains(&linear) {
        config.format = linear;
    } else {
        tracing::debug!(format = ?config.format, "no non-sRGB variant, blending in sRGB");
    }
    let alpha_mode = [
        wgpu::CompositeAlphaMode::PreMultiplied,
        wgpu::CompositeAlphaMode::PostMultiplied,
    ]
    .into_iter()
    .find(|mode| caps.alpha_modes.contains(mode));
    let transparent = transparent && alpha_mode.is_some();
    if transparent {
        config.alpha_mode = alpha_mode.expect("checked above");
    } else if alpha_mode.is_none() {
        tracing::debug!(modes = ?caps.alpha_modes, "no transparent surface available");
    }
    config.present_mode = wgpu::PresentMode::AutoVsync;
    config.desired_maximum_frame_latency = 1;

    configure_checked(surface, &device, &config)?;
    Ok((device, queue, config, transparent))
}

/// Configure `surface`, returning the error instead of panicking on it, as an
/// uncaptured configure error would.
fn configure_checked(
    surface: &wgpu::Surface<'_>,
    device: &wgpu::Device,
    config: &wgpu::SurfaceConfiguration,
) -> Result<(), RenderError> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
    surface.configure(device, config);
    match pollster::block_on(scope.pop()) {
        Some(err) => Err(RenderError::Configure(err.to_string())),
        None => Ok(()),
    }
}

/// Run `create`, which allocates GPU memory, and return `None` (after
/// logging) instead of panicking if the device ran out of memory.
pub(crate) fn oom_checked<T>(device: &wgpu::Device, create: impl FnOnce() -> T) -> Option<T> {
    let scope = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let created = create();
    match pollster::block_on(scope.pop()) {
        Some(err) => {
            tracing::error!("GPU allocation failed: {err}");
            None
        }
        None => Some(created),
    }
}

/// Flag the device as lost when wgpu reports it, and when an error nobody
/// captured turns up (wgpu's default handler for those panics).
fn watch_device(device: &wgpu::Device) -> Arc<AtomicBool> {
    let lost = Arc::new(AtomicBool::new(false));
    let flag = lost.clone();
    device.set_device_lost_callback(move |reason, message| {
        if reason != wgpu::DeviceLostReason::Destroyed {
            tracing::error!(?reason, "GPU device lost: {message}");
        }
        flag.store(true, Ordering::Release);
    });
    let flag = lost.clone();
    device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
        tracing::error!("GPU error: {err}");
        flag.store(true, Ordering::Release);
    }));
    lost
}
