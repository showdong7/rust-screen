//! Recent captures. The files in the output folder are the only record: nothing else is
//! stored, and deleting a file removes it from the list.
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

use eframe::egui::{self, RichText, Sense, Vec2};
use image::RgbaImage;

use crate::theme::Palette;

const LIMIT: usize = 12;
const COLUMNS: usize = 3;
const CARD_WIDTH: f32 = 212.0;
const THUMBNAIL: Vec2 = Vec2::new(CARD_WIDTH, 124.0);

/// What the user wants to do with a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Edit,
    Copy,
    Pin,
    Locate,
}

struct Loaded {
    path: PathBuf,
    /// The original size and a small preview, or why the file cannot be read.
    image: Result<([u32; 2], egui::ColorImage), String>,
}

struct Item {
    path: PathBuf,
    size: Result<[u32; 2], String>,
    texture: Option<egui::TextureHandle>,
}

/// The open dialog.
pub struct Recent {
    folder: PathBuf,
    items: Vec<Item>,
    loader: Option<Receiver<Loaded>>,
    error: Option<String>,
}

impl Recent {
    /// Lists the newest captures and loads their thumbnails in the background.
    pub fn open(ctx: &egui::Context, folder: PathBuf) -> Self {
        let (loader, error) = match newest(&folder, LIMIT) {
            Ok(paths) => {
                let (sender, receiver) = mpsc::channel();
                let ctx = ctx.clone();
                // Ends early when the dialog closes and drops the receiver.
                thread::spawn(move || {
                    for path in paths {
                        let image = load(&path).map(|image| {
                            let size = [image.width(), image.height()];
                            (size, thumbnail(&image, ctx.pixels_per_point()))
                        });
                        if sender.send(Loaded { path, image }).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                    drop(sender);
                    ctx.request_repaint();
                });
                (Some(receiver), None)
            }
            Err(error) => (None, Some(error)),
        };
        Self {
            folder,
            items: Vec::new(),
            loader,
            error,
        }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Some(loader) = &self.loader {
            match loader.try_recv() {
                Ok(Loaded { path, image }) => {
                    let (size, texture) = match image {
                        Ok((size, preview)) => {
                            let name = path.to_string_lossy();
                            let options = egui::TextureOptions::LINEAR;
                            (Ok(size), Some(ctx.load_texture(name, preview, options)))
                        }
                        Err(error) => (Err(error), None),
                    };
                    self.items.push(Item {
                        path,
                        size,
                        texture,
                    });
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => self.loader = None,
            }
        }
    }

    /// Returns the chosen action, and whether the dialog should close.
    pub fn show(&mut self, ctx: &egui::Context, busy: bool) -> (Option<(Action, PathBuf)>, bool) {
        self.receive(ctx);
        let mut chosen = None;
        let mut close = false;
        let response = egui::Modal::new(egui::Id::new("recent_captures")).show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            let spacing = ui.spacing().item_spacing.x;
            ui.set_width(COLUMNS as f32 * (CARD_WIDTH + spacing) + 6.0);
            ui.horizontal(|ui| {
                ui.heading("最近截圖");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button("關閉").clicked();
                    if self.loader.is_some() {
                        ui.spinner();
                    }
                });
            });
            ui.label(
                RichText::new(self.folder.to_string_lossy())
                    .small()
                    .color(colors.muted),
            );
            ui.add_space(6.0);
            if let Some(error) = &self.error {
                ui.colored_label(colors.error, error);
            } else if self.items.is_empty() {
                ui.label(if self.loader.is_some() {
                    "正在讀取…"
                } else {
                    "儲存資料夾中還沒有截圖。"
                });
            }
            let height = (ctx.content_rect().height() - 190.0).max(200.0);
            egui::ScrollArea::vertical()
                .max_height(height)
                // Otherwise it keeps the height it had before the thumbnails arrived.
                .min_scrolled_height(height)
                .show(ui, |ui| {
                    for row in self.items.chunks(COLUMNS) {
                        ui.horizontal_top(|ui| {
                            for item in row {
                                ui.push_id(&item.path, |ui| {
                                    if let Some(action) = card(ui, item, busy) {
                                        chosen = Some((action, item.path.clone()));
                                    }
                                });
                            }
                        });
                        ui.add_space(8.0);
                    }
                });
        });
        (chosen, close || response.should_close())
    }
}

fn card(ui: &mut egui::Ui, item: &Item, busy: bool) -> Option<Action> {
    let colors = Palette::for_ui(ui);
    let mut action = None;
    ui.vertical(|ui| {
        ui.set_width(CARD_WIDTH);
        ui.spacing_mut().item_spacing.y = 4.0;
        let usable = item.size.is_ok() && !busy;
        let sense = if usable {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(THUMBNAIL, sense);
        ui.painter().rect_filled(rect, 6.0, colors.canvas);
        if let Some(texture) = &item.texture {
            let size = texture.size_vec2();
            let scale = (rect.width() / size.x)
                .min(rect.height() / size.y)
                .min(1.0 / ui.ctx().pixels_per_point());
            ui.painter().image(
                texture.id(),
                egui::Rect::from_center_size(rect.center(), size * scale),
                egui::Rect::from_min_max(egui::Pos2::ZERO, egui::Pos2::new(1.0, 1.0)),
                egui::Color32::WHITE,
            );
        }
        if response.hovered() && usable {
            ui.painter().rect_stroke(
                rect,
                6.0,
                egui::Stroke::new(2.0_f32, colors.accent),
                egui::StrokeKind::Inside,
            );
        }
        if response.on_hover_text("在編輯器中開啟").clicked() {
            action = Some(Action::Edit);
        }
        let name = item.path.file_name().unwrap_or_default().to_string_lossy();
        let caption = match &item.size {
            Ok([width, height]) => {
                let time = taken_at(&name).unwrap_or_else(|| name.to_string());
                RichText::new(format!("{time}　{width} × {height}")).color(colors.muted)
            }
            Err(error) => RichText::new(error).color(colors.error),
        };
        ui.add(egui::Label::new(caption.small()).truncate())
            .on_hover_text(name);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.add_enabled_ui(usable, |ui| {
                for (label, choice) in [
                    ("編輯", Action::Edit),
                    ("複製", Action::Copy),
                    ("釘選", Action::Pin),
                ] {
                    if ui.small_button(label).clicked() {
                        action = Some(choice);
                    }
                }
            });
            if ui
                .small_button("位置")
                .on_hover_text("在檔案總管中顯示")
                .clicked()
            {
                action = Some(Action::Locate);
            }
        });
    });
    action
}

/// Whether `export::write_image` wrote the file: `capture_YYYYMMDD_HHMMSS_mmm[_n].png/jpg`.
fn stamp(name: &str) -> Option<&str> {
    let (stem, extension) = name.rsplit_once('.')?;
    let stamp = stem.strip_prefix("capture_")?;
    let mut parts = stamp.split('_');
    let digits = |part: Option<&str>, length: usize| {
        part.is_some_and(|part| {
            part.len() == length && part.bytes().all(|byte| byte.is_ascii_digit())
        })
    };
    let valid = matches!(extension.to_ascii_lowercase().as_str(), "png" | "jpg")
        && digits(parts.next(), 8)
        && digits(parts.next(), 6)
        && digits(parts.next(), 3)
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    valid.then_some(stamp)
}

/// `capture_20261230_142530_123.png` → `12/30 14:25:30`
fn taken_at(name: &str) -> Option<String> {
    let stamp = stamp(name)?;
    Some(format!(
        "{}/{} {}:{}:{}",
        &stamp[4..6],
        &stamp[6..8],
        &stamp[9..11],
        &stamp[11..13],
        &stamp[13..15]
    ))
}

/// The newest captures in `folder`, newest first. File names start with the local time,
/// so copying or restoring files does not change their order.
fn newest(folder: &Path, limit: usize) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        // Created by the first save.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("無法讀取儲存資料夾：{error}")),
    };
    let mut names = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| stamp(name).is_some())
        .collect::<Vec<_>>();
    names.sort_unstable_by(|a, b| b.cmp(a));
    names.truncate(limit);
    Ok(names.into_iter().map(|name| folder.join(name)).collect())
}

pub fn load(path: &Path) -> Result<RgbaImage, String> {
    image::open(path)
        .map(|image| image.into_rgba8())
        .map_err(|error| match error {
            image::ImageError::IoError(error) if error.kind() == std::io::ErrorKind::NotFound => {
                "檔案已不存在".into()
            }
            error => format!("無法開啟圖片：{error}"),
        })
}

fn thumbnail(image: &RgbaImage, pixels_per_point: f32) -> egui::ColorImage {
    let limit = THUMBNAIL * pixels_per_point;
    let (width, height) = image.dimensions();
    let scale = (limit.x / width as f32)
        .min(limit.y / height as f32)
        .min(1.0);
    let fit = |value: u32| ((value as f32 * scale).round() as u32).max(1);
    let small = image::imageops::thumbnail(image, fit(width), fit(height));
    egui::ColorImage::from_rgba_unmultiplied(
        [small.width() as usize, small.height() as usize],
        small.as_raw(),
    )
}

/// Opens the folder with the file selected.
pub fn locate(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    if !path.exists() {
        return Err("檔案已不存在".into());
    }
    // Explorer wants only the path quoted, not the whole argument. Windows paths cannot
    // contain quotes.
    std::process::Command::new("explorer.exe")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("無法開啟檔案總管：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::ImageFormat, export};

    #[test]
    fn lists_only_own_captures_newest_first() {
        let folder =
            std::env::temp_dir().join(format!("rust-screen-recent-{}", std::process::id()));
        assert_eq!(newest(&folder, 3), Ok(Vec::new()));
        fs::create_dir_all(folder.join("capture_20270101_000000_000.png")).unwrap();
        for name in [
            "capture_20261229_235959_999.png",
            "capture_20261230_080000_001.jpg",
            "capture_20261230_080000_001_1.jpg",
            "capture_20250101_000000_000.png",
            "capture_20261230_090000.png",
            "capture_backup.png",
            "photo.png",
            "capture_20261230_100000_000.txt",
        ] {
            fs::write(folder.join(name), "x").unwrap();
        }
        let names = |limit| {
            let paths = newest(&folder, limit).unwrap();
            let names = paths.iter().map(|path| path.file_name().unwrap());
            names
                .map(|name| name.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        let newest_three = names(3);
        assert!(newest_three[0].starts_with("capture_20261230_080000_001"));
        assert!(newest_three[1].starts_with("capture_20261230_080000_001"));
        assert_eq!(newest_three[2], "capture_20261229_235959_999.png");
        assert_eq!(names(99).len(), 4);
        // Not an image: reported instead of shown.
        assert!(load(&folder.join("capture_20250101_000000_000.png")).is_err());

        let image = RgbaImage::from_pixel(640, 200, image::Rgba([10, 20, 30, 255]));
        let saved = export::write_image(&image, &folder, ImageFormat::Png, 0).unwrap();
        let name = saved.file_name().unwrap().to_string_lossy().into_owned();
        assert!(taken_at(&name).is_some(), "{name}");
        let loaded = load(&saved).unwrap();
        assert_eq!(loaded, image);
        let small = thumbnail(&loaded, 1.0);
        assert_eq!(small.size, [212, 66]);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn caption_shows_the_local_time_from_the_file_name() {
        assert_eq!(
            taken_at("capture_20261230_142530_123_2.jpg").as_deref(),
            Some("12/30 14:25:30")
        );
        assert_eq!(taken_at("capture_2026.png"), None);
        assert_eq!(taken_at("截圖.png"), None);
    }
}
