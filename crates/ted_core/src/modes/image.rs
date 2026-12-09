//! Image mode: visiting a PNG, JPEG, GIF (its first frame), WebP or BMP file shows the
//! picture instead of its bytes. It starts shrunk to fit the window; `+` / `-` zoom, `0`
//! fits it again, `1` shows it at actual size and the arrows pan a zoomed image. Changes
//! on disk reload it, keeping the zoom when the size is unchanged.
//!
//! The buffer is drawn by a `BufferRenderer` and holds no text. Files decode on a job
//! thread, and the frame carries the decoded pixels for the frontend to scale.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use image::{DynamicImage, ImageFormat, ImageReader};

use crate::buffer::{Buffer, BufferId};
use crate::commands::external_changes;
use crate::editor::Editor;
use crate::face::FaceId;
use crate::frame::{Frame, Image, Rect};
use crate::mode::Mode;
use crate::view::{BufferRenderer, RenderCtx};

pub const MODE: &str = "Image";

/// Each zoom step multiplies or divides the scale by this.
const ZOOM_STEP: f32 = 1.25;
const MIN_SCALE: f32 = 1.0 / 64.0;
const MAX_SCALE: f32 = 64.0;
/// Each pan step moves this fraction of the window.
const PAN_STEP: f32 = 0.1;

enum Content {
    Loading,
    Shown { image: Arc<Image>, format: &'static str },
    Failed(String),
}

#[derive(Clone, Copy)]
enum Zoom {
    /// Shrunk to fit the window, never enlarged.
    Fit,
    Scale(f32),
}

/// An image buffer's picture and how it is placed, shared by its commands and renderer.
struct Viewer {
    content: Content,
    zoom: Zoom,
    /// The point of the image, in image pixels, at the window's center along each axis
    /// where the image is larger than the window.
    center: (f32, f32),
    /// The window area of the last frame, in pixels, and the scale `Fit` had in it.
    area: (f32, f32),
    fit: f32,
    /// Bumped by every load, so only the latest decode is shown.
    load: u64,
}

impl Viewer {
    fn scale(&self) -> f32 {
        match self.zoom {
            Zoom::Fit => self.fit,
            Zoom::Scale(scale) => scale,
        }
    }

    fn zoom(&mut self, factor: f32) {
        self.zoom = Zoom::Scale((self.scale() * factor).clamp(MIN_SCALE, MAX_SCALE));
    }

    fn fit(&mut self) {
        self.zoom = Zoom::Fit;
        if let Content::Shown { image, .. } = &self.content {
            self.center = (image.width as f32 / 2.0, image.height as f32 / 2.0);
        }
    }

    /// Moves the view by `(dx, dy)` pan steps; rendering keeps it on the image.
    fn pan(&mut self, (dx, dy): (f32, f32)) {
        let step = PAN_STEP / self.scale();
        self.center.0 += dx * step * self.area.0;
        self.center.1 += dy * step * self.area.1;
    }

    /// Where `image` goes in `area` at the current zoom: centered along each axis it
    /// fits in, else panned to `center`, which is kept from showing past the image's edge.
    fn place(&mut self, image: &Image, area: Rect) -> Rect {
        let (w, h) = (image.width as f32, image.height as f32);
        self.area = (area.w, area.h);
        self.fit = (area.w / w).min(area.h / h).min(1.0);
        let scale = self.scale();
        let offset = |center: &mut f32, len: f32, extent: f32| {
            if len * scale <= extent {
                return (extent - len * scale) / 2.0;
            }
            let half = extent / 2.0 / scale;
            *center = center.clamp(half, len - half);
            extent / 2.0 - *center * scale
        };
        let x = offset(&mut self.center.0, w, area.w);
        let y = offset(&mut self.center.1, h, area.h);
        Rect::new((area.x + x).round(), (area.y + y).round(), (w * scale).round(), (h * scale).round())
    }
}

/// Buffer-local handle on an image buffer's viewer.
#[derive(Default)]
struct ImageBuffer(Option<Rc<RefCell<Viewer>>>);

struct ImageRenderer(Rc<RefCell<Viewer>>);

impl BufferRenderer for ImageRenderer {
    fn render(&mut self, frame: &mut Frame, area: Rect, _focused: bool, cx: &RenderCtx) {
        frame.fill_rect(area, cx.faces.bg(FaceId::DEFAULT));
        if area.is_empty() {
            return;
        }
        let mut viewer = self.0.borrow_mut();
        let message = match &viewer.content {
            Content::Shown { image, .. } => {
                let image = image.clone();
                let rect = viewer.place(&image, area);
                frame.draw_image(image, rect, area);
                return;
            }
            Content::Loading => "Loading…".to_string(),
            Content::Failed(e) => format!("Cannot show this image: {}", e),
        };
        frame.draw_text_clipped(area.x + cx.metrics.char_w, area.y, message, cx.faces.text(FaceId::DEFAULT), area);
    }

    fn modeline(&self) -> String {
        let viewer = self.0.borrow();
        match &viewer.content {
            Content::Shown { image, format } => {
                format!("   {}x{} {}   {}%", image.width, image.height, format, (viewer.scale() * 100.0).round())
            }
            Content::Loading | Content::Failed(_) => String::new(),
        }
    }
}

pub fn register(ed: &mut Editor) {
    let c = &mut ed.commands;
    c.register("image-zoom-in", "Enlarge the image", |ed, _| adjust(ed, |v| v.zoom(ZOOM_STEP)));
    c.register("image-zoom-out", "Shrink the image", |ed, _| adjust(ed, |v| v.zoom(1.0 / ZOOM_STEP)));
    c.register("image-fit", "Shrink the image to fit the window", |ed, _| adjust(ed, Viewer::fit));
    c.register("image-actual-size", "Show the image at its actual size", |ed, _| {
        adjust(ed, |v| v.zoom = Zoom::Scale(1.0))
    });
    let pans = [
        ("image-pan-left", "Pan a zoomed image left", (-1.0, 0.0)),
        ("image-pan-right", "Pan a zoomed image right", (1.0, 0.0)),
        ("image-pan-up", "Pan a zoomed image up", (0.0, -1.0)),
        ("image-pan-down", "Pan a zoomed image down", (0.0, 1.0)),
    ];
    for (name, doc, step) in pans {
        c.register(name, doc, move |ed, _| adjust(ed, |v| v.pan(step)));
    }
    c.register("image-revert", "Read the image from its file again", |ed, _| {
        let id = ed.active_buffer_id();
        if reload(ed, id) {
            ed.set_status("Reloading image");
        }
    });

    ed.define_mode(
        Mode::new(MODE)
            .special()
            .revert("image-revert")
            .help_group("Zoom", &["image-zoom-in", "image-zoom-out", "image-fit", "image-actual-size"])
            .help_group("Pan", &["image-pan-left", "image-pan-right", "image-pan-up", "image-pan-down"])
            .keys(&[
                ("+", "image-zoom-in"),
                ("=", "image-zoom-in"),
                ("-", "image-zoom-out"),
                ("0", "image-fit"),
                ("1", "image-actual-size"),
                ("<left>", "image-pan-left"),
                ("C-b", "image-pan-left"),
                ("<right>", "image-pan-right"),
                ("C-f", "image-pan-right"),
                ("<up>", "image-pan-up"),
                ("C-p", "image-pan-up"),
                ("<down>", "image-pan-down"),
                ("C-n", "image-pan-down"),
            ]),
    );
}

/// Whether `path` names an image this mode decodes, going by its extension.
pub fn is_image(path: &Path) -> bool {
    ImageFormat::from_path(path).is_ok_and(|format| format.reading_enabled())
}

/// The image buffer visiting `path`, created (and its file read) if none is open, without
/// showing it. An open one whose file changed is read again.
pub(crate) fn visit(ed: &mut Editor, path: &Path) -> BufferId {
    if let Some(id) = ed.buffers.find_path(path) {
        if ed.buffers[id].is_modified_on_disk() {
            reload(ed, id);
        }
        return id;
    }
    let viewer = Rc::new(RefCell::new(Viewer {
        content: Content::Loading,
        zoom: Zoom::Fit,
        center: (0.0, 0.0),
        area: (0.0, 0.0),
        fit: 1.0,
        load: 0,
    }));
    let mut buf = Buffer::new("", "");
    buf.set_path(path);
    if let Some(mode) = ed.modes.get(MODE) {
        buf.set_mode(mode);
    }
    buf.set_renderer(Some(Box::new(ImageRenderer(viewer.clone()))));
    buf.local_mut::<ImageBuffer>().0 = Some(viewer);
    let id = ed.add_buffer(buf);
    external_changes::track(ed, id);
    reload(ed, id);
    id
}

/// Reads buffer `id`'s image from its file again, on a job thread; the old picture stays
/// up until the new one is decoded. Returns false if the buffer shows no image.
pub(crate) fn reload(ed: &mut Editor, id: BufferId) -> bool {
    let buf = &mut ed.buffers[id];
    let (Some(path), Some(viewer)) =
        (buf.path().map(Path::to_path_buf), buf.local::<ImageBuffer>().and_then(|b| b.0.clone()))
    else {
        return false;
    };
    // Before reading, so a write during the decode reloads it again.
    buf.acknowledge_disk_version();
    let load = {
        let mut viewer = viewer.borrow_mut();
        viewer.load += 1;
        viewer.load
    };
    ed.spawn(move |ctx| {
        let decoded = decode(&path);
        ctx.send(move |ed| show(ed, id, load, decoded));
    });
    true
}

/// Shows load `load` of buffer `id`'s image, unless a later load has started.
fn show(ed: &mut Editor, id: BufferId, load: u64, decoded: Result<(Image, &'static str), String>) {
    let Some(viewer) = ed.buffers.get(id).and_then(|b| b.local::<ImageBuffer>()).and_then(|b| b.0.as_ref()) else {
        return;
    };
    let mut viewer = viewer.borrow_mut();
    if viewer.load != load {
        return;
    }
    viewer.content = match decoded {
        Ok((image, format)) => {
            let resized = match &viewer.content {
                Content::Shown { image: old, .. } => (old.width, old.height) != (image.width, image.height),
                Content::Loading | Content::Failed(_) => true,
            };
            let image = Arc::new(image);
            if resized {
                viewer.zoom = Zoom::Fit;
                viewer.center = (image.width as f32 / 2.0, image.height as f32 / 2.0);
            }
            Content::Shown { image, format }
        }
        Err(e) => Content::Failed(e),
    };
}

/// Runs `change` on the active buffer's viewer, if it is an image buffer.
fn adjust(ed: &mut Editor, change: impl FnOnce(&mut Viewer)) {
    if let Some(viewer) = ed.active_buffer().local::<ImageBuffer>().and_then(|b| b.0.as_ref()) {
        change(&mut viewer.borrow_mut());
    }
}

fn decode(path: &Path) -> Result<(Image, &'static str), String> {
    let reader = ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| e.to_string())?;
    let format = reader.format().map_or("image", format_name);
    let decoded = reader.decode().map_err(|e| e.to_string())?;
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return Err("the image is empty".to_string());
    }
    let argb = |r: u8, g: u8, b: u8, a: u8| u32::from_be_bytes([a, r, g, b]);
    // Opaque RGB (JPEG) converts directly, without an RGBA copy in between.
    let pixels = match decoded {
        DynamicImage::ImageRgb8(rgb) => {
            rgb.as_raw().as_chunks().0.iter().map(|&[r, g, b]| argb(r, g, b, 255)).collect()
        }
        other => other.into_rgba8().as_raw().as_chunks().0.iter().map(|&[r, g, b, a]| argb(r, g, b, a)).collect(),
    };
    Ok((Image { width, height, pixels }, format))
}

fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        ImageFormat::WebP => "WebP",
        ImageFormat::Bmp => "BMP",
        _ => "image",
    }
}
