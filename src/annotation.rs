//! Editable annotations use original image pixels, independent of window DPI and preview size.
use std::collections::VecDeque;

use eframe::egui::{self, Color32, Pos2, Rect, Vec2};

use crate::geometry::CropRect;

const UNDO_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tool {
    #[default]
    Select,
    Line,
    Rectangle,
    Ellipse,
    Arrow,
    /// A freehand line.
    Pen,
    /// A wide, see-through freehand line.
    Highlighter,
    Text,
    /// A numbered circle. The numbers follow the order of the steps in the document.
    Step,
    /// Replaces a rectangle with averaged cells of the original pixels.
    Mosaic,
    /// Replaces a rectangle with a blurred copy of the original pixels.
    Blur,
}

impl Tool {
    pub const ALL: [(Self, &'static str); 11] = [
        (Self::Select, "選取"),
        (Self::Line, "直線"),
        (Self::Rectangle, "方形"),
        (Self::Ellipse, "橢圓"),
        (Self::Arrow, "箭頭"),
        (Self::Pen, "手繪筆"),
        (Self::Highlighter, "螢光筆"),
        (Self::Text, "文字"),
        (Self::Step, "步驟"),
        (Self::Mosaic, "馬賽克"),
        (Self::Blur, "模糊"),
    ];

    /// Effects are drawn from the original pixels, beneath every other annotation.
    pub fn is_effect(self) -> bool {
        matches!(self, Self::Mosaic | Self::Blur)
    }

    /// Tools that record the path of the pointer.
    pub fn is_freehand(self) -> bool {
        matches!(self, Self::Pen | Self::Highlighter)
    }

    /// Tools whose size follows the font size, anchored at the top-left corner.
    pub fn is_text_sized(self) -> bool {
        matches!(self, Self::Text | Self::Step)
    }

    /// Tools defined by a rectangle, which needs both a width and a height.
    pub fn is_area(self) -> bool {
        matches!(
            self,
            Self::Rectangle | Self::Ellipse | Self::Mosaic | Self::Blur
        )
    }
}

/// Mosaic cell size / blur radius limits, in original image pixels.
pub const STRENGTH_RANGE: std::ops::RangeInclusive<f32> = 2.0..=64.0;
/// Highlighter width limits, in original image pixels.
pub const MARKER_WIDTH_RANGE: std::ops::RangeInclusive<f32> = 4.0..=100.0;
/// Text stays readable under the highlighter.
const MARKER_OPACITY: f32 = 0.4;
/// Diameter of a step's circle, as a multiple of the font size.
const STEP_SIZE: f32 = 1.6;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Style {
    pub color: Color32,
    pub width: f32,
    pub font_size: f32,
    pub filled: bool,
    /// Mosaic cell size / blur radius, in original image pixels.
    pub strength: f32,
    /// The highlighter keeps its own colour and width: a thin red line and a wide
    /// yellow one are both wanted on the same image.
    pub marker_color: Color32,
    pub marker_width: f32,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            color: Color32::from_rgb(235, 55, 55),
            width: 3.0,
            font_size: 32.0,
            filled: false,
            strength: 12.0,
            marker_color: Color32::from_rgb(255, 221, 0),
            marker_width: 24.0,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Annotation {
    pub tool: Tool,
    pub start: Pos2,
    pub end: Pos2,
    pub style: Style,
    /// The text, or a step's number.
    pub text: String,
    /// The recorded path of a freehand tool; `start` and `end` are its bounding box.
    pub points: Vec<Pos2>,
}

impl Annotation {
    /// `position` is where the pointer was pressed: the centre of a step, the top-left
    /// corner of a text and the first point of everything else.
    pub fn new(tool: Tool, position: Pos2, style: Style) -> Self {
        let mut item = Self {
            tool,
            start: position,
            end: position,
            style,
            text: String::new(),
            points: if tool.is_freehand() {
                vec![position]
            } else {
                Vec::new()
            },
        };
        if tool == Tool::Step {
            item.centre_step(position);
        }
        item
    }

    /// Diameter of a step's circle.
    pub fn step_size(&self) -> f32 {
        self.style.font_size * STEP_SIZE
    }

    fn centre_step(&mut self, centre: Pos2) {
        self.start = centre - Vec2::splat(self.step_size() * 0.5);
        self.end = self.start;
    }

    pub fn stroke_width(&self) -> f32 {
        if self.tool == Tool::Highlighter {
            self.style.marker_width
        } else {
            self.style.width
        }
    }

    /// Straight-alpha drawing colour.
    pub fn rgba(&self) -> [u8; 4] {
        if self.tool == Tool::Highlighter {
            let mut rgba = self.style.marker_color.to_srgba_unmultiplied();
            rgba[3] = (f32::from(rgba[3]) * MARKER_OPACITY).round() as u8;
            rgba
        } else {
            self.style.color.to_srgba_unmultiplied()
        }
    }

    /// Whether a finished drag drew something rather than being a slip of the hand.
    /// `scale` converts image pixels to the units of `min_length`.
    pub fn is_drawn(&self, scale: f32, min_length: f32) -> bool {
        let size = Rect::from_two_pos(self.start, self.end).size() * scale;
        self.tool == Tool::Step
            || (size.length() >= min_length && (!self.tool.is_area() || size.min_elem() >= 1.0))
    }

    /// Stretches a freehand path from one bounding box to another.
    pub fn fit_points(&mut self, from: Rect, to: Rect) {
        let map = |value: f32, from: egui::Rangef, to: egui::Rangef| {
            if from.span() > 0.0 {
                to.min + (value - from.min) / from.span() * to.span()
            } else {
                to.min
            }
        };
        for point in &mut self.points {
            point.x = map(point.x, from.x_range(), to.x_range());
            point.y = map(point.y, from.y_range(), to.y_range());
        }
    }

    /// Follows the pointer. With `regular` (Shift) areas become square and freehand
    /// lines become straight, in steps of 45°.
    pub fn set_end(&mut self, mut end: Pos2, regular: bool, bounds: Rect) {
        end = end.clamp(bounds.min, bounds.max);
        if self.tool == Tool::Step {
            self.centre_step(end);
            return;
        }
        if self.tool.is_freehand() {
            let first = self.points[0];
            if regular {
                self.points.truncate(1);
                let step = std::f32::consts::FRAC_PI_4;
                let direction = Vec2::angled(((end - first).angle() / step).round() * step);
                end = (first + direction * (end - first).dot(direction))
                    .clamp(bounds.min, bounds.max);
            }
            if self
                .points
                .last()
                .is_none_or(|last| last.distance(end) >= 1.0)
            {
                self.points.push(end);
            }
            let path = Rect::from_points(&self.points);
            (self.start, self.end) = (path.min, path.max);
            return;
        }
        if regular && self.tool.is_area() {
            let delta = end - self.start;
            let x_limit = if delta.x < 0.0 {
                self.start.x - bounds.left()
            } else {
                bounds.right() - self.start.x
            };
            let y_limit = if delta.y < 0.0 {
                self.start.y - bounds.top()
            } else {
                bounds.bottom() - self.start.y
            };
            let side = delta.x.abs().max(delta.y.abs()).min(x_limit).min(y_limit);
            end = self.start
                + Vec2::new(
                    if delta.x < 0.0 { -side } else { side },
                    if delta.y < 0.0 { -side } else { side },
                );
        }
        self.end = end;
    }

    /// Paths are shared by hit testing and both rendering targets.
    pub fn paths(&self) -> Vec<Vec<Pos2>> {
        match self.tool {
            Tool::Line => vec![vec![self.start, self.end]],
            Tool::Arrow => {
                let delta = self.end - self.start;
                let length = delta.length();
                if length < 0.01 {
                    return Vec::new();
                }
                let direction = delta / length;
                let head = (self.style.width * 4.0).max(12.0).min(length * 0.6);
                let base = self.end - direction * head;
                let wing = Vec2::new(-direction.y, direction.x) * head * 0.45;
                vec![
                    vec![self.start, self.end],
                    vec![base + wing, self.end, base - wing],
                ]
            }
            Tool::Rectangle => {
                let r = Rect::from_two_pos(self.start, self.end);
                vec![vec![
                    r.left_top(),
                    r.right_top(),
                    r.right_bottom(),
                    r.left_bottom(),
                    r.left_top(),
                ]]
            }
            Tool::Ellipse => {
                let r = Rect::from_two_pos(self.start, self.end);
                // Sub-pixel chord error, even on large screenshots.
                let count = ((r.width().max(r.height()) * 0.5).sqrt() * 8.0)
                    .ceil()
                    .clamp(32.0, 2048.0) as usize;
                vec![
                    (0..=count)
                        .map(|i| {
                            let angle = i as f32 / count as f32 * std::f32::consts::TAU;
                            r.center()
                                + Vec2::new(
                                    angle.cos() * r.width() * 0.5,
                                    angle.sin() * r.height() * 0.5,
                                )
                        })
                        .collect(),
                ]
            }
            Tool::Pen | Tool::Highlighter => vec![smooth(&self.points)],
            _ => Vec::new(),
        }
    }

    pub fn hit(&self, point: Pos2, tolerance: f32, text_size: Vec2) -> bool {
        if self.tool.is_text_sized() {
            return Rect::from_min_size(self.start, text_size)
                .expand(tolerance)
                .contains(point);
        }
        if self.tool.is_effect() {
            return Rect::from_two_pos(self.start, self.end)
                .expand(tolerance)
                .contains(point);
        }
        if self.style.filled {
            let rect = Rect::from_two_pos(self.start, self.end);
            if self.tool == Tool::Rectangle && rect.contains(point) {
                return true;
            }
            if self.tool == Tool::Ellipse && rect.width() > 0.0 && rect.height() > 0.0 {
                let delta = (point - rect.center()) / (rect.size() * 0.5);
                if delta.length_sq() <= 1.0 {
                    return true;
                }
            }
        }
        self.paths().iter().any(|path| {
            path.windows(2).any(|pair| {
                segment_distance(point, pair[0], pair[1]) <= tolerance + self.stroke_width() * 0.5
            })
        })
    }

    pub fn translate(&mut self, delta: Vec2) {
        self.start += delta;
        self.end += delta;
        for point in &mut self.points {
            *point += delta;
        }
    }
}

/// Rounds the corners between recorded points with quadratic curves through the middle
/// of each segment. Fast strokes have points far apart, which would look angular.
/// Where the stroke turns back it still reaches the recorded point.
fn smooth(points: &[Pos2]) -> Vec<Pos2> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let last = points.len() - 1;
    let mut path = vec![points[0]];
    for index in 1..last {
        let [previous, control, next] = [points[index - 1], points[index], points[index + 1]];
        let from = path[path.len() - 1];
        let to = if index == last - 1 {
            next
        } else {
            control.lerp(next, 0.5)
        };
        if (control - previous).dot(next - control) < 0.0 {
            path.extend([control, to]);
            continue;
        }
        let pieces = (from.distance(to) / 3.0).ceil().clamp(1.0, 12.0) as usize;
        path.extend((1..=pieces).map(|piece| {
            let t = piece as f32 / pieces as f32;
            from.lerp(control, t).lerp(control.lerp(to, t), t)
        }));
    }
    path
}

fn segment_distance(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(0.0001)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

#[derive(Clone, Debug, PartialEq)]
pub struct Document {
    pub items: Vec<Annotation>,
    pub view: CropRect,
}

pub struct Editor {
    pub document: Document,
    saved: Document,
    undo: VecDeque<Document>,
    redo: Vec<Document>,
    pub selected: Option<usize>,
    pub tool: Tool,
    pub style: Style,
    pub draft: Option<Annotation>,
    pub moving: Option<(Pos2, Document)>,
    pub resizing: Option<ResizeDrag>,
    pub text_edit: Option<TextEdit>,
    pub version: u64,
}

pub struct ResizeDrag {
    pub handle: crate::annotation_resize::Handle,
    pub bounds: Rect,
    pub before: Document,
    pub offset: Vec2,
}

pub struct TextEdit {
    pub item: Annotation,
    pub index: Option<usize>,
    pub focus: bool,
    pub composing: bool,
}

impl Editor {
    pub fn new(width: u32, height: u32, style: Style) -> Self {
        let document = Document {
            items: Vec::new(),
            view: CropRect {
                x: 0,
                y: 0,
                width,
                height,
            },
        };
        Self {
            saved: document.clone(),
            document,
            undo: VecDeque::new(),
            redo: Vec::new(),
            selected: None,
            tool: Tool::Select,
            style,
            draft: None,
            moving: None,
            resizing: None,
            text_edit: None,
            version: 0,
        }
    }

    pub fn dirty(&self) -> bool {
        self.document != self.saved
            || self.text_edit.as_ref().is_some_and(|edit| {
                if let Some(index) = edit.index {
                    self.document.items.get(index) != Some(&edit.item)
                } else {
                    !edit.item.text.trim().is_empty()
                }
            })
            || self.draft.is_some()
    }

    pub fn saved(&mut self) {
        self.saved = self.document.clone();
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn repaint(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    pub fn commit(&mut self, before: Document) {
        if before != self.document {
            self.undo.push_back(before);
            if self.undo.len() > UNDO_LIMIT {
                self.undo.pop_front();
            }
            self.redo.clear();
            self.repaint();
        }
    }

    pub fn undo(&mut self) {
        self.cancel_gesture();
        if let Some(previous) = self.undo.pop_back() {
            self.redo
                .push(std::mem::replace(&mut self.document, previous));
            self.selected = None;
            self.repaint();
        }
    }

    pub fn redo(&mut self) {
        self.cancel_gesture();
        if let Some(next) = self.redo.pop() {
            self.undo
                .push_back(std::mem::replace(&mut self.document, next));
            self.selected = None;
            self.repaint();
        }
    }

    pub fn delete(&mut self) {
        self.cancel_gesture();
        if let Some(index) = self
            .selected
            .take()
            .filter(|i| *i < self.document.items.len())
        {
            let before = self.document.clone();
            self.document.items.remove(index);
            // Close the gap when a step was removed.
            let steps = self.document.items.iter_mut();
            for (index, item) in steps.filter(|item| item.tool == Tool::Step).enumerate() {
                item.text = (index + 1).to_string();
            }
            self.commit(before);
        }
    }

    /// A new annotation of the current tool and style, pressed at `position`.
    pub fn start_item(&self, position: Pos2) -> Annotation {
        let mut item = Annotation::new(self.tool, position, self.style);
        if self.tool == Tool::Step {
            let steps = self.document.items.iter();
            let count = steps.filter(|item| item.tool == Tool::Step).count();
            item.text = (count + 1).to_string();
        }
        item
    }

    /// Adds a finished annotation as one undoable change and selects it.
    pub fn add(&mut self, item: Annotation) {
        let before = self.document.clone();
        self.selected = Some(self.document.items.len());
        self.document.items.push(item);
        self.commit(before);
    }

    pub fn finish_text(&mut self) {
        if let Some(edit) = self.text_edit.take() {
            let before = self.document.clone();
            if edit.item.text.trim().is_empty() {
                self.repaint();
                return;
            }
            if let Some(index) = edit.index {
                self.document.items[index] = edit.item;
                self.selected = Some(index);
            } else {
                self.selected = Some(self.document.items.len());
                self.document.items.push(edit.item);
            }
            self.commit(before);
            self.repaint();
        }
    }

    pub fn finish_gesture(&mut self) {
        if let Some(item) = self.draft.take() {
            if item.is_drawn(1.0, 1.0) {
                self.add(item);
            }
            self.repaint();
        }
        if let Some((_, before)) = self.moving.take() {
            self.commit(before);
        }
        if let Some(drag) = self.resizing.take() {
            self.commit(drag.before);
        }
    }

    pub fn cancel_gesture(&mut self) {
        if let Some((_, before)) = self.moving.take() {
            self.document = before;
        }
        if let Some(drag) = self.resizing.take() {
            self.document = drag.before;
            if let Some(index) = self.selected {
                self.style = self.document.items[index].style;
            }
        }
        self.draft = None;
        self.text_edit = None;
        self.repaint();
    }

    /// Items in paint order, including the open text editor and the shape being drawn.
    /// Borrows instead of cloning: the preview calls this on every drag frame.
    pub fn visible_items(&self) -> impl Iterator<Item = &Annotation> {
        let edit = self.text_edit.as_ref();
        let replaced = edit.and_then(|edit| edit.index.map(|index| (index, &edit.item)));
        self.document
            .items
            .iter()
            .enumerate()
            .map(move |(index, item)| match replaced {
                Some((replaced, edited)) if replaced == index => edited,
                _ => item,
            })
            .chain(
                edit.filter(|edit| edit.index.is_none())
                    .map(|edit| &edit.item),
            )
            .chain(&self.draft)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn style() -> Style {
        Style {
            color: Color32::RED,
            width: 3.0,
            font_size: 28.0,
            filled: false,
            strength: 12.0,
            ..Style::default()
        }
    }

    #[test]
    fn history_tracks_saved_state_and_crop_without_flattening() {
        let mut editor = Editor::new(800, 600, style());
        let before = editor.document.clone();
        editor
            .document
            .items
            .push(Annotation::new(Tool::Arrow, Pos2::new(10.0, 20.0), style()));
        editor.commit(before);
        assert!(editor.dirty());
        editor.saved();
        let before = editor.document.clone();
        editor.document.view = CropRect {
            x: 50,
            y: 60,
            width: 300,
            height: 200,
        };
        editor.commit(before);
        editor.undo();
        assert!(!editor.dirty());
        assert_eq!(editor.document.items[0].start, Pos2::new(10.0, 20.0));
        editor.redo();
        assert_eq!(editor.document.view.x, 50);
        assert!(editor.dirty());
    }

    #[test]
    fn outline_hit_testing_does_not_select_empty_centers() {
        let mut item = Annotation::new(Tool::Ellipse, Pos2::ZERO, style());
        item.end = Pos2::new(100.0, 80.0);
        assert!(item.hit(Pos2::new(50.0, 0.0), 2.0, Vec2::ZERO));
        assert!(!item.hit(Pos2::new(50.0, 40.0), 2.0, Vec2::ZERO));
        item.tool = Tool::Arrow;
        item.start = item.end;
        assert!(item.paths().is_empty());
    }

    #[test]
    fn square_stays_square_at_image_edge_in_reverse_drag() {
        let mut item = Annotation::new(Tool::Rectangle, Pos2::new(80.0, 70.0), style());
        item.set_end(
            Pos2::new(10.0, 20.0),
            true,
            Rect::from_min_max(Pos2::ZERO, Pos2::new(100.0, 100.0)),
        );
        assert_eq!(
            (item.end.x - item.start.x).abs(),
            (item.end.y - item.start.y).abs()
        );
        assert_eq!(item.end, Pos2::new(10.0, 0.0));
    }

    #[test]
    fn freehand_paths_keep_their_shape_when_moved_and_stretched() {
        let bounds = Rect::from_min_max(Pos2::ZERO, Pos2::new(300.0, 200.0));
        let mut item = Annotation::new(Tool::Pen, Pos2::new(50.0, 50.0), style());
        for point in [(90.0, 20.0), (130.0, 80.0), (130.2, 80.2), (900.0, 60.0)] {
            item.set_end(point.into(), false, bounds);
        }
        // The jitter of less than a pixel is dropped and the last point is clamped.
        assert_eq!(item.points.len(), 4);
        assert_eq!(item.start, Pos2::new(50.0, 20.0));
        assert_eq!(item.end, Pos2::new(300.0, 80.0));
        assert!(item.hit(Pos2::new(299.0, 60.0), 3.0, Vec2::ZERO));
        assert!(!item.hit(Pos2::new(60.0, 75.0), 3.0, Vec2::ZERO));
        let path = item.paths().remove(0);
        assert_eq!(
            (path[0], *path.last().unwrap()),
            (item.points[0], item.points[3])
        );
        assert!(path.len() > item.points.len());

        item.translate(Vec2::new(10.0, -5.0));
        assert_eq!(item.points[0], Pos2::new(60.0, 45.0));
        let from = Rect::from_two_pos(item.start, item.end);
        item.fit_points(from, Rect::from_min_size(Pos2::ZERO, from.size() * 2.0));
        assert_eq!(item.points[0], Pos2::new(0.0, 60.0));
        assert_eq!(item.points[3], Pos2::new(500.0, 80.0));
    }

    #[test]
    fn shift_draws_straight_freehand_lines() {
        let bounds = Rect::from_min_max(Pos2::ZERO, Pos2::new(300.0, 200.0));
        let mut item = Annotation::new(Tool::Highlighter, Pos2::new(50.0, 50.0), style());
        item.set_end(Pos2::new(80.0, 90.0), false, bounds);
        item.set_end(Pos2::new(200.0, 58.0), true, bounds);
        assert_eq!(item.points.len(), 2);
        assert!((item.points[1] - Pos2::new(200.0, 50.0)).length() < 0.01);
        assert_eq!(item.stroke_width(), item.style.marker_width);
        assert_eq!(item.rgba()[3], 102);
    }

    #[test]
    fn steps_are_numbered_in_order_and_renumbered_after_deletion() {
        let mut editor = Editor::new(800, 600, style());
        editor.tool = Tool::Step;
        for x in [100.0, 200.0, 300.0] {
            let item = editor.start_item(Pos2::new(x, 100.0));
            assert_eq!(item.start.x + item.step_size() * 0.5, x);
            assert!(item.is_drawn(1.0, 3.0));
            editor.add(item);
        }
        let numbers = |editor: &Editor| {
            let items = editor.document.items.iter();
            items.map(|item| item.text.clone()).collect::<Vec<_>>()
        };
        assert_eq!(numbers(&editor), ["1", "2", "3"]);
        editor.selected = Some(0);
        editor.delete();
        assert_eq!(numbers(&editor), ["1", "2"]);
        assert_eq!(editor.start_item(Pos2::ZERO).text, "3");
        editor.undo();
        assert_eq!(numbers(&editor), ["1", "2", "3"]);
    }

    #[test]
    fn cancelled_move_and_text_edit_preserve_document() {
        let mut editor = Editor::new(100, 100, style());
        editor
            .document
            .items
            .push(Annotation::new(Tool::Text, Pos2::ZERO, style()));
        let before = editor.document.clone();
        editor.moving = Some((Pos2::ZERO, before.clone()));
        editor.document.items[0].translate(Vec2::new(20.0, 30.0));
        editor.cancel_gesture();
        assert_eq!(editor.document, before);
        assert!(!editor.can_undo());
    }

    #[test]
    fn text_reediting_and_deletion_are_undoable_and_clear_stale_editors() {
        let mut editor = Editor::new(800, 600, style());
        let mut item = Annotation::new(Tool::Text, Pos2::new(20.0, 30.0), style());
        item.text = "原始文字".into();
        editor.document.items.push(item.clone());
        editor.saved();
        item.text = "修改文字\n第二行".into();
        editor.text_edit = Some(TextEdit {
            item: item.clone(),
            index: Some(0),
            focus: true,
            composing: false,
        });
        assert!(editor.dirty());
        editor.finish_text();
        assert_eq!(editor.document.items[0].text, "修改文字\n第二行");
        editor.undo();
        assert!(!editor.dirty());
        editor.redo();
        editor.selected = Some(0);
        editor.text_edit = Some(TextEdit {
            item,
            index: Some(0),
            focus: true,
            composing: false,
        });
        editor.delete();
        assert!(editor.text_edit.is_none());
        assert!(editor.document.items.is_empty());
        editor.undo();
        assert_eq!(editor.document.items.len(), 1);
    }
}
