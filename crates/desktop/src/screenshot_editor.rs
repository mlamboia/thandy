use std::path::{Path, PathBuf};

use image::RgbaImage;
use uuid::Uuid;

const MAX_HISTORY: usize = 48;
pub const ANNOTATION_COLOR: [u8; 4] = [214, 91, 255, 255];
#[cfg(test)]
pub const CROP_COLOR: [u8; 4] = [83, 221, 184, 255];

/// A drawing the user made on top of the screenshot. Coordinates are in image
/// pixels so the shapes survive window resizes and can be replayed at any zoom.
#[derive(Debug, Clone)]
pub enum Shape {
    Stroke {
        points: Vec<(f32, f32)>,
        color: [u8; 4],
        width: u32,
    },
    Line {
        start: (f32, f32),
        end: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Arrow {
        start: (f32, f32),
        end: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Rectangle {
        start: (f32, f32),
        end: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
    Ellipse {
        start: (f32, f32),
        end: (f32, f32),
        color: [u8; 4],
        width: u32,
    },
}

enum Change {
    Shape(Shape),
    Shapes(Vec<Shape>),
    Base {
        previous: RgbaImage,
        previous_shapes: Vec<Shape>,
    },
}

/// Non-destructive screenshot annotator: the base bitmap stays untouched while
/// every drawing is kept as a shape. Rendering replays the shapes on demand, so
/// undo/redo is cheap and a background change does not erase annotations.
pub struct ScreenshotEditor {
    base: RgbaImage,
    shapes: Vec<Shape>,
    undo: Vec<Change>,
    redo: Vec<Change>,
}

impl ScreenshotEditor {
    pub fn from_image(image: RgbaImage) -> Self {
        Self {
            base: image,
            shapes: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.base.dimensions()
    }

    #[cfg(test)]
    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn add_shape(&mut self, shape: Shape) {
        self.undo.push(Change::Shape(shape.clone()));
        if self.undo.len() > MAX_HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.shapes.push(shape);
    }

    /// Moves every annotation by `dx, dy`. Used when the capture shifts inside
    /// the composition (for example when a window header is added or removed).
    pub fn translate_shapes(&mut self, dx: f32, dy: f32) {
        for shape in &mut self.shapes {
            match shape {
                Shape::Stroke { points, .. } => {
                    for point in points {
                        point.0 += dx;
                        point.1 += dy;
                    }
                }
                Shape::Line { start, end, .. }
                | Shape::Arrow { start, end, .. }
                | Shape::Rectangle { start, end, .. }
                | Shape::Ellipse { start, end, .. } => {
                    start.0 += dx;
                    start.1 += dy;
                    end.0 += dx;
                    end.1 += dy;
                }
            }
        }
    }

    pub fn clear_shapes(&mut self) {
        if self.shapes.is_empty() {
            return;
        }
        let previous = std::mem::take(&mut self.shapes);
        self.undo.push(Change::Shapes(previous));
        if self.undo.len() > MAX_HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    pub fn undo(&mut self) -> bool {
        let Some(change) = self.undo.pop() else {
            return false;
        };
        match change {
            Change::Shape(_) => {
                if let Some(removed) = self.shapes.pop() {
                    self.redo.push(Change::Shape(removed));
                } else {
                    return false;
                }
            }
            Change::Shapes(previous) => {
                let current = std::mem::replace(&mut self.shapes, previous);
                self.redo.push(Change::Shapes(current));
            }
            Change::Base {
                previous,
                previous_shapes,
            } => {
                let current_base = std::mem::replace(&mut self.base, previous);
                let current_shapes = std::mem::replace(&mut self.shapes, previous_shapes);
                self.redo.push(Change::Base {
                    previous: current_base,
                    previous_shapes: current_shapes,
                });
            }
        }
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(change) = self.redo.pop() else {
            return false;
        };
        match change {
            Change::Shape(shape) => {
                self.undo.push(Change::Shape(shape.clone()));
                self.shapes.push(shape);
            }
            Change::Shapes(previous) => {
                let current = std::mem::replace(&mut self.shapes, previous);
                self.undo.push(Change::Shapes(current));
            }
            Change::Base {
                previous,
                previous_shapes,
            } => {
                let current_base = std::mem::replace(&mut self.base, previous);
                let current_shapes = std::mem::replace(&mut self.shapes, previous_shapes);
                self.undo.push(Change::Base {
                    previous: current_base,
                    previous_shapes: current_shapes,
                });
            }
        }
        true
    }

    /// Replaces the composed base (for example after switching the background)
    /// while keeping the annotations already drawn on top of it.
    pub fn replace_base(&mut self, base: RgbaImage) {
        self.base = base;
        self.undo.clear();
        self.redo.clear();
    }

    /// Crops a centered square, the most common screenshot-editor operation.
    pub fn crop_center_square(&mut self) {
        self.crop_center_aspect(1, 1)
            .expect("the centered square always fits the image");
    }

    /// Crops the largest centered rectangle with the given aspect ratio.
    pub fn crop_center_aspect(
        &mut self,
        ratio_width: u32,
        ratio_height: u32,
    ) -> Result<(), String> {
        if ratio_width == 0 || ratio_height == 0 {
            return Err("aspect ratio must be positive".to_owned());
        }
        let (image_width, image_height) = self.base.dimensions();
        if image_width == 0 || image_height == 0 {
            return Err("the screenshot has no pixels to crop".to_owned());
        }
        let target = ratio_width as f64 / ratio_height as f64;
        let current = f64::from(image_width) / f64::from(image_height);
        let (crop_width, crop_height) = if current > target {
            let width = (f64::from(image_height) * target) as u32;
            (width.clamp(1, image_width), image_height)
        } else {
            let height = (f64::from(image_width) / target) as u32;
            (image_width, height.clamp(1, image_height))
        };
        let x = (image_width - crop_width) / 2;
        let y = (image_height - crop_height) / 2;
        self.crop(x, y, crop_width, crop_height)
    }

    pub fn crop(&mut self, x: u32, y: u32, width: u32, height: u32) -> Result<(), String> {
        let (image_width, image_height) = self.base.dimensions();
        if width == 0
            || height == 0
            || x.saturating_add(width) > image_width
            || y.saturating_add(height) > image_height
        {
            return Err("crop rectangle is outside the screenshot".to_owned());
        }
        self.record_base_change();
        self.base = image::imageops::crop_imm(&self.base, x, y, width, height).to_image();
        // Annotations were positioned against the previous frame; dropping them
        // keeps the canvas honest, and undo restores both the base and the shapes.
        self.shapes.clear();
        Ok(())
    }

    pub fn blur(&mut self, sigma: f32) {
        let sigma = sigma.clamp(0.5, 20.0);
        self.record_base_change();
        self.base = image::imageops::blur(&self.base, sigma);
    }

    /// Composes the base bitmap with every annotation, in draw order.
    pub fn render(&self) -> RgbaImage {
        let mut image = self.base.clone();
        for shape in &self.shapes {
            draw_shape_on(&mut image, shape);
        }
        image
    }

    #[cfg(test)]
    pub fn to_png_bytes(&self) -> Result<Vec<u8>, String> {
        let mut bytes = std::io::Cursor::new(Vec::new());
        self.render()
            .write_to(&mut bytes, image::ImageFormat::Png)
            .map_err(|error| format!("could not encode screenshot: {error}"))?;
        Ok(bytes.into_inner())
    }

    pub fn save_png(&self, directory: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("could not create screenshot folder: {error}"))?;
        let path = directory.join(format!("thandy-screenshot-{}.png", Uuid::new_v4()));
        self.save_png_to(&path)?;
        Ok(path)
    }

    pub fn save_png_to(&self, path: &Path) -> Result<(), String> {
        self.render()
            .save(path)
            .map_err(|error| format!("could not save screenshot: {error}"))
    }

    fn record_base_change(&mut self) {
        self.undo.push(Change::Base {
            previous: self.base.clone(),
            previous_shapes: self.shapes.clone(),
        });
        if self.undo.len() > MAX_HISTORY {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
}

/// Paints a shape over an existing bitmap. Used for committed annotations and
/// for the live draft preview while the user is still dragging.
pub fn draw_shape_on(image: &mut RgbaImage, shape: &Shape) {
    apply_shape(image, shape);
}

fn apply_shape(image: &mut RgbaImage, shape: &Shape) {
    match shape {
        Shape::Stroke {
            points,
            color,
            width,
        } => {
            if points.len() == 1 {
                stamp(
                    image,
                    points[0].0.round() as i64,
                    points[0].1.round() as i64,
                    *color,
                    *width,
                );
            }
            for pair in points.windows(2) {
                draw_line(image, pair[0], pair[1], *color, *width);
            }
        }
        Shape::Line {
            start,
            end,
            color,
            width,
        } => draw_line(image, *start, *end, *color, *width),
        Shape::Arrow {
            start,
            end,
            color,
            width,
        } => {
            draw_line(image, *start, *end, *color, *width);
            draw_arrow_head(image, *start, *end, *color, *width);
        }
        Shape::Rectangle {
            start,
            end,
            color,
            width,
        } => {
            let left = start.0.min(end.0);
            let right = start.0.max(end.0);
            let top = start.1.min(end.1);
            let bottom = start.1.max(end.1);
            draw_line(image, (left, top), (right, top), *color, *width);
            draw_line(image, (right, top), (right, bottom), *color, *width);
            draw_line(image, (right, bottom), (left, bottom), *color, *width);
            draw_line(image, (left, bottom), (left, top), *color, *width);
        }
        Shape::Ellipse {
            start,
            end,
            color,
            width,
        } => {
            let center_x = (start.0 + end.0) / 2.0;
            let center_y = (start.1 + end.1) / 2.0;
            let radius_x = ((end.0 - start.0) / 2.0).abs();
            let radius_y = ((end.1 - start.1) / 2.0).abs();
            if radius_x < 0.5 || radius_y < 0.5 {
                return;
            }
            let steps = ((radius_x + radius_y) * 2.5).clamp(64.0, 1440.0) as u32;
            for step in 0..=steps {
                let angle = std::f32::consts::TAU * step as f32 / steps as f32;
                stamp(
                    image,
                    (center_x + radius_x * angle.cos()).round() as i64,
                    (center_y + radius_y * angle.sin()).round() as i64,
                    *color,
                    *width,
                );
            }
        }
    }
}

fn draw_arrow_head(
    image: &mut RgbaImage,
    start: (f32, f32),
    end: (f32, f32),
    color: [u8; 4],
    thickness: u32,
) {
    let length = ((end.0 - start.0).powi(2) + (end.1 - start.1).powi(2))
        .sqrt()
        .max(1.0);
    let head = (length * 0.22).clamp(8.0, 42.0);
    let angle = (end.1 - start.1).atan2(end.0 - start.0).to_degrees();
    for offset in [-150.0_f32, 150.0] {
        let radians = (angle + offset).to_radians();
        let point = (end.0 + head * radians.cos(), end.1 + head * radians.sin());
        draw_line(image, end, point, color, thickness);
    }
}

fn draw_line(
    image: &mut RgbaImage,
    start: (f32, f32),
    end: (f32, f32),
    color: [u8; 4],
    thickness: u32,
) {
    let mut x0 = start.0.round() as i64;
    let mut y0 = start.1.round() as i64;
    let x1 = end.0.round() as i64;
    let y1 = end.1.round() as i64;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut error = dx + dy;
    loop {
        stamp(image, x0, y0, color, thickness);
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

fn stamp(image: &mut RgbaImage, x: i64, y: i64, color: [u8; 4], thickness: u32) {
    let (width, height) = image.dimensions();
    let radius = thickness.max(1) / 2;
    for offset_y in -(radius as i64)..=(radius as i64) {
        for offset_x in -(radius as i64)..=(radius as i64) {
            // Round the brush footprint so thick annotations look hand-drawn
            // instead of square, while still keeping 1px tools crisp.
            if radius > 1
                && offset_x * offset_x + offset_y * offset_y > (radius as i64) * (radius as i64)
            {
                continue;
            }
            let px = x + offset_x;
            let py = y + offset_y;
            if px >= 0 && py >= 0 && (px as u32) < width && (py as u32) < height {
                let index = ((py as u32 * width + px as u32) * 4) as usize;
                if color[3] == 255 {
                    image.as_mut()[index..index + 4].copy_from_slice(&color);
                } else {
                    let destination = [
                        image.as_raw()[index],
                        image.as_raw()[index + 1],
                        image.as_raw()[index + 2],
                        image.as_raw()[index + 3],
                    ];
                    let blended = blend_over(destination, color);
                    image.as_mut()[index..index + 4].copy_from_slice(&blended);
                }
            }
        }
    }
}

fn blend_over(destination: [u8; 4], source: [u8; 4]) -> [u8; 4] {
    let source_alpha = f32::from(source[3]) / 255.0;
    let destination_alpha = f32::from(destination[3]) / 255.0;
    let out_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if out_alpha <= f32::EPSILON {
        return [0, 0, 0, 0];
    }
    let mut output = [0u8; 4];
    for channel in 0..3 {
        let value = (f32::from(source[channel]) * source_alpha
            + f32::from(destination[channel]) * destination_alpha * (1.0 - source_alpha))
            / out_alpha;
        output[channel] = value.round().clamp(0.0, 255.0) as u8;
    }
    output[3] = (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgba;

    fn sample() -> ScreenshotEditor {
        let image = RgbaImage::from_fn(120, 80, |x, y| {
            Rgba([(x % 255) as u8, (y % 255) as u8, 100, 255])
        });
        ScreenshotEditor::from_image(image)
    }

    fn red_rectangle() -> Shape {
        Shape::Rectangle {
            start: (2.0, 2.0),
            end: (100.0, 60.0),
            color: [255, 0, 0, 255],
            width: 3,
        }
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
    fn blur_preserves_annotations_and_undo_keeps_shapes() {
        let mut editor = sample();
        editor.add_shape(red_rectangle());
        editor.blur(2.0);
        assert_eq!(editor.shapes().len(), 1);
        assert!(editor.can_undo());
        assert!(editor.undo());
        assert_eq!(editor.shapes().len(), 1);
        let bytes = editor.to_png_bytes().expect("encode png");
        assert!(bytes.starts_with(b"\x89PNG"));
    }

    #[test]
    fn shapes_change_pixels_and_clear_is_undoable() {
        let mut editor = sample();
        let before = editor.render().get_pixel(0, 0).0;
        editor.add_shape(red_rectangle());
        let after = editor.render().get_pixel(4, 2).0;
        assert_ne!(before, after);
        assert_eq!(after, [255, 0, 0, 255]);
        editor.clear_shapes();
        assert!(editor.shapes().is_empty());
        assert!(editor.undo());
        assert_eq!(editor.shapes().len(), 1);
    }

    #[test]
    fn annotations_survive_a_background_swap_and_crop_validates() {
        let mut editor = sample();
        editor.add_shape(red_rectangle());
        editor.replace_base(RgbaImage::from_pixel(120, 80, Rgba([0, 0, 0, 255])));
        assert_eq!(editor.shapes().len(), 1);
        assert!(editor.crop(0, 0, 20, 20).is_ok());
        assert!(editor.crop(10, 10, 20, 20).is_err());
    }

    #[test]
    fn translate_shapes_moves_every_annotation_by_the_same_delta() {
        let mut editor = sample();
        editor.add_shape(Shape::Stroke {
            points: vec![(1.0, 2.0), (3.0, 4.0)],
            color: [1, 2, 3, 255],
            width: 2,
        });
        editor.add_shape(red_rectangle());
        editor.translate_shapes(10.0, -5.0);
        match &editor.shapes()[0] {
            Shape::Stroke { points, .. } => {
                assert_eq!(points, &vec![(11.0, -3.0), (13.0, -1.0)]);
            }
            other => panic!("unexpected shape {other:?}"),
        }
        match &editor.shapes()[1] {
            Shape::Rectangle { start, end, .. } => {
                assert_eq!((*start, *end), ((12.0, -3.0), (110.0, 55.0)));
            }
            other => panic!("unexpected shape {other:?}"),
        }
    }

    #[test]
    fn every_tool_renders_without_panicking() {
        let mut editor = sample();
        editor.add_shape(Shape::Stroke {
            points: vec![(10.0, 10.0), (20.0, 22.0), (40.0, 18.0)],
            color: ANNOTATION_COLOR,
            width: 4,
        });
        editor.add_shape(Shape::Line {
            start: (5.0, 70.0),
            end: (115.0, 70.0),
            color: CROP_COLOR,
            width: 2,
        });
        editor.add_shape(Shape::Arrow {
            start: (10.0, 10.0),
            end: (80.0, 50.0),
            color: CROP_COLOR,
            width: 3,
        });
        editor.add_shape(red_rectangle());
        editor.add_shape(Shape::Ellipse {
            start: (10.0, 10.0),
            end: (60.0, 40.0),
            color: [0, 255, 0, 180],
            width: 3,
        });
        assert_eq!(editor.shapes().len(), 5);
        assert_eq!(editor.render().dimensions(), (120, 80));
    }

    #[test]
    fn crop_center_aspect_keeps_the_requested_ratio_and_is_undoable() {
        let mut editor = sample();
        editor.crop_center_aspect(16, 9).expect("crop 16:9");
        assert_eq!(editor.dimensions(), (120, 67));
        assert!(editor.undo());
        assert_eq!(editor.dimensions(), (120, 80));
        editor.crop_center_aspect(4, 3).expect("crop 4:3");
        assert_eq!(editor.dimensions(), (106, 80));
        assert!(editor.crop_center_aspect(0, 3).is_err());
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
