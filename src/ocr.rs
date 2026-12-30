//! Text recognition with the engine built into Windows. Everything stays on this
//! computer. Call it from a background thread; large images take a while.
use image::{RgbaImage, imageops};
use windows::{
    Foundation::Rect,
    Globalization::Language as WindowsLanguage,
    Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap},
    Media::Ocr::{OcrEngine, OcrLine},
    Storage::Streams::DataWriter,
    core::HSTRING,
};

/// Images up to this many pixels are doubled first: the engine is made for scanned pages,
/// where letters are larger than on a screen. Other factors recognised less in tests.
const ENLARGE_BELOW: u64 = 3_000_000;
/// How far above the size limit to look for a blank row to split a tall image at.
const SPLIT_SEARCH: u32 = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Language {
    /// Such as `zh-Hant-TW`.
    pub tag: String,
    pub name: String,
}

pub struct Recognized {
    pub text: String,
    /// The tag of the language that was used.
    pub language: String,
    /// All installed languages.
    pub languages: Vec<Language>,
}

fn failed(error: windows::core::Error) -> String {
    format!("無法辨識文字：{error}")
}

/// `language` is a tag from an earlier result. The user's display languages decide when
/// it is empty or no longer installed.
pub fn recognize(image: &RgbaImage, language: &str) -> Result<Recognized, String> {
    let languages = OcrEngine::AvailableRecognizerLanguages()
        .and_then(|languages| {
            languages
                .into_iter()
                .map(|language| {
                    Ok(Language {
                        tag: language.LanguageTag()?.to_string(),
                        name: language.DisplayName()?.to_string(),
                    })
                })
                .collect::<windows::core::Result<Vec<_>>>()
        })
        .map_err(failed)?;
    let engine = languages
        .iter()
        .find(|available| available.tag == language)
        .or(languages.first().filter(|_| languages.len() == 1))
        .map_or_else(OcrEngine::TryCreateFromUserProfileLanguages, |language| {
            engine(&language.tag)
        });
    let engine = match (engine, languages.first()) {
        (Ok(engine), _) => engine,
        // None of the display languages can be recognised, but another one can.
        (Err(_), Some(language)) => engine_or_error(&language.tag)?,
        (Err(_), None) => {
            return Err("Windows 尚未安裝文字辨識語言。請到「設定 → 時間與語言 → 語言與地區」，在語言選項中安裝「光學字元辨識」".into());
        }
    };
    let limit = OcrEngine::MaxImageDimension().map_err(failed)?;
    let mut lines = Vec::new();
    for part in parts(image, limit) {
        let scale = scale(part.width(), part.height(), limit);
        let resized;
        let part = if scale == 1.0 {
            &part
        } else {
            let fit = |value: u32| ((value as f32 * scale) as u32).clamp(1, limit);
            let (width, height) = (fit(part.width()), fit(part.height()));
            resized = imageops::resize(&part, width, height, imageops::FilterType::Lanczos3);
            &resized
        };
        let result = engine
            .RecognizeAsync(&bitmap(part).map_err(failed)?)
            .and_then(|operation| operation.get())
            .map_err(failed)?;
        for line in result.Lines().map_err(failed)? {
            lines.push(join_words(&words(&line).map_err(failed)?));
        }
    }
    let language = engine
        .RecognizerLanguage()
        .and_then(|language| language.LanguageTag())
        .map_err(failed)?;
    Ok(Recognized {
        text: lines.join("\n"),
        language: language.to_string(),
        languages,
    })
}

fn engine(tag: &str) -> windows::core::Result<OcrEngine> {
    OcrEngine::TryCreateFromLanguage(&WindowsLanguage::CreateLanguage(&HSTRING::from(tag))?)
}

fn engine_or_error(tag: &str) -> Result<OcrEngine, String> {
    engine(tag).map_err(failed)
}

fn bitmap(image: &RgbaImage) -> windows::core::Result<SoftwareBitmap> {
    let mut bytes = image.as_raw().clone();
    for pixel in bytes.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    let writer = DataWriter::new()?;
    writer.WriteBytes(&bytes)?;
    SoftwareBitmap::CreateCopyFromBuffer(
        &writer.DetachBuffer()?,
        BitmapPixelFormat::Bgra8,
        image.width() as i32,
        image.height() as i32,
    )
}

/// Enlarges small images and shrinks those that are wider than the engine accepts.
fn scale(width: u32, height: u32, limit: u32) -> f32 {
    let longest = width.max(height);
    if longest > limit {
        limit as f32 / longest as f32
    } else if u64::from(width) * u64::from(height) <= ENLARGE_BELOW && longest * 2 <= limit {
        2.0
    } else {
        1.0
    }
}

/// Splits a tall image, such as a scrolling capture, at rows without text.
fn parts(image: &RgbaImage, limit: u32) -> Vec<RgbaImage> {
    let (width, height) = image.dimensions();
    let mut parts = Vec::new();
    let mut top = 0;
    while height - top > limit {
        let end = top + limit;
        let split = (end.saturating_sub(SPLIT_SEARCH).max(top + 1)..=end)
            .rev()
            .min_by_key(|row| variation(image, *row - 1))
            .unwrap_or(end);
        parts.push(imageops::crop_imm(image, 0, top, width, split - top).to_image());
        top = split;
    }
    parts.push(if top == 0 {
        image.clone()
    } else {
        imageops::crop_imm(image, 0, top, width, height - top).to_image()
    });
    parts
}

/// How much neighbouring pixels in a row differ; zero for a plain background.
fn variation(image: &RgbaImage, row: u32) -> u64 {
    let stride = image.width() as usize * 4;
    let pixels = &image.as_raw()[row as usize * stride..][..stride];
    let greens = pixels.iter().skip(1).step_by(4);
    greens
        .clone()
        .zip(greens.skip(1))
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum()
}

struct Word {
    text: String,
    left: f32,
    right: f32,
    height: f32,
}

fn words(line: &OcrLine) -> windows::core::Result<Vec<Word>> {
    line.Words()?
        .into_iter()
        .map(|word| {
            let Rect {
                X: left,
                Width: width,
                Height: height,
                ..
            } = word.BoundingRect()?;
            Ok(Word {
                text: word.Text()?.to_string(),
                left,
                right: left + width,
                height,
            })
        })
        .collect()
}

/// The engine returns every Chinese character as a word of its own. Spaces are kept only
/// between words of languages that use them, or where there is a visible gap.
fn join_words(words: &[Word]) -> String {
    let mut line = String::new();
    let mut previous: Option<&Word> = None;
    for word in words {
        if let Some(previous) = previous {
            let before = previous.text.chars().next_back().is_some_and(is_cjk);
            let after = word.text.chars().next().is_some_and(is_cjk);
            let gap = (word.left - previous.right) / previous.height.max(word.height).max(1.0);
            let space = match (before, after) {
                (false, false) => true,
                (true, true) => gap > 0.8,
                _ => gap > 0.25,
            };
            if space {
                line.push(' ');
            }
        }
        line.push_str(&word.text);
        previous = Some(word);
    }
    line
}

/// Characters written without spaces between words. Korean does use spaces.
fn is_cjk(character: char) -> bool {
    matches!(character,
        '\u{2E80}'..='\u{312F}' | '\u{31A0}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}'
        | '\u{FE30}'..='\u{FE4F}' | '\u{FF00}'..='\u{FFEF}' | '\u{20000}'..='\u{3FFFF}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn word(text: &str, left: f32, width: f32) -> Word {
        Word {
            text: text.into(),
            left,
            right: left + width,
            height: 20.0,
        }
    }

    #[test]
    fn chinese_has_no_spaces_and_english_keeps_them() {
        let line = [
            word("帳", 0.0, 20.0),
            word("號", 21.0, 20.0),
            word("API", 50.0, 40.0),
            word("key", 98.0, 40.0),
            word("第", 160.0, 20.0),
            word("3", 181.0, 10.0),
            word("章", 192.0, 20.0),
            // The next column of a table.
            word("金", 260.0, 20.0),
        ];
        assert_eq!(join_words(&line), "帳號 API key 第3章 金");
        assert_eq!(join_words(&[]), "");
    }

    #[test]
    fn tall_images_are_split_between_lines_without_losing_rows() {
        // 10 px of "text" in every 30 rows.
        let image = RgbaImage::from_fn(60, 2500, |x, y| {
            let ink = y % 30 < 10 && x % 4 < 2;
            Rgba(if ink { [0, 0, 0, 255] } else { [255; 4] })
        });
        let parts = parts(&image, 1000);
        assert_eq!(parts.iter().map(|part| part.height()).sum::<u32>(), 2500);
        let mut top = 0;
        for part in &parts {
            assert!(part.height() <= 1000);
            top += part.height();
            assert!(
                top == 2500 || (top - 1) % 30 >= 10,
                "cut through text at {top}"
            );
        }
        assert_eq!(super::parts(&image, 2500).len(), 1);
    }

    #[test]
    fn images_are_scaled_to_what_the_engine_reads_best() {
        assert_eq!(scale(800, 600, 10_000), 2.0);
        assert_eq!(scale(3840, 2160, 10_000), 1.0);
        assert_eq!(scale(20_000, 300, 10_000), 0.5);
        assert_eq!(scale(1500, 100, 2600), 1.0);
    }

    /// Languages differ between computers, so this only runs where English is installed.
    #[test]
    fn recognizes_rendered_text_when_english_is_installed() {
        let font = crate::annotation_render::load_font();
        let mut item = crate::annotation::Annotation::new(
            crate::annotation::Tool::Text,
            eframe::egui::Pos2::new(20.0, 20.0),
            crate::annotation::Style {
                color: eframe::egui::Color32::BLACK,
                font_size: 28.0,
                ..Default::default()
            },
        );
        item.text = "Total amount 1280\nSave changes".into();
        let paper = RgbaImage::from_pixel(420, 120, Rgba([255; 4]));
        let view = crate::geometry::CropRect {
            x: 0,
            y: 0,
            width: 420,
            height: 120,
        };
        let image = crate::annotation_render::compose(&paper, &[item], &font, view).unwrap();
        match recognize(&image, "en-US") {
            Ok(result) if result.language == "en-US" => {
                assert_eq!(result.text, "Total amount 1280\nSave changes");
            }
            Ok(result) => assert!(!result.languages.iter().any(|l| l.tag == "en-US")),
            Err(error) => assert!(error.contains("尚未安裝"), "{error}"),
        }
    }
}
