//! On-screen frame around an area being captured.
//!
//! The frame is a click-through, non-activating, topmost window shaped to a thin border.
//! It is excluded from screen capture (`WDA_EXCLUDEFROMCAPTURE`), so it never appears in
//! a screenshot.
use std::{
    mem::zeroed,
    ptr::{null, null_mut},
    sync::{OnceLock, mpsc},
    thread::{self, JoinHandle},
};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, CombineRgn, CreateRectRgn, CreateSolidBrush, DT_CENTER, DT_NOPREFIX,
        DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawTextW, EndPaint, FillRect, PAINTSTRUCT,
        RGN_DIFF, RGN_OR, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        GetMessageW, GetWindowTextW, HTTRANSPARENT, IDC_ARROW, LWA_ALPHA, LoadCursorW,
        MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage, SW_SHOWNOACTIVATE,
        SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, ShowWindow,
        TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    },
};

use crate::{geometry::DesktopRect, platform};

/// How long a flashed frame stays on screen.
const FLASH_MS: u32 = 700;
/// Border width in physical pixels.
const THICKNESS: i32 = 6;
/// Label box at the top centre of the frame.
const LABEL: [i32; 2] = [340, 34];
/// Rust Screen orange, as COLORREF (0x00BBGGRR).
const COLOR: u32 = 0x0024_7AFF;
const OPACITY: u8 = 230;

/// A frame that stays until this is dropped.
pub struct Indicator {
    window: usize,
    worker: Option<JoinHandle<()>>,
}

impl Indicator {
    /// `None` when the frame cannot be shown, for example because this version of
    /// Windows could not keep it out of the capture.
    pub fn show(bounds: DesktopRect, label: &'static str) -> Option<Self> {
        let (ready, created) = mpsc::channel();
        let worker = thread::spawn(move || {
            let _ = run(bounds, label, None, |window| {
                let _ = ready.send(window as usize);
            });
        });
        match created.recv() {
            Ok(window) => Some(Self {
                window,
                worker: Some(worker),
            }),
            Err(_) => {
                let _ = worker.join();
                None
            }
        }
    }
}

impl Drop for Indicator {
    fn drop(&mut self) {
        // SAFETY: the window belongs to our worker, which destroys it and ends.
        unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Shows the frame briefly on its own thread and returns immediately.
pub fn flash(bounds: DesktopRect) {
    thread::spawn(move || {
        if let Err(error) = run(bounds, "", Some(FLASH_MS), |_| ()) {
            eprintln!("capture indicator not shown: {error}");
        }
    });
}

/// Frame-shaped region in window coordinates; small areas are filled entirely.
fn frame_region(width: i32, height: i32) -> Option<(RECT, Option<RECT>)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let outer = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    let inner = (width > THICKNESS * 3 && height > THICKNESS * 3).then_some(RECT {
        left: THICKNESS,
        top: THICKNESS,
        right: width - THICKNESS,
        bottom: height - THICKNESS,
    });
    Some((outer, inner))
}

fn label_rect(width: i32) -> RECT {
    let left = ((width - LABEL[0]) / 2).max(0);
    RECT {
        left,
        top: 0,
        right: (left + LABEL[0]).min(width),
        bottom: LABEL[1],
    }
}

fn run(
    bounds: DesktopRect,
    label: &str,
    duration: Option<u32>,
    ready: impl FnOnce(HWND),
) -> Result<(), String> {
    static CLASS: OnceLock<Result<u16, String>> = OnceLock::new();
    platform::enable_dpi_awareness();
    let width = i32::try_from(bounds.width).map_err(|_| "area too wide".to_owned())?;
    let height = i32::try_from(bounds.height).map_err(|_| "area too tall".to_owned())?;
    let (outer, inner) = frame_region(width, height).ok_or("empty area")?;
    // SAFETY: the class lives for the process; the window and its message loop stay on
    // this thread, and the region handed to SetWindowRgn is owned by the system after.
    unsafe {
        let atom = CLASS
            .get_or_init(|| {
                platform::register_class(
                    "RustScreenCaptureIndicator",
                    Some(window_proc),
                    LoadCursorW(null_mut(), IDC_ARROW),
                )
                .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(Clone::clone)?;
        // The window text is the label.
        let title = platform::wide(label);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            *atom as usize as *const u16,
            title.as_ptr(),
            WS_POPUP,
            bounds.x,
            bounds.y,
            width,
            height,
            null_mut(),
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // Exclude before the window is ever visible, so no capture can include it.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
            let error = std::io::Error::last_os_error();
            DestroyWindow(hwnd);
            return Err(format!("cannot exclude it from capture: {error}"));
        }
        SetLayeredWindowAttributes(hwnd, 0, OPACITY, LWA_ALPHA);
        let region = CreateRectRgn(outer.left, outer.top, outer.right, outer.bottom);
        if let Some(inner) = inner {
            let hole = CreateRectRgn(inner.left, inner.top, inner.right, inner.bottom);
            CombineRgn(region, region, hole, RGN_DIFF);
            DeleteObject(hole);
        }
        if !label.is_empty() {
            let area = label_rect(width);
            let text = CreateRectRgn(area.left, area.top, area.right, area.bottom);
            CombineRgn(region, region, text, RGN_OR);
            DeleteObject(text);
        }
        if SetWindowRgn(hwnd, region, 0) == 0 {
            DeleteObject(region);
        }
        if let Some(duration) = duration {
            SetTimer(hwnd, 1, duration, None);
        }
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        ready(hwnd);
        let mut message: MSG = zeroed();
        while GetMessageW(&raw mut message, null_mut(), 0, 0) > 0 {
            TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: called by Windows on this window's own thread with valid arguments.
    unsafe {
        match message {
            WM_PAINT => {
                let mut paint: PAINTSTRUCT = zeroed();
                let dc = BeginPaint(hwnd, &raw mut paint);
                let mut rect: RECT = zeroed();
                GetClientRect(hwnd, &raw mut rect);
                let brush = CreateSolidBrush(COLOR);
                FillRect(dc, &raw const rect, brush);
                DeleteObject(brush);
                let mut label = [0u16; 128];
                let length = GetWindowTextW(hwnd, label.as_mut_ptr(), label.len() as i32);
                if length > 0 {
                    SetBkMode(dc, TRANSPARENT as i32);
                    SetTextColor(dc, 0);
                    let mut area = label_rect(rect.right);
                    DrawTextW(
                        dc,
                        label.as_ptr(),
                        length,
                        &raw mut area,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
                EndPaint(hwnd, &raw const paint);
                0
            }
            WM_ERASEBKGND => 1,
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_TIMER => {
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_has_a_hole_unless_the_area_is_tiny() {
        let (outer, inner) = frame_region(200, 100).unwrap();
        assert_eq!((outer.right, outer.bottom), (200, 100));
        let inner = inner.unwrap();
        assert_eq!((inner.left, inner.top), (THICKNESS, THICKNESS));
        assert_eq!(
            (inner.right, inner.bottom),
            (200 - THICKNESS, 100 - THICKNESS)
        );
        assert!(frame_region(12, 400).unwrap().1.is_none());
        assert!(frame_region(0, 10).is_none());
    }

    #[test]
    fn label_stays_inside_the_frame() {
        let wide = label_rect(1000);
        assert_eq!((wide.left, wide.right), (330, 670));
        let narrow = label_rect(200);
        assert_eq!((narrow.left, narrow.right), (0, 200));
    }
}
