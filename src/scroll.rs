//! Scrolling capture: turns the mouse wheel over an area, finds out how far the content
//! moved between two frames, and joins the frames into one tall image.
use std::{
    collections::HashMap,
    mem::zeroed,
    ptr::null_mut,
    time::{Duration, Instant},
};

use image::RgbaImage;
use windows_sys::Win32::{
    Foundation::{HWND, POINT},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_MOUSE, MOD_NOREPEAT, MOUSEEVENTF_WHEEL,
            MOUSEINPUT, RegisterHotKey, SendInput, UnregisterHotKey, VK_ESCAPE,
        },
        WindowsAndMessaging::{
            GA_ROOT, GetAncestor, GetCursorPos, MSG, PM_REMOVE, PeekMessageW, SetCursorPos,
            SetForegroundWindow, WHEEL_DELTA, WM_HOTKEY, WindowFromPoint,
        },
    },
};

use crate::{geometry::DesktopRect, indicator::Indicator, platform};

/// Rows are compared in this many side-by-side blocks, so that a scrollbar or an
/// animation in one of them does not hide that the rest has moved.
const BLOCKS: usize = 16;
/// The result never gets taller than this, or larger than `MAX_PIXELS`.
const MAX_HEIGHT: usize = 20_000;
const MAX_PIXELS: usize = 60_000_000;
const MIN_HEIGHT: u32 = 120;
/// Rows below a fixed page header that may still contain its shadow.
const HEADER_MARGIN: usize = 12;
const POLL: Duration = Duration::from_millis(40);
/// Nothing moved for this long after turning the wheel: the end of the page.
const REACTION: Duration = Duration::from_millis(500);
/// Pages that never stand still are captured anyway after this long.
const SETTLE: Duration = Duration::from_millis(1200);

pub struct ScrollCapture {
    pub image: RgbaImage,
    /// Why the image may not contain everything.
    pub note: Option<String>,
}

/// Captures `area` and everything that can be scrolled into it. The user stops early by
/// pressing Esc or moving the mouse.
pub fn capture(area: DesktopRect, window: Option<usize>) -> Result<ScrollCapture, String> {
    if area.height < MIN_HEIGHT {
        return Err(format!(
            "捲動長截圖的範圍太矮，請選取至少 {MIN_HEIGHT} px 高的範圍"
        ));
    }
    // Pointer positions below must be in the same physical pixels as `area`.
    platform::enable_dpi_awareness();
    let mut screen = Screen::new(area, window);
    let _frame = Indicator::show(area, "捲動擷取中，按 Esc 或移動滑鼠停止");
    run(
        &mut screen,
        MAX_HEIGHT.min(MAX_PIXELS / area.width as usize),
    )
}

/// What scrolls. Separate from the screen so that tests can simulate a page.
trait Source {
    fn frame(&mut self) -> Result<RgbaImage, String>;
    fn scroll(&mut self, notches: u32) -> Result<(), String>;
    fn wait(&mut self, time: Duration);
    /// The user wants to stop.
    fn stopped(&mut self) -> bool;
}

fn run(source: &mut impl Source, limit: usize) -> Result<ScrollCapture, String> {
    let mut previous = Frame::new(settle(source, None)?);
    let (width, height) = (previous.image.width(), previous.rows.len());
    let stride = width as usize * 4;
    let mut canvas = previous.image.as_raw().clone();
    let mut notches = 1;
    let mut per_notch: Option<f32> = None;
    let note = loop {
        if source.stopped() {
            break None;
        }
        if canvas.len() / stride >= limit {
            break Some("已達長度上限，後面的內容沒有擷取");
        }
        source.scroll(notches)?;
        let expected = per_notch.map(|pixels| (pixels * notches as f32) as usize);
        let mut next = Frame::new(settle(source, Some(&previous.image))?);
        let mut moved = Shift::between(&previous, &next, expected);
        if moved == Shift::None && !source.stopped() {
            // Something small may have moved before the page itself reacted.
            source.wait(REACTION);
            next = Frame::new(settle(source, None)?);
            moved = Shift::between(&previous, &next, expected);
        }
        let distance = match moved {
            Shift::By(distance) => distance,
            Shift::None if canvas.len() == height * stride => {
                break Some("這個範圍沒有捲動，只擷取到一個畫面");
            }
            Shift::None => break None,
            Shift::Unknown if source.stopped() => break None,
            Shift::Unknown => break Some("畫面變化太大，無法繼續接合，只擷取到這裡"),
        };
        let header = header(&previous, &next);
        // Everything above the seam comes from the earlier frame. The seam is as high as
        // possible: whatever floats over the lower part of the page, such as a footer or
        // a chat button, is then only visible once, at the very end.
        let seam = (header + HEADER_MARGIN).min(height - distance);
        canvas.truncate(canvas.len() - (height - distance - seam) * stride);
        canvas.extend_from_slice(&next.image.as_raw()[seam * stride..]);

        let measured = distance as f32 / notches as f32;
        per_notch = Some(measured);
        // Enough overlap remains to recognise the content even below a fixed header.
        let target = (height - header.min(height / 2)) as f32 * 0.45;
        notches = ((target / measured) as u32).clamp(1, notches * 3).min(12);
        previous = next;
    };
    canvas.truncate(limit * stride);
    let rows = (canvas.len() / stride) as u32;
    Ok(ScrollCapture {
        image: RgbaImage::from_raw(width, rows, canvas).ok_or("無法建立長截圖")?,
        note: note.map(Into::into),
    })
}

/// Waits until two frames in a row are identical. With `before`, first waits for the
/// picture to change at all.
fn settle(source: &mut impl Source, before: Option<&RgbaImage>) -> Result<RgbaImage, String> {
    let mut last = source.frame()?;
    let mut waited = Duration::ZERO;
    while before == Some(&last) && waited < REACTION && !source.stopped() {
        source.wait(POLL);
        waited += POLL;
        last = source.frame()?;
    }
    if before == Some(&last) {
        return Ok(last);
    }
    waited = Duration::ZERO;
    let mut still = 0;
    while still < 2 && waited < SETTLE {
        source.wait(POLL);
        waited += POLL;
        let frame = source.frame()?;
        still = if frame == last { still + 1 } else { 0 };
        last = frame;
    }
    Ok(last)
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Cell {
    hash: u64,
    /// Not just one flat colour, so finding it elsewhere means something.
    busy: bool,
}

struct Frame {
    image: RgbaImage,
    rows: Vec<[Cell; BLOCKS]>,
}

impl Frame {
    fn new(image: RgbaImage) -> Self {
        let width = image.width() as usize;
        let rows = image
            .as_raw()
            .chunks_exact(width * 4)
            .map(|row| {
                std::array::from_fn(|block| {
                    let range = width * block / BLOCKS * 4..width * (block + 1) / BLOCKS * 4;
                    let (pixels, _) = row[range].as_chunks::<4>();
                    let mut hash = 0u64;
                    for pixel in pixels {
                        let value = u64::from(u32::from_le_bytes(*pixel));
                        hash = (hash.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
                    }
                    let busy = pixels.iter().any(|pixel| *pixel != pixels[0]);
                    Cell { hash, busy }
                })
            })
            .collect();
        Self { image, rows }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shift {
    /// The page did not move.
    None,
    /// The content moved up by this many rows.
    By(usize),
    /// The picture changed, but not by scrolling a distance that can be recognised.
    Unknown,
}

impl Shift {
    /// `expected` decides between distances that fit equally well, as in long tables.
    fn between(previous: &Frame, next: &Frame, expected: Option<usize>) -> Self {
        let height = next.rows.len();
        let mut busy = 0;
        let mut changed = Vec::new();
        for (y, (before, after)) in previous.rows.iter().zip(&next.rows).enumerate() {
            for block in 0..BLOCKS {
                busy += usize::from(after[block].busy);
                if after[block].busy && before[block] != after[block] {
                    changed.push((y, block));
                }
            }
        }
        // A blinking cursor or a clock.
        if changed.len() <= (busy / 33).max(4) {
            return Self::None;
        }

        // Every changed cell votes for the distances to where it was before.
        let mut places: HashMap<(usize, u64), Vec<usize>> = HashMap::new();
        for (y, row) in previous.rows.iter().enumerate() {
            for (block, cell) in row.iter().enumerate().filter(|(_, cell)| cell.busy) {
                places.entry((block, cell.hash)).or_default().push(y);
            }
        }
        let mut votes = vec![0u32; height];
        for &(y, block) in &changed {
            let Some(places) = places.get(&(block, next.rows[y][block].hash)) else {
                continue;
            };
            // Lines and borders look the same everywhere and say little.
            if places.len() <= 64 {
                for place in places.iter().filter(|place| **place > y) {
                    votes[place - y] += 1;
                }
            }
        }
        let mut distances = (1..height)
            .filter(|distance| votes[*distance] > 0)
            .collect::<Vec<_>>();
        distances.sort_unstable_by_key(|distance| std::cmp::Reverse(votes[*distance]));
        let candidates = distances
            .into_iter()
            .take(8)
            .filter_map(|distance| {
                let overlap = changed.partition_point(|(y, _)| y + distance < height);
                let matched = changed[..overlap]
                    .iter()
                    .filter(|(y, block)| {
                        previous.rows[y + distance][*block] == next.rows[*y][*block]
                    })
                    .count();
                // Fixed parts and animations never match, so most is enough.
                (matched >= 8 && matched * 5 >= overlap * 2).then_some((
                    distance,
                    matched,
                    matched as f32 / overlap as f32,
                ))
            })
            .collect::<Vec<_>>();
        // Matching more than half of a large overlap beats all of a small one.
        let score = |(_, matched, ratio): (usize, usize, f32)| matched as f32 * (2.0 - 1.0 / ratio);
        let Some(best) = candidates
            .iter()
            .copied()
            .max_by(|a, b| score(*a).total_cmp(&score(*b)))
        else {
            return Self::Unknown;
        };
        let Some(expected) = expected else {
            return Self::By(best.0);
        };
        candidates
            .into_iter()
            .filter(|(_, matched, ratio)| *matched * 4 >= best.1 && *ratio >= best.2 * 0.95)
            .map(|(distance, ..)| distance)
            .min_by_key(|distance| distance.abs_diff(expected))
            .map_or(Self::Unknown, Self::By)
    }
}

/// Rows at the top that stay in place while the rest scrolls. Blank rows below may be
/// included, which does no harm.
fn header(previous: &Frame, next: &Frame) -> usize {
    previous
        .rows
        .iter()
        .zip(&next.rows)
        .take_while(|(before, after)| {
            let same = before.iter().zip(*after).filter(|(a, b)| a == b).count();
            same * 4 >= BLOCKS * 3
        })
        .count()
}

/// The real screen, wheel and pointer.
struct Screen {
    area: DesktopRect,
    /// Where the pointer was before, and where it was put.
    original: Option<POINT>,
    placed: Option<POINT>,
    /// Esc is reserved while capturing, so that it does not also reach the program below.
    escape: bool,
    stopped: bool,
}

impl Screen {
    fn new(area: DesktopRect, window: Option<usize>) -> Self {
        // Low in the area: highlights under the pointer are cut off with the overlap.
        let target = POINT {
            x: area.x + area.width as i32 / 2,
            y: area.y + (area.height as i32 * 3) / 4,
        };
        // SAFETY: POINT values are plain data; window handles are validated by each call.
        // The hotkey belongs to this thread, which also removes it.
        let screen = unsafe {
            let window = window.map_or_else(
                || GetAncestor(WindowFromPoint(target), GA_ROOT),
                |window| window as HWND,
            );
            if !window.is_null() {
                SetForegroundWindow(window);
            }
            let original = pointer();
            SetCursorPos(target.x, target.y);
            Self {
                area,
                original,
                placed: pointer(),
                escape: RegisterHotKey(null_mut(), 1, MOD_NOREPEAT, u32::from(VK_ESCAPE)) != 0,
                stopped: false,
            }
        };
        // The selection overlay has just closed; let the desktop repaint.
        std::thread::sleep(Duration::from_millis(250));
        screen
    }
}

fn pointer() -> Option<POINT> {
    // SAFETY: POINT is an output structure.
    unsafe {
        let mut point: POINT = zeroed();
        (GetCursorPos(&raw mut point) != 0).then_some(point)
    }
}

impl Source for Screen {
    fn frame(&mut self) -> Result<RgbaImage, String> {
        platform::capture(self.area)
    }

    fn scroll(&mut self, notches: u32) -> Result<(), String> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: -(WHEEL_DELTA as i32) as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        };
        // Single notches: some programs ignore how far one event turns the wheel.
        for _ in 0..notches {
            // SAFETY: one valid INPUT structure of the given size.
            if unsafe { SendInput(1, &raw const input, size_of::<INPUT>() as i32) } != 1 {
                return Err("無法捲動：Windows 拒絕模擬滑鼠滾輪".into());
            }
        }
        Ok(())
    }

    fn wait(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while !self.stopped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn stopped(&mut self) -> bool {
        // SAFETY: MSG is an output structure; only this thread's hotkey messages are read.
        let escape = unsafe {
            let mut message: MSG = zeroed();
            if self.escape {
                PeekMessageW(
                    &raw mut message,
                    null_mut(),
                    WM_HOTKEY,
                    WM_HOTKEY,
                    PM_REMOVE,
                ) != 0
            } else {
                GetAsyncKeyState(i32::from(VK_ESCAPE)) < 0
            }
        };
        let moved = match (pointer(), self.placed) {
            (Some(now), Some(placed)) => {
                (now.x - placed.x).abs() > 3 || (now.y - placed.y).abs() > 3
            }
            _ => false,
        };
        self.stopped |= escape || moved;
        self.stopped
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        // SAFETY: the hotkey was registered by this thread; the position is plain data.
        unsafe {
            if self.escape {
                UnregisterHotKey(null_mut(), 1);
            }
            // Put the pointer back, unless the user has taken over.
            if let (Some(original), Some(placed), Some(now)) =
                (self.original, self.placed, pointer())
                && (now.x, now.y) == (placed.x, placed.y)
            {
                SetCursorPos(original.x, original.y);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    const WIDTH: u32 = 320;
    const VIEW: u32 = 300;
    const HEADER: u32 = 30;
    const FOOTER: u32 = 24;

    /// Lines of pseudo text on white, all different.
    fn page(height: u32) -> RgbaImage {
        RgbaImage::from_fn(WIDTH, height, |x, y| {
            let (line, row) = (y / 18, y % 18);
            let seed = (x / 3)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(line.wrapping_mul(40_503))
                .wrapping_add(row / 2 * 977);
            let ink = row < 11 && x < 40 + line * 37 % 230 && seed.wrapping_mul(seed) >> 29 < 3;
            Rgba(if ink { [30, 30, 40, 255] } else { [255; 4] })
        })
    }

    /// A window with a fixed header and footer, a scrollbar, a floating button and a
    /// highlighted line under the pointer. Scrolls smoothly.
    struct Page {
        page: RgbaImage,
        position: f32,
        target: f32,
        step: f32,
        fixed_parts: bool,
        ticker: u32,
        stop_after: Option<u32>,
    }

    impl Page {
        fn new(height: u32, step: f32) -> Self {
            Self {
                page: page(height),
                position: 0.0,
                target: 0.0,
                step,
                fixed_parts: true,
                ticker: 0,
                stop_after: None,
            }
        }
    }

    impl Source for Page {
        fn frame(&mut self) -> Result<RgbaImage, String> {
            let top = self.position.round() as u32;
            let highlighted = (top + VIEW * 3 / 4) / 18;
            let thumb = top * VIEW / self.page.height();
            Ok(RgbaImage::from_fn(WIDTH, VIEW, |x, y| {
                if self.fixed_parts {
                    if y < HEADER {
                        return Rgba([20, 60, (x % 200) as u8, 255]);
                    }
                    if y >= VIEW - FOOTER {
                        return Rgba([60, (x % 180) as u8, 20, 255]);
                    }
                    if x >= WIDTH - 10 {
                        let on = (thumb..thumb + 40).contains(&y);
                        return Rgba(if on { [90; 4] } else { [220; 4] });
                    }
                    if (250..280).contains(&x) && (230..260).contains(&y) {
                        return Rgba([200, 0, (x + y) as u8, 255]);
                    }
                }
                let mut pixel = *self.page.get_pixel(x, top + y);
                if self.fixed_parts && (top + y) / 18 == highlighted {
                    pixel[0] = pixel[0].saturating_sub(25);
                }
                pixel
            }))
        }

        fn scroll(&mut self, notches: u32) -> Result<(), String> {
            let end = (self.page.height() - VIEW) as f32;
            self.target = (self.target + notches as f32 * self.step).min(end);
            Ok(())
        }

        fn wait(&mut self, time: Duration) {
            self.ticker += 1;
            let part = (time.as_secs_f32() * 12.0).min(1.0);
            self.position += (self.target - self.position) * part;
            if (self.target - self.position).abs() < 0.6 {
                self.position = self.target;
            }
        }

        fn stopped(&mut self) -> bool {
            self.stop_after.is_some_and(|after| self.ticker >= after)
        }
    }

    #[test]
    fn joins_a_page_with_fixed_and_floating_parts() {
        for step in [37.0, 100.0, 120.0] {
            let mut source = Page::new(2000, step);
            let result = run(&mut source, MAX_HEIGHT).unwrap();
            assert_eq!(result.note, None, "step {step}");
            assert_eq!(result.image.dimensions(), (WIDTH, 2000), "step {step}");
            for (x, y, pixel) in result.image.enumerate_pixels() {
                let place = format!("step {step} at {x},{y}");
                if y < HEADER {
                    assert_eq!(pixel.0[..2], [20, 60], "header, {place}");
                } else if y >= 2000 - FOOTER {
                    assert_eq!(pixel.0[0], 60, "footer, {place}");
                } else if x < 250 && y < 2000 - VIEW {
                    // Neither the highlighted line nor the footer is left behind.
                    assert_eq!(pixel, source.page.get_pixel(x, y), "{place}");
                } else if x < WIDTH - 10 && y < 2000 - VIEW {
                    assert_ne!(pixel.0[1], 0, "floating button, {place}");
                }
            }
        }
    }

    #[test]
    fn joins_a_plain_area_exactly() {
        let mut source = Page::new(1500, 110.0);
        source.fixed_parts = false;
        let result = run(&mut source, MAX_HEIGHT).unwrap();
        assert!(result.image == source.page && result.note.is_none());
    }

    #[test]
    fn stops_when_asked_and_explains_what_is_missing() {
        let mut source = Page::new(4000, 100.0);
        source.stop_after = Some(40);
        let result = run(&mut source, MAX_HEIGHT).unwrap();
        let height = result.image.height();
        assert!((VIEW + 100..4000).contains(&height), "{height}");
        assert_eq!(result.note, None);

        let mut still = Page::new(VIEW, 100.0);
        let result = run(&mut still, MAX_HEIGHT).unwrap();
        assert_eq!(result.image.height(), VIEW);
        assert!(result.note.unwrap().contains("沒有捲動"));

        // One notch skips more than the area shows.
        let mut fast = Page::new(4000, 450.0);
        let result = run(&mut fast, MAX_HEIGHT).unwrap();
        assert_eq!(result.image.height(), VIEW);
        assert!(result.note.unwrap().contains("無法繼續接合"));

        let mut long = Page::new(4000, 130.0);
        let result = run(&mut long, 1000).unwrap();
        assert_eq!(result.image.height(), 1000);
        assert!(result.note.unwrap().contains("長度上限"));
    }

    /// A real window that shows part of a page and follows the mouse wheel smoothly.
    mod window {
        use super::super::*;
        use crate::platform::{Bitmap, wide};
        use std::{
            ptr::null,
            sync::mpsc::{self, Sender},
        };
        use windows_sys::Win32::{
            Foundation::{LPARAM, LRESULT, WPARAM},
            Graphics::Gdi::{BeginPaint, BitBlt, EndPaint, InvalidateRect, PAINTSTRUCT, SRCCOPY},
            UI::WindowsAndMessaging::*,
        };

        struct State {
            page: Bitmap,
            view: i32,
            position: i32,
            target: i32,
        }

        /// Runs until it receives WM_CLOSE. Sends its handle once it is visible.
        pub fn run(page: &RgbaImage, area: DesktopRect, ready: &Sender<usize>) {
            platform::enable_dpi_awareness();
            platform::register_class("RustScreenScrollTest", Some(procedure), null_mut()).unwrap();
            let mut state = State {
                page: Bitmap::from_rgba(page).unwrap(),
                view: area.height as i32,
                position: 0,
                target: 0,
            };
            // SAFETY: the window lives and dies on this thread, within the life of state.
            unsafe {
                let window = CreateWindowExW(
                    WS_EX_TOPMOST,
                    wide("RustScreenScrollTest").as_ptr(),
                    wide("Rust Screen scroll test").as_ptr(),
                    WS_POPUP | WS_VISIBLE,
                    area.x,
                    area.y,
                    area.width as i32,
                    area.height as i32,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                );
                SetWindowLongPtrW(window, GWLP_USERDATA, (&raw mut state) as isize);
                InvalidateRect(window, null(), 0);
                SetTimer(window, 1, 15, None);
                ready.send(window as usize).unwrap();
                let mut message: MSG = zeroed();
                while GetMessageW(&raw mut message, null_mut(), 0, 0) > 0 {
                    DispatchMessageW(&raw const message);
                }
            }
        }

        unsafe extern "system" fn procedure(
            window: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            // SAFETY: the pointer is null or set by run() above on this thread.
            unsafe {
                let state = GetWindowLongPtrW(window, GWLP_USERDATA) as *mut State;
                if message == WM_DESTROY {
                    PostQuitMessage(0);
                    return 0;
                }
                if state.is_null() {
                    return DefWindowProcW(window, message, wparam, lparam);
                }
                let state = &mut *state;
                match message {
                    WM_MOUSEWHEEL => {
                        let turned = i32::from((wparam >> 16) as u16 as i16);
                        let end = state.page.height() as i32 - state.view;
                        state.target = (state.target - turned * 90 / 120).clamp(0, end);
                    }
                    WM_TIMER => {
                        let left = state.target - state.position;
                        if left != 0 {
                            state.position += if left.abs() < 4 { left } else { left / 3 };
                            InvalidateRect(window, null(), 0);
                        }
                    }
                    WM_PAINT => {
                        let mut paint: PAINTSTRUCT = zeroed();
                        let dc = BeginPaint(window, &raw mut paint);
                        BitBlt(
                            dc,
                            0,
                            0,
                            state.page.width() as i32,
                            state.view,
                            state.page.dc,
                            0,
                            state.position,
                            SRCCOPY,
                        );
                        EndPaint(window, &raw const paint);
                    }
                    _ => return DefWindowProcW(window, message, wparam, lparam),
                }
                0
            }
        }

        pub fn open(page: RgbaImage, area: DesktopRect) -> usize {
            let (ready, opened) = mpsc::channel();
            std::thread::spawn(move || run(&page, area, &ready));
            opened.recv().unwrap()
        }

        pub fn close(window: usize) {
            // SAFETY: posting to a window of this process.
            unsafe { PostMessageW(window as HWND, WM_CLOSE, 0, 0) };
        }
    }

    #[test]
    #[ignore = "requires an unlocked Windows desktop; moves the mouse pointer for a few seconds"]
    fn scrolls_a_real_window_to_the_end() {
        let area = DesktopRect {
            x: 120,
            y: 120,
            width: WIDTH,
            height: 400,
        };
        let page = page(1700);
        platform::enable_dpi_awareness();
        let window = window::open(page.clone(), area);
        let before = pointer().unwrap();
        let result = capture(area, Some(window));
        let after = pointer().unwrap();
        window::close(window);
        let result = result.unwrap();
        assert_eq!(result.note, None);
        assert_eq!(result.image.dimensions(), page.dimensions());
        assert!(result.image == page);
        assert_eq!((before.x, before.y), (after.x, after.y));
    }

    #[test]
    fn repeating_content_uses_the_expected_distance() {
        // Every 40 rows look the same.
        let frame = |top: u32| {
            Frame::new(RgbaImage::from_fn(WIDTH, VIEW, |x, y| {
                let row = (top + y) % 40;
                Rgba([(row * 6) as u8, (x * row % 251) as u8, 0, 255])
            }))
        };
        let (before, after) = (frame(0), frame(90));
        assert_eq!(Shift::between(&before, &after, Some(92)), Shift::By(90));
        assert_eq!(Shift::between(&before, &after, None), Shift::By(10));
        assert_eq!(Shift::between(&before, &frame(0), Some(92)), Shift::None);
    }
}
