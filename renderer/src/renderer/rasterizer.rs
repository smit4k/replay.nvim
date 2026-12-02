use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use cosmic_text::{
    Attrs, AttrsOwned, Buffer, Family, FontSystem, Metrics, PhysicalGlyph, Shaping, Style,
    SwashCache, SwashContent, SwashImage, Weight, Wrap, fontdb,
};
use tiny_skia::{Color, FillRule, IntRect, Paint, PathBuilder, Pixmap, Rect, Transform};

use super::headless_nvim::{Cell, CursorShape, Grid, Highlight};

const KEY_ICONS: [(char, &str); 2] = [('⌫', "\u{f0b5c}"), ('⏎', "\u{ebea}")];

#[derive(Clone, Copy, Debug)]
pub struct RgbaFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// Tightly packed, row-major RGBA8 pixels.
    pub pixels: &'a [u8],
    pub reused: bool,
}

/// Shapes text per grid cell so glyph advances never move later columns.
pub struct Rasterizer {
    fonts: FontSystem,
    family: String,
    icon_family: Option<String>,
    buffer: Buffer,
    keystroke: Buffer,
    key_icons: HashMap<char, (&'static str, AttrsOwned)>,
    swash: SwashCache,
    glyphs: HashMap<(Arc<str>, bool, bool, u32), Vec<PhysicalGlyph>>,
    baseline: f32,
    cell_width: u32,
    cell_height: u32,
    canvas: Option<(u32, u32)>,
    origin: (f32, f32),
    pixmap: Pixmap,
    cursor: Option<(f32, f32)>,
    rendered_key: Option<String>,
}

impl Rasterizer {
    /// Use an installed family or font file. Sizes are in pixels.
    pub fn new(
        cell_width: u32,
        cell_height: u32,
        font_size: f32,
        font: Option<&Path>,
        canvas: Option<(u32, u32)>,
    ) -> io::Result<Self> {
        if cell_width == 0 || cell_height == 0 || !font_size.is_finite() || font_size <= 0.0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid cell or font size",
            ));
        }
        let mut fonts = FontSystem::new();
        let db = fonts.db_mut();
        let font_from_file = match font {
            Some(path) if path.is_file() => {
                let data = std::fs::read(path)?;
                db.load_font_source(fontdb::Source::Binary(Arc::new(data)))
                    .into_iter()
                    .find_map(|id| db.face(id)?.families.first().map(|(name, _)| name.clone()))
            }
            _ => None,
        };
        let installed = |name: &str| {
            db.faces()
                .flat_map(|face| &face.families)
                .find(|(family, _)| family.eq_ignore_ascii_case(name))
                .map(|(family, _)| family.clone())
        };
        let nerd = installed("JetBrainsMono Nerd Font Mono").or_else(|| {
            db.faces()
                .flat_map(|face| &face.families)
                .map(|(family, _)| family)
                .filter(|family| {
                    family.ends_with(" Nerd Font Mono") && !family.starts_with("Symbols ")
                })
                .min()
                .cloned()
        });
        let family = match font {
            Some(font) => font_from_file
                .or_else(|| font.to_str().and_then(installed))
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("renderer font not found: {}", font.display()),
                    )
                })?,
            None => nerd
                .clone()
                .or_else(|| {
                    ["Menlo", "DejaVu Sans Mono", "Consolas", "Noto Sans Mono"]
                        .into_iter()
                        .find_map(installed)
                })
                .or_else(|| {
                    db.faces()
                        .find(|face| face.monospaced)?
                        .families
                        .first()
                        .map(|(family, _)| family.clone())
                })
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "no usable renderer font found")
                })?,
        };
        let icon_family = nerd
            .or_else(|| installed("Symbols Nerd Font Mono"))
            .filter(|icons| *icons != family);

        let mut buffer = Buffer::new(&mut fonts, Metrics::new(font_size, cell_height as f32));
        buffer.borrow_with(&mut fonts).set_wrap(Wrap::None);
        let baseline = font_baseline(&mut buffer, &mut fonts, &family, canvas.map(|_| cell_width));

        let mut keystroke = Buffer::new_empty(Metrics::new(30.0, 38.0));
        let key_icons = load_key_icons(&mut keystroke, &mut fonts, &family, icon_family.as_deref());
        Ok(Self {
            fonts,
            family,
            icon_family,
            buffer,
            keystroke,
            key_icons,
            swash: SwashCache::new(),
            glyphs: HashMap::new(),
            baseline,
            cell_width,
            cell_height,
            canvas,
            origin: (0.0, 0.0),
            pixmap: new_pixmap(1, 1)?,
            cursor: None,
            rendered_key: None,
        })
    }

    /// Render a complete grid. Set `grid_changed` after any grid update.
    pub fn render(
        &mut self,
        grid: &Grid,
        elapsed: Duration,
        key: Option<&str>,
        grid_changed: bool,
    ) -> io::Result<RgbaFrame<'_>> {
        let key = key.unwrap_or_default();
        let key_changed = self.rendered_key.as_deref() != Some(key);
        // The cursor can still be moving between captured redraws.
        if !grid_changed
            && !key_changed
            && self.cursor == grid.cursor().map(|(col, row)| (col as f32, row as f32))
        {
            return Ok(self.frame(true));
        }

        let (columns, rows) = grid.dimensions();
        if columns == 0 || rows == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty render grid",
            ));
        }
        let size = |cells, pixels| {
            u32::try_from(cells)
                .ok()
                .and_then(|cells| cells.checked_mul(pixels))
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame size overflow"))
        };
        let (width, height) = if let Some((width, height)) = self.canvas {
            let cell_width = (width / columns as u32).min(height / rows as u32 / 2);
            if cell_width == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "render grid exceeds the video canvas",
                ));
            }
            let cell_height = cell_width * 2;
            if (cell_width, cell_height) != (self.cell_width, self.cell_height) {
                let font_size =
                    self.buffer.metrics().font_size * cell_height as f32 / self.cell_height as f32;
                self.cell_width = cell_width;
                self.cell_height = cell_height;
                self.buffer
                    .set_metrics(Metrics::new(font_size, cell_height as f32));
                self.baseline = font_baseline(
                    &mut self.buffer,
                    &mut self.fonts,
                    &self.family,
                    Some(cell_width),
                );
                self.glyphs.clear();
                self.cursor = None;
            }
            self.origin = (
                ((width - columns as u32 * cell_width) / 2) as f32,
                ((height - rows as u32 * cell_height) / 2) as f32,
            );
            (width, height)
        } else {
            (
                size(columns, self.cell_width)?,
                size(rows, self.cell_height)?,
            )
        };
        if self.pixmap.width() != width || self.pixmap.height() != height {
            self.pixmap = new_pixmap(width, height)?;
            self.cursor = None;
        }

        let background = grid.highlight(0).background.unwrap_or(0);
        self.pixmap.fill(color(background, 255));
        for (i, cell) in grid.cells().iter().enumerate() {
            let bg = grid.highlight(cell.highlight).background.unwrap_or(0);
            if bg != background
                && let Some(bounds) =
                    self.cell_bounds((i % columns) as f32, (i / columns) as f32, 1)
            {
                fill_rect(&mut self.pixmap, bounds, bg, 255);
            }
        }
        for (i, cell) in grid.cells().iter().enumerate() {
            let highlight = grid.highlight(cell.highlight);
            if let Some(bounds) = self.cell_bounds(
                (i % columns) as f32,
                (i / columns) as f32,
                cell_span(grid, columns, i),
            ) {
                self.draw_cell(cell, highlight, bounds);
            }
        }
        self.draw_cursor(grid, elapsed);
        if !key.is_empty() {
            self.draw_keystroke(key);
        }
        if key_changed {
            self.rendered_key = Some(key.to_owned());
        }

        Ok(self.frame(false))
    }

    fn frame(&self, reused: bool) -> RgbaFrame<'_> {
        RgbaFrame {
            width: self.pixmap.width(),
            height: self.pixmap.height(),
            pixels: self.pixmap.data(),
            reused,
        }
    }

    fn shape_keystroke(&mut self, key: &str) {
        let attrs = Attrs::new()
            .family(Family::Name(&self.family))
            .weight(Weight::BOLD);
        let mut spans = Vec::new();
        let mut start = 0;
        for (index, ch) in key.char_indices() {
            if let Some((icon, icon_attrs)) = self.key_icons.get(&ch) {
                spans.push((&key[start..index], attrs.clone()));
                spans.push((*icon, icon_attrs.as_attrs()));
                start = index + ch.len_utf8();
            }
        }
        if spans.is_empty() {
            shape_in_family(&mut self.keystroke, &mut self.fonts, key, &attrs);
        } else {
            spans.push((&key[start..], attrs.clone()));
            self.keystroke
                .set_rich_text(spans, &attrs, Shaping::Advanced, None);
            self.keystroke.shape_until_scroll(&mut self.fonts, false);
        }
    }

    fn draw_keystroke(&mut self, key: &str) {
        let width = self.pixmap.width() as f32;
        let height = self.pixmap.height() as f32;
        let scale = (width / 1920.0).min(height / 1080.0);
        let margin = 28.0 * scale;
        let padding = 18.0 * scale;
        let text_height = 38.0 * scale;
        let box_height = 62.0 * scale;
        let radius = 12.0 * scale;

        self.keystroke
            .set_metrics(Metrics::new(30.0 * scale, text_height));
        self.shape_keystroke(key);
        let Some(line) = self.keystroke.layout_runs().next() else {
            return;
        };
        let box_width = (line.line_w.ceil() + padding * 2.0)
            .max(76.0 * scale)
            .min(width - 2.0 * margin);
        let right = width - margin;
        let bottom = height - margin;
        let left = right - box_width;
        let top = bottom - box_height;
        let mut path = PathBuilder::new();
        path.move_to(left + radius, top);
        path.line_to(right - radius, top);
        path.quad_to(right, top, right, top + radius);
        path.line_to(right, bottom - radius);
        path.quad_to(right, bottom, right - radius, bottom);
        path.line_to(left + radius, bottom);
        path.quad_to(left, bottom, left, bottom - radius);
        path.line_to(left, top + radius);
        path.quad_to(left, top, left + radius, top);
        path.close();
        if let Some(path) = path.finish() {
            let mut paint = Paint::default();
            paint.set_color(color(0, 192));
            self.pixmap.fill_path(
                &path,
                &paint,
                FillRule::Winding,
                Transform::identity(),
                None,
            );
        }

        let Some(bounds) = Rect::from_xywh(
            (left + padding).round(),
            (top + (box_height - text_height) / 2.0).round(),
            box_width - padding * 2.0,
            text_height,
        ) else {
            return;
        };
        let remaining = bounds.width() - line.line_w;
        // Keep the newest keys in view if the sequence is wider than the box.
        let offset = if remaining < 0.0 {
            remaining
        } else {
            remaining / 2.0
        };
        for glyph in line.glyphs {
            let glyph = glyph.physical((offset, line.line_y), 1.0);
            if let Some(image) = self.swash.get_image(&mut self.fonts, glyph.cache_key) {
                blend_glyph(&mut self.pixmap, bounds, &glyph, image, 0xff_ff_ff);
            }
        }
    }

    fn cell_bounds(&self, col: f32, row: f32, span: u32) -> Option<Rect> {
        Rect::from_xywh(
            self.origin.0 + col * self.cell_width as f32,
            self.origin.1 + row * self.cell_height as f32,
            (self.cell_width * span) as f32,
            self.cell_height as f32,
        )
    }

    fn draw_cell(&mut self, cell: &Cell, highlight: Highlight, bounds: Rect) {
        let foreground = highlight.foreground.unwrap_or(0xff_ff_ff);
        if !cell.text.trim().is_empty() {
            let width = bounds.width() as u32;
            let key = (cell.text.clone(), highlight.bold, highlight.italic, width);
            let glyphs = if let Some(glyphs) = self.glyphs.get(&key) {
                glyphs
            } else {
                let glyphs = self.fit_cell(&cell.text, highlight, width);
                self.glyphs.entry(key).or_insert(glyphs)
            };
            for glyph in glyphs {
                if let Some(image) = self.swash.get_image(&mut self.fonts, glyph.cache_key) {
                    blend_glyph(&mut self.pixmap, bounds, glyph, image, foreground);
                }
            }
        }
        // Continuation cells are already covered by their leading glyph's decoration.
        if !cell.text.is_empty() {
            if highlight.underline
                && let Some(line) =
                    Rect::from_xywh(bounds.left(), bounds.bottom() - 1.0, bounds.width(), 1.0)
            {
                fill_rect(
                    &mut self.pixmap,
                    line,
                    highlight.special.unwrap_or(foreground),
                    255,
                );
            }
            if highlight.strikethrough
                && let Some(line) = Rect::from_xywh(
                    bounds.left(),
                    bounds.top() + (bounds.height() * 0.5).floor(),
                    bounds.width(),
                    1.0,
                )
            {
                fill_rect(&mut self.pixmap, line, foreground, 255);
            }
        }
    }

    fn fit_cell(&mut self, text: &str, highlight: Highlight, width: u32) -> Vec<PhysicalGlyph> {
        let Some(cell) = IntRect::from_xywh(0, 0, width, self.cell_height) else {
            return Vec::new();
        };
        let ch = text.chars().next().map_or(0, u32::from);
        let icon = matches!(ch, 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd);
        // Box drawing, blocks, and Powerline separators deliberately meet the cell edges.
        let joins_cells = matches!(ch, 0x2500..=0x259f | 0xe0b0..=0xe0d7);
        let attrs = Attrs::new()
            .family(Family::Name(&self.family))
            .weight(if highlight.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .style(if highlight.italic {
                Style::Italic
            } else {
                Style::Normal
            });
        shape_in_family(&mut self.buffer, &mut self.fonts, text, &attrs);

        let mut scale = 1.0;
        let mut glyphs = physical_glyphs(&self.buffer, self.baseline, scale);
        let mut ink = (!joins_cells)
            .then(|| glyph_ink(&glyphs, &mut self.fonts, &mut self.swash, cell))
            .flatten();
        if icon && let Some(fallback) = &self.icon_family {
            let missing = !uses_family(&self.buffer, &self.fonts, attrs.family);
            let oversized =
                ink.is_some_and(|ink| ink.width() > width || ink.height() > cell.height());
            let fallback = Family::Name(fallback);
            if missing || oversized {
                shape_in_family(
                    &mut self.buffer,
                    &mut self.fonts,
                    text,
                    &attrs.clone().family(fallback),
                );
                let candidate = physical_glyphs(&self.buffer, self.baseline, scale);
                let candidate_ink = (!joins_cells)
                    .then(|| glyph_ink(&candidate, &mut self.fonts, &mut self.swash, cell))
                    .flatten();
                if uses_family(&self.buffer, &self.fonts, fallback)
                    && (missing
                        || candidate_ink.is_some_and(|ink| {
                            ink.width() <= width && ink.height() <= cell.height()
                        }))
                {
                    glyphs = candidate;
                    ink = candidate_ink;
                } else {
                    shape_in_family(&mut self.buffer, &mut self.fonts, text, &attrs);
                }
            }
        }

        // shortcut: a fixed-size bitmap may resist rescaling, keep the cell clip after a few attempts.
        for attempt in 0..=4 {
            let Some(bounds) = ink.filter(|bounds| !cell.contains(bounds)) else {
                break;
            };
            if bounds.width() <= width && bounds.height() <= cell.height() {
                let x = if icon {
                    (cell.right() - bounds.width() as i32) / 2 - bounds.left()
                } else {
                    0.clamp(-bounds.left(), cell.right() - bounds.right())
                };
                let y = 0.clamp(-bounds.top(), cell.bottom() - bounds.bottom());
                for glyph in &mut glyphs {
                    glyph.x += x;
                    glyph.y += y;
                }
                break;
            }
            if attempt == 4 {
                break;
            }
            scale *= (width as f32 / bounds.width() as f32)
                .min(cell.height() as f32 / bounds.height() as f32)
                .min(0.95);
            glyphs = physical_glyphs(&self.buffer, self.baseline, scale);
            ink = glyph_ink(&glyphs, &mut self.fonts, &mut self.swash, cell);
        }
        glyphs
    }

    fn draw_cursor(&mut self, grid: &Grid, elapsed: Duration) {
        let Some((col, row)) = grid.cursor() else {
            self.cursor = None;
            return;
        };
        let target = (col as f32, row as f32);
        let mut position = self.cursor.unwrap_or(target);
        let follow = 1.0 - (-elapsed.as_secs_f32() / 0.045).exp();
        position.0 += (target.0 - position.0) * follow;
        position.1 += (target.1 - position.1) * follow;
        if (target.0 - position.0)
            .abs()
            .max((target.1 - position.1).abs())
            < 0.01
        {
            position = target;
        }
        self.cursor = Some(position);

        let (columns, _) = grid.dimensions();
        let i = row * columns + col;
        let cell = &grid.cells()[i];
        let highlight = grid.highlight(cell.highlight);
        let style = grid.cursor_style();
        let (foreground, background) = if style.highlight == 0 {
            (
                highlight.background.unwrap_or(0),
                highlight.foreground.unwrap_or(0xff_ff_ff),
            )
        } else {
            let cursor = grid.highlight(style.highlight);
            (
                cursor.foreground.unwrap_or(0),
                cursor.background.unwrap_or(0xff_ff_ff),
            )
        };
        let Some(bounds) = self.cell_bounds(position.0, position.1, cell_span(grid, columns, i))
        else {
            return;
        };
        let fraction = f32::from(style.percentage) / 100.0;
        match style.shape {
            CursorShape::Block => {
                let settled = position == target;
                fill_rect(
                    &mut self.pixmap,
                    bounds,
                    background,
                    if settled { 255 } else { 176 },
                );
                if settled {
                    self.draw_cell(
                        cell,
                        Highlight {
                            foreground: Some(foreground),
                            ..highlight
                        },
                        bounds,
                    );
                }
            }
            CursorShape::Horizontal => {
                let height = (fraction * bounds.height()).max(1.0);
                if let Some(bar) = Rect::from_xywh(
                    bounds.left(),
                    bounds.bottom() - height,
                    bounds.width(),
                    height,
                ) {
                    fill_rect(&mut self.pixmap, bar, background, 255);
                }
            }
            CursorShape::Vertical => {
                let width = (fraction * self.cell_width as f32).max(1.0);
                if let Some(bar) =
                    Rect::from_xywh(bounds.left(), bounds.top(), width, bounds.height())
                {
                    fill_rect(&mut self.pixmap, bar, background, 255);
                }
            }
        }
    }
}

fn load_key_icons(
    buffer: &mut Buffer,
    fonts: &mut FontSystem,
    family: &str,
    fallback: Option<&str>,
) -> HashMap<char, (&'static str, AttrsOwned)> {
    KEY_ICONS
        .into_iter()
        .filter_map(|(key, icon)| {
            std::iter::once(family).chain(fallback).find_map(|name| {
                let family = Family::Name(name);
                let attrs = Attrs::new().family(family).weight(Weight::BOLD);
                shape_in_family(buffer, fonts, icon, &attrs);
                if !uses_family(buffer, fonts, family) {
                    return None;
                }
                let weight = buffer.layout_runs().next()?.glyphs.first()?.font_weight;
                Some((key, (icon, AttrsOwned::new(&attrs.weight(weight)))))
            })
        })
        .collect()
}

fn shape_in_family(buffer: &mut Buffer, fonts: &mut FontSystem, text: &str, attrs: &Attrs<'_>) {
    buffer.set_text(text, attrs, Shaping::Advanced, None);
    buffer.shape_until_scroll(fonts, false);
    // Cosmic Text can skip the configured family when the requested weight is unavailable.
    if !uses_family(buffer, fonts, attrs.family)
        && let Some(face) = fonts
            .db()
            .query(&fontdb::Query {
                families: &[attrs.family],
                style: attrs.style,
                weight: attrs.weight,
                stretch: attrs.stretch,
            })
            .and_then(|id| fonts.db().face(id))
        && face.weight != attrs.weight
    {
        let (id, weight) = (face.id, face.weight);
        if fonts.get_font(id, weight).is_some_and(|font| {
            let charmap = font.as_swash().charmap();
            text.chars().all(|ch| charmap.map(ch) != 0)
        }) {
            buffer.set_text(text, &attrs.clone().weight(weight), Shaping::Advanced, None);
            buffer.shape_until_scroll(fonts, false);
        }
    }
}

fn uses_family(buffer: &Buffer, fonts: &FontSystem, family: Family<'_>) -> bool {
    let name = fonts.db().family_name(&family);
    let mut glyphs = buffer.layout_runs().flat_map(|line| line.glyphs).peekable();
    glyphs.peek().is_some()
        && glyphs.all(|glyph| {
            glyph.glyph_id != 0
                && fonts
                    .db()
                    .face(glyph.font_id)
                    .is_some_and(|face| face.families.iter().any(|(family, _)| family == name))
        })
}

fn physical_glyphs(buffer: &Buffer, baseline: f32, scale: f32) -> Vec<PhysicalGlyph> {
    buffer
        .layout_runs()
        .flat_map(|line| line.glyphs)
        .map(|glyph| glyph.physical((0.0, baseline), scale))
        .collect()
}

fn glyph_ink(
    glyphs: &[PhysicalGlyph],
    fonts: &mut FontSystem,
    swash: &mut SwashCache,
    cell: IntRect,
) -> Option<IntRect> {
    let mut ink: Option<IntRect> = None;
    for glyph in glyphs {
        let Some(image) = swash.get_image(fonts, glyph.cache_key) else {
            continue;
        };
        let x = glyph.x + image.placement.left;
        let y = glyph.y - image.placement.top;
        let Some(mut bounds) =
            IntRect::from_xywh(x, y, image.placement.width, image.placement.height)
        else {
            continue;
        };
        if !cell.contains(&bounds) {
            // Swash can pad a bitmap with transparent edge pixels.
            let (stride, alpha) = match image.content {
                SwashContent::Mask => (1, 0),
                SwashContent::Color => (4, 3),
                SwashContent::SubpixelMask => continue,
            };
            let width = bounds.width() as usize;
            let (mut left, mut top, mut right, mut bottom) =
                (bounds.right(), bounds.bottom(), x, y);
            for (i, pixel) in image.data.chunks_exact(stride).enumerate() {
                if pixel[alpha] != 0 {
                    let px = x + (i % width) as i32;
                    let py = y + (i / width) as i32;
                    left = left.min(px);
                    top = top.min(py);
                    right = right.max(px + 1);
                    bottom = bottom.max(py + 1);
                }
            }
            let Some(visible) = IntRect::from_ltrb(left, top, right, bottom) else {
                continue;
            };
            bounds = visible;
        }
        ink = match ink {
            Some(ink) => IntRect::from_ltrb(
                ink.left().min(bounds.left()),
                ink.top().min(bounds.top()),
                ink.right().max(bounds.right()),
                ink.bottom().max(bounds.bottom()),
            ),
            None => Some(bounds),
        };
    }
    ink
}

fn font_baseline(
    buffer: &mut Buffer,
    fonts: &mut FontSystem,
    family: &str,
    cell_width: Option<u32>,
) -> f32 {
    shape_in_family(
        buffer,
        fonts,
        "M",
        &Attrs::new().family(Family::Name(family)),
    );
    if let Some(width) = cell_width
        && let Some(advance) = buffer.layout_runs().next().map(|line| line.line_w)
        && advance > 0.0
    {
        let metrics = buffer.metrics();
        let size = (metrics.font_size * width as f32 / advance).min(metrics.line_height);
        buffer.set_metrics(Metrics::new(size, metrics.line_height));
        buffer.shape_until_scroll(fonts, false);
    }
    buffer
        .layout_runs()
        .next()
        .map_or(0.0, |line| line.line_y.round())
}

fn cell_span(grid: &Grid, columns: usize, i: usize) -> u32 {
    if i % columns + 1 < columns && grid.cells()[i + 1].text.is_empty() {
        2
    } else {
        1
    }
}

fn new_pixmap(width: u32, height: u32) -> io::Result<Pixmap> {
    Pixmap::new(width, height).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid frame size {width}x{height}"),
        )
    })
}

fn color(rgb: u32, alpha: u8) -> Color {
    Color::from_rgba8((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8, alpha)
}

fn fill_rect(pixmap: &mut Pixmap, rect: Rect, rgb: u32, alpha: u8) {
    let mut paint = Paint::default();
    paint.set_color(color(rgb, alpha));
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

fn blend_glyph(
    pixmap: &mut Pixmap,
    bounds: Rect,
    glyph: &PhysicalGlyph,
    image: &SwashImage,
    rgb: u32,
) {
    let x = bounds.left() as i32 + glyph.x + image.placement.left;
    let y = bounds.top() as i32 + glyph.y - image.placement.top;
    let width = image.placement.width as usize;
    let left = x.max(bounds.left() as i32);
    let right = (x + image.placement.width as i32).min(bounds.right() as i32);
    let top = y.max(bounds.top() as i32);
    let bottom = (y + image.placement.height as i32).min(bounds.bottom() as i32);
    let stride = pixmap.width() as usize * 4;
    let rgba = pixmap.data_mut();
    let mask_rgb = [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8];

    for py in top..bottom {
        for px in left..right {
            let src = (py - y) as usize * width + (px - x) as usize;
            let (color, alpha) = match image.content {
                SwashContent::Mask => (mask_rgb, image.data[src]),
                SwashContent::Color => {
                    let i = src * 4;
                    (
                        [image.data[i], image.data[i + 1], image.data[i + 2]],
                        image.data[i + 3],
                    )
                }
                SwashContent::SubpixelMask => return,
            };
            if alpha != 0 {
                let dst = py as usize * stride + px as usize * 4;
                // The frame is opaque, so source-over only changes the RGB channels.
                let a = u16::from(alpha);
                for (channel, source) in rgba[dst..dst + 3].iter_mut().zip(color) {
                    *channel = ((u16::from(source) * a + u16::from(*channel) * (255 - a) + 127)
                        / 255) as u8;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmpv::ext::to_value;

    #[test]
    #[ignore = "requires Menlo and an installed Nerd Font with the overlay icons"]
    fn keystroke_icons_use_the_nerd_font_or_unicode() -> io::Result<()> {
        let mut rasterizer = Rasterizer::new(12, 24, 19.0, Some(Path::new("Menlo")), None)?;
        let key = "a ⌃⌫ ⏎ ␣ ⇥ ⇤";
        let icon_family = rasterizer.icon_family.clone().unwrap();
        rasterizer.shape_keystroke(key);
        let line = &rasterizer.keystroke.lines[0];
        assert_eq!(line.text(), "a ⌃\u{f0b5c} \u{ebea} ␣ ⇥ ⇤");
        for glyph in rasterizer
            .keystroke
            .layout_runs()
            .flat_map(|run| run.glyphs)
        {
            let text = &line.text()[glyph.start..glyph.end];
            if KEY_ICONS.iter().any(|&(_, icon)| text == icon) {
                assert_ne!(glyph.glyph_id, 0, "{text} is missing");
                let face = rasterizer.fonts.db().face(glyph.font_id).unwrap();
                assert!(face.families.iter().any(|(name, _)| *name == icon_family));
            }
        }

        rasterizer.key_icons = load_key_icons(
            &mut rasterizer.keystroke,
            &mut rasterizer.fonts,
            &rasterizer.family,
            None,
        );
        rasterizer.shape_keystroke(key);
        assert_eq!(rasterizer.keystroke.lines[0].text(), key);
        assert!(
            rasterizer
                .keystroke
                .layout_runs()
                .flat_map(|run| run.glyphs)
                .all(|glyph| glyph.glyph_id != 0)
        );
        Ok(())
    }

    #[test]
    fn transparent_padding_does_not_count_as_overflow() {
        let mut fonts = FontSystem::new_with_locale_and_db("en".into(), fontdb::Database::new());
        let mut swash = SwashCache::new();
        let (cache_key, x, y) = cosmic_text::CacheKey::new(
            fontdb::ID::dummy(),
            1,
            16.0,
            (0.0, 0.0),
            Weight::NORMAL,
            cosmic_text::CacheKeyFlags::empty(),
        );
        let image = SwashImage {
            placement: cosmic_text::Placement {
                left: -1,
                top: 1,
                width: 4,
                height: 2,
            },
            content: SwashContent::Mask,
            data: vec![0, 0, 0, 0, 0, 128, 128, 0],
            ..Default::default()
        };
        swash.image_cache.insert(cache_key, Some(image));
        let glyph = PhysicalGlyph { cache_key, x, y };
        let cell = IntRect::from_xywh(0, 0, 2, 1).unwrap();
        assert_eq!(
            glyph_ink(&[glyph], &mut fonts, &mut swash, cell),
            Some(cell)
        );
    }

    #[test]
    #[ignore = "requires Liga SFMono Nerd Font and JetBrainsMono Nerd Font Mono"]
    fn sfmono_glyphs_fit_their_cell_spans() -> io::Result<()> {
        let mut rasterizer = Rasterizer::new(
            14,
            28,
            22.65,
            Some(Path::new("Liga SFMono Nerd Font")),
            None,
        )?;
        let icon = "\u{f002}";
        let mut grid = Grid::default();
        grid.apply_redraw(
            &to_value((
                ("grid_resize", (1, 7, 1)),
                ("hl_attr_define", (1, HashMap::from([("italic", true)]))),
                ("hl_attr_define", (2, HashMap::from([("bold", true)]))),
                (
                    "grid_line",
                    (
                        1,
                        0,
                        0,
                        [
                            (icon, 0),
                            ("f", 1),
                            (icon, 0),
                            ("", 0),
                            ("界", 0),
                            ("", 0),
                            ("N", 2),
                        ],
                    ),
                ),
                ("flush",),
            ))
            .map_err(io::Error::other)?,
        )?;
        rasterizer.render(&grid, Duration::ZERO, None, true)?;

        for (text, bold, italic, width, family) in [
            (icon, false, false, 14, Some("JetBrainsMono Nerd Font Mono")),
            ("f", false, true, 14, Some("Liga SFMono Nerd Font")),
            (icon, false, false, 28, Some("Liga SFMono Nerd Font")),
            ("界", false, false, 28, None),
            ("N", true, false, 14, Some("Liga SFMono Nerd Font")),
        ] {
            let glyphs = &rasterizer.glyphs[&(Arc::from(text), bold, italic, width)];
            let cell = IntRect::from_xywh(0, 0, width, 28).unwrap();
            assert!(
                glyph_ink(glyphs, &mut rasterizer.fonts, &mut rasterizer.swash, cell)
                    .is_some_and(|ink| cell.contains(&ink)),
                "{text} extends beyond its {width}px cell"
            );
            if let Some(family) = family {
                assert!(
                    glyphs.iter().all(|glyph| {
                        rasterizer
                            .fonts
                            .db()
                            .face(glyph.cache_key.font_id)
                            .unwrap()
                            .families
                            .iter()
                            .any(|(name, _)| name == family)
                    }),
                    "{text} should use {family}"
                );
            }
        }
        rasterizer.icon_family = None;
        let glyphs = rasterizer.fit_cell(icon, Highlight::default(), 14);
        let cell = IntRect::from_xywh(0, 0, 14, 28).unwrap();
        assert!(
            glyph_ink(&glyphs, &mut rasterizer.fonts, &mut rasterizer.swash, cell)
                .is_some_and(|ink| cell.contains(&ink)),
            "the original icon should fit when a fallback is unavailable"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires an installed monospace font"]
    fn reused_frames_match_full_redraws() -> io::Result<()> {
        let mut grid = Grid::default();
        grid.apply_redraw(
            &to_value((
                ("grid_resize", (1, 10, 5)),
                ("default_colors_set", (0xffffff, 0x303030, 0)),
                ("grid_cursor_goto", (1, 0, 0)),
                ("flush",),
            ))
            .map_err(io::Error::other)?,
        )?;
        let move_cursor =
            to_value((("grid_cursor_goto", (1, 0, 5)), ("flush",))).map_err(io::Error::other)?;
        let recolor = to_value((("default_colors_set", (0xffffff, 0x505050, 0)), ("flush",)))
            .map_err(io::Error::other)?;
        let mut cached = Rasterizer::new(12, 24, 19.0, None, Some((320, 180)))?;
        let mut reference = Rasterizer::new(12, 24, 19.0, None, Some((320, 180)))?;
        let elapsed = Duration::from_secs(1) / 60;

        for index in 0..28 {
            let redraw = match index {
                4 => Some(&move_cursor),
                24 => Some(&recolor),
                _ => None,
            };
            if let Some(events) = redraw {
                grid.apply_redraw(events)?;
            }
            let key = (1..3).contains(&index).then_some("Esc");
            let expected = reference.render(&grid, elapsed, key, true)?;
            let actual = cached.render(&grid, elapsed, key, redraw.is_some())?;
            assert!(actual.pixels == expected.pixels, "frame {index} differs");
        }
        Ok(())
    }
}
