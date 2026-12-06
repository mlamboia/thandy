use std::path::{Path, PathBuf};

use image::{ImageBuffer, Rgba, RgbaImage};
use uuid::Uuid;

const MAX_HISTORY: usize = 24;
pub const ANNOTATION_COLOR: [u8; 4] = [214, 91, 255, 255];
pub const CROP_COLOR: [u8; 4] = [83, 221, 184, 255];

/// Non-destructive-ish screenshot annotator: every mutation stores the previous
/// bitmap so undo and redo are explicit and bounded in memory.
#[allow(dead_code)]
pub struct ScreenshotEditor {
    image: RgbaImage,
    undo: Vec<RgbaImage>,
    redo: Vec<RgbaImage>,
    source: Option<PathBuf>,
}

#[allow(dead_code)]
impl ScreenshotEditor {
    pub fn open(path: &Path) -> Result<Self, String> {
        let image = image::open(path)
            .map_err(|error| format!("could not open screenshot: {error}"))?
            .into_rgba8();
        Ok(Self {
            image,
            undo: Vec::new(),
            redo: Vec::new(),
            source: Some(path.to_path_buf()),
        })
    }

    pub fn from_image(image: RgbaImage) -> Self {
        Self {
            image,
            undo: Vec::new(),
            redo: Vec::new(),
            source: None,
        }
    }

    pub fn image(&self) -> &RgbaImage {
        &self.image
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.image.dimensions()
    }

    pub fn source(&self) -> Option<&Path> {
        self.source.as_deref()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop() else {
            return false;
        };
        self.redo.push(std::mem::replace(&mut self.image, previous));
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop() else {
            return false;
        };
        self.undo.push(std::mem::replace(&mut self.image, next));
        true
    }

    /// Adds a gradient background and padding. `background` receives normalized
    /// coordinates so the same operation backs every preset.
    pub fn add_background(&mut self, padding: u32, background: impl Fn(f32, f32) -> Rgba<u8>) {
        self.mutate(|image| {
            let (width, height) = image.dimensions();
            let canvas_width = width.saturating_add(padding * 2).max(1);
            let canvas_height = height.saturating_add(padding * 2).max(1);
            let mut canvas = ImageBuffer::new(canvas_width, canvas_height);
            for y in 0..canvas_height {
                let y_ratio = if canvas_height > 1 {
                    y as f32 / (canvas_height - 1) as f32
                } else {
                    0.0
                };
                for x in 0..canvas_width {
                    let x_ratio = if canvas_width > 1 {
                        x as f32 / (canvas_width - 1) as f32
                    } else {
                        0.0
                    };
                    canvas.put_pixel(x, y, background(x_ratio, y_ratio));
                }
            }
            image::imageops::overlay(&mut canvas, &image, padding.into(), padding.into());
            canvas
        });
    }

    /// Crops a centered square, the most common screenshot-editor operation.
    pub fn crop_center_square(&mut self) {
        self.mutate(|image| {
            let (width, height) = image.dimensions();
            let side = width.min(height).max(1);
            let x = (width - side) / 2;
            let y = (height - side) / 2;
            image::imageops::crop_imm(&image, x, y, side, side).to_image()
        });
    }

    pub fn crop(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), String> {
        let (image_width, image_height) = self.image.dimensions();
        if width == 0
            || height == 0
            || x.saturating_add(width) > image_width
            || y.saturating_add(height) > image_height
        {
            return Err("crop rectangle is outside the screenshot".to_owned());
        }
        self.mutate(|image| image::imageops::crop_imm(&image, x, y, width, height).to_image());
        Ok(())
    }

    pub fn blur(&mut self, sigma: f32) {
        let sigma = sigma.clamp(0.5, 20.0);
        self.mutate(|image| image::imageops::blur(&image, sigma));
    }

    pub fn draw_rectangle(&mut self, margin: u32, color: Rgba<u8>, thickness: u32) {
        self.mutate(|mut image| {
            let (width, height) = image.dimensions();
            let margin = margin
                .min(width.saturating_sub(2) / 2)
                .min(height.saturating_sub(2) / 2);
            let thickness = thickness.max(1).min(width.min(height) / 2).max(1);
            let left = margin;
            let top = margin;
            let right = width.saturating_sub(1 + margin);
            let bottom = height.saturating_sub(1 + margin);
            for offset in 0..thickness {
                let left = left.saturating_add(offset);
                let right = right.saturating_sub(offset);
                let top = top.saturating_add(offset);
                let bottom = bottom.saturating_sub(offset);
                for x in left..=right {
                    image.put_pixel(x, top, color);
                    image.put_pixel(x, bottom, color);
                }
                for y in top..=bottom {
                    image.put_pixel(left, y, color);
                    image.put_pixel(right, y, color);
                }
            }
            image
        });
    }

    pub fn draw_arrow(
        &mut self,
        start: (u32, u32),
        end: (u32, u32),
        color: Rgba<u8>,
        thickness: u32,
    ) {
        self.mutate(|mut image| {
            draw_line(&mut image, start, end, color, thickness.max(1));
            let (width, height) = image.dimensions();
            let length = ((end.0 as f32 - start.0 as f32).powi(2)
                + (end.1 as f32 - start.1 as f32).powi(2))
            .sqrt()
            .max(1.0);
            let head = (length * 0.22).clamp(8.0, 42.0);
            let angle =
                ((end.1 as f32 - start.1 as f32).atan2(end.0 as f32 - start.0 as f32)).to_degrees();
            for offset in [-150.0_f32, 150.0] {
                let radians = (angle + offset).to_radians();
                let x = (end.0 as f32 + head * radians.cos())
                    .round()
                    .clamp(0.0, width.saturating_sub(1) as f32) as u32;
                let y = (end.1 as f32 + head * radians.sin())
                    .round()
                    .clamp(0.0, height.saturating_sub(1) as f32) as u32;
                draw_line(&mut image, end, (x, y), color, thickness.max(1));
            }
            image
        });
    }

    pub fn to_png_bytes(&self) -> Result<Vec<u8>, String> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        self.image
            .write_to(&mut bytes, image::ImageFormat::Png)
            .map_err(|error| format!("could not encode screenshot: {error}"))?;
        Ok(bytes.into_inner())
    }

    pub fn save_png(&self, directory: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("could not create screenshot folder: {error}"))?;
        let path = directory.join(format!("thandy-screenshot-{}.png", Uuid::new_v4()));
        self.image
            .save(&path)
            .map_err(|error| format!("could not save screenshot: {error}"))?;
        Ok(path)
    }

    pub fn save_png_to(&self, path: &Path) -> Result<(), String> {
        self.image
            .save(path)
            .map_err(|error| format!("could not save screenshot: {error}"))
    }

    fn mutate(&mut self, operation: impl FnOnce(RgbaImage) -> RgbaImage) {
        let previous = self.image.clone();
        let next = operation(previous.clone());
        self.undo.push(previous);
        if self.undo.len() > MAX_HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.image = next;
    }
}

fn draw_line(
    image: &mut RgbaImage,
    start: (u32, u32),
    end: (u32, u32),
    color: Rgba<u8>,
    thickness: u32,
) {
    let (width, height) = image.dimensions();
    let mut x0 = start.0 as i64;
    let mut y0 = start.1 as i64;
    let x1 = end.0 as i64;
    let y1 = end.1 as i64;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        stamp(image, x0, y0, color, thickness, width, height);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let doubled = error * 2;
        if doubled >= dy {
            error += dy;
            x0 += sx;
        }
        if doubled <= dx {
            error += dx;
            y0 += sy;
        }
    }
}

fn stamp(
    image: &mut RgbaImage,
    x: i64,
    y: i64,
    color: Rgba<u8>,
    thickness: u32,
    width: u32,
    height: u32,
) {
    let radius = thickness / 2;
    for offset_y in -(radius as i64)..=(radius as i64) {
        for offset_x in -(radius as i64)..=(radius as i64) {
            let px = x + offset_x;
            let py = y + offset_y;
            if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                image.put_pixel(px as u32, py as u32, color);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ScreenshotEditor {
        let image = RgbaImage::from_fn(120, 80, |x, y| {
            Rgba([(x % 255) as u8, (y % 255) as u8, 100, 255])
        });
        ScreenshotEditor::from_image(image)
    }

    #[test]
    fn crop_and_undo_redo_restore_dimensions() {
        let mut editor = sample();
        assert_eq!(editor.dimensions(), (120, 80));
        editor.crop_center_square();
        assert_eq!(editor.dimensions(), (80, 80));
        assert!(editor.undo());
        assert_eq!(editor.dimensions(), (120, 80));
        assert!(editor.redo());
        assert_eq!(editor.dimensions(), (80, 80));
        assert!(!editor.redo());
    }

    #[test]
    fn background_and_blur_change_pixels_without_changing_undo_contract() {
        let mut editor = sample();
        editor.add_background(10, |x, y| {
            Rgba([(x * 255.0) as u8, (y * 255.0) as u8, 40, 255])
        });
        assert_eq!(editor.dimensions(), (140, 100));
        editor.blur(2.0);
        assert!(editor.can_undo());
        let bytes = editor.to_png_bytes().expect("encode png");
        assert!(bytes.starts_with(b"\x89PNG"));
    }

    #[test]
    fn annotations_change_pixels_and_validates_crop() {
        let mut editor = sample();
        let before = editor.image().get_pixel(0, 0).0;
        editor.draw_rectangle(0, Rgba(ANNOTATION_COLOR), 2);
        assert_ne!(editor.image().get_pixel(0, 0).0, before);
        editor.draw_arrow((10, 10), (80, 50), Rgba(CROP_COLOR), 3);
        assert!(editor.crop(0, 0, 20, 20).is_ok());
        assert!(editor.crop(10, 10, 20, 20).is_err());
    }

    #[test]
    fn saves_png_to_directory_and_explicit_path() {
        let editor = sample();
        let directory = std::env::temp_dir().join(format!("thandy-shot-{}", Uuid::new_v4()));
        let path = editor.save_png(&directory).expect("save png");
        assert!(path.exists());
        let explicit = directory.join("explicit.png");
        editor.save_png_to(&explicit).expect("save explicit png");
        assert!(explicit.exists());
        let _ = std::fs::remove_dir_all(directory);
    }
}
