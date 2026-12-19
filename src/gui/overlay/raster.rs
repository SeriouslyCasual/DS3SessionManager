//! egui's shapes to pixels, on the processor.
//!
//! The overlay is drawn without the graphics card, so this module does what
//! egui's GPU back ends do, in plain code:
//! - each mesh triangle is filled at pixel centres, with a top-left fill
//!   rule on a fixed-point grid of 1/256 pixel, so a pixel on an edge two
//!   triangles share is drawn once, never twice and never not at all;
//! - the vertex colour and texture coordinate are interpolated across the
//!   triangle; the texel is multiplied by the colour (both premultiplied,
//!   in gamma space) and blended "source over" onto the picture:
//!   `dst = src + dst * (1 - src.a)`, as egui_glow's blend state does;
//! - textures are sampled the way their options ask (nearest or bilinear,
//!   with the wrap mode), on their full-size level only (no mipmaps).
//!
//! egui anti-aliases by feathering (thin edge triangles whose alpha goes to
//! zero), so correct interpolation is all the smoothing needed.
//!
//! Nothing here can panic on odd input: positions that are not finite skip
//! their triangle, far ones are clamped, indices out of range are skipped,
//! and every pixel loop is bounded by the clip rectangle and the picture.

use eframe::egui;
use egui::epaint::{ImageData, ImageDelta, Mesh, Primitive, TextureId, Vertex};
use egui::{Color32, Rect, TextureFilter, TextureOptions, TextureWrapMode};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

/// Sub-pixel steps per pixel on the fixed-point grid (8 bits).
const SUB: i64 = 256;
/// Half a pixel on the grid: a pixel's centre.
const HALF: i64 = SUB / 2;
/// The farthest a vertex may lie from the origin, in pixels. Farther ones
/// are clamped, which keeps every edge product inside an `i64`.
const MAX_PX: f32 = (1 << 20) as f32;

/// A picture: premultiplied `0xAARRGGBB` pixels, top row first (the byte
/// order Windows wants for a layered window).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Canvas {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
}

impl Canvas {
    /// A fully transparent picture.
    pub fn new(width: u32, height: u32) -> Self {
        Canvas {
            width,
            height,
            pixels: vec![0; width as usize * height as usize],
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    /// Every pixel back to transparent.
    #[cfg(test)]
    pub fn clear(&mut self) {
        self.pixels.fill(0);
    }

    /// The picture as a 24-bit BMP file, laid over a solid `backdrop`
    /// colour (RGB). For looking at pictures on disk.
    #[cfg(test)]
    pub fn to_bmp(&self, backdrop: [u8; 3]) -> Vec<u8> {
        const HEADERS: usize = 14 + 40;
        let width = self.width as usize;
        let height = self.height as usize;
        let row = (width * 3 + 3) & !3;
        let data = row * height;
        let file = HEADERS + data;
        let field = |v: usize| u32::try_from(v).unwrap_or(u32::MAX).to_le_bytes();

        let mut out = Vec::with_capacity(file);
        // The file header.
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&field(file));
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&field(HEADERS));
        // The info header (BITMAPINFOHEADER); a positive height means the
        // rows are stored bottom-up.
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&field(width));
        out.extend_from_slice(&field(height));
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // no compression
        out.extend_from_slice(&field(data));
        out.extend_from_slice(&2835u32.to_le_bytes()); // 72 dpi
        out.extend_from_slice(&2835u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        let over = |c: u32, alpha: u32, back: u8| -> u8 {
            let v = c * 255 + u32::from(back) * (255 - alpha);
            ((v + 127) / 255).min(255) as u8
        };
        for y in (0..height).rev() {
            let start = y * width;
            let line = self.pixels.get(start..start + width).unwrap_or(&[]);
            for &p in line {
                let [a, r, g, b] = p.to_be_bytes().map(u32::from);
                out.push(over(b, a, backdrop[2]));
                out.push(over(g, a, backdrop[1]));
                out.push(over(r, a, backdrop[0]));
            }
            out.resize(out.len() + row - width * 3, 0);
        }
        out
    }

    /// Sets every pixel of `area` (already inside the canvas) to `value`.
    fn fill(&mut self, area: PixelRect, value: u32) {
        let width = self.width as usize;
        for y in area.y0..area.y1 {
            let start = y as usize * width;
            if let Some(line) = self
                .pixels
                .get_mut(start + area.x0 as usize..start + area.x1 as usize)
            {
                line.fill(value);
            }
        }
    }
}

/// One texture, kept as egui gave it (premultiplied texels).
struct Texture {
    width: usize,
    height: usize,
    texels: Vec<Color32>,
    options: TextureOptions,
}

impl Texture {
    /// The texel at `(x, y)` after wrapping, as `[r, g, b, a]` in 0..=255.
    fn texel(&self, x: i64, y: i64) -> [f32; 4] {
        let wrap = self.options.wrap_mode;
        let x = wrap_index(x, self.width, wrap);
        let y = wrap_index(y, self.height, wrap);
        match self.texels.get(y * self.width + x) {
            Some(c) => c.to_array().map(f32::from),
            None => [0.0; 4],
        }
    }

    /// The colour at normalized `(u, v)`, as `[r, g, b, a]` in 0..=255.
    fn sample(&self, u: f32, v: f32, filter: TextureFilter) -> [f32; 4] {
        if self.width == 0 || self.height == 0 {
            return [0.0; 4];
        }
        let x = u * self.width as f32;
        let y = v * self.height as f32;
        match filter {
            TextureFilter::Nearest => self.texel(x.floor() as i64, y.floor() as i64),
            TextureFilter::Linear => {
                // Texel centres sit at half steps, as on the graphics card.
                let (x, y) = (x - 0.5, y - 0.5);
                let (fx, fy) = (x.floor(), y.floor());
                let (tx, ty) = (x - fx, y - fy);
                let (x0, y0) = (fx as i64, fy as i64);
                let (x1, y1) = (x0.saturating_add(1), y0.saturating_add(1));
                let a = self.texel(x0, y0);
                let b = self.texel(x1, y0);
                let c = self.texel(x0, y1);
                let d = self.texel(x1, y1);
                std::array::from_fn(|i| {
                    let top = a[i] + (b[i] - a[i]) * tx;
                    let bottom = c[i] + (d[i] - c[i]) * tx;
                    top + (bottom - top) * ty
                })
            }
        }
    }

    /// Copies `image` in with its top-left texel at `[x, y]`; the part that
    /// falls outside is dropped.
    fn patch(&mut self, [x, y]: [usize; 2], image: &egui::ColorImage) {
        if x >= self.width {
            return;
        }
        let (pw, ph) = (image.width(), image.height());
        let source = image.pixels();
        let cols = pw.min(self.width - x);
        for row in 0..ph {
            let Some(ty) = y.checked_add(row).filter(|&ty| ty < self.height) else {
                break;
            };
            let Some(to) = ty.checked_mul(self.width).and_then(|t| t.checked_add(x)) else {
                break;
            };
            let from = row * pw;
            if let (Some(src), Some(dst)) = (
                source.get(from..from + cols),
                self.texels.get_mut(to..to + cols),
            ) {
                dst.copy_from_slice(src);
            }
        }
    }
}

/// A texel index wrapped into `0..n` (`n` > 0).
fn wrap_index(i: i64, n: usize, mode: TextureWrapMode) -> usize {
    let n = n as i64;
    let i = match mode {
        TextureWrapMode::ClampToEdge => i.clamp(0, n - 1),
        TextureWrapMode::Repeat => i.rem_euclid(n),
        TextureWrapMode::MirroredRepeat => {
            let m = i.rem_euclid(2 * n);
            if m < n { m } else { 2 * n - 1 - m }
        }
    };
    i as usize
}

/// The textures egui's meshes refer to (its font atlas), kept in memory.
#[derive(Default)]
pub struct Textures {
    map: HashMap<TextureId, Texture>,
    /// Freed by the last delta: egui frees after painting, so they go at
    /// the next update.
    freed: Vec<TextureId>,
}

impl Textures {
    /// [`Self::update`], then empties `delta`: egui's debug builds panic
    /// when a delta that still holds changes is dropped.
    pub fn take(&mut self, delta: &mut egui::TexturesDelta) {
        self.update(delta);
        delta.clear();
    }

    /// Take in what a frame changed. The textures it sets are ready for
    /// this frame's [`draw`]; the ones it frees stay until the next update,
    /// since egui frees a texture only after the frame is painted.
    pub fn update(&mut self, delta: &egui::TexturesDelta) {
        for id in self.freed.drain(..) {
            self.map.remove(&id);
        }
        for (&id, deltas) in &delta.set {
            for d in deltas {
                self.apply(id, d);
            }
        }
        self.freed.extend(delta.free.iter().copied());
    }

    fn apply(&mut self, id: TextureId, delta: &ImageDelta) {
        let ImageData::Color(image) = &delta.image;
        match delta.pos {
            None => {
                let (width, height) = (image.width(), image.height());
                let mut texels = image.pixels().to_vec();
                texels.resize(width.saturating_mul(height), Color32::TRANSPARENT);
                let texture = Texture {
                    width,
                    height,
                    texels,
                    options: delta.options,
                };
                self.map.insert(id, texture);
            }
            Some(pos) => {
                if let Some(texture) = self.map.get_mut(&id) {
                    texture.options = delta.options;
                    texture.patch(pos, image);
                }
            }
        }
    }
}

/// Draw tessellated shapes onto the canvas.
pub fn draw(
    canvas: &mut Canvas,
    primitives: &[egui::ClippedPrimitive],
    textures: &Textures,
    pixels_per_point: f32,
) {
    if !(pixels_per_point.is_finite() && pixels_per_point > 0.0) {
        return;
    }
    for primitive in primitives {
        let clip = PixelRect::new(primitive.clip_rect, pixels_per_point, canvas);
        match &primitive.primitive {
            Primitive::Mesh(mesh) => {
                if let Some(texture) = textures.map.get(&mesh.texture_id) {
                    draw_mesh(canvas, clip, mesh, texture, pixels_per_point);
                }
            }
            Primitive::Clear(rect) => {
                let area = PixelRect::new(*rect, pixels_per_point, canvas).within(clip);
                canvas.fill(area, 0);
            }
            Primitive::Callback(_) => {}
        }
    }
}

/// A rectangle of whole pixels, `x0..x1` by `y0..y1`, inside the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PixelRect {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

impl PixelRect {
    /// `rect` (points) in pixels, rounded as egui_glow rounds its scissor
    /// rectangle, and clamped to the canvas.
    fn new(rect: Rect, pixels_per_point: f32, canvas: &Canvas) -> Self {
        let px = |v: f32, max: u32| ((v * pixels_per_point).round() as i64).clamp(0, max.into());
        let x0 = px(rect.min.x, canvas.width);
        let y0 = px(rect.min.y, canvas.height);
        PixelRect {
            x0,
            y0,
            x1: px(rect.max.x, canvas.width).max(x0),
            y1: px(rect.max.y, canvas.height).max(y0),
        }
    }

    fn within(self, other: PixelRect) -> Self {
        let x0 = self.x0.max(other.x0);
        let y0 = self.y0.max(other.y0);
        PixelRect {
            x0,
            y0,
            x1: self.x1.min(other.x1).max(x0),
            y1: self.y1.min(other.y1).max(y0),
        }
    }
}

fn draw_mesh(
    canvas: &mut Canvas,
    clip: PixelRect,
    mesh: &Mesh,
    texture: &Texture,
    pixels_per_point: f32,
) {
    if clip.x0 >= clip.x1 || clip.y0 >= clip.y1 {
        return;
    }
    for tri in mesh.indices.as_chunks::<3>().0 {
        let corners = tri.map(|i| mesh.vertices.get(i as usize));
        if let [Some(a), Some(b), Some(c)] = corners {
            draw_triangle(canvas, clip, [a, b, c], texture, pixels_per_point);
        }
    }
}

/// A vertex on the fixed-point grid.
struct Corner {
    x: i64,
    y: i64,
    color: [f32; 4],
    uv: [f32; 2],
}

impl Corner {
    fn new(v: &Vertex, pixels_per_point: f32) -> Option<Self> {
        let grid = |p: f32| {
            let p = p * pixels_per_point;
            p.is_finite()
                .then(|| (p.clamp(-MAX_PX, MAX_PX) * SUB as f32).round() as i64)
        };
        let finite = |t: f32| if t.is_finite() { t } else { 0.0 };
        Some(Corner {
            x: grid(v.pos.x)?,
            y: grid(v.pos.y)?,
            color: v.color.to_array().map(f32::from),
            uv: [finite(v.uv.x), finite(v.uv.y)],
        })
    }
}

/// An edge function: positive on the triangle's inner side.
struct Edge {
    /// The value at the current row's first pixel centre.
    row: i64,
    /// Change per pixel to the right.
    step_x: i64,
    /// Change per pixel down.
    step_y: i64,
    /// The least value that counts as inside: 0 on a top or left edge,
    /// 1 elsewhere (the top-left fill rule).
    min: i64,
}

impl Edge {
    fn new(a: &Corner, b: &Corner, x: i64, y: i64) -> Self {
        let dx = b.x - a.x;
        let dy = b.y - a.y;
        // With the corners turning so the area is positive (clockwise on
        // screen, y down), a top edge runs right and a left edge runs up.
        let top_left = (dy == 0 && dx > 0) || dy < 0;
        Edge {
            row: dx * (y - a.y) - dy * (x - a.x),
            step_x: -dy * SUB,
            step_y: dx * SUB,
            min: if top_left { 0 } else { 1 },
        }
    }

    /// The value `k` pixels right of the row's first.
    fn at(&self, k: i64) -> i64 {
        self.row + self.step_x * k
    }

    /// The part of `span` (pixel offsets along the row) on this edge's
    /// inner side: where `row + step_x * k >= min`. Exact, so it agrees
    /// with testing each pixel.
    fn narrow(&self, span: Range<i64>) -> Range<i64> {
        let need = self.min - self.row;
        let step = self.step_x;
        let (lo, hi) = match step.cmp(&0) {
            Ordering::Equal if need <= 0 => (span.start, span.end),
            Ordering::Equal => (span.start, span.start),
            Ordering::Greater => (-floor_div(-need, step), span.end),
            Ordering::Less => (span.start, floor_div(need, step) + 1),
        };
        let start = lo.clamp(span.start, span.end);
        start..hi.clamp(start, span.end)
    }
}

/// `a / b` rounded down (`b` is not 0).
fn floor_div(a: i64, b: i64) -> i64 {
    let q = a / b;
    if a % b != 0 && (a < 0) != (b < 0) {
        q - 1
    } else {
        q
    }
}

fn draw_triangle(
    canvas: &mut Canvas,
    clip: PixelRect,
    vertices: [&Vertex; 3],
    texture: &Texture,
    pixels_per_point: f32,
) {
    let [a, b, c] = vertices.map(|v| Corner::new(v, pixels_per_point));
    let (Some(v0), Some(mut v1), Some(mut v2)) = (a, b, c) else {
        return;
    };
    let mut area = (v1.x - v0.x) * (v2.y - v0.y) - (v1.y - v0.y) * (v2.x - v0.x);
    if area == 0 {
        return;
    }
    if area < 0 {
        std::mem::swap(&mut v1, &mut v2);
        area = -area;
    }

    // The pixels whose centres can lie inside, cut to the clip rectangle.
    let min_x = v0.x.min(v1.x).min(v2.x);
    let max_x = v0.x.max(v1.x).max(v2.x);
    let min_y = v0.y.min(v1.y).min(v2.y);
    let max_y = v0.y.max(v1.y).max(v2.y);
    let x0 = ((min_x - HALF + SUB - 1) >> 8).max(clip.x0);
    let x1 = (((max_x - HALF) >> 8) + 1).min(clip.x1);
    let y0 = ((min_y - HALF + SUB - 1) >> 8).max(clip.y0);
    let y1 = (((max_y - HALF) >> 8) + 1).min(clip.y1);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    // Each weight belongs to the corner opposite its edge.
    let (cx, cy) = (x0 * SUB + HALF, y0 * SUB + HALF);
    let mut e0 = Edge::new(&v1, &v2, cx, cy);
    let mut e1 = Edge::new(&v2, &v0, cx, cy);
    let mut e2 = Edge::new(&v0, &v1, cx, cy);
    let inv_area = 1.0 / area as f32;

    let same_color = v0.color == v1.color && v1.color == v2.color;
    let same_uv = v0.uv == v1.uv && v1.uv == v2.uv;
    // One texture coordinate at all three corners (panels, feathering,
    // outlines): no texel is crossed, so it is always magnification.
    let filter = if same_uv {
        texture.options.magnification
    } else {
        choose_filter([&v0, &v1, &v2], [&e0, &e1, &e2], inv_area, texture)
    };
    let const_texel = same_uv.then(|| texture.sample(v0.uv[0], v0.uv[1], filter));
    // A solid triangle (one colour, one texel, as every untextured shape
    // is) needs no per-pixel work but the blend.
    let solid = match const_texel {
        Some(t) if same_color => Some(modulate(v0.color, t)),
        _ => None,
    };
    // In whole numbers (a plain colour on the white texel) it blends in
    // integers, to the same result.
    let whole = solid
        .filter(|s| s.iter().all(|v| v.fract() == 0.0 && *v <= 255.0))
        .map(pack);

    let shade = |w0: i64, w1: i64, w2: i64| -> [f32; 4] {
        if let Some(s) = solid {
            return s;
        }
        let b = [
            w0 as f32 * inv_area,
            w1 as f32 * inv_area,
            w2 as f32 * inv_area,
        ];
        let color = if same_color {
            v0.color
        } else {
            std::array::from_fn(|i| b[0] * v0.color[i] + b[1] * v1.color[i] + b[2] * v2.color[i])
        };
        let texel = match const_texel {
            Some(t) => t,
            None => {
                let u = b[0] * v0.uv[0] + b[1] * v1.uv[0] + b[2] * v2.uv[0];
                let v = b[0] * v0.uv[1] + b[1] * v1.uv[1] + b[2] * v2.uv[1];
                texture.sample(u, v, filter)
            }
        };
        modulate(color, texel)
    };

    let width = canvas.width as usize;
    for y in y0..y1 {
        // The run of this row's pixels inside all three edges.
        let span = e2.narrow(e1.narrow(e0.narrow(0..x1 - x0)));
        let line = y as usize * width + x0 as usize;
        let run = line + span.start as usize..line + span.end as usize;
        if let Some(pixels) = canvas.pixels.get_mut(run).filter(|p| !p.is_empty()) {
            match (whole, solid) {
                (Some(p), _) if p >> 24 == 0xFF => pixels.fill(p),
                (Some(p), _) => pixels.iter_mut().for_each(|d| *d = blend_whole(*d, p)),
                (None, Some(s)) => pixels.iter_mut().for_each(|d| *d = blend(*d, s)),
                (None, None) => {
                    let (mut w0, mut w1, mut w2) =
                        (e0.at(span.start), e1.at(span.start), e2.at(span.start));
                    for dst in pixels {
                        *dst = blend(*dst, shade(w0, w1, w2));
                        w0 += e0.step_x;
                        w1 += e1.step_x;
                        w2 += e2.step_x;
                    }
                }
            }
        }
        e0.row += e0.step_y;
        e1.row += e1.step_y;
        e2.row += e2.step_y;
    }
}

/// Magnification or minification, as the graphics card picks it: by how
/// many texels one pixel step crosses.
fn choose_filter(
    corners: [&Corner; 3],
    edges: [&Edge; 3],
    inv_area: f32,
    texture: &Texture,
) -> TextureFilter {
    // d(u, v) / d(x, y), in texels per pixel.
    let mut grad = [[0.0f32; 2]; 2];
    for (corner, edge) in corners.iter().zip(edges) {
        for (k, g) in grad.iter_mut().enumerate() {
            g[0] += corner.uv[k] * edge.step_x as f32 * inv_area;
            g[1] += corner.uv[k] * edge.step_y as f32 * inv_area;
        }
    }
    let (w, h) = (texture.width as f32, texture.height as f32);
    let along_x = (grad[0][0] * w).hypot(grad[1][0] * h);
    let along_y = (grad[0][1] * w).hypot(grad[1][1] * h);
    if along_x.max(along_y) > 1.0 {
        texture.options.minification
    } else {
        texture.options.magnification
    }
}

/// Colour times texel, both premultiplied, in 0..=255. Exact for a white
/// texel: the colour comes back unchanged.
fn modulate(color: [f32; 4], texel: [f32; 4]) -> [f32; 4] {
    std::array::from_fn(|i| color[i] * texel[i] / 255.0)
}

/// `[r, g, b, a]` in 0..=255 to `0xAARRGGBB`, rounded and clamped.
fn pack(c: [f32; 4]) -> u32 {
    let [r, g, b, a] = c.map(|v| v.round().clamp(0.0, 255.0) as u32);
    a << 24 | r << 16 | g << 8 | b
}

/// `src` over the pixel `dst`, premultiplied: `dst = src + dst * (1 - src.a)`.
fn blend(dst: u32, src: [f32; 4]) -> u32 {
    let keep = 1.0 - src[3] * (1.0 / 255.0);
    let [a, r, g, b] = dst.to_be_bytes().map(f32::from);
    pack([
        src[0] + r * keep,
        src[1] + g * keep,
        src[2] + b * keep,
        src[3] + a * keep,
    ])
}

/// [`blend`] for a source in whole numbers (`0xAARRGGBB`), in integers.
/// The same result: `dst * keep / 255` is never exactly half way, so
/// rounding it here or after the float sum agrees.
fn blend_whole(dst: u32, src: u32) -> u32 {
    let keep = 255 - (src >> 24);
    [0, 8, 16, 24].into_iter().fold(0, |out, shift| {
        let s = src >> shift & 0xFF;
        let d = dst >> shift & 0xFF;
        out | (s + (d * keep + 127) / 255).min(255) << shift
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Pos2, pos2, vec2};

    const SOLID: Color32 = Color32::from_rgb(200, 100, 40);
    const HALF_RED: Color32 = Color32::from_rgba_premultiplied(100, 50, 0, 128);

    /// A 1 x 1 white font texture: enough for every untextured shape.
    fn white() -> Textures {
        let mut delta = egui::TexturesDelta::default();
        delta.push(
            TextureId::default(),
            ImageDelta::full(
                egui::ColorImage::new([1, 1], vec![Color32::WHITE]),
                TextureOptions::LINEAR,
            ),
        );
        let mut textures = Textures::default();
        textures.take(&mut delta);
        textures
    }

    fn vertex(pos: Pos2, uv: Pos2, color: Color32) -> Vertex {
        Vertex { pos, uv, color }
    }

    /// A rectangle as two triangles, sharing the `min`-`max` diagonal.
    fn quad(rect: Rect, uv: Rect, color: Color32, texture_id: TextureId) -> Mesh {
        let mut mesh = Mesh::with_texture(texture_id);
        mesh.add_rect_with_uv(rect, uv, color);
        mesh
    }

    fn solid(rect: Rect, color: Color32) -> egui::ClippedPrimitive {
        let uv = Rect::from_min_max(egui::epaint::WHITE_UV, egui::epaint::WHITE_UV);
        prim(quad(rect, uv, color, TextureId::default()))
    }

    fn prim(mesh: Mesh) -> egui::ClippedPrimitive {
        egui::ClippedPrimitive {
            clip_rect: Rect::EVERYTHING,
            primitive: Primitive::Mesh(mesh),
        }
    }

    fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Rect {
        Rect::from_min_max(pos2(x0, y0), pos2(x1, y1))
    }

    fn at(canvas: &Canvas, x: u32, y: u32) -> u32 {
        canvas.pixels()[(y * canvas.width() + x) as usize]
    }

    fn argb(c: Color32) -> u32 {
        let [r, g, b, a] = c.to_array().map(u32::from);
        a << 24 | r << 16 | g << 8 | b
    }

    /// The pixels equal to `value`, as `(x, y)`, and whether all others
    /// are transparent.
    fn covered(canvas: &Canvas, value: u32) -> (Vec<(u32, u32)>, bool) {
        let mut hits = Vec::new();
        let mut rest_clear = true;
        for y in 0..canvas.height() {
            for x in 0..canvas.width() {
                let p = at(canvas, x, y);
                if p == value {
                    hits.push((x, y));
                } else if p != 0 {
                    rest_clear = false;
                }
            }
        }
        (hits, rest_clear)
    }

    fn block(x: std::ops::Range<u32>, y: std::ops::Range<u32>) -> Vec<(u32, u32)> {
        y.flat_map(|y| x.clone().map(move |x| (x, y))).collect()
    }

    #[test]
    fn an_opaque_rectangle_fills_exactly_its_pixels() {
        let mut canvas = Canvas::new(10, 10);
        draw(
            &mut canvas,
            &[solid(rect(2.0, 3.0, 6.0, 8.0), SOLID)],
            &white(),
            1.0,
        );
        let (hits, rest_clear) = covered(&canvas, argb(SOLID));
        assert_eq!(hits, block(2..6, 3..8));
        assert!(rest_clear);
    }

    #[test]
    fn centres_on_an_edge_follow_the_top_left_rule() {
        // Every edge, and the diagonal, runs through pixel centres; the
        // colour is half transparent, so a pixel drawn twice would show.
        let mut canvas = Canvas::new(8, 8);
        draw(
            &mut canvas,
            &[solid(rect(1.5, 1.5, 4.5, 4.5), HALF_RED)],
            &white(),
            1.0,
        );
        let (hits, rest_clear) = covered(&canvas, argb(HALF_RED));
        assert_eq!(hits, block(1..4, 1..4));
        assert!(rest_clear);
    }

    #[test]
    fn rectangles_sharing_an_edge_leave_no_gap_and_no_seam() {
        let mut canvas = Canvas::new(10, 6);
        let shapes = [
            solid(rect(1.5, 1.5, 4.5, 4.5), HALF_RED),
            solid(rect(4.5, 1.5, 7.5, 4.5), HALF_RED),
            // And one below, sharing a horizontal edge.
            solid(rect(1.5, 4.5, 7.5, 5.5), HALF_RED),
        ];
        draw(&mut canvas, &shapes, &white(), 1.0);
        let (hits, rest_clear) = covered(&canvas, argb(HALF_RED));
        assert_eq!(hits, block(1..7, 1..5));
        assert!(rest_clear);

        // The same with edges between pixel centres.
        canvas.clear();
        let shapes = [
            solid(rect(1.3, 1.0, 4.7, 4.0), HALF_RED),
            solid(rect(4.7, 1.0, 8.2, 4.0), HALF_RED),
        ];
        draw(&mut canvas, &shapes, &white(), 1.0);
        let (hits, rest_clear) = covered(&canvas, argb(HALF_RED));
        assert_eq!(hits, block(1..8, 1..4));
        assert!(rest_clear);
    }

    #[test]
    fn a_fan_around_a_centre_draws_every_pixel_once() {
        // Eight triangles meeting at a pixel centre, edges at all angles.
        let centre = pos2(5.5, 5.5);
        let ring = [
            pos2(0.0, 0.0),
            pos2(5.5, 0.2),
            pos2(11.0, 0.0),
            pos2(10.7, 5.5),
            pos2(11.0, 11.0),
            pos2(5.5, 10.6),
            pos2(0.0, 11.0),
            pos2(0.3, 5.5),
        ];
        let mut mesh = Mesh::default();
        let uv = egui::epaint::WHITE_UV;
        mesh.vertices.push(vertex(centre, uv, HALF_RED));
        for p in ring {
            mesh.vertices.push(vertex(p, uv, HALF_RED));
        }
        for i in 0..8u32 {
            mesh.indices.extend([0, 1 + i, 1 + (i + 1) % 8]);
        }
        let mut canvas = Canvas::new(11, 11);
        draw(&mut canvas, &[prim(mesh)], &white(), 1.0);
        // Inside the fan's hull every pixel is the colour blended once.
        let (hits, rest_clear) = covered(&canvas, argb(HALF_RED));
        assert!(rest_clear, "a pixel was drawn twice");
        assert!(block(1..10, 1..10).iter().all(|p| hits.contains(p)));
    }

    #[test]
    fn triangles_in_either_winding_draw_the_same() {
        let tri = |order: [u32; 3]| {
            let mut mesh = Mesh::default();
            for p in [pos2(1.0, 1.0), pos2(9.0, 2.0), pos2(3.0, 8.0)] {
                mesh.vertices
                    .push(vertex(p, egui::epaint::WHITE_UV, HALF_RED));
            }
            mesh.indices.extend(order);
            prim(mesh)
        };
        let mut one = Canvas::new(10, 10);
        let mut two = Canvas::new(10, 10);
        draw(&mut one, &[tri([0, 1, 2])], &white(), 1.0);
        draw(&mut two, &[tri([0, 2, 1])], &white(), 1.0);
        assert_eq!(one, two);
        assert!(one.pixels().iter().any(|&p| p != 0));
    }

    #[test]
    fn the_clip_rectangle_is_respected() {
        let mut canvas = Canvas::new(10, 10);
        let mut shape = solid(rect(0.0, 0.0, 10.0, 10.0), SOLID);
        shape.clip_rect = rect(2.0, 3.0, 5.0, 5.0);
        draw(&mut canvas, &[shape], &white(), 1.0);
        let (hits, rest_clear) = covered(&canvas, argb(SOLID));
        assert_eq!(hits, block(2..5, 3..5));
        assert!(rest_clear);
    }

    #[test]
    fn blending_is_premultiplied_source_over() {
        let mut canvas = Canvas::new(4, 4);
        let shapes = [
            solid(rect(0.0, 0.0, 4.0, 4.0), SOLID),
            solid(rect(0.0, 0.0, 4.0, 4.0), HALF_RED),
        ];
        draw(&mut canvas, &shapes, &white(), 1.0);
        let keep = 1.0 - 128.0 / 255.0;
        let over = |s: f32, d: f32| (s + d * keep).round() as u8;
        let expected = Color32::from_rgba_premultiplied(
            over(100.0, 200.0),
            over(50.0, 100.0),
            over(0.0, 40.0),
            over(128.0, 255.0),
        );
        assert!(canvas.pixels().iter().all(|&p| p == argb(expected)));

        // Over a transparent pixel the source lands as it is.
        let mut canvas = Canvas::new(2, 2);
        draw(
            &mut canvas,
            &[solid(rect(0.0, 0.0, 2.0, 2.0), HALF_RED)],
            &white(),
            1.0,
        );
        assert_eq!(at(&canvas, 0, 0), argb(HALF_RED));
    }

    #[test]
    fn the_integer_blend_matches_the_float_blend() {
        let grey = |v: u32| v << 24 | v << 16 | v << 8 | v;
        for a in 0..=255u32 {
            for s in 0..=a {
                let src = a << 24 | s << 16 | s << 8 | s;
                let float = [s, s, s, a].map(|v| v as f32);
                for d in (0..=255).step_by(5) {
                    let dst = grey(d);
                    assert_eq!(blend_whole(dst, src), blend(dst, float), "{a} {s} {d}");
                }
            }
        }
    }

    #[test]
    fn colour_is_interpolated_across_a_triangle() {
        // Transparent on the left, white on the right, over ten pixels.
        let mut mesh = Mesh::default();
        let uv = egui::epaint::WHITE_UV;
        for (p, c) in [
            (pos2(0.0, 0.0), Color32::TRANSPARENT),
            (pos2(10.0, 0.0), Color32::WHITE),
            (pos2(10.0, 2.0), Color32::WHITE),
            (pos2(0.0, 2.0), Color32::TRANSPARENT),
        ] {
            mesh.vertices.push(vertex(p, uv, c));
        }
        mesh.indices.extend([0, 1, 2, 0, 2, 3]);
        let mut canvas = Canvas::new(10, 2);
        draw(&mut canvas, &[prim(mesh)], &white(), 1.0);
        for x in 0..10 {
            let level = ((x as f32 + 0.5) / 10.0 * 255.0).round() as u8;
            let expected = Color32::from_rgba_premultiplied(level, level, level, level);
            assert_eq!(at(&canvas, x, 0), argb(expected), "x = {x}");
            assert_eq!(at(&canvas, x, 1), argb(expected), "x = {x}");
        }
    }

    #[test]
    fn pixels_per_point_scales_positions_and_clip() {
        let mut canvas = Canvas::new(10, 10);
        draw(
            &mut canvas,
            &[solid(rect(1.0, 1.0, 3.0, 4.0), SOLID)],
            &white(),
            2.0,
        );
        let (hits, rest_clear) = covered(&canvas, argb(SOLID));
        assert_eq!(hits, block(2..6, 2..8));
        assert!(rest_clear);

        canvas.clear();
        let mut shape = solid(rect(0.0, 0.0, 5.0, 5.0), SOLID);
        shape.clip_rect = rect(1.0, 1.0, 2.0, 2.0);
        draw(&mut canvas, &[shape], &white(), 2.0);
        let (hits, _) = covered(&canvas, argb(SOLID));
        assert_eq!(hits, block(2..4, 2..4));
    }

    /// A 4 x 4 user texture of distinct opaque texels.
    fn checker(options: TextureOptions) -> (Textures, Vec<Color32>) {
        let texels: Vec<Color32> = (0..16u8)
            .map(|i| Color32::from_rgb(i * 15, 255 - i * 15, i * 7))
            .collect();
        let mut delta = egui::TexturesDelta::default();
        delta.push(
            TextureId::User(7),
            ImageDelta::full(egui::ColorImage::new([4, 4], texels.clone()), options),
        );
        let mut textures = Textures::default();
        textures.take(&mut delta);
        (textures, texels)
    }

    fn textured(rect: Rect, color: Color32) -> egui::ClippedPrimitive {
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        prim(quad(rect, uv, color, TextureId::User(7)))
    }

    #[test]
    fn a_textured_quad_reproduces_its_texture() {
        for options in [TextureOptions::NEAREST, TextureOptions::LINEAR] {
            let (textures, texels) = checker(options);
            let mut canvas = Canvas::new(8, 6);
            let shape = textured(rect(2.0, 1.0, 6.0, 5.0), Color32::WHITE);
            draw(&mut canvas, &[shape], &textures, 1.0);
            for y in 0..4 {
                for x in 0..4 {
                    let texel = texels[(y * 4 + x) as usize];
                    assert_eq!(
                        at(&canvas, x + 2, y + 1),
                        argb(texel),
                        "{options:?} {x},{y}"
                    );
                }
            }
            assert_eq!(at(&canvas, 1, 1), 0);
            assert_eq!(at(&canvas, 6, 1), 0);
        }
    }

    #[test]
    fn the_vertex_colour_tints_the_texture() {
        let (textures, texels) = checker(TextureOptions::NEAREST);
        let tint = Color32::from_rgba_premultiplied(128, 128, 128, 128);
        let mut canvas = Canvas::new(4, 4);
        draw(
            &mut canvas,
            &[textured(rect(0.0, 0.0, 4.0, 4.0), tint)],
            &textures,
            1.0,
        );
        let [r, g, b, a] = texels[5]
            .to_array()
            .map(|c| (f32::from(c) * 128.0 / 255.0).round() as u8);
        let expected = Color32::from_rgba_premultiplied(r, g, b, a);
        assert_eq!(at(&canvas, 1, 1), argb(expected));
    }

    #[test]
    fn bilinear_sampling_mixes_neighbours_and_nearest_does_not() {
        // A 2 x 1 texture, black then white, stretched over 8 pixels.
        let make = |options| {
            let mut delta = egui::TexturesDelta::default();
            let image = egui::ColorImage::new([2, 1], vec![Color32::BLACK, Color32::WHITE]);
            delta.push(TextureId::User(7), ImageDelta::full(image, options));
            let mut textures = Textures::default();
            textures.take(&mut delta);
            textures
        };
        let shape = || textured(rect(0.0, 0.0, 8.0, 1.0), Color32::WHITE);
        let mut canvas = Canvas::new(8, 1);
        draw(&mut canvas, &[shape()], &make(TextureOptions::NEAREST), 1.0);
        assert_eq!(at(&canvas, 3, 0), argb(Color32::BLACK));
        assert_eq!(at(&canvas, 4, 0), argb(Color32::WHITE));

        canvas.clear();
        draw(&mut canvas, &[shape()], &make(TextureOptions::LINEAR), 1.0);
        // Pixel 3's centre, u = 3.5 / 8, lies 3/8 of a texel past black's
        // centre; the ends clamp to the edge texels.
        let mid = (255.0f32 * 0.375).round() as u8;
        assert_eq!(at(&canvas, 3, 0), argb(Color32::from_rgb(mid, mid, mid)));
        assert_eq!(at(&canvas, 0, 0), argb(Color32::BLACK));
        assert_eq!(at(&canvas, 7, 0), argb(Color32::WHITE));
    }

    #[test]
    fn a_partial_update_lands_at_its_position() {
        let (mut textures, mut texels) = checker(TextureOptions::NEAREST);
        let green = Color32::from_rgb(0, 255, 0);
        let mut delta = egui::TexturesDelta::default();
        let patch = egui::ColorImage::new([2, 1], vec![green; 2]);
        delta.push(
            TextureId::User(7),
            ImageDelta::partial([1, 2], patch, TextureOptions::NEAREST),
        );
        textures.take(&mut delta);
        texels[2 * 4 + 1] = green;
        texels[2 * 4 + 2] = green;
        let mut canvas = Canvas::new(4, 4);
        let shape = textured(rect(0.0, 0.0, 4.0, 4.0), Color32::WHITE);
        draw(&mut canvas, &[shape], &textures, 1.0);
        for y in 0..4 {
            for x in 0..4 {
                assert_eq!(at(&canvas, x, y), argb(texels[(y * 4 + x) as usize]));
            }
        }
    }

    #[test]
    fn a_freed_or_missing_texture_draws_nothing() {
        let (mut textures, _) = checker(TextureOptions::NEAREST);
        let shape = || textured(rect(0.0, 0.0, 4.0, 4.0), Color32::WHITE);
        let mut delta = egui::TexturesDelta::default();
        delta.free(TextureId::User(7));
        textures.take(&mut delta);
        // egui frees after painting: this frame still draws it.
        let mut canvas = Canvas::new(4, 4);
        draw(&mut canvas, &[shape()], &textures, 1.0);
        assert!(canvas.pixels().iter().all(|&p| p != 0));

        textures.update(&egui::TexturesDelta::default());
        canvas.clear();
        draw(&mut canvas, &[shape()], &textures, 1.0);
        assert!(canvas.pixels().iter().all(|&p| p == 0));

        // A texture never given.
        let uv = Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
        let mesh = quad(
            rect(0.0, 0.0, 4.0, 4.0),
            uv,
            Color32::WHITE,
            TextureId::User(99),
        );
        draw(&mut canvas, &[prim(mesh)], &textures, 1.0);
        assert!(canvas.pixels().iter().all(|&p| p == 0));
    }

    #[test]
    fn a_clear_primitive_empties_its_rectangle() {
        let mut canvas = Canvas::new(6, 6);
        draw(
            &mut canvas,
            &[solid(rect(0.0, 0.0, 6.0, 6.0), SOLID)],
            &white(),
            1.0,
        );
        let clear = egui::ClippedPrimitive {
            clip_rect: rect(0.0, 0.0, 3.0, 6.0),
            primitive: Primitive::Clear(rect(1.0, 1.0, 5.0, 3.0)),
        };
        draw(&mut canvas, &[clear], &white(), 1.0);
        let (hits, _) = covered(&canvas, 0);
        assert_eq!(hits, block(1..3, 1..3));
    }

    #[test]
    fn far_vertices_still_fill_the_canvas() {
        let mut canvas = Canvas::new(5, 5);
        let mut mesh = Mesh::default();
        let uv = egui::epaint::WHITE_UV;
        for p in [pos2(-1e6, -1e6), pos2(3e6, -1e6), pos2(-1e6, 3e6)] {
            mesh.vertices.push(vertex(p, uv, SOLID));
        }
        mesh.indices.extend([0, 1, 2]);
        draw(&mut canvas, &[prim(mesh)], &white(), 1.0);
        assert!(canvas.pixels().iter().all(|&p| p == argb(SOLID)));
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let uv = egui::epaint::WHITE_UV;
        let mut mesh = Mesh::default();
        for p in [
            pos2(f32::NAN, 1.0),
            pos2(f32::INFINITY, f32::NEG_INFINITY),
            pos2(1e30, -1e30),
            pos2(f32::MAX, f32::MIN),
            pos2(3.0, 3.0),
            pos2(3.0, 3.0),
            pos2(-5.0, 2.0),
        ] {
            mesh.vertices.push(vertex(p, uv, SOLID));
        }
        let odd_uv = pos2(f32::NAN, f32::INFINITY);
        mesh.vertices.push(vertex(pos2(1.0, 1.0), odd_uv, SOLID));
        // Out-of-range indices, degenerate triangles and a stray pair.
        let triangles = [
            [0, 1, 2],
            [2, 3, 4],
            [4, 5, 6],
            [4, 5, 5],
            [0, 99, u32::MAX],
            [3, 4, 7],
        ];
        mesh.indices.extend(triangles.concat());
        mesh.indices.extend([6, 7]);
        let mut odd_texture = quad(
            rect(0.0, 0.0, 4.0, 4.0),
            rect(f32::NAN, -1e30, 1e30, f32::INFINITY),
            Color32::WHITE,
            TextureId::User(7),
        );
        let far_uv = pos2(1e38, -1e38);
        odd_texture
            .vertices
            .push(vertex(pos2(1.0, 1.0), far_uv, Color32::WHITE));
        odd_texture.indices.extend([0, 1, 4]);
        let mut inverted = solid(rect(6.0, 6.0, 1.0, 1.0), SOLID);
        inverted.clip_rect = rect(5.0, 5.0, 2.0, 2.0);
        let shapes = vec![
            prim(mesh),
            prim(Mesh::default()),
            prim(odd_texture),
            egui::ClippedPrimitive {
                clip_rect: rect(f32::NAN, f32::NEG_INFINITY, f32::INFINITY, f32::NAN),
                primitive: Primitive::Clear(rect(-1e30, f32::NAN, 1e30, 1e30)),
            },
            inverted,
        ];

        let mut textures = white();
        let patch = |w: usize, h: usize| egui::ColorImage::new([w, h], vec![SOLID; w * h]);
        for options in [
            TextureOptions::LINEAR_REPEAT,
            TextureOptions::NEAREST_MIRRORED_REPEAT,
            TextureOptions::LINEAR_MIRRORED_REPEAT,
        ] {
            let mut delta = egui::TexturesDelta::default();
            let id = TextureId::User(7);
            delta.push(id, ImageDelta::full(patch(3, 2), options));
            // Patches that miss the texture, partly or wholly, or name none.
            delta.push(id, ImageDelta::partial([2, 1], patch(4, 4), options));
            let far = [usize::MAX, usize::MAX];
            delta.push(id, ImageDelta::partial(far, patch(2, 2), options));
            // Far to the right on a row that exists.
            delta.push(
                id,
                ImageDelta::partial([usize::MAX, 1], patch(2, 2), options),
            );
            let none = TextureId::User(8);
            delta.push(none, ImageDelta::partial([0, 0], patch(1, 1), options));
            textures.take(&mut delta);
            for ppp in [1.0, 2.5, 0.0, -1.0, f32::NAN, f32::INFINITY, 1e-30, 1e30] {
                for (w, h) in [(0, 0), (0, 5), (5, 0), (1, 1), (16, 9)] {
                    let mut canvas = Canvas::new(w, h);
                    draw(&mut canvas, &shapes, &textures, ppp);
                }
            }
        }
        // An empty texture.
        let mut delta = egui::TexturesDelta::default();
        let empty = egui::ColorImage::new([0, 0], vec![]);
        delta.push(
            TextureId::User(7),
            ImageDelta::full(empty, TextureOptions::LINEAR),
        );
        textures.take(&mut delta);
        let mut canvas = Canvas::new(8, 8);
        draw(&mut canvas, &shapes, &textures, 1.0);
    }

    #[test]
    fn to_bmp_writes_a_valid_file() {
        let mut canvas = Canvas::new(3, 2);
        // Top-left opaque red; bottom-right half-transparent white.
        canvas.pixels[0] = 0xFFFF_0000;
        canvas.pixels[5] = 0x8080_8080;
        let bmp = canvas.to_bmp([0, 0, 255]);
        let u32_at = |i: usize| u32::from_le_bytes([bmp[i], bmp[i + 1], bmp[i + 2], bmp[i + 3]]);
        let u16_at = |i: usize| u16::from_le_bytes([bmp[i], bmp[i + 1]]);
        let row = 12; // 3 pixels x 3 bytes, padded to 4
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(bmp.len(), 54 + row * 2);
        assert_eq!(u32_at(2) as usize, bmp.len());
        assert_eq!(u32_at(10), 54);
        assert_eq!(u32_at(14), 40);
        assert_eq!((u32_at(18), u32_at(22)), (3, 2));
        assert_eq!((u16_at(26), u16_at(28)), (1, 24));
        assert_eq!(u32_at(34) as usize, row * 2);
        // Rows are stored bottom-up, pixels as blue, green, red.
        let pixel = |x: usize, y: usize| {
            let i = 54 + (1 - y) * row + x * 3;
            [bmp[i], bmp[i + 1], bmp[i + 2]]
        };
        assert_eq!(pixel(0, 0), [0, 0, 255]); // red
        assert_eq!(pixel(1, 0), [255, 0, 0]); // the blue backdrop
        // 128 + 255 * (127 / 255) = 255 blue; 128 green and red.
        assert_eq!(pixel(2, 1), [255, 128, 128]);
        assert_eq!(&bmp[54 + 9..54 + 12], &[0, 0, 0]); // padding

        assert_eq!(Canvas::new(0, 0).to_bmp([0; 3]).len(), 54);
    }

    /// One headless egui frame, with the window's fonts, painted with
    /// `paint` on a layer painter: its primitives, texture changes and scale.
    fn egui_frame(
        size: egui::Vec2,
        mut paint: impl FnMut(&egui::Painter),
    ) -> (Vec<egui::ClippedPrimitive>, egui::TexturesDelta, f32) {
        let ctx = egui::Context::default();
        crate::gui::theme::install(&ctx);
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, size)),
            ..Default::default()
        };
        let output = ctx.run_pass(input, |ctx| {
            let layer = egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("overlay"));
            paint(&ctx.layer_painter(layer));
        });
        let ppp = output.pixels_per_point;
        (
            ctx.tessellate(output.shapes, ppp),
            output.textures_delta,
            ppp,
        )
    }

    #[test]
    fn a_real_egui_frame_draws_plausibly() {
        let panel = rect(10.0, 10.0, 210.0, 70.0);
        let fill = Color32::from_rgb(30, 30, 40);
        let mut text_rect = Rect::NOTHING;
        let (primitives, mut delta, ppp) = egui_frame(vec2(240.0, 90.0), |p| {
            p.rect_filled(panel, 8.0, fill);
            text_rect = p.text(
                pos2(20.0, 20.0),
                egui::Align2::LEFT_TOP,
                "Player 123",
                crate::gui::theme::text(14.0),
                Color32::WHITE,
            );
        });
        assert_eq!(ppp, 1.0);
        let mut textures = Textures::default();
        textures.take(&mut delta);
        let mut canvas = Canvas::new(240, 90);
        draw(&mut canvas, &primitives, &textures, ppp);

        // The panel's inside, away from the text, is its colour exactly.
        assert_eq!(at(&canvas, 150, 60), argb(fill));
        assert_eq!(at(&canvas, 20, 60), argb(fill));
        // Rounded corners stay transparent; so does everything outside.
        for (x, y) in [(10, 10), (209, 10), (10, 69), (209, 69)] {
            assert_eq!(at(&canvas, x, y) >> 24, 0, "corner {x},{y}");
        }
        for y in 0..canvas.height() {
            for x in 0..canvas.width() {
                let inside = (9..=211).contains(&x) && (9..=71).contains(&y);
                assert!(
                    inside || at(&canvas, x, y) == 0,
                    "{x},{y} outside the panel"
                );
            }
        }
        // The text is there: bright pixels inside its rectangle, none
        // between it and the panel's right edge.
        assert!(
            text_rect.width() > 30.0 && text_rect.height() > 8.0,
            "{text_rect:?}"
        );
        let red = |x: u32, y: u32| at(&canvas, x, y) >> 16 & 0xFF;
        let (x0, y0) = (text_rect.min.x as u32, text_rect.min.y as u32);
        let (x1, y1) = (text_rect.max.x.ceil() as u32, text_rect.max.y.ceil() as u32);
        let text = block(x0..x1, y0..y1);
        let lit = text.iter().filter(|&&(x, y)| red(x, y) > 150).count();
        assert!(lit > 40, "only {lit} text pixels");
        let beyond = block(x1 + 1..200, 15..65);
        assert!(beyond.iter().all(|&(x, y)| red(x, y) == 30));
        // Anti-aliased: some text pixels lie between the panel and white.
        let partial = text
            .iter()
            .filter(|&&(x, y)| (60..200).contains(&red(x, y)))
            .count();
        assert!(partial > 5, "{partial} partial pixels");
    }

    /// Prints how long a typical overlay picture takes to draw. Run with
    /// `cargo test --release raster -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn draw_time_of_a_typical_overlay() {
        let size = vec2(450.0, 160.0);
        let (primitives, mut delta, ppp) = egui_frame(size, |p| {
            let back = Color32::from_black_alpha(178);
            p.rect_filled(Rect::from_min_size(Pos2::ZERO, size), 8.0, back);
            for i in 0..8 {
                let y = 8.0 + i as f32 * 18.0;
                p.text(
                    pos2(12.0, y),
                    egui::Align2::LEFT_TOP,
                    format!("Character {i}   SteamName{i}   SL 120   {} ms", 40 + i * 7),
                    crate::gui::theme::text(14.0),
                    Color32::from_rgb(230, 220, 200),
                );
            }
        });
        let mut textures = Textures::default();
        textures.take(&mut delta);
        let mut canvas = Canvas::new(450, 160);
        let rounds = 500;
        let start = std::time::Instant::now();
        for _ in 0..rounds {
            canvas.clear();
            draw(&mut canvas, &primitives, &textures, ppp);
        }
        let each = start.elapsed() / rounds;
        let triangles: usize = primitives
            .iter()
            .map(|p| match &p.primitive {
                Primitive::Mesh(m) => m.indices.len() / 3,
                _ => 0,
            })
            .sum();
        println!("draw: {each:?} per 450 x 160 picture ({triangles} triangles)");
    }
}
