//! Native, borderless desktop selector. All coordinates are physical screenshot pixels.
use std::{
    mem::{size_of, zeroed},
    ptr::null_mut,
    sync::OnceLock,
};

use image::RgbaImage;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::*,
    System::LibraryLoader::GetModuleHandleW,
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Input::KeyboardAndMouse::{
            GetKeyState, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_ESCAPE, VK_LEFT,
            VK_RETURN, VK_RIGHT, VK_SHIFT, VK_UP,
        },
        WindowsAndMessaging::*,
    },
};

use crate::{
    geometry::{CropRect, DesktopRect},
    platform::{self, Bitmap, wide},
};

/// Black at 60% opacity leaves 40% of the original, matching the former 2/5 dimming.
const DIM_ALPHA: u8 = 153;
/// How often [`select`] checks `SelectOptions::stop`.
const STOP_CHECK_MS: u32 = 100;
/// Moving less than this after pressing on a highlighted window still counts as a click.
const DRAG_THRESHOLD: f32 = 4.0;
/// Source pixels shown along each side of the magnifier; odd, so one is in the centre.
const MAGNIFIER_SPAN: i32 = 15;
/// Side of one magnified pixel at 100 % display scaling.
const MAGNIFIER_CELL: i32 = 9;
const PANEL_WIDTH: i32 = 470;
const PANEL_TEXT_HEIGHT: i32 = 68;
const PANEL_MARGIN: i32 = 12;

/// What the user may select, and when to give up.
#[derive(Default)]
pub struct SelectOptions<'a> {
    /// Positions a rectangle of this size instead of dragging one out.
    pub fixed: Option<[u32; 2]>,
    /// Windows that light up under the pointer and are selected with a click, topmost
    /// first (see `enumerate::selectable_windows`). Not used with `fixed`.
    pub windows: Vec<(usize, DesktopRect)>,
    /// The overlay closes without a result soon after this becomes true, for selections
    /// requested by something other than the user.
    pub stop: Option<&'a dyn Fn() -> bool>,
}

/// A confirmed selection.
pub struct Selected {
    /// The chosen area in desktop coordinates.
    pub area: DesktopRect,
    pub image: RgbaImage,
    /// The window that was clicked, unless an area was dragged out.
    pub window: Option<usize>,
}

#[derive(Debug)]
struct Selection {
    width: u32,
    height: u32,
    fixed: Option<[u32; 2]>,
    /// Selectable windows in screenshot pixels, topmost first.
    targets: Vec<(usize, CropRect)>,
    /// The entry of `targets` that is highlighted, until a drag starts.
    snapped: Option<usize>,
    origin: Option<[f32; 2]>,
    pointer: [f32; 2],
    crop: Option<CropRect>,
}

impl Selection {
    fn new(width: u32, height: u32, fixed: Option<[u32; 2]>) -> Self {
        Self {
            width,
            height,
            fixed,
            targets: Vec::new(),
            snapped: None,
            origin: None,
            pointer: [0.0, 0.0],
            crop: None,
        }
    }

    fn update(&mut self, point: [f32; 2]) {
        self.pointer = [
            point[0].clamp(0.0, self.width as f32),
            point[1].clamp(0.0, self.height as f32),
        ];
        if let Some([width, height]) = self.fixed {
            let width = width.clamp(1, self.width);
            let height = height.clamp(1, self.height);
            let mut crop = CropRect {
                x: (self.pointer[0] - width as f32 / 2.0).max(0.0).round() as u32,
                y: (self.pointer[1] - height as f32 / 2.0).max(0.0).round() as u32,
                width,
                height,
            };
            crop.fit(self.width, self.height);
            self.crop = Some(crop);
        } else if let Some(origin) = self.origin {
            let moved = (self.pointer[0] - origin[0]).hypot(self.pointer[1] - origin[1]);
            if self.snapped.is_some() && moved < DRAG_THRESHOLD {
                return;
            }
            self.snapped = None;
            self.crop = Some(CropRect::from_points(
                origin,
                self.pointer,
                self.width,
                self.height,
            ));
        } else {
            let [x, y] = self.pointer.map(|value| value as u32);
            self.snapped = self.targets.iter().position(|(_, area)| {
                (area.x..area.x + area.width).contains(&x)
                    && (area.y..area.y + area.height).contains(&y)
            });
            self.crop = self.snapped.map(|index| self.targets[index].1);
        }
    }

    /// The window that is highlighted instead of a dragged area.
    fn window(&self) -> Option<usize> {
        self.snapped.map(|index| self.targets[index].0)
    }

    /// The screenshot pixel under the pointer.
    fn pixel(&self) -> [i32; 2] {
        [
            (self.pointer[0] as i32).min(self.width as i32 - 1),
            (self.pointer[1] as i32).min(self.height as i32 - 1),
        ]
    }

    fn begin(&mut self, point: [f32; 2]) {
        self.origin = None;
        self.crop = None;
        self.update(point);
        self.origin = Some(self.pointer);
    }

    fn finish(&mut self, point: [f32; 2]) -> Option<CropRect> {
        // A release without a matching press (e.g. the capture button's release) is ignored.
        self.origin?;
        self.update(point);
        self.origin = None;
        self.crop.filter(|crop| {
            self.fixed.is_some() || self.snapped.is_some() || (crop.width >= 2 && crop.height >= 2)
        })
    }
}

struct Brush(HBRUSH);
impl Drop for Brush {
    fn drop(&mut self) {
        // SAFETY: brushes are created specifically for this overlay.
        unsafe { DeleteObject(self.0) };
    }
}

struct State {
    selection: Selection,
    /// Desktop position of the screenshot's top-left pixel, to show real coordinates.
    desktop_origin: [i32; 2],
    /// The native capture itself; it is never modified.
    original: Bitmap,
    /// Offscreen composition target. Dimming is applied per damaged rectangle, so no
    /// second full-size dimmed copy of the desktop is kept.
    frame: Bitmap,
    /// A single black pixel, stretched by AlphaBlend to dim the frame.
    black: Bitmap,
    accent: Brush,
    background: Brush,
    done: bool,
    armed: bool,
    result: Option<CropRect>,
}

impl State {
    fn new(original: Bitmap, fixed: Option<[u32; 2]>) -> Result<Self, String> {
        // SAFETY: these brushes are owned by State and released with the DIB surfaces.
        let accent = Brush(unsafe { CreateSolidBrush(0x00B9_D74E) });
        let background = Brush(unsafe { CreateSolidBrush(0x0027_1B13) });
        if accent.0.is_null() || background.0.is_null() {
            return Err("無法建立選框畫筆".into());
        }
        let (width, height) = (original.width(), original.height());
        Ok(Self {
            selection: Selection::new(width, height, fixed),
            desktop_origin: [0, 0],
            frame: Bitmap::blank(width, height)?,
            black: Bitmap::blank(1, 1)?, // new DIB sections are zero-filled
            original,
            accent,
            background,
            done: false,
            armed: false,
            result: None,
        })
    }

    /// What is on screen now, to work out later which parts need repainting.
    fn shown(&self, hwnd: HWND) -> ([f32; 2], Option<CropRect>, RECT) {
        (
            self.selection.pointer,
            self.selection.crop,
            self.hint_rect(hwnd),
        )
    }

    fn pointer(&self, hwnd: HWND) -> [f32; 2] {
        // SAFETY: POINT is an output struct. ScreenToClient accounts for negative monitor origins.
        unsafe {
            let mut point: POINT = zeroed();
            GetCursorPos(&raw mut point);
            ScreenToClient(hwnd, &raw mut point);
            [point.x as f32, point.y as f32]
        }
    }

    fn event_point(&self, hwnd: HWND, lparam: LPARAM) -> [f32; 2] {
        message_point(lparam, self.pointer(hwnd))
    }

    fn paint(&self, hwnd: HWND) {
        // SAFETY: BeginPaint/EndPaint are paired. Only this final BitBlt touches the
        // window DC; all intermediate dimming, selection and text drawing stays offscreen.
        unsafe {
            let mut paint: PAINTSTRUCT = zeroed();
            let dc = BeginPaint(hwnd, &raw mut paint);
            if !dc.is_null() {
                let dirty = paint.rcPaint;
                if dirty.right > dirty.left && dirty.bottom > dirty.top {
                    self.compose_frame(self.hint_rect(hwnd), dirty);
                    BitBlt(
                        dc,
                        dirty.left,
                        dirty.top,
                        dirty.right - dirty.left,
                        dirty.bottom - dirty.top,
                        self.frame.dc,
                        dirty.left,
                        dirty.top,
                        SRCCOPY,
                    );
                }
            }
            EndPaint(hwnd, &raw const paint);
        }
    }

    fn compose_frame(&self, label: RECT, dirty: RECT) {
        // SAFETY: the persistent memory DC has the same physical dimensions as the
        // source DIB. Restore the clip and all DC attributes before the next frame.
        unsafe {
            let dc = self.frame.dc;
            let saved = SaveDC(dc);
            if saved != 0 {
                IntersectClipRect(dc, dirty.left, dirty.top, dirty.right, dirty.bottom);
            }
            let left = dirty.left.max(0);
            let top = dirty.top.max(0);
            let width = dirty.right.min(self.selection.width as i32) - left;
            let height = dirty.bottom.min(self.selection.height as i32) - top;
            if width > 0 && height > 0 {
                BitBlt(
                    dc,
                    left,
                    top,
                    width,
                    height,
                    self.original.dc,
                    left,
                    top,
                    SRCCOPY,
                );
                AlphaBlend(
                    dc,
                    left,
                    top,
                    width,
                    height,
                    self.black.dc,
                    0,
                    0,
                    1,
                    1,
                    BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        BlendFlags: 0,
                        SourceConstantAlpha: DIM_ALPHA,
                        AlphaFormat: 0,
                    },
                );
            }
            if let Some(crop) = self.selection.crop {
                let x = crop.x as i32;
                let y = crop.y as i32;
                let width = crop.width as i32;
                let height = crop.height as i32;
                BitBlt(dc, x, y, width, height, self.original.dc, x, y, SRCCOPY);
                let rect = RECT {
                    left: x,
                    top: y,
                    right: x + width,
                    bottom: y + height,
                };
                FrameRect(dc, &raw const rect, self.accent.0);
                let inner = RECT {
                    left: x + 1,
                    top: y + 1,
                    right: x + width - 1,
                    bottom: y + height - 1,
                };
                if width > 3 && height > 3 {
                    FrameRect(dc, &raw const inner, self.accent.0);
                }
            }

            FillRect(dc, &raw const label, self.background.0);
            let x = label.left;
            // Only as tall as the text when there is no room for the magnifier.
            let y = label.bottom - PANEL_TEXT_HEIGHT;
            let side = y - label.top - PANEL_MARGIN;
            let dimensions = self
                .selection
                .crop
                .map(|crop| format!("{} × {} px", crop.width, crop.height))
                .unwrap_or_else(|| "直接在螢幕拖曳選取範圍".into());
            let hint = if self.selection.fixed.is_some() {
                "固定尺寸：移動或拖曳定位，放開完成｜Esc / 右鍵取消"
            } else if self.selection.snapped.is_some() {
                "點一下擷取此視窗，或按住左鍵拖曳範圍｜Esc / 右鍵取消"
            } else {
                "按住左鍵拖曳，放開完成｜Esc / 右鍵取消"
            };
            let previous = SelectObject(dc, GetStockObject(DEFAULT_GUI_FONT));
            SetBkMode(dc, TRANSPARENT as i32);
            if side >= MAGNIFIER_SPAN {
                self.draw_magnifier(dc, x + PANEL_MARGIN, label.top + PANEL_MARGIN, side);
            }
            SetTextColor(dc, 0x00B9D74E);
            let title = wide(&dimensions);
            let mut title_rect = RECT {
                left: x + 12,
                top: y + 9,
                right: label.right - 8,
                bottom: y + 30,
            };
            DrawTextW(
                dc,
                title.as_ptr(),
                -1,
                &raw mut title_rect,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
            );
            SetTextColor(dc, 0x00F0E5D7);
            let hint = wide(hint);
            let mut hint_rect = RECT {
                left: x + 12,
                top: y + 35,
                right: label.right - 8,
                bottom: label.bottom - 4,
            };
            DrawTextW(
                dc,
                hint.as_ptr(),
                -1,
                &raw mut hint_rect,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(dc, previous);
            if saved != 0 {
                RestoreDC(dc, saved);
            }
        }
    }

    /// The pixels around the pointer, enlarged, with the position and colour of the one
    /// in the centre beside them.
    fn draw_magnifier(&self, dc: HDC, left: i32, top: i32, side: i32) {
        let cell = side / MAGNIFIER_SPAN;
        let side = cell * MAGNIFIER_SPAN;
        let half = MAGNIFIER_SPAN / 2;
        let [x, y] = self.selection.pixel();
        // The part of the magnified square that lies inside the screenshot.
        let span = |centre: i32, size: u32| {
            let start = (centre - half).max(0);
            let end = (centre + half + 1).min(size as i32);
            (start, end - start, (start - (centre - half)) * cell)
        };
        let (source_x, columns, offset_x) = span(x, self.selection.width);
        let (source_y, rows, offset_y) = span(y, self.selection.height);
        let square = |left: i32, top: i32, side: i32| RECT {
            left,
            top,
            right: left + side,
            bottom: top + side,
        };
        let whole = square(left, top, side);
        // SAFETY: both DCs belong to State; drawing is clipped to the damaged rectangle
        // by the caller, which also restores every DC attribute changed here.
        unsafe {
            FillRect(dc, &raw const whole, GetStockObject(BLACK_BRUSH));
            SetStretchBltMode(dc, COLORONCOLOR);
            StretchBlt(
                dc,
                left + offset_x,
                top + offset_y,
                columns * cell,
                rows * cell,
                self.original.dc,
                source_x,
                source_y,
                columns,
                rows,
                SRCCOPY,
            );
            // Around the centre pixel, not over it.
            let centre = square(left + half * cell - 1, top + half * cell - 1, cell + 2);
            FrameRect(dc, &raw const centre, self.accent.0);
            FrameRect(dc, &raw const whole, self.accent.0);

            let color = GetPixel(self.original.dc, x, y);
            let [red, green, blue, _] = color.to_le_bytes();
            let text_left = left + side + PANEL_MARGIN;
            let swatch = square(text_left, top + 28, 16);
            SetDCBrushColor(dc, color);
            FillRect(dc, &raw const swatch, GetStockObject(DC_BRUSH));
            FrameRect(dc, &raw const swatch, self.accent.0);
            SetTextColor(dc, 0x00F0E5D7);
            for (offset, indent, line) in [
                (
                    4,
                    0,
                    format!(
                        "X {}，Y {}",
                        self.desktop_origin[0] + x,
                        self.desktop_origin[1] + y
                    ),
                ),
                (
                    28,
                    24,
                    format!("#{red:02X}{green:02X}{blue:02X}（{red}, {green}, {blue}）"),
                ),
                (56, 0, "方向鍵移動 1 px，加 Shift 移動 10 px".into()),
            ] {
                let mut area = RECT {
                    left: text_left + indent,
                    top: top + offset,
                    right: left + PANEL_WIDTH - 2 * PANEL_MARGIN,
                    bottom: top + offset + 22,
                };
                DrawTextW(
                    dc,
                    wide(&line).as_ptr(),
                    -1,
                    &raw mut area,
                    DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
                );
            }
        }
    }

    fn hint_rect(&self, hwnd: HWND) -> RECT {
        // SAFETY: monitor and coordinate APIs only fill their output structs. Anchor
        // the label to the same queued-event pointer used to draw the selection.
        unsafe {
            let mut point = POINT {
                x: self.selection.pointer[0] as i32,
                y: self.selection.pointer[1] as i32,
            };
            ClientToScreen(hwnd, &raw mut point);
            let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
            let mut info: MONITORINFO = zeroed();
            info.cbSize = size_of::<MONITORINFO>() as u32;
            let mut area = RECT {
                left: 0,
                top: 0,
                right: self.selection.width as i32,
                bottom: self.selection.height as i32,
            };
            if GetMonitorInfoW(monitor, &raw mut info) != 0 {
                let mut origin = POINT {
                    x: info.rcMonitor.left,
                    y: info.rcMonitor.top,
                };
                ScreenToClient(hwnd, &raw mut origin);
                area = RECT {
                    left: origin.x,
                    top: origin.y,
                    right: origin.x + info.rcMonitor.right - info.rcMonitor.left,
                    bottom: origin.y + info.rcMonitor.bottom - info.rcMonitor.top,
                };
            }
            let (mut dpi, mut unused) = (0, 0);
            if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused) < 0 {
                dpi = 96;
            }
            let magnifier = MAGNIFIER_CELL * dpi as i32 / 96 * MAGNIFIER_SPAN;
            panel_rect(
                self.selection.pixel(),
                area,
                PANEL_WIDTH,
                PANEL_MARGIN + magnifier + PANEL_TEXT_HEIGHT,
            )
        }
    }

    fn invalidate_changes(
        &self,
        hwnd: HWND,
        (old_pointer, old_crop, old_label): ([f32; 2], Option<CropRect>, RECT),
    ) {
        let label = self.hint_rect(hwnd);
        // SAFETY: each damaged rectangle is in client pixels. Background erase stays
        // disabled; unchanged parts of the virtual desktop are no longer invalidated.
        unsafe {
            if old_crop != self.selection.crop {
                for crop in [old_crop, self.selection.crop].into_iter().flatten() {
                    let rect = RECT {
                        left: crop.x as i32,
                        top: crop.y as i32,
                        right: (crop.x + crop.width) as i32,
                        bottom: (crop.y + crop.height) as i32,
                    };
                    InvalidateRect(hwnd, &raw const rect, 0);
                }
            }
            // The magnifier follows the pointer even where the panel cannot move further.
            if old_crop != self.selection.crop || old_pointer != self.selection.pointer {
                InvalidateRect(hwnd, &raw const old_label, 0);
                InvalidateRect(hwnd, &raw const label, 0);
            }
        }
    }
}

/// Places the information panel beside the pointer: below and to the right, or on the
/// other side where the monitor ends, so that it never hides the pixels being selected.
fn panel_rect(pointer: [i32; 2], monitor: RECT, width: i32, height: i32) -> RECT {
    let place = |pointer: i32, gap: i32, size: i32, start: i32, end: i32| {
        if pointer + gap + size <= end {
            pointer + gap
        } else {
            (pointer - gap - size).max(start)
        }
    };
    let left = place(pointer[0], 22, width, monitor.left, monitor.right);
    let top = place(pointer[1], 28, height, monitor.top, monitor.bottom);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn message_point(lparam: LPARAM, current: [f32; 2]) -> [f32; 2] {
    // Use the position belonging to this queued mouse event, rather than a later cursor
    // position. LPARAM packs signed 16-bit coordinates; unwrap unusually wide desktops
    // using the current pointer only as a hint for the 65536-pixel coordinate band.
    let packed = lparam as u32;
    let x = packed as u16 as i16 as f32;
    let y = (packed >> 16) as u16 as i16 as f32;
    [
        x + ((current[0] - x) / 65536.0).round() * 65536.0,
        y + ((current[1] - y) / 65536.0).round() * 65536.0,
    ]
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: userdata points to the Box<State> kept alive by select() until after
    // DestroyWindow. No state is freed by callbacks; destruction occurs in the outer loop.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        if message == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        if message == WM_ERASEBKGND {
            return 1;
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut State;
        if pointer.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let state = &mut *pointer;
        match message {
            WM_PAINT => state.paint(hwnd),
            WM_LBUTTONDOWN => {
                let previous = state.shown(hwnd);
                state.selection.begin(state.event_point(hwnd, lparam));
                state.invalidate_changes(hwnd, previous);
                SetCapture(hwnd);
            }
            WM_MOUSEMOVE => {
                let previous = state.shown(hwnd);
                state.selection.update(state.event_point(hwnd, lparam));
                state.invalidate_changes(hwnd, previous);
            }
            WM_LBUTTONUP => {
                let previous = state.shown(hwnd);
                if let Some(crop) = state.selection.finish(state.event_point(hwnd, lparam)) {
                    state.result = Some(crop);
                    state.done = true;
                }
                state.invalidate_changes(hwnd, previous);
                ReleaseCapture();
            }
            WM_KEYDOWN => match wparam as u16 {
                VK_ESCAPE => state.done = true,
                VK_RETURN
                    if state.selection.fixed.is_some() || state.selection.snapped.is_some() =>
                {
                    state.result = state.selection.crop;
                    state.done = true;
                }
                VK_LEFT => nudge_pointer(-1, 0),
                VK_RIGHT => nudge_pointer(1, 0),
                VK_UP => nudge_pointer(0, -1),
                VK_DOWN => nudge_pointer(0, 1),
                _ => {}
            },
            WM_RBUTTONDOWN | WM_CLOSE | WM_DESTROY | WM_CANCELMODE | WM_DISPLAYCHANGE => {
                state.done = true
            }
            WM_KILLFOCUS if state.armed => state.done = true,
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
        0
    }
}

/// Moves the real pointer, so the usual mouse messages update the selection.
fn nudge_pointer(x: i32, y: i32) {
    // SAFETY: POINT is an output struct; the other calls take plain values.
    unsafe {
        let step = if GetKeyState(i32::from(VK_SHIFT)) < 0 {
            10
        } else {
            1
        };
        let mut point: POINT = zeroed();
        if GetCursorPos(&raw mut point) != 0 {
            SetCursorPos(point.x + x * step, point.y + y * step);
        }
    }
}

struct OverlayWindow(HWND);
impl Drop for OverlayWindow {
    fn drop(&mut self) {
        // SAFETY: this window belongs to the current worker thread. Callbacks still have
        // access to State because OverlayWindow is dropped first.
        unsafe { DestroyWindow(self.0) };
    }
}

struct OwnedState(*mut State);
impl Drop for OwnedState {
    fn drop(&mut self) {
        // SAFETY: the state was allocated by Box::into_raw and the window is already destroyed.
        unsafe { drop(Box::from_raw(self.0)) };
    }
}

/// The visible part of `area` in screenshot pixels.
fn crop_of(area: DesktopRect, bounds: DesktopRect) -> Option<CropRect> {
    let area = bounds.intersection(area)?;
    Some(CropRect {
        x: (area.x - bounds.x) as u32,
        y: (area.y - bounds.y) as u32,
        width: area.width,
        height: area.height,
    })
}

/// Freeze the captured desktop and let the user select directly on its physical coordinates.
/// Mouse release confirms; Esc, right-click, focus loss or display changes cancel.
/// Takes ownership of the native capture and converts only the selected pixels to RGBA.
pub fn select(
    capture: Bitmap,
    bounds: DesktopRect,
    options: SelectOptions<'_>,
) -> Result<Option<Selected>, String> {
    let SelectOptions {
        fixed,
        windows,
        stop,
    } = options;
    static CLASS: OnceLock<Result<u16, String>> = OnceLock::new();
    // SAFETY: class has process lifetime, the window and message loop share one thread,
    // and the boxed state outlives every call into window_proc.
    unsafe {
        let instance = GetModuleHandleW(null_mut());
        let atom = CLASS
            .get_or_init(|| {
                platform::register_class(
                    "RustScreenSelectionOverlay",
                    Some(window_proc),
                    LoadCursorW(null_mut(), IDC_CROSS),
                )
                .map_err(|error| format!("無法建立螢幕選取視窗：{error}"))
            })
            .as_ref()
            .map_err(Clone::clone)?;
        let mut state = State::new(capture, fixed)?;
        state.desktop_origin = [bounds.x, bounds.y];
        state.selection.targets = windows
            .into_iter()
            .filter_map(|(window, area)| Some((window, crop_of(area, bounds)?)))
            .collect();
        let state = Box::into_raw(Box::new(state));
        // Keep only a raw owning pointer while Win32 callbacks can mutate the state.
        // This avoids holding a Box's unique reference across reentrant window callbacks.
        let _state_owner = OwnedState(state);
        let title = wide("Rust Screen · 直接選取螢幕");
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_APPWINDOW,
            *atom as usize as *const u16,
            title.as_ptr(),
            WS_POPUP,
            bounds.x,
            bounds.y,
            bounds.width as i32,
            bounds.height as i32,
            null_mut(),
            null_mut(),
            instance,
            state.cast(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "開啟選取視窗失敗：{}",
                std::io::Error::last_os_error()
            ));
        }
        let window = OverlayWindow(hwnd);
        (*state).selection.update((*state).pointer(hwnd));
        SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            bounds.x,
            bounds.y,
            bounds.width as i32,
            bounds.height as i32,
            SWP_SHOWWINDOW | SWP_FRAMECHANGED,
        );
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
        (*state).armed = true;
        UpdateWindow(hwnd);
        if stop.is_some() {
            // Wakes the blocking message loop below; destroyed together with the window.
            SetTimer(hwnd, 1, STOP_CHECK_MS, None);
        }
        let mut message: MSG = zeroed();
        loop {
            // window_proc mutates done through GWLP_USERDATA during DispatchMessageW.
            if (*state).done || stop.is_some_and(|stop| stop()) {
                break;
            }
            let result = GetMessageW(&raw mut message, hwnd, 0, 0);
            if result == -1 {
                return Err(format!(
                    "螢幕選取作業失敗：{}",
                    std::io::Error::last_os_error()
                ));
            }
            if result == 0 {
                break;
            }
            TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
        ReleaseCapture();
        drop(window);
        Ok((*state).result.map(|mut crop| {
            crop.fit((*state).original.width(), (*state).original.height());
            let area = DesktopRect {
                x: bounds.x + crop.x as i32,
                y: bounds.y + crop.y as i32,
                width: crop.width,
                height: crop.height,
            };
            Selected {
                area,
                image: (*state).original.to_rgba(crop),
                window: (*state).selection.window(),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rendering_fixture() -> (State, RECT, RECT) {
        let image = RgbaImage::from_pixel(128, 96, image::Rgba([100, 150, 200, 255]));
        let state = State::new(Bitmap::from_rgba(&image).unwrap(), None).unwrap();
        let full = RECT {
            left: 0,
            top: 0,
            right: 128,
            bottom: 96,
        };
        let label = RECT {
            left: 256,
            top: 256,
            right: 726,
            bottom: 324,
        };
        (state, full, label)
    }

    fn pixel(dc: HDC, x: i32, y: i32) -> u32 {
        // SAFETY: tests sample only in-bounds pixels of their own memory DCs.
        unsafe {
            GdiFlush();
            GetPixel(dc, x, y)
        }
    }

    #[test]
    fn frame_composes_bright_selection_and_dim_background_without_altering_capture() {
        let (mut state, full, label) = rendering_fixture();
        state.selection.crop = Some(CropRect {
            x: 10,
            y: 10,
            width: 50,
            height: 50,
        });
        state.compose_frame(label, full);
        assert_eq!(pixel(state.frame.dc, 25, 25), 0x00C89664); // source RGB 100,150,200
        assert_eq!(pixel(state.frame.dc, 100, 80), 0x00503C28); // dimmed RGB 40,60,80
        assert_eq!(pixel(state.frame.dc, 10, 10), 0x00B9D74E); // selection border
        assert_eq!(pixel(state.original.dc, 100, 80), 0x00C89664);
        assert_eq!(pixel(state.original.dc, 10, 10), 0x00C89664);
    }

    #[test]
    fn moving_selection_clears_old_pixels_and_preserves_unchanged_frame_regions() {
        let (mut state, full, label) = rendering_fixture();
        state.selection.crop = Some(CropRect {
            x: 10,
            y: 10,
            width: 50,
            height: 50,
        });
        state.compose_frame(label, full);
        // SAFETY: place a sentinel in our own bitmap outside the upcoming damaged region.
        unsafe { SetPixelV(state.frame.dc, 110, 80, 0x00010203) };
        state.selection.crop = Some(CropRect {
            x: 60,
            y: 20,
            width: 30,
            height: 30,
        });
        state.compose_frame(
            label,
            RECT {
                left: 10,
                top: 10,
                right: 90,
                bottom: 60,
            },
        );
        assert_eq!(pixel(state.frame.dc, 25, 25), 0x00503C28); // previous selection cleared
        assert_eq!(pixel(state.frame.dc, 70, 30), 0x00C89664); // current selection bright
        assert_eq!(pixel(state.frame.dc, 110, 80), 0x00010203); // outside damage untouched
        state.compose_frame(
            label,
            RECT {
                left: 100,
                top: 70,
                right: 128,
                bottom: 96,
            },
        );
        assert_eq!(pixel(state.frame.dc, 110, 80), 0x00503C28); // clip restored between paints
    }

    #[test]
    fn confirmed_selection_converts_only_the_selected_capture_pixels() {
        let image = RgbaImage::from_fn(40, 30, |x, y| image::Rgba([x as u8, y as u8, 7, 255]));
        let state = State::new(Bitmap::from_rgba(&image).unwrap(), None).unwrap();
        let crop = CropRect {
            x: 5,
            y: 6,
            width: 20,
            height: 10,
        };
        assert_eq!(
            state.original.to_rgba(crop),
            image::imageops::crop_imm(&image, 5, 6, 20, 10).to_image()
        );
    }

    #[test]
    fn mouse_event_uses_queued_position_even_when_cursor_has_moved() {
        let packed = (200u32 << 16 | 300) as LPARAM;
        assert_eq!(message_point(packed, [900.0, 700.0]), [300.0, 200.0]);
        let wide = (200u32 << 16 | 40000) as LPARAM;
        assert_eq!(message_point(wide, [41000.0, 300.0]), [40000.0, 200.0]);
    }

    #[test]
    fn direct_drag_handles_reverse_direction_and_ignores_accidental_click() {
        let mut selection = Selection::new(1920, 1080, None);
        assert_eq!(selection.finish([200.0, 100.0]), None);
        selection.begin([900.0, 700.0]);
        selection.update([100.0, 200.0]);
        assert_eq!(
            selection.finish([100.0, 200.0]),
            Some(CropRect {
                x: 100,
                y: 200,
                width: 800,
                height: 500
            })
        );
        selection.begin([100.0, 200.0]);
        assert_eq!(selection.finish([100.0, 200.0]), None);
    }

    /// A window at 100,100 (400 × 300) in front of a larger one at 0,0 (1000 × 800).
    fn with_windows() -> Selection {
        let bounds = DesktopRect {
            x: -500,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let window = |x: i32, y: i32, width: u32, height: u32| {
            let area = DesktopRect {
                x,
                y,
                width,
                height,
            };
            crop_of(area, bounds).unwrap()
        };
        let mut selection = Selection::new(1920, 1080, None);
        selection.targets = vec![
            (11, window(-400, 100, 400, 300)),
            // Starts left of the desktop; only the visible part can be selected.
            (22, window(-700, 0, 1200, 800)),
        ];
        selection
    }

    #[test]
    fn clicking_selects_the_topmost_window_under_the_pointer() {
        let mut selection = with_windows();
        selection.update([150.0, 150.0]);
        assert_eq!(selection.window(), Some(11));
        selection.update([700.0, 500.0]);
        assert_eq!(selection.window(), Some(22));
        selection.begin([700.0, 500.0]);
        // A hand tremor between press and release is still a click.
        assert_eq!(
            selection.finish([702.0, 501.0]),
            Some(CropRect {
                x: 0,
                y: 0,
                width: 1000,
                height: 800
            })
        );
        assert_eq!(selection.window(), Some(22));
        // No window there: a click still does nothing.
        selection.update([1500.0, 900.0]);
        assert_eq!((selection.window(), selection.crop), (None, None));
        selection.begin([1500.0, 900.0]);
        assert_eq!(selection.finish([1500.0, 900.0]), None);
    }

    #[test]
    fn dragging_over_a_window_selects_the_dragged_area_only() {
        let mut selection = with_windows();
        selection.begin([150.0, 150.0]);
        selection.update([300.0, 250.0]);
        assert_eq!(selection.window(), None);
        // Returning to the start does not turn the drag back into a click.
        selection.update([153.0, 153.0]);
        assert_eq!(
            selection.finish([153.0, 153.0]),
            Some(CropRect {
                x: 150,
                y: 150,
                width: 3,
                height: 3
            })
        );
        assert_eq!(selection.window(), None);
    }

    #[test]
    fn panel_never_covers_the_pointer() {
        let monitor = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        for x in [-1920, -1000, -300, -1] {
            for y in [0, 500, 900, 1079] {
                let panel = panel_rect([x, y], monitor, 470, 215);
                assert!(panel.left >= monitor.left && panel.right <= monitor.right);
                assert!(panel.top >= monitor.top && panel.bottom <= monitor.bottom);
                let covers_x = (panel.left..panel.right).contains(&x);
                let covers_y = (panel.top..panel.bottom).contains(&y);
                assert!(!(covers_x && covers_y), "covers {x},{y}");
            }
        }
    }

    #[test]
    fn magnifier_centres_the_pixel_under_the_pointer_and_stays_inside_the_capture() {
        let image = RgbaImage::from_fn(200, 160, |x, y| {
            image::Rgba(match (x, y) {
                (199, 0) => [250, 10, 20, 255],
                _ => [100, 150, 200, 255],
            })
        });
        let mut state = State::new(Bitmap::from_rgba(&image).unwrap(), None).unwrap();
        state.selection.update([500.0, -5.0]); // clamped to the top-right pixel
        assert_eq!(state.selection.pixel(), [199, 0]);
        state.draw_magnifier(state.frame.dc, 0, 0, 150);
        let cell = 150 / MAGNIFIER_SPAN;
        let centre = MAGNIFIER_SPAN / 2 * cell + cell / 2;
        assert_eq!(pixel(state.frame.dc, centre, centre), 0x00140AFA);
        assert_eq!(
            pixel(state.frame.dc, centre - 2 * cell, centre + 2 * cell),
            0x00C89664
        );
        // Beyond the right and top edges there is nothing to magnify.
        assert_eq!(pixel(state.frame.dc, centre + 2 * cell, centre), 0);
        assert_eq!(pixel(state.frame.dc, centre, centre - 2 * cell), 0);
        assert_eq!(pixel(state.original.dc, 199, 0), 0x00140AFA);
    }

    #[test]
    fn fixed_selection_preserves_size_at_desktop_edges() {
        let mut selection = Selection::new(1920, 1080, Some([800, 600]));
        selection.begin([1800.0, 1000.0]);
        assert_eq!(
            selection.finish([2200.0, 1200.0]),
            Some(CropRect {
                x: 1120,
                y: 480,
                width: 800,
                height: 600
            })
        );
        selection.fixed = Some([4000, 3000]);
        selection.update([0.0, 0.0]);
        assert_eq!(
            selection.crop,
            Some(CropRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080
            })
        );
    }
}
