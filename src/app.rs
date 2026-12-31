use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, RichText, Sense, Vec2};
use image::RgbaImage;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::{
    annotation_render, annotation_ui, autostart,
    canvas::{self, Canvas},
    config::{self, CaptureMode, ImageFormat, OutputSize, Settings},
    enumerate, export, fonts,
    hotkey::HotkeyService,
    ocr, pin, platform,
    recent::{self, Recent},
    scroll,
    selector::{self, SelectOptions, Selected},
    single_instance::Activation,
    theme::{self, Palette},
    tray::{self, TrayEvent, TrayService},
    update::{self, Check, UpdateService},
    watermark,
};

enum JobResult {
    Captured(Shot),
    /// An image that already exists as a file.
    Opened(Shot, PathBuf),
    Cancelled,
    Saved(PathBuf, Option<String>),
    Copied,
    Pinned,
    Recognized(ocr::Recognized),
}

struct Shot {
    /// The original pixels.
    image: RgbaImage,
    /// Prepared off the UI thread.
    preview: egui::ColorImage,
    /// The size came from a dragged area rather than a window or the whole desktop.
    dragged: bool,
    /// Desktop position of the image's top-left pixel, if it came from the screen.
    origin: Option<[i32; 2]>,
    /// DPI of the monitor the image came from.
    dpi: u32,
    /// Something the user should know about this image.
    note: Option<String>,
}

#[derive(Clone)]
enum PendingAction {
    Capture(Option<usize>),
    Open(PathBuf),
    Exit,
}

pub struct ScreenApp {
    window: usize,
    activation: Arc<Activation>,
    settings: Settings,
    /// The settings file could not be loaded or backed up, so saving must not replace it.
    settings_need_backup: bool,
    shortcut_input: String,
    active_shortcut: Option<String>,
    output_input: String,
    hotkeys: HotkeyService,
    tray: Option<TrayService>,
    hidden_in_tray: Arc<AtomicBool>,
    quitting: bool,
    canvas: Option<Canvas>,
    job: Option<Receiver<Result<JobResult, String>>>,
    status: String,
    is_error: bool,
    settings_changed: Option<Instant>,
    annotation_font: ab_glyph::FontArc,
    pending_action: Option<PendingAction>,
    after_save: Option<PendingAction>,
    /// `Shot::note` of the open capture, shown until it is saved.
    capture_note: Option<String>,
    logo: egui::TextureHandle,
    show_about: bool,
    updates: UpdateService,
    show_update: bool,
    recent: Option<Recent>,
    /// Text found in the open image, while its dialog is open.
    recognized: Option<ocr::Recognized>,
    autostart: Result<autostart::State, String>,
}

const WEBSITE_URL: &str = "https://rust-screen.fujin365.cc/";
const GITHUB_URL: &str = "https://github.com/showdong7/rust-screen";

/// Header logo height in points, next to the 23 pt "RUST SCREEN" title.
const LOGO_SIZE: f32 = 32.0;
/// The 256 px icon is pre-shrunk to this size: egui has no mipmaps, so drawing the
/// original at 32 pt would alias. 64 px stays sharp up to 200 % display scaling.
const LOGO_TEXTURE_PX: u32 = 64;

/// The Cargo version as the About dialog and the website write it: "V0.11.0 beta".
fn display_version(version: &str) -> String {
    format!("V{}", version.replacen('-', " ", 1))
}

fn new_version_label(version: &str, colors: Palette) -> RichText {
    RichText::new(format!("有新版本 {}", display_version(version)))
        .strong()
        .color(colors.accent)
}

fn load_logo(ctx: &egui::Context) -> egui::TextureHandle {
    let icon = image::load_from_memory(include_bytes!("../assets/rust-screen.png"))
        .expect("the bundled application icon must be a valid PNG")
        .to_rgba8();
    let icon = image::imageops::resize(
        &icon,
        LOGO_TEXTURE_PX,
        LOGO_TEXTURE_PX,
        image::imageops::FilterType::Lanczos3,
    );
    let size = [icon.width() as usize, icon.height() as usize];
    ctx.load_texture(
        "rust-screen-logo",
        egui::ColorImage::from_rgba_unmultiplied(size, icon.as_raw()),
        egui::TextureOptions::LINEAR,
    )
}

impl ScreenApp {
    /// `start_in_tray` keeps the window hidden, unless there is a problem to report.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        activation: Arc<Activation>,
        start_in_tray: bool,
    ) -> Self {
        configure_style(&cc.egui_ctx);
        let mut settings_need_backup = false;
        let (settings, error) = match config::load() {
            Ok(settings) => (settings, None),
            Err(error) => {
                // The defaults used now are saved over this file sooner or later.
                let error = match config::back_up() {
                    Ok(Some(backup)) => format!(
                        "{error}；目前使用預設值，原設定已備份至 {}",
                        backup.display()
                    ),
                    Ok(None) => error,
                    Err(backup_error) => {
                        settings_need_backup = true;
                        format!("{error}；目前使用預設值。{backup_error}，因此不會覆寫原設定檔")
                    }
                };
                (Settings::default(), Some(error))
            }
        };
        theme::apply(&cc.egui_ctx, settings.theme);
        let window = match cc.window_handle().expect("native window handle").as_raw() {
            RawWindowHandle::Win32(handle) => handle.hwnd.get() as usize,
            _ => unreachable!("Windows build requires a Win32 window"),
        };
        let hidden_in_tray = Arc::new(AtomicBool::new(false));
        let hotkeys = HotkeyService::new(cc.egui_ctx.clone(), window, hidden_in_tray.clone());
        let registration = hotkeys.register(&settings.shortcut);
        let active_shortcut = registration
            .as_ref()
            .ok()
            .map(|_| settings.shortcut.clone());
        let error = error.or_else(|| registration.err());
        let (tray, tray_error) =
            match TrayService::new(cc.egui_ctx.clone(), window, hidden_in_tray.clone()) {
                Ok(tray) => (Some(tray), None),
                Err(error) => (None, Some(format!("{error}；關閉視窗將直接退出程式"))),
            };
        let error = match (error, tray_error) {
            (Some(first), Some(second)) => Some(format!("{first}；{second}")),
            (first, second) => first.or(second),
        };
        if start_in_tray && tray.is_some() && error.is_none() {
            hidden_in_tray.store(true, Ordering::Release);
            autostart::keep_hidden(window, hidden_in_tray.clone());
        }
        activation.bind(cc.egui_ctx.clone(), window, hidden_in_tray.clone());
        let updates = {
            let tray = tray.as_ref().map(TrayService::window);
            let hidden = hidden_in_tray.clone();
            UpdateService::new(
                cc.egui_ctx.clone(),
                settings.check_updates,
                move |release| {
                    // A capture hides the window without setting `hidden`: a notification
                    // must not end up in the image. An open window shows a button instead.
                    let away = hidden.load(Ordering::Acquire) || platform::is_minimized(window);
                    let title = format!("有新版本 {}", display_version(&release.version));
                    tray.is_some_and(|tray| {
                        away && tray::notify(tray, &title, "建議更新 Rust Screen，點一下查看內容。")
                    })
                },
            )
        };
        Self {
            window,
            activation,
            shortcut_input: settings.shortcut.clone(),
            output_input: settings.output_dir.to_string_lossy().into_owned(),
            settings,
            settings_need_backup,
            active_shortcut,
            hotkeys,
            tray,
            hidden_in_tray,
            quitting: false,
            canvas: None,
            job: None,
            status: error
                .clone()
                .unwrap_or_else(|| "準備就緒，按快捷鍵開始截圖".into()),
            is_error: error.is_some(),
            settings_changed: None,
            annotation_font: annotation_render::load_font(),
            pending_action: None,
            after_save: None,
            capture_note: None,
            logo: load_logo(&cc.egui_ctx),
            show_about: false,
            updates,
            show_update: false,
            recent: None,
            recognized: None,
            autostart: autostart::state(),
        }
    }

    fn message(&mut self, text: impl Into<String>, error: bool) {
        self.status = text.into();
        self.is_error = error;
    }

    fn editing(&self) -> bool {
        self.canvas.as_ref().is_some_and(|canvas| canvas.editing)
    }

    fn hide_to_tray(&mut self) {
        if self.tray.is_none() || self.quitting {
            return;
        }
        self.persist();
        self.hidden_in_tray.store(true, Ordering::Release);
        platform::hide_window(self.window);
    }

    fn request_exit(&mut self, ctx: &egui::Context) {
        if let Some(canvas) = &mut self.canvas {
            canvas.annotations.finish_gesture();
        }
        if self.unsaved_annotations() {
            self.pending_action = Some(PendingAction::Exit);
            platform::restore_window(self.window, true);
            return;
        }
        self.quitting = true;
        self.hidden_in_tray.store(false, Ordering::Release);
        if self.job.is_some() {
            self.message("正在完成目前作業，完成後退出程式…", false);
        }
        ctx.request_repaint();
    }

    fn save_settings(&mut self) -> Result<(), String> {
        if self.settings_need_backup {
            config::back_up().map_err(|error| format!("設定未儲存，以保留原設定檔。{error}"))?;
            self.settings_need_backup = false;
        }
        config::save(&self.settings)
    }

    fn persist(&mut self) {
        self.settings_changed = None;
        if let Err(error) = self.save_settings() {
            self.message(error, true);
        }
    }

    fn unsaved_annotations(&self) -> bool {
        self.canvas.as_ref().is_some_and(|canvas| {
            canvas.never_saved
                || canvas.annotations.dirty()
                || (canvas.editing && canvas.crop != canvas.annotations.document.view)
        })
    }

    fn perform_action(&mut self, ctx: &egui::Context, action: PendingAction) {
        match action {
            PendingAction::Capture(target) => self.capture(ctx, target),
            PendingAction::Open(path) => self.open_file(ctx, path),
            PendingAction::Exit => self.request_exit(ctx),
        }
    }

    fn about_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        let (mut close, mut show_update) = (false, false);
        let response = egui::Modal::new(egui::Id::new("about")).show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            ui.set_width(340.0);
            ui.horizontal(|ui| {
                ui.add(egui::Image::new((self.logo.id(), Vec2::splat(LOGO_SIZE))));
                ui.label(
                    RichText::new("RUST SCREEN")
                        .size(20.0)
                        .strong()
                        .color(colors.accent),
                );
            });
            ui.label(RichText::new("螢幕截圖工具").color(colors.muted));
            ui.add_space(10.0);
            egui::Grid::new("about_info")
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("版本").strong());
                    ui.label(display_version(env!("CARGO_PKG_VERSION")));
                    ui.end_row();
                    ui.label(RichText::new("官網").strong());
                    ui.hyperlink_to(WEBSITE_URL, WEBSITE_URL);
                    ui.end_row();
                    ui.label(RichText::new("GitHub").strong());
                    ui.hyperlink_to(GITHUB_URL, GITHUB_URL);
                    ui.end_row();
                });
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            show_update = self.update_status(ui);
            ui.add_space(12.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui.button("關閉").clicked();
            });
        });
        if close || show_update || response.should_close() {
            self.show_about = false;
        }
        if show_update {
            self.open_update();
        }
    }

    /// The update controls of the About dialog. Returns whether to show the newer version.
    fn update_status(&mut self, ui: &mut egui::Ui) -> bool {
        let colors = Palette::for_ui(ui);
        let mut show = false;
        ui.horizontal(|ui| {
            let check = self.updates.check();
            if check == Check::Running {
                ui.spinner();
                ui.label("正在檢查更新…");
                return;
            }
            if ui.button("檢查更新").clicked() {
                self.updates.check_now();
            }
            if let Check::Failed(error) = check {
                ui.add(egui::Label::new(RichText::new(error).color(colors.error)).wrap());
            } else if let Some(release) = self.updates.newer() {
                show = ui
                    .button(new_version_label(&release.version, colors))
                    .clicked();
            } else if check == Check::Finished {
                ui.label("已是最新版本");
            }
        });
        if ui
            .checkbox(&mut self.settings.check_updates, "自動檢查更新")
            .changed()
        {
            self.settings_changed = Some(Instant::now());
            self.updates.set_enabled(self.settings.check_updates);
        }
        ui.label(
            RichText::new("每天連線到官網一次，只讀取版本資訊，不會傳送截圖或個人資料。")
                .small()
                .color(colors.muted),
        );
        show
    }

    fn open_update(&mut self) {
        if let Some(release) = self.updates.newer() {
            self.updates.seen(&release.version);
            self.show_update = true;
        }
    }

    fn update_dialog(&mut self, ctx: &egui::Context) {
        if !self.show_update {
            return;
        }
        let Some(release) = self.updates.newer() else {
            self.show_update = false;
            return;
        };
        let (mut download, mut locate, mut skip, mut close) = (false, false, false, false);
        let response = egui::Modal::new(egui::Id::new("update")).show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            ui.set_width(460.0);
            ui.heading("有新版本，建議更新");
            ui.add_space(6.0);
            egui::Grid::new("update_versions")
                .num_columns(2)
                .spacing([14.0, 8.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("目前版本").strong());
                    ui.label(display_version(env!("CARGO_PKG_VERSION")));
                    ui.end_row();
                    ui.label(RichText::new("最新版本").strong());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(display_version(&release.version))
                                .strong()
                                .color(colors.accent),
                        );
                        ui.label(RichText::new(&release.date).color(colors.muted));
                    });
                    ui.end_row();
                });
            if !release.notes.is_empty() {
                ui.add_space(8.0);
                ui.label(RichText::new("更新內容").strong());
                let height = (ctx.content_rect().height() - 420.0).clamp(80.0, 260.0);
                egui::ScrollArea::vertical()
                    .max_height(height)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for note in &release.notes {
                            ui.horizontal_top(|ui| {
                                ui.label("•");
                                ui.add(egui::Label::new(note).wrap());
                            });
                        }
                    });
            }
            ui.add_space(8.0);
            ui.label(RichText::new("更新方式").strong());
            ui.label("1. 按「前往下載」，在官網下載 rust-screen.zip 並解壓縮。");
            ui.label("2. 按「退出程式」結束 Rust Screen，再用新的 rust-screen.exe 取代舊檔。");
            ui.label("3. 重新開啟程式。設定與截圖都會保留。");
            ui.label(
                RichText::new("有使用 MCP 伺服器時，請一併更新 rust-screen-mcp.exe。")
                    .small()
                    .color(colors.muted),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                skip = ui
                    .button("略過此版本")
                    .on_hover_text("不再提醒這個版本；之後的版本仍會通知。")
                    .clicked();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    download = ui
                        .button(RichText::new("前往下載").color(colors.accent))
                        .on_hover_text(update::DOWNLOAD_URL)
                        .clicked();
                    locate = ui
                        .button("開啟程式資料夾")
                        .on_hover_text("在檔案總管中顯示目前的 rust-screen.exe")
                        .clicked();
                    close = ui.button("稍後").clicked();
                });
            });
        });
        if download {
            ctx.open_url(egui::OpenUrl::new_tab(update::DOWNLOAD_URL));
        }
        if locate {
            let result = std::env::current_exe()
                .map_err(|error| format!("無法取得程式位置：{error}"))
                .and_then(|exe| recent::locate(&exe));
            if let Err(error) = result {
                self.message(error, true);
            }
        }
        if skip {
            self.updates.skip(&release.version);
        }
        if skip || close || response.should_close() {
            self.show_update = false;
        }
    }

    fn unsaved_dialog(&mut self, ctx: &egui::Context) {
        let Some(action) = self.pending_action.clone() else {
            return;
        };
        let mut choice = 0;
        let never_saved = self
            .canvas
            .as_ref()
            .is_some_and(|canvas| canvas.never_saved);
        let response = egui::Modal::new(egui::Id::new("unsaved_annotations")).show(ctx, |ui| {
            if never_saved {
                ui.heading("這張截圖尚未儲存");
                ui.label("要先儲存目前圖片，再繼續操作嗎？捨棄後將無法復原。");
            } else {
                ui.heading("尚有未儲存的標註或裁切");
                ui.label("要先另存目前圖片，再繼續操作嗎？");
            }
            if self.is_error {
                ui.colored_label(ui.visuals().error_fg_color, &self.status);
            }
            ui.add_enabled_ui(self.job.is_none(), |ui| {
                ui.horizontal(|ui| {
                    if ui
                        .button(match action {
                            PendingAction::Exit => "儲存並退出",
                            _ => "儲存後繼續",
                        })
                        .clicked()
                    {
                        choice = 1;
                    }
                    if ui
                        .button(match action {
                            PendingAction::Exit => "捨棄並退出",
                            _ => "捨棄並繼續",
                        })
                        .clicked()
                    {
                        choice = 2;
                    }
                    if ui.button("返回編輯").clicked() {
                        choice = 3;
                    }
                })
            });
        });
        if choice == 0 && response.should_close() {
            choice = 3;
        }
        match choice {
            1 => {
                self.pending_action = None;
                self.save_capture(ctx);
                if self.job.is_some() {
                    self.after_save = Some(action);
                } else {
                    self.pending_action = Some(action);
                }
            }
            2 => {
                self.pending_action = None;
                self.canvas = None;
                self.perform_action(ctx, action);
            }
            3 => {
                self.pending_action = None;
            }
            _ => {}
        }
    }

    fn copy_capture(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(canvas) = &mut self.canvas else {
            return;
        };
        canvas.annotations.finish_text();
        let image = Arc::clone(&canvas.image);
        let document = canvas.annotations.document.clone();
        let font = self.annotation_font.clone();
        let watermark = self.settings.watermark.clone();
        let options = self.settings.export.sanitized();
        let dpi = canvas.dpi;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message("正在合成並複製圖片…", false);
        let ctx = ctx.clone();
        thread::spawn(move || {
            // The clipboard gets the same output size as saved files: pasting into
            // mail or documents is the main reason to shrink.
            let result = annotation_render::compose(&image, &document.items, &font, document.view)
                .map(|image| export::resize(image, &options, dpi))
                .and_then(|image| watermark::stamp(image, &watermark, &font))
                .and_then(|image| export::copy_image(&image))
                .map(|()| JobResult::Copied);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    /// Reads the text in the current image as it looks now, so masked areas stay masked.
    fn recognize_text(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(canvas) = &mut self.canvas else {
            return;
        };
        canvas.annotations.finish_text();
        let image = Arc::clone(&canvas.image);
        let document = canvas.annotations.document.clone();
        let font = self.annotation_font.clone();
        let language = self.settings.ocr_language.clone();
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message("正在辨識文字…", false);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = annotation_render::compose(&image, &document.items, &font, document.view)
                .and_then(|image| ocr::recognize(&image, &language))
                .map(JobResult::Recognized);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn recognized_dialog(&mut self, ctx: &egui::Context) {
        let busy = self.job.is_some();
        let Some(result) = &mut self.recognized else {
            return;
        };
        let (mut copy, mut close, mut language) = (false, false, None);
        let response = egui::Modal::new(egui::Id::new("recognized_text")).show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            ui.set_width(560.0);
            ui.horizontal(|ui| {
                ui.heading("擷取到的文字");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_enabled_ui(!busy, |ui| {
                        let name = |tag: &str| {
                            let mut languages = result.languages.iter();
                            languages
                                .find(|language| language.tag == tag)
                                .map_or(tag, |language| &language.name)
                                .to_owned()
                        };
                        egui::ComboBox::from_id_salt("ocr_language")
                            .selected_text(name(&result.language))
                            .width(170.0)
                            .show_ui(ui, |ui| {
                                for choice in &result.languages {
                                    let selected = choice.tag == result.language;
                                    if ui.selectable_label(selected, &choice.name).clicked()
                                        && !selected
                                    {
                                        language = Some(choice.tag.clone());
                                    }
                                }
                            });
                        ui.label("語言");
                    });
                    if busy {
                        ui.spinner();
                    }
                });
            });
            ui.add_space(6.0);
            let height = (ctx.content_rect().height() - 260.0).clamp(160.0, 420.0);
            egui::ScrollArea::vertical()
                .max_height(height)
                .min_scrolled_height(height)
                .show(ui, |ui| {
                    ui.add_enabled(
                        !busy,
                        egui::TextEdit::multiline(&mut result.text)
                            .hint_text("沒有找到文字，可改選其他語言再試一次。")
                            .desired_rows(8)
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.label(
                RichText::new(
                    "由 Windows 內建功能在本機辨識，圖片不會上傳。結果可能有誤，可直接修改。",
                )
                .small()
                .color(colors.muted),
            );
            ui.add_space(8.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui.button("關閉").clicked();
                copy = ui
                    .add_enabled(
                        !busy && !result.text.is_empty(),
                        egui::Button::new(RichText::new("全部複製").color(colors.accent)),
                    )
                    .clicked();
            });
        });
        close |= response.should_close();
        if copy {
            ctx.copy_text(result.text.clone());
        }
        if copy || close {
            self.recognized = None;
        }
        if copy {
            self.message("文字已複製到剪貼簿", false);
        }
        if let Some(language) = language {
            self.settings.ocr_language = language;
            self.settings_changed = Some(Instant::now());
            self.recognize_text(ctx);
        }
    }

    /// Opens the current image (with annotations, without the watermark) in a pin.
    fn pin_capture(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(canvas) = &mut self.canvas else {
            return;
        };
        canvas.annotations.finish_text();
        let image = Arc::clone(&canvas.image);
        let document = canvas.annotations.document.clone();
        // Where the visible (cropped) image was on the desktop when it was captured.
        let at = canvas.origin.map(|[x, y]| {
            [
                x.saturating_add(document.view.x as i32),
                y.saturating_add(document.view.y as i32),
            ]
        });
        let font = self.annotation_font.clone();
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message("正在釘選到桌面…", false);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let repaint = ctx.clone();
            let result = annotation_render::compose(&image, &document.items, &font, document.view)
                .and_then(|image| {
                    pin::open(image.into_owned(), at, move || repaint.request_repaint())
                })
                .map(|_| JobResult::Pinned);
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    /// Whether the open image can be replaced now. Asks about unsaved changes first and
    /// continues with `action` afterwards.
    fn can_replace_image(&mut self, action: PendingAction) -> bool {
        if self.job.is_some() || self.quitting || self.pending_action.is_some() {
            return false;
        }
        self.recent = None;
        self.recognized = None;
        if let Some(canvas) = &mut self.canvas {
            canvas.annotations.finish_gesture();
        }
        if self.unsaved_annotations() {
            self.pending_action = Some(action);
            platform::restore_window(self.window, true);
            return false;
        }
        if self.editing() {
            self.message("請先儲存或取消目前的選取範圍", false);
            return false;
        }
        true
    }

    /// Opens a saved capture in the editor.
    fn open_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        if !self.can_replace_image(PendingAction::Open(path.clone())) {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message("正在開啟圖片…", false);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = recent::load(&path).map(|image| {
                let shot = Shot {
                    preview: canvas::preview_image(&image),
                    image,
                    dragged: false,
                    origin: None,
                    // Already saved at its output size.
                    dpi: export::BASE_DPI,
                    note: None,
                };
                JobResult::Opened(shot, path)
            });
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn open_recent(&mut self, ctx: &egui::Context) {
        let folder = self.output_input.trim();
        if folder.is_empty() {
            self.message("請先輸入儲存資料夾", true);
            return;
        }
        self.recent = Some(Recent::open(ctx, PathBuf::from(folder)));
    }

    fn recent_dialog(&mut self, ctx: &egui::Context) {
        let busy = self.job.is_some() || self.quitting;
        let Some(dialog) = &mut self.recent else {
            return;
        };
        let (chosen, close) = dialog.show(ctx, busy);
        if close {
            self.recent = None;
        }
        let Some((action, path)) = chosen else {
            return;
        };
        match action {
            recent::Action::Edit => self.open_file(ctx, path),
            recent::Action::Locate => {
                if let Err(error) = recent::locate(&path) {
                    self.message(error, true);
                }
            }
            recent::Action::Copy | recent::Action::Pin => {
                let (sender, receiver) = mpsc::channel();
                self.job = Some(receiver);
                self.recent = None;
                self.message("正在讀取圖片…", false);
                let ctx = ctx.clone();
                thread::spawn(move || {
                    let repaint = ctx.clone();
                    let result = recent::load(&path).and_then(|image| {
                        if action == recent::Action::Copy {
                            return export::copy_image(&image).map(|()| JobResult::Copied);
                        }
                        pin::open(image, None, move || repaint.request_repaint())
                            .map(|_| JobResult::Pinned)
                    });
                    let _ = sender.send(result);
                    ctx.request_repaint();
                });
            }
        }
    }

    fn capture(&mut self, ctx: &egui::Context, target: Option<usize>) {
        if !self.can_replace_image(PendingAction::Capture(target)) {
            return;
        }
        let mode = self.settings.mode;
        let fixed = self
            .settings
            .fixed_size
            .then_some([self.settings.crop_width, self.settings.crop_height]);
        let uncovered = self.settings.uncovered_windows;
        let delay = self.settings.delay_ms;
        let target = target.filter(|target| *target != self.window);
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message("正在擷取畫面…", false);
        // Native restoration works even when a hidden winit window no longer receives paints.
        platform::hide_window(self.window);
        let window = self.window;
        let ctx = ctx.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(delay));
            platform::enable_dpi_awareness();
            let result = (|| {
                let mut dragged = false;
                let mut note = None;
                let (area, image) = match mode {
                    CaptureMode::Region => {
                        let bounds = platform::desktop_bounds()?;
                        let options = SelectOptions {
                            fixed,
                            windows: enumerate::selectable_windows(),
                            stop: None,
                        };
                        // The selector draws straight from the native capture bitmap and
                        // converts only the selected pixels.
                        let Some(Selected {
                            area,
                            image,
                            window,
                        }) = selector::select(platform::capture_bitmap(bounds)?, bounds, options)?
                        else {
                            return Ok(JobResult::Cancelled);
                        };
                        dragged = window.is_none();
                        // The frozen screenshot already shows a window that nothing covers.
                        match window.filter(|_| uncovered).map(|window| {
                            let covered = enumerate::frame_bounds(window)
                                .is_some_and(|frame| enumerate::is_covered(window, frame));
                            (window, covered)
                        }) {
                            Some((window, true)) => {
                                let shot = platform::capture_window(window, true)?;
                                note = shot.warning;
                                (shot.area, shot.image)
                            }
                            _ => (area, image),
                        }
                    }
                    CaptureMode::Desktop => {
                        let bounds = platform::desktop_bounds()?;
                        (bounds, platform::capture(bounds)?)
                    }
                    CaptureMode::Scroll => {
                        let bounds = platform::desktop_bounds()?;
                        let options = SelectOptions {
                            windows: enumerate::selectable_windows(),
                            ..SelectOptions::default()
                        };
                        let Some(selected) =
                            selector::select(platform::capture_bitmap(bounds)?, bounds, options)?
                        else {
                            return Ok(JobResult::Cancelled);
                        };
                        let result = scroll::capture(selected.area, selected.window)?;
                        note = result.note;
                        (selected.area, result.image)
                    }
                    CaptureMode::Window => {
                        let window = target.unwrap_or_else(platform::foreground_window);
                        let shot = platform::capture_window(window, uncovered)?;
                        note = shot.warning;
                        (shot.area, shot.image)
                    }
                };
                let preview = canvas::preview_image(&image);
                let dpi = enumerate::monitors()
                    .map(|monitors| enumerate::dpi_for(&monitors, area))
                    .unwrap_or(export::BASE_DPI);
                Ok(JobResult::Captured(Shot {
                    image,
                    preview,
                    dragged,
                    origin: Some([area.x, area.y]),
                    dpi,
                    note,
                }))
            })();
            let _ = sender.send(result);
            platform::restore_window(window, true);
            ctx.request_repaint();
        });
    }

    fn save_capture(&mut self, ctx: &egui::Context) {
        if self.job.is_some() {
            return;
        }
        let Some(canvas) = &mut self.canvas else {
            return;
        };
        canvas.annotations.finish_text();
        if canvas.editing {
            let before = canvas.annotations.document.clone();
            canvas.annotations.document.view = canvas.crop;
            canvas.annotations.commit(before);
            canvas.editing = false;
            canvas.drag = None;
        }
        let image = Arc::clone(&canvas.image);
        let document = canvas.annotations.document.clone();
        let font = self.annotation_font.clone();
        let output_dir = PathBuf::from(self.output_input.trim());
        if self.output_input.trim().is_empty() {
            self.message("請先輸入儲存資料夾", true);
            return;
        }
        let auto_copy = self.settings.auto_copy;
        let watermark = self.settings.watermark.clone();
        let options = self.settings.export.sanitized();
        let dpi = canvas.dpi;
        let (sender, receiver) = mpsc::channel();
        self.job = Some(receiver);
        self.message(format!("正在儲存 {}…", options.format.label()), false);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = (|| {
                let image =
                    annotation_render::compose(&image, &document.items, &font, document.view)?;
                // Scale before the watermark so its font size stays in output pixels.
                let image = export::resize(image, &options, dpi);
                let image = watermark::stamp(image, &watermark, &font)?;
                let (path, warning) = export::save_as(
                    &image,
                    &output_dir,
                    auto_copy,
                    options.format,
                    options.jpeg_quality,
                )?;
                Ok(JobResult::Saved(path, warning))
            })();
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn check_job(&mut self, ctx: &egui::Context) {
        let result = match self.job.as_ref().map(Receiver::try_recv) {
            Some(Ok(result)) => result,
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                Err("背景作業意外停止，請再試一次".into())
            }
            _ => return,
        };
        self.job = None;
        match result {
            Ok(JobResult::Captured(shot)) => {
                let Shot {
                    image,
                    preview,
                    dragged,
                    origin,
                    dpi,
                    note,
                } = shot;
                self.capture_note = note;
                if dragged && !self.settings.fixed_size {
                    self.settings.crop_width = image.width();
                    self.settings.crop_height = image.height();
                    self.settings_changed = Some(Instant::now());
                }
                let mut canvas = Canvas::new(ctx, image, preview, &self.settings);
                canvas.origin = origin;
                canvas.dpi = dpi;
                if self.settings.edit_before_save {
                    // Nothing reaches the disk or clipboard until the user saves, so
                    // sensitive areas can be masked before any copy exists.
                    canvas.never_saved = true;
                    let view = canvas.annotations.document.view;
                    self.canvas = Some(canvas);
                    self.message(
                        format!(
                            "已擷取 {} × {} px，尚未儲存：可標註、馬賽克或模糊後按「儲存 {}」（Ctrl+S）{}",
                            view.width,
                            view.height,
                            self.settings.export.format.label(),
                            self.capture_note
                                .as_ref()
                                .map(|note| format!("。{note}"))
                                .unwrap_or_default()
                        ),
                        self.capture_note.is_some(),
                    );
                } else {
                    self.canvas = Some(canvas);
                    self.save_capture(ctx);
                }
            }
            Ok(JobResult::Opened(shot, path)) => {
                let mut canvas = Canvas::new(ctx, shot.image, shot.preview, &self.settings);
                canvas.dpi = shot.dpi;
                self.capture_note = None;
                self.canvas = Some(canvas);
                self.message(
                    format!("已開啟 {}；修改後會另存新檔，不會覆寫原檔", path.display()),
                    false,
                );
            }
            Ok(JobResult::Cancelled) => self.message("已取消螢幕選取", false),
            Ok(JobResult::Saved(path, warning)) => {
                if let Some(canvas) = &mut self.canvas {
                    canvas.annotations.saved();
                    canvas.never_saved = false;
                }
                let note = self.capture_note.take();
                if let Some(warning) = warning {
                    self.message(
                        format!("已儲存 {}；剪貼簿失敗：{warning}", path.display()),
                        true,
                    );
                } else if let Some(note) = note {
                    self.message(format!("已儲存 {}。{note}", path.display()), true);
                } else {
                    self.message(
                        format!(
                            "已儲存 {}{}",
                            path.display(),
                            if self.settings.auto_copy {
                                "，並複製到剪貼簿"
                            } else {
                                ""
                            }
                        ),
                        false,
                    );
                }
                if let Some(action) = self.after_save.take() {
                    self.perform_action(ctx, action);
                }
            }
            Ok(JobResult::Copied) => self.message("圖片（含標註）已複製到剪貼簿", false),
            Ok(JobResult::Pinned) => self.message(
                "已釘選到桌面：拖曳移動、滾輪縮放、Ctrl+滾輪調整透明度；雙擊或 Esc 關閉，右鍵開啟選單",
                false,
            ),
            Ok(JobResult::Recognized(result)) => {
                self.message("文字辨識完成", false);
                self.recognized = Some(result);
            }
            Err(error) => {
                self.recognized = None;
                self.pending_action = self.after_save.take();
                self.message(error, true);
            }
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let colors = Palette::for_ui(ui);
        let busy = self.job.is_some();
        let editing = self.editing();
        ui.add_space(10.0);
        section(ui, "01", "截圖模式");
        ui.add_space(8.0);
        for mode in [
            CaptureMode::Region,
            CaptureMode::Desktop,
            CaptureMode::Window,
            CaptureMode::Scroll,
        ] {
            ui.add_enabled_ui(!busy && !editing, |ui| {
                if ui
                    .selectable_value(&mut self.settings.mode, mode, mode.label())
                    .changed()
                {
                    self.settings_changed = Some(Instant::now());
                }
            });
        }
        ui.add_space(10.0);
        let hint = match self.settings.mode {
            CaptureMode::Region if self.settings.edit_before_save => {
                "點一下視窗，或拖曳選取範圍，放開後進入編輯；Esc 或右鍵取消。"
            }
            CaptureMode::Region => "點一下視窗，或拖曳選取範圍，放開即儲存；Esc 或右鍵取消。",
            CaptureMode::Desktop => "擷取所有螢幕，保留原始像素。",
            CaptureMode::Scroll => {
                "選取要捲動的範圍（可點一下視窗），程式會自動往下捲，接成一張長圖。按 Esc 或移動滑鼠可提前停止。"
            }
            CaptureMode::Window => "快捷鍵擷取目前前景視窗；按鈕則擷取本程式隱藏後的前景視窗。",
        };
        ui.label(RichText::new(hint).small().color(colors.muted));
        if matches!(
            self.settings.mode,
            CaptureMode::Region | CaptureMode::Window
        ) {
            ui.add_enabled_ui(!busy && !editing, |ui| {
                if ui
                    .checkbox(&mut self.settings.uncovered_windows, "視窗截圖排除遮擋物")
                    .on_hover_text(
                        "視窗被其他程式遮住時，改由視窗自行繪製內容，不拍到遮擋物。\n少數程式不支援，會自動改拍螢幕上的畫面。",
                    )
                    .changed()
                {
                    self.settings_changed = Some(Instant::now());
                }
            });
        }
        if self.settings.mode == CaptureMode::Region {
            ui.add_enabled_ui(!busy && !editing, |ui| {
                let mut changed = ui
                    .checkbox(&mut self.settings.fixed_size, "固定截圖尺寸")
                    .changed();
                ui.add_enabled_ui(self.settings.fixed_size, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("寬");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.settings.crop_width)
                                    .range(1..=32768)
                                    .suffix(" px"),
                            )
                            .changed();
                        ui.label("高");
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut self.settings.crop_height)
                                    .range(1..=32768)
                                    .suffix(" px"),
                            )
                            .changed();
                    });
                });
                if changed {
                    self.settings_changed = Some(Instant::now());
                }
            });
        }
        ui.add_space(12.0);
        if ui
            .add_enabled(
                !busy && !editing,
                egui::Button::new(RichText::new("開始截圖").strong().color(colors.button_text))
                    .fill(colors.accent)
                    .min_size(Vec2::new(ui.available_width(), 42.0)),
            )
            .clicked()
        {
            self.capture(ctx, None);
        }
        ui.add_space(22.0);
        section(ui, "02", "全域快捷鍵");
        ui.add_space(8.0);
        ui.label("可在其他程式或最小化時使用");
        ui.add(
            egui::TextEdit::singleline(&mut self.shortcut_input)
                .hint_text("Ctrl+Shift+S")
                .desired_width(f32::INFINITY),
        );
        if ui.button("套用快捷鍵").clicked() {
            match self.hotkeys.register(&self.shortcut_input) {
                Ok(()) => {
                    self.settings.shortcut = self.shortcut_input.trim().to_string();
                    self.active_shortcut = Some(self.settings.shortcut.clone());
                    self.message(format!("快捷鍵已啟用：{}", self.settings.shortcut), false);
                    self.persist();
                }
                Err(error) => self.message(error, true),
            }
        }
        ui.label(
            RichText::new(format!(
                "目前：{}",
                self.active_shortcut.as_deref().unwrap_or("未啟用")
            ))
            .small()
            .color(if self.active_shortcut.is_some() {
                colors.accent
            } else {
                colors.error
            }),
        );
        ui.label(
            RichText::new("支援 Ctrl / Shift / Alt / Win + 字母、數字、F1～F24、PrintScreen")
                .small()
                .color(colors.muted),
        );

        ui.add_space(22.0);
        section(ui, "03", "儲存與選項");
        ui.add_space(8.0);
        ui.label("圖片儲存資料夾");
        if ui
            .add(egui::TextEdit::singleline(&mut self.output_input).desired_width(f32::INFINITY))
            .changed()
            && !self.output_input.trim().is_empty()
        {
            self.settings.output_dir = PathBuf::from(self.output_input.trim());
            self.settings_changed = Some(Instant::now());
        }
        ui.horizontal(|ui| {
            if ui.button("開啟資料夾").clicked() {
                self.open_output();
            }
            if ui.button("儲存設定").clicked() {
                self.message("設定已儲存", false);
                self.persist();
            }
        });
        if ui
            .checkbox(&mut self.settings.auto_copy, "儲存時複製到剪貼簿")
            .changed()
        {
            self.settings_changed = Some(Instant::now());
        }
        if ui
            .checkbox(
                &mut self.settings.edit_before_save,
                "擷取後先編輯，按儲存才存檔",
            )
            .changed()
        {
            self.settings_changed = Some(Instant::now());
        }
        ui.label(
            RichText::new("可先遮蔽敏感資訊；儲存前不會寫入硬碟或剪貼簿。")
                .small()
                .color(colors.muted),
        );
        ui.horizontal(|ui| {
            ui.label("擷取延遲");
            if ui
                .add(
                    egui::DragValue::new(&mut self.settings.delay_ms)
                        .range(200..=10000)
                        .speed(50)
                        .suffix(" ms"),
                )
                .changed()
            {
                self.settings_changed = Some(Instant::now());
            }
        });
        ui.label(
            RichText::new("擷取前會暫時隱藏本程式，避免拍到操作介面。")
                .small()
                .color(colors.muted),
        );
        self.autostart_control(ui);

        ui.add_space(22.0);
        section(ui, "04", "輸出尺寸與格式");
        ui.add_space(8.0);
        if self.export_controls(ui) {
            self.settings_changed = Some(Instant::now());
        }

        ui.add_space(22.0);
        section(ui, "05", "浮水印");
        ui.add_space(8.0);
        if self.watermark_controls(ui) {
            self.settings_changed = Some(Instant::now());
        }
        ui.add_space(16.0);
        ui.separator();
        ui.label(
            RichText::new("WINDOWS 10 / 11   ·   PNG / JPEG")
                .small()
                .color(colors.muted),
        );
    }

    fn autostart_control(&mut self, ui: &mut egui::Ui) {
        use autostart::State;
        let colors = Palette::for_ui(ui);
        // Task Manager or another copy may have changed it in the meantime.
        if ui.input(|input| input.events.contains(&egui::Event::WindowFocused(true))) {
            self.autostart = autostart::state();
        }
        let mut enabled = matches!(self.autostart, Ok(State::On | State::Blocked));
        if ui
            .checkbox(&mut enabled, "登入 Windows 時自動啟動")
            .on_hover_text("啟動後縮在系統匣，不顯示視窗；快捷鍵可直接使用。")
            .changed()
        {
            self.autostart = autostart::set(enabled);
        }
        let hint = match &self.autostart {
            Ok(State::Off | State::On) => return,
            Ok(State::Blocked) => {
                "已在 Windows 的「啟動應用程式」中停用，請到工作管理員的「啟動應用程式」重新啟用。"
                    .to_owned()
            }
            Ok(State::OtherCopy(command)) => {
                format!("目前自動啟動的是另一份程式：{command}。勾選後改為啟動這一份。")
            }
            Err(error) => error.clone(),
        };
        ui.label(RichText::new(hint).small().color(colors.error));
    }

    /// Returns whether any output size or format setting changed.
    fn export_controls(&mut self, ui: &mut egui::Ui) -> bool {
        let colors = Palette::for_ui(ui);
        // The final crop of the open capture, to show what the settings produce.
        let current = self.canvas.as_ref().map(|canvas| {
            let view = if canvas.editing {
                canvas.crop
            } else {
                canvas.annotations.document.view
            };
            (view.width, view.height, canvas.dpi)
        });
        let options = &mut self.settings.export;
        let mut changed = false;
        egui::Grid::new("export_options")
            .num_columns(2)
            .spacing([10.0, 8.0])
            .show(ui, |ui| {
                ui.label("尺寸");
                egui::ComboBox::from_id_salt("output_size")
                    .selected_text(options.size.label())
                    .show_ui(ui, |ui| {
                        for size in OutputSize::ALL {
                            changed |= ui
                                .selectable_value(&mut options.size, size, size.label())
                                .changed();
                        }
                    });
                ui.end_row();
                match options.size {
                    OutputSize::Percent => {
                        ui.label("比例");
                        ui.horizontal(|ui| {
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut options.percent)
                                        .range(config::ExportOptions::PERCENT_RANGE)
                                        .suffix(" %"),
                                )
                                .changed();
                            for preset in [75, 50] {
                                if ui
                                    .selectable_label(
                                        options.percent == preset,
                                        format!("{preset}%"),
                                    )
                                    .clicked()
                                {
                                    options.percent = preset;
                                    changed = true;
                                }
                            }
                        });
                        ui.end_row();
                    }
                    OutputSize::LongEdge => {
                        ui.label("長邊");
                        ui.horizontal(|ui| {
                            changed |= ui
                                .add(
                                    egui::DragValue::new(&mut options.long_edge)
                                        .range(config::ExportOptions::LONG_EDGE_RANGE)
                                        .speed(10)
                                        .suffix(" px"),
                                )
                                .changed();
                            for preset in [1920, 1280] {
                                if ui
                                    .selectable_label(
                                        options.long_edge == preset,
                                        preset.to_string(),
                                    )
                                    .clicked()
                                {
                                    options.long_edge = preset;
                                    changed = true;
                                }
                            }
                        });
                        ui.end_row();
                    }
                    OutputSize::Original | OutputSize::ScreenScale => {}
                }
                ui.label("格式");
                ui.horizontal(|ui| {
                    for format in [ImageFormat::Png, ImageFormat::Jpeg] {
                        changed |= ui
                            .selectable_value(&mut options.format, format, format.label())
                            .changed();
                    }
                });
                ui.end_row();
                if options.format == ImageFormat::Jpeg {
                    ui.label("品質");
                    changed |= ui
                        .add(egui::Slider::new(
                            &mut options.jpeg_quality,
                            config::ExportOptions::JPEG_QUALITY_RANGE,
                        ))
                        .changed();
                    ui.end_row();
                }
            });
        let size_hint = match current {
            Some((width, height, dpi)) => {
                let (out_width, out_height) = export::output_size(options, width, height, dpi);
                let screen = if options.size == OutputSize::ScreenScale {
                    format!("（螢幕縮放 {}%）", dpi * 100 / export::BASE_DPI)
                } else {
                    String::new()
                };
                if (out_width, out_height) == (width, height) {
                    format!("目前截圖輸出 {width} × {height} px，維持原尺寸{screen}。")
                } else {
                    format!("目前截圖：{width} × {height} → {out_width} × {out_height} px{screen}")
                }
            }
            None => match options.size {
                OutputSize::Original => "保留原始像素。".into(),
                OutputSize::ScreenScale => {
                    "依截圖所在螢幕的縮放還原（150% 時縮成 2/3），與畫面上看到的大小相同；100% 不變。"
                        .into()
                }
                OutputSize::Percent => format!("等比例縮小為 {}%。", options.percent),
                OutputSize::LongEdge => {
                    format!("長邊超過 {} px 時等比例縮小，不會放大。", options.long_edge)
                }
            },
        };
        ui.label(RichText::new(size_hint).small().color(colors.muted));
        ui.label(
            RichText::new(if options.format == ImageFormat::Jpeg {
                "JPEG 檔案較小，適合 email；細字與線條邊緣可能出現些微雜點。儲存與複製都會套用。"
            } else {
                "儲存與複製到剪貼簿都會套用；釘選與編輯中的原始截圖不受影響。"
            })
            .small()
            .color(colors.muted),
        );
        changed
    }

    /// Returns whether any watermark setting changed. The preview updates live.
    fn watermark_controls(&mut self, ui: &mut egui::Ui) -> bool {
        let colors = Palette::for_ui(ui);
        let watermark = &mut self.settings.watermark;
        let mut changed = ui
            .checkbox(&mut watermark.enabled, "每張圖加上浮水印")
            .changed();
        ui.add_enabled_ui(watermark.enabled, |ui| {
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut watermark.text)
                        .hint_text("浮水印文字")
                        .char_limit(config::Watermark::TEXT_LIMIT)
                        .desired_width(f32::INFINITY),
                )
                .changed();
            egui::Grid::new("watermark_options")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    ui.label("深淺");
                    changed |= ui
                        .add(
                            egui::Slider::new(
                                &mut watermark.opacity,
                                config::Watermark::OPACITY_RANGE,
                            )
                            .custom_formatter(|value, _| format!("{:.0}%", value * 100.0))
                            .custom_parser(|text| {
                                text.trim()
                                    .trim_end_matches('%')
                                    .parse::<f64>()
                                    .ok()
                                    .map(|value| value / 100.0)
                            }),
                        )
                        .changed();
                    ui.end_row();
                    ui.label("角度");
                    changed |= ui
                        .add(
                            egui::Slider::new(&mut watermark.angle, config::Watermark::ANGLE_RANGE)
                                .step_by(1.0)
                                .suffix("°"),
                        )
                        .changed();
                    ui.end_row();
                    ui.label("字級");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut watermark.font_size)
                                .range(config::Watermark::FONT_SIZE_RANGE)
                                .suffix(" px"),
                        )
                        .changed();
                    ui.end_row();
                    ui.label("顏色");
                    ui.horizontal(|ui| {
                        changed |= ui.color_edit_button_srgb(&mut watermark.color).changed();
                        for (label, color) in [
                            ("灰", [128, 128, 128]),
                            ("黑", [0, 0, 0]),
                            ("白", [255, 255, 255]),
                        ] {
                            if ui
                                .selectable_label(watermark.color == color, label)
                                .clicked()
                            {
                                watermark.color = color;
                                changed = true;
                            }
                        }
                    });
                    ui.end_row();
                });
        });
        ui.label(
            RichText::new(if watermark.enabled && !watermark.active() {
                "請輸入浮水印文字。"
            } else {
                "儲存與複製時加在最上層，預覽即時顯示；原始截圖不受影響。"
            })
            .small()
            .color(if watermark.enabled && !watermark.active() {
                colors.error
            } else {
                colors.muted
            }),
        );
        changed
    }

    fn open_output(&mut self) {
        let directory = PathBuf::from(self.output_input.trim());
        if self.output_input.trim().is_empty() {
            self.message("請先輸入儲存資料夾", true);
            return;
        }
        let result = fs::create_dir_all(&directory).and_then(|_| {
            // Explorer accepts paths directly; there is no command-shell interpolation.
            std::process::Command::new("explorer.exe")
                .arg(directory)
                .spawn()
        });
        if let Err(error) = result {
            self.message(format!("無法開啟資料夾：{error}"), true);
        }
    }

    fn preview(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let colors = Palette::for_ui(ui);
        let busy = self.job.is_some()
            || self.pending_action.is_some()
            || self.after_save.is_some()
            || self.quitting;
        let editing = self.editing();
        ui.horizontal(|ui| {
            ui.heading(if editing {
                "選取截圖範圍"
            } else {
                "截圖預覽"
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!busy && !editing, egui::Button::new("最近截圖"))
                    .on_hover_text("開啟、複製或釘選儲存資料夾中最近的截圖")
                    .clicked()
                {
                    self.open_recent(ctx);
                }
                if let Some(canvas) = &self.canvas {
                    ui.label(
                        RichText::new(format!(
                            "{} × {} px",
                            canvas.annotations.document.view.width,
                            canvas.annotations.document.view.height
                        ))
                        .color(colors.muted),
                    );
                }
            });
        });
        ui.add_space(8.0);
        if !editing && let Some(canvas) = &mut self.canvas {
            ui.add_enabled_ui(!busy, |ui| {
                annotation_ui::toolbar(ui, &mut canvas.annotations)
            });
            let style = canvas.annotations.style;
            let color = style.color.to_srgba_unmultiplied();
            let marker_color = style.marker_color.to_srgba_unmultiplied();
            if self.settings.annotation_color != color
                || self.settings.annotation_width != style.width
                || self.settings.annotation_font_size != style.font_size
                || self.settings.annotation_filled != style.filled
                || self.settings.annotation_strength != style.strength
                || self.settings.annotation_marker_color != marker_color
                || self.settings.annotation_marker_width != style.marker_width
            {
                self.settings.annotation_color = color;
                self.settings.annotation_width = style.width;
                self.settings.annotation_font_size = style.font_size;
                self.settings.annotation_filled = style.filled;
                self.settings.annotation_strength = style.strength;
                self.settings.annotation_marker_color = marker_color;
                self.settings.annotation_marker_width = style.marker_width;
                self.settings_changed = Some(Instant::now());
            }
            ui.add_space(6.0);
        }
        if editing {
            let canvas = self.canvas.as_mut().unwrap();
            let mut changed = false;
            ui.horizontal_wrapped(|ui| {
                changed |= ui
                    .checkbox(&mut self.settings.fixed_size, "固定尺寸")
                    .changed();
                ui.label("寬");
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut canvas.crop.width)
                            .range(1..=canvas.image.width())
                            .suffix(" px"),
                    )
                    .changed();
                ui.label("高");
                changed |= ui
                    .add(
                        egui::DragValue::new(&mut canvas.crop.height)
                            .range(1..=canvas.image.height())
                            .suffix(" px"),
                    )
                    .changed();
                if ui.small_button("800 × 600").clicked() {
                    canvas.crop.width = 800;
                    canvas.crop.height = 600;
                    changed = true;
                }
                if ui.small_button("1280 × 720").clicked() {
                    canvas.crop.width = 1280;
                    canvas.crop.height = 720;
                    changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label("X");
                ui.add(
                    egui::DragValue::new(&mut canvas.crop.x)
                        .range(0..=canvas.image.width().saturating_sub(canvas.crop.width)),
                );
                ui.label("Y");
                ui.add(
                    egui::DragValue::new(&mut canvas.crop.y)
                        .range(0..=canvas.image.height().saturating_sub(canvas.crop.height)),
                );
                ui.label(RichText::new("原始像素座標").small().color(colors.muted));
            });
            canvas.crop.fit(canvas.image.width(), canvas.image.height());
            if changed {
                self.settings.crop_width = canvas.crop.width;
                self.settings.crop_height = canvas.crop.height;
                self.settings_changed = Some(Instant::now());
            }
            ui.label(
                RichText::new(if self.settings.fixed_size {
                    "拖曳移動固定大小的範圍；在其他位置點選可重新定位。"
                } else {
                    "空白處拖曳建立範圍；框內拖曳移動；右下角拖曳調整大小。"
                })
                .small()
                .color(colors.muted),
            );
            ui.add_space(6.0);
        }

        let mut save = false;
        let mut cancel = false;
        let mut copy = false;
        let mut refine = false;
        let mut pin = false;
        let mut recognize = false;
        let ocr_hint = "辨識圖片中的文字，已遮蔽的部分維持遮蔽";
        let pin_hint = "以獨立視窗固定在最上層：拖曳移動、滾輪縮放，雙擊或 Esc 關閉";
        let format_label = self.settings.export.format.label();
        if self.canvas.is_some() {
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if editing {
                        save = ui
                            .button(RichText::new("儲存選取範圍  [Enter]").color(colors.accent))
                            .clicked();
                        cancel = ui.button("取消  [Esc]").clicked();
                    } else if self.canvas.as_ref().is_some_and(|c| c.never_saved) {
                        save = ui
                            .button(
                                RichText::new(format!("儲存 {}  [Ctrl+S]", format_label))
                                    .strong()
                                    .color(colors.accent),
                            )
                            .clicked();
                        copy = ui.button("複製圖片").clicked();
                        pin = ui.button("釘選到桌面").on_hover_text(pin_hint).clicked();
                        recognize = ui.button("擷取文字").on_hover_text(ocr_hint).clicked();
                        refine = ui.button("調整範圍").clicked();
                    } else {
                        copy = ui.button("複製圖片").clicked();
                        pin = ui.button("釘選到桌面").on_hover_text(pin_hint).clicked();
                        recognize = ui.button("擷取文字").on_hover_text(ocr_hint).clicked();
                        if ui.button("開啟儲存位置").clicked() {
                            self.open_output();
                        }
                        save = ui
                            .button(
                                if self
                                    .canvas
                                    .as_ref()
                                    .is_some_and(|c| !c.annotations.document.items.is_empty())
                                {
                                    format!("另存標註 {format_label}")
                                } else {
                                    format!("另存一份 {format_label}")
                                },
                            )
                            .clicked();
                        refine = ui.button("調整範圍").clicked();
                    }
                });
            });
        }
        ui.add_space(10.0);
        if let Some(canvas) = &mut self.canvas {
            let available = ui.available_size().max(Vec2::new(1.0, 1.0));
            ui.add_enabled_ui(!busy, |ui| {
                canvas::draw_canvas(
                    ui,
                    canvas,
                    self.settings.fixed_size,
                    available,
                    &self.annotation_font,
                    &self.settings.watermark,
                    &self.settings.export,
                )
            });
            if canvas.editing
                && (self.settings.crop_width != canvas.crop.width
                    || self.settings.crop_height != canvas.crop.height)
            {
                self.settings.crop_width = canvas.crop.width;
                self.settings.crop_height = canvas.crop.height;
                self.settings_changed = Some(Instant::now());
            }
            if canvas.editing && !busy && !ctx.wants_keyboard_input() {
                save |= ctx.input(|input| input.key_pressed(egui::Key::Enter));
                cancel |= ctx.input(|input| input.key_pressed(egui::Key::Escape));
            }
            // Ctrl+S saves only while there is something unsaved, so repeated presses
            // do not write duplicate files. An open text editor is applied first.
            if !canvas.editing
                && !busy
                && (canvas.never_saved || canvas.annotations.dirty())
                && ctx.input_mut(|input| input.consume_key(egui::Modifiers::COMMAND, egui::Key::S))
            {
                save = true;
            }
        } else {
            let (rect, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
            ui.painter().rect_filled(rect, 12.0, colors.empty);
            ui.painter().text(
                rect.center() - Vec2::new(0.0, 28.0),
                egui::Align2::CENTER_CENTER,
                "準備擷取你的畫面",
                egui::FontId::proportional(26.0),
                colors.heading,
            );
            ui.painter().text(
                rect.center() + Vec2::new(0.0, 18.0),
                egui::Align2::CENTER_CENTER,
                self.active_shortcut
                    .as_deref()
                    .unwrap_or("按左側「開始截圖」"),
                egui::FontId::proportional(20.0),
                colors.accent,
            );
            ui.painter().text(
                rect.center() + Vec2::new(0.0, 56.0),
                egui::Align2::CENTER_CENTER,
                "可調整視窗大小 · 精確像素範圍 · 全域快捷鍵",
                egui::FontId::proportional(14.0),
                colors.muted,
            );
        }
        if save {
            self.save_capture(ctx);
        }
        if refine && let Some(canvas) = &mut self.canvas {
            canvas.annotations.finish_text();
            canvas.annotations.cancel_gesture();
            canvas.editing = true;
            canvas.crop = canvas.annotations.document.view;
            self.message(
                "可調整寬高或拖曳微調範圍，Enter 儲存新圖片，Esc 取消編輯",
                false,
            );
        }
        if cancel {
            if let Some(canvas) = &mut self.canvas {
                canvas.editing = false;
                canvas.drag = None;
            }
            self.message("已取消裁切，保留原圖與標註", false);
        }
        if copy {
            self.copy_capture(ctx);
        }
        if pin {
            self.pin_capture(ctx);
        }
        if recognize {
            self.recognize_text(ctx);
        }
        if self.job.is_none()
            && !busy
            && let Some(canvas) = &mut self.canvas
        {
            annotation_ui::text_window(ctx, &mut canvas.annotations);
        }
    }
}

impl eframe::App for ScreenApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.activation.take_requested() {
            self.hidden_in_tray.store(false, Ordering::Release);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.check_job(ctx);
        while let Some(event) = self
            .tray
            .as_ref()
            .and_then(|tray| tray.events.try_recv().ok())
        {
            match event {
                TrayEvent::Open => platform::restore_window(self.window, true),
                TrayEvent::Recent => {
                    platform::restore_window(self.window, true);
                    if self.pending_action.is_none() && !self.editing() {
                        self.open_recent(ctx);
                    }
                }
                TrayEvent::Update => {
                    platform::restore_window(self.window, true);
                    self.open_update();
                }
                TrayEvent::Exit => self.request_exit(ctx),
                TrayEvent::Error(error) => {
                    self.tray = None;
                    self.message(error, true);
                }
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) && !self.quitting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.tray.is_some() {
                self.hide_to_tray();
            } else {
                self.request_exit(ctx);
            }
        } else if ctx.input(|input| input.viewport().close_requested()) && self.job.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.quitting && self.job.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        let mut target = None;
        while let Ok(window) = self.hotkeys.events.try_recv() {
            target = Some(window);
        }
        if let Some(window) = target {
            self.capture(ctx, Some(window));
        }
        if self
            .settings_changed
            .is_some_and(|changed| changed.elapsed() >= Duration::from_millis(800))
        {
            self.persist();
        }
        if self.job.is_some() || self.settings_changed.is_some() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                // The theme's 9 pt item spacing separates the logo from the title.
                ui.add(egui::Image::new((self.logo.id(), Vec2::splat(LOGO_SIZE))));
                ui.label(
                    RichText::new("RUST SCREEN")
                        .size(23.0)
                        .strong()
                        .color(colors.accent),
                );
                ui.label(RichText::new(" / 螢幕截圖工具").color(colors.muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("退出程式").clicked() {
                        self.request_exit(ctx);
                    }
                    if self.tray.is_some() && ui.button("縮至系統匣").clicked() {
                        self.hide_to_tray();
                    }
                    if ui.button("關於").clicked() {
                        self.updates.clear_check();
                        self.show_about = true;
                    }
                    if let Some(release) = self.updates.offered()
                        && ui
                            .button(new_version_label(&release.version, colors))
                            .on_hover_text("查看更新內容與更新方式")
                            .clicked()
                    {
                        self.open_update();
                    }
                    let pins = pin::count();
                    if pins > 0
                        && ui
                            .button(format!("關閉釘選（{pins}）"))
                            .on_hover_text("關閉所有釘選在桌面上的截圖")
                            .clicked()
                    {
                        pin::close_all();
                    }
                    // Makes way for the buttons in a narrow window: section 02 of the
                    // sidebar shows the same.
                    if ui.available_width() >= 100.0 {
                        let (text, color) = if self.active_shortcut.is_some() {
                            ("全域快捷鍵已啟用", colors.accent)
                        } else {
                            ("全域快捷鍵未啟用", colors.error)
                        };
                        ui.label(RichText::new(text).small().color(color));
                    }
                });
            });
            ui.add_space(10.0);
        });
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            let colors = Palette::for_ui(ui);
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let status_width =
                    (ui.available_width() - theme::PICKER_WIDTH - ui.spacing().item_spacing.x)
                        .max(0.0);
                ui.allocate_ui_with_layout(
                    Vec2::new(status_width, 26.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_min_width(status_width);
                        if self.job.is_some() {
                            ui.spinner();
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&self.status).color(if self.is_error {
                                colors.error
                            } else {
                                colors.muted
                            }))
                            .wrap(),
                        );
                    },
                );
                if theme::picker(ui, &mut self.settings.theme) {
                    theme::apply(ctx, self.settings.theme);
                    self.settings_changed = Some(Instant::now());
                }
            });
            ui.add_space(6.0);
        });
        egui::SidePanel::left("settings")
            .exact_width(278.0)
            .resizable(false)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.sidebar(ui, ctx));
            });
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(10.0);
            self.preview(ui, ctx);
        });
        self.recent_dialog(ctx);
        self.recognized_dialog(ctx);
        self.unsaved_dialog(ctx);
        self.about_dialog(ctx);
        self.update_dialog(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Err(error) = self.save_settings() {
            eprintln!("{error}");
        }
    }
}

fn section(ui: &mut egui::Ui, number: &str, title: &str) {
    let colors = Palette::for_ui(ui);
    ui.horizontal(|ui| {
        // Just under the 16 pt title; monospace keeps 01/02/03 equally wide so titles align.
        ui.label(
            RichText::new(number)
                .size(15.0)
                .monospace()
                .strong()
                .color(colors.accent),
        );
        ui.label(RichText::new(title).strong().size(16.0));
    });
}

fn configure_style(ctx: &egui::Context) {
    let mut definitions = egui::FontDefinitions::default();
    // Shared with the annotation renderer; the file is read only once.
    if let Some(bytes) = fonts::cjk() {
        definitions
            .font_data
            .insert("cjk".into(), egui::FontData::from_static(bytes).into());
        definitions
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "cjk".into());
        definitions
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("cjk".into());
    }
    ctx.set_fonts(definitions);
    theme::configure(ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_dialog_version_comes_from_the_cargo_version() {
        assert_eq!(display_version("0.11.0-beta"), "V0.11.0 beta");
        assert_eq!(display_version("1.0.0"), "V1.0.0");
    }
}
