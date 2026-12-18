//! The window's own surface on Windows. nuntio draws through a
//! DirectComposition layer over it and never paints it, so it is white;
//! it shows wherever the layer leaves the window uncovered, e.g. in the
//! gaps while the window is dragged larger. The window class's background
//! brush paints it in the terminal's background instead.

use nuntio_term::Rgb;
use windows_sys::Win32::Foundation::{COLORREF, HWND};
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject};
use windows_sys::Win32::UI::WindowsAndMessaging::{GCLP_HBRBACKGROUND, SetClassLongPtrW};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

pub struct WindowBackground {
    /// The window's HWND; 0 if winit gave none, then nothing is painted.
    hwnd: isize,
    /// The color and brush (an `HBRUSH`) the window class paints with now.
    brush: Option<(Rgb, isize)>,
}

impl WindowBackground {
    pub fn new(window: &Window) -> Self {
        let hwnd = match window.window_handle().map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        };
        Self { hwnd, brush: None }
    }

    /// Paint the window's surface in `color`; `None` leaves it unpainted.
    pub fn set(&mut self, color: Option<Rgb>) {
        if self.hwnd == 0 || self.brush.map(|(color, _)| color) == color {
            return;
        }
        let brush = match color {
            Some(color) => {
                // SAFETY: a plain GDI call.
                let brush = unsafe { CreateSolidBrush(colorref(color)) };
                if brush.is_null() {
                    tracing::debug!("failed to create the window background brush");
                    return;
                }
                brush as isize
            }
            None => 0,
        };
        self.replace(brush);
        self.brush = color.map(|color| (color, brush));
    }

    /// Give the window class `brush` (0 for none) and delete the previous one.
    fn replace(&mut self, brush: isize) {
        // SAFETY: `hwnd` is our window; the class holds the brush until it is
        // replaced here, and a destroyed window makes the call fail harmlessly.
        unsafe { SetClassLongPtrW(self.hwnd as HWND, GCLP_HBRBACKGROUND, brush) };
        if let Some((_, old)) = self.brush.take() {
            // SAFETY: the class no longer uses `old`.
            unsafe { DeleteObject(old as _) };
        }
    }
}

impl Drop for WindowBackground {
    fn drop(&mut self) {
        if self.brush.is_some() {
            self.replace(0);
        }
    }
}

/// `color` as GDI's 0x00BBGGRR.
fn colorref(color: Rgb) -> COLORREF {
    u32::from(color.r) | u32::from(color.g) << 8 | u32::from(color.b) << 16
}
