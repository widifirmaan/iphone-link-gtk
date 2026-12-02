use std::path::PathBuf;
use std::sync::OnceLock;

use iphone_link_video::linux_decoder::DecodedVideoFrame;
use ocrs::{ImageSource, OcrEngine, OcrEngineParams};

static OCR_ENGINE: OnceLock<Result<OcrEngine, String>> = OnceLock::new();

#[derive(Clone, Debug)]
pub struct OcrOutput {
    pub text: String,
    pub links: Vec<String>,
}

pub fn extract_text_and_links(frame: &DecodedVideoFrame) -> Result<OcrOutput, String> {
    extract_text_and_links_with_mode(frame, false)
}

pub fn extract_text_and_links_for_links(frame: &DecodedVideoFrame) -> Result<OcrOutput, String> {
    extract_text_and_links_with_mode(frame, true)
}

fn is_valid_non_noise_ocr(raw: &str) -> bool {
    let t = raw.trim();
    !t.is_empty()
        && !crate::ocr_engine::is_balloon_popup_text(t)
        && !crate::ocr_engine::is_notes_folder_list_frame(t)
}

fn extract_text_and_links_with_mode(
    frame: &DecodedVideoFrame,
    prefer_links: bool,
) -> Result<OcrOutput, String> {
    let width = usize::try_from(frame.width).map_err(|_| "Invalid frame width".to_string())?;
    let height = usize::try_from(frame.height).map_err(|_| "Invalid frame height".to_string())?;
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| "Frame dimensions are too large".to_string())?;
    let pixel_count = width
        .checked_mul(height)
        .filter(|count| *count <= 40_000_000)
        .ok_or_else(|| "Frame dimensions are too large for OCR".to_string())?;
    if width == 0
        || height == 0
        || frame.stride < row_bytes
        || frame.bgra.len() < frame.stride.saturating_mul(height)
    {
        return Err("The latest video frame is incomplete.".to_string());
    }

    let mut rgb = Vec::with_capacity(pixel_count.saturating_mul(3));
    for y in 0..height {
        let row = &frame.bgra[y * frame.stride..y * frame.stride + row_bytes];
        for bgra in row.chunks_exact(4) {
            rgb.extend_from_slice(&[bgra[2], bgra[1], bgra[0]]);
        }
    }
    let engine = ocr_engine()?;
    let run_pass = |buf: &[u8], w: u32, h: u32| -> Result<String, String> {
        let input = ImageSource::from_bytes(buf, (w, h))
            .map_err(|error| format!("Could not prepare frame for OCR: {error}"))?;
        let prepared = engine
            .prepare_input(input)
            .map_err(|error| format!("Could not preprocess the frame for OCR: {error}"))?;
        let raw = engine
            .get_text(&prepared)
            .map_err(|error| format!("OCR failed: {error}"))?;
        Ok(raw.trim().to_string())
    };

    let pass1_raw = run_pass(&rgb, frame.width, frame.height)?;
    let pass1_clean = clean_extracted_ocr_text(&pass1_raw);
    let pass1_links = if is_valid_non_noise_ocr(&pass1_clean) {
        crate::link_grabber::extract_and_normalize_links(&pass1_clean)
    } else {
        Vec::new()
    };

    let need_2x = !is_valid_non_noise_ocr(&pass1_clean)
        || pass1_clean.chars().count() < 12
        || (prefer_links && pass1_links.is_empty());

    let mut chosen_text = if is_valid_non_noise_ocr(&pass1_clean) {
        pass1_clean.clone()
    } else {
        String::new()
    };
    let mut chosen_links = pass1_links;

    if need_2x && width <= 2200 && height <= 2800 {
        // Ordered priority matching Windows dual-candidate OCR: 2x Natural (1.0x) -> 2x Contrast (1.35x) -> 1x.
        for contrast in [1.0_f32, 1.35_f32] {
            let (up_rgb, up_w, up_h) = upscale_rgb_2x_with_contrast(&rgb, width, height, contrast);
            let Ok(cand_raw) = run_pass(&up_rgb, up_w, up_h) else {
                continue;
            };
            let cand_clean = clean_extracted_ocr_text(&cand_raw);
            if !is_valid_non_noise_ocr(&cand_clean) {
                continue;
            }
            let cand_links = crate::link_grabber::extract_and_normalize_links(&cand_clean);
            if prefer_links {
                if !cand_links.is_empty() && chosen_links.is_empty() {
                    chosen_text = cand_clean;
                    chosen_links = cand_links;
                    break;
                }
                if chosen_text.is_empty() {
                    chosen_text = cand_clean;
                    chosen_links = cand_links;
                }
            } else if chosen_text.is_empty()
                || cand_clean.chars().count() > chosen_text.chars().count()
            {
                chosen_text = cand_clean;
                chosen_links = cand_links;
                if contrast <= 1.01 && chosen_text.chars().count() >= 12 {
                    break;
                }
            }
        }
    }

    if chosen_text.is_empty() {
        return Err("No readable text was found in the latest frame.".to_string());
    }

    Ok(OcrOutput {
        text: chosen_text,
        links: chosen_links,
    })
}

fn upscale_rgb_2x_with_contrast(
    rgb: &[u8],
    w: usize,
    h: usize,
    contrast_factor: f32,
) -> (Vec<u8>, u32, u32) {
    let out_w = w.saturating_mul(2);
    let out_h = h.saturating_mul(2);
    let apply_contrast = (contrast_factor - 1.0).abs() > 0.01;
    let mut out = vec![0u8; out_w.saturating_mul(out_h).saturating_mul(3)];
    for y in 0..out_h {
        let sy = (y as f32) * 0.5;
        let y0 = (sy.floor() as usize).min(h - 1);
        let y1 = (y0 + 1).min(h - 1);
        let fy = sy - (y0 as f32);
        for x in 0..out_w {
            let sx = (x as f32) * 0.5;
            let x0 = (sx.floor() as usize).min(w - 1);
            let x1 = (x0 + 1).min(w - 1);
            let fx = sx - (x0 as f32);
            let i00 = (y0 * w + x0) * 3;
            let i10 = (y0 * w + x1) * 3;
            let i01 = (y1 * w + x0) * 3;
            let i11 = (y1 * w + x1) * 3;
            let di = (y * out_w + x) * 3;
            for c in 0..3 {
                let top = f32::from(rgb[i00 + c]) * (1.0 - fx) + f32::from(rgb[i10 + c]) * fx;
                let bot = f32::from(rgb[i01 + c]) * (1.0 - fx) + f32::from(rgb[i11 + c]) * fx;
                let mixed = top * (1.0 - fy) + bot * fy;
                let val = if apply_contrast {
                    ((mixed - 128.0) * contrast_factor + 128.0).clamp(0.0, 255.0)
                } else {
                    mixed.clamp(0.0, 255.0)
                };
                out[di + c] = val.round() as u8;
            }
        }
    }
    (out, out_w as u32, out_h as u32)
}

fn clean_extracted_ocr_text(raw: &str) -> String {
    let normalized = raw
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string();
    crate::ocr_engine::auto_correct_ocr_text(&normalized)
        .replace("\r\n", "\n")
        .trim()
        .to_string()
}

fn ocr_engine() -> Result<&'static OcrEngine, String> {
    match OCR_ENGINE.get_or_init(load_ocr_engine) {
        Ok(engine) => Ok(engine),
        Err(error) => Err(error.clone()),
    }
}

fn load_ocr_engine() -> Result<OcrEngine, String> {
    let model_dir = find_model_directory()?;
    let detection_path = model_dir.join("text-detection.onnx");
    let recognition_path = model_dir.join("text-recognition.onnx");
    let detection = rten::Model::load_file(&detection_path)
        .map_err(|error| format!("Could not load OCR detection model: {error}"))?;
    let recognition = rten::Model::load_file(&recognition_path)
        .map_err(|error| format!("Could not load OCR recognition model: {error}"))?;
    OcrEngine::new(OcrEngineParams {
        detection_model: Some(detection),
        recognition_model: Some(recognition),
        ..Default::default()
    })
    .map_err(|error| format!("Could not initialize OCR engine: {error}"))
}

fn find_model_directory() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("IPHONE_LINK_OCR_MODELS_DIR") {
        candidates.push(PathBuf::from(path));
    }
    if let Some(appdir) = std::env::var_os("APPDIR") {
        candidates.push(PathBuf::from(appdir).join("usr/share/iphone-link/ocr-models"));
    }
    if let Ok(executable) = std::env::current_exe() {
        if let Some(usr_dir) = executable.parent().and_then(|bin_dir| bin_dir.parent()) {
            candidates.push(usr_dir.join("share/iphone-link/ocr-models"));
        }
    }
    candidates
        .push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/linux/ocr-models"));
    candidates
        .into_iter()
        .find(|path| {
            path.join("text-detection.onnx").is_file()
                && path.join("text-recognition.onnx").is_file()
        })
        .ok_or_else(|| {
            "OCR models are missing. Rebuild the AppImage with its bundled OCR models or set IPHONE_LINK_OCR_MODELS_DIR."
                .to_string()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_invalid_frame_before_loading_models() {
        let frame = DecodedVideoFrame {
            width: 10,
            height: 10,
            stride: 40,
            bgra: vec![0; 8],
        };
        assert!(
            extract_text_and_links(&frame)
                .unwrap_err()
                .contains("incomplete")
        );
    }

    #[test]
    fn loads_bundled_ocr_models() {
        assert!(ocr_engine().is_ok());
    }

    #[test]
    fn blank_frame_does_not_produce_fabricated_ocr_text() {
        let frame = DecodedVideoFrame {
            width: 256,
            height: 256,
            stride: 256 * 4,
            bgra: vec![255; 256 * 256 * 4],
        };
        assert!(
            extract_text_and_links(&frame)
                .unwrap_err()
                .contains("No readable text")
        );
    }

    #[test]
    fn recognizes_text_and_links_from_a_frame() {
        let image = image::load_from_memory(include_bytes!("testdata/ocr_instagram_link.png"))
            .unwrap()
            .to_rgb8();
        let mut bgra = Vec::with_capacity(image.width() as usize * image.height() as usize * 4);
        for pixel in image.pixels() {
            bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]);
        }
        let frame = DecodedVideoFrame {
            width: image.width(),
            height: image.height(),
            stride: image.width() as usize * 4,
            bgra,
        };

        let output = extract_text_and_links(&frame).expect("fixture text should be recognized");
        assert!(output.text.to_lowercase().contains("instagram"));
        assert!(
            output
                .links
                .iter()
                .any(|link| link.contains("instagram.com")),
            "recognized text: {:?}; extracted links: {:?}",
            output.text,
            output.links
        );
    }

    #[test]
    fn optical_cleanup_repairs_confusables_and_filters_balloons() {
        let cleaned = clean_extracted_ocr_text(
            "Momen @eril<l<ristian di !olom komentar (Al Generated Content)",
        );
        assert!(cleaned.contains("@erikkristian"));
        assert!(cleaned.contains("kolom"));
        assert!(cleaned.contains("(AI Generated Content)"));
        assert!(!is_valid_non_noise_ocr("Cut | Copy | Paste"));
        assert!(!is_valid_non_noise_ocr("<<<NOTES_LIST_VIEW>>>"));
    }
}
