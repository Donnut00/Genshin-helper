//! Direct `%WINDIR%\Fonts` loading via `fontdb::Database::load_font_file` +
//! `cosmic-text::FontSystem::new_with_locale_and_db` (zero full-system scan on standard Windows),
//! Latin-extended / CJK UTF-8 shaping (`Shaping::Advanced`), and premultiplied `tiny-skia` rasterization.

use cosmic_text::{
    Align, Attrs, Buffer, Color, Ellipsize, EllipsizeHeightLimit, Family, FontSystem, Metrics,
    Shaping, Style, SwashCache, SwashContent, Weight, Wrap, fontdb,
};
use gh_win32::locale::detect_windows_locale_name;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tiny_skia::{PixmapMut, PremultipliedColorU8};

type FontBytesPool = OnceLock<Mutex<HashMap<PathBuf, Vec<Arc<Vec<u8>>>>>>;
static TARGET_FONT_BYTES_CACHE: FontBytesPool = OnceLock::new();

fn load_cached_target_font_bytes(fonts_dir: &Path) -> Vec<Arc<Vec<u8>>> {
    let cache = TARGET_FONT_BYTES_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(fonts_dir)
    {
        return hit.clone();
    }
    let mut loaded = Vec::new();
    for file_name in TARGET_FONT_FILES {
        let path = fonts_dir.join(file_name);
        if path.is_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            loaded.push(Arc::new(bytes));
        }
    }
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(fonts_dir.to_path_buf())
        .or_insert_with(|| loaded)
        .clone()
}

const TARGET_FONT_FILES: [&str; 8] = [
    "segoeui.ttf",
    "seguisb.ttf",
    "segoeuib.ttf",
    "arial.ttf",
    "arialbd.ttf",
    "tahoma.ttf",
    "tahomabd.ttf",
    "seguisym.ttf",
];

const MAX_SAFE_DRAW_COORD: f32 = 1.0e6;

#[inline]
fn is_safe_draw_coord(v: f32) -> bool {
    v.is_finite() && v.abs() <= MAX_SAFE_DRAW_COORD
}

#[inline]
fn sanitize_max_width(max_width: Option<f32>) -> Option<f32> {
    max_width
        .filter(|w| w.is_finite())
        .map(|w| w.clamp(0.0, MAX_SAFE_DRAW_COORD))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FontWeightRole {
    #[default]
    Regular,
    Semibold,
    Bold,
}

impl FontWeightRole {
    pub const fn to_cosmic_weight(self) -> Weight {
        match self {
            Self::Regular => Weight::NORMAL,
            Self::Semibold => Weight::SEMIBOLD,
            Self::Bold => Weight::BOLD,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextAlign {
    #[default]
    Left,
    Center,
    Right,
}

impl TextAlign {
    const fn to_cosmic(self) -> Align {
        match self {
            Self::Left => Align::Left,
            Self::Center => Align::Center,
            Self::Right => Align::Right,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextEffect {
    #[default]
    None,
    Shadow {
        offset_x: i32,
        offset_y: i32,
        color: [u8; 4],
    },
    Outline {
        radius_px: i32,
        color: [u8; 4],
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    pub family: &'static str,
    pub weight: FontWeightRole,
    pub size_px: f32,
    pub line_height_px: f32,
    pub color: [u8; 4],
}

impl TextStyle {
    pub fn new(size_px: f32, weight: FontWeightRole, color: [u8; 4]) -> Self {
        let size = size_px.max(1.0);
        Self {
            family: "Segoe UI",
            weight,
            size_px: size,
            line_height_px: (size * 1.25).round().max(1.0),
            color,
        }
    }

    pub fn with_line_height(mut self, line_height_px: f32) -> Self {
        self.line_height_px = line_height_px.max(1.0);
        self
    }

    pub fn with_family(mut self, family: &'static str) -> Self {
        self.family = family;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TextMetricsBox {
    pub width: f32,
    pub height: f32,
    pub visual_top_offset: f32,
    pub visual_height: f32,
    pub line_count: usize,
}

/// Max shaped layouts kept per `HudFonts`; the map is cleared when a miss finds it full.
const LAYOUT_CACHE_CAP: usize = 256;

/// Everything that influences shaping/layout of a `Buffer` (the draw colour does not: it is
/// only stored in the glyph attrs and rasterization takes its colour from the call).
/// The font set is fixed after `HudFonts::new`, so no font generation is needed.
#[derive(Clone, PartialEq, Eq, Hash)]
struct LayoutKey {
    text: String,
    family: &'static str,
    weight: u8,
    size_bits: u32,
    line_height_bits: u32,
    max_width_bits: Option<u32>,
    align: u8,
    wrap: u8,
    ellipsize: (u8, u64),
}

struct CachedLayout {
    buffer: Buffer,
    metrics: Option<TextMetricsBox>,
}

/// Effective (size, line height) exactly as handed to cosmic-text.
fn effective_metrics(style: &TextStyle) -> (f32, f32) {
    let size_px = if style.size_px.is_finite() {
        style.size_px.max(1.0)
    } else {
        1.0
    };
    let line_height_px = if style.line_height_px.is_finite() {
        style.line_height_px.max(1.0)
    } else {
        (size_px * 1.25).round().max(1.0)
    };
    (size_px, line_height_px)
}

impl LayoutKey {
    fn new(
        text: &str,
        style: &TextStyle,
        max_width: Option<f32>,
        align: Align,
        wrap: Wrap,
        ellipsize: Ellipsize,
    ) -> Self {
        let (size_px, line_height_px) = effective_metrics(style);
        let limit_bits = |l: EllipsizeHeightLimit| match l {
            EllipsizeHeightLimit::Lines(n) => (0u8, n as u64),
            EllipsizeHeightLimit::Height(h) => (1u8, u64::from(h.to_bits())),
        };
        Self {
            text: text.to_owned(),
            family: style.family,
            weight: match style.weight {
                FontWeightRole::Regular => 0,
                FontWeightRole::Semibold => 1,
                FontWeightRole::Bold => 2,
            },
            size_bits: size_px.to_bits(),
            line_height_bits: line_height_px.to_bits(),
            max_width_bits: sanitize_max_width(max_width).map(f32::to_bits),
            align: match align {
                Align::Left => 0,
                Align::Right => 1,
                Align::Center => 2,
                Align::Justified => 3,
                Align::End => 4,
            },
            wrap: match wrap {
                Wrap::None => 0,
                Wrap::Glyph => 1,
                Wrap::Word => 2,
                Wrap::WordOrGlyph => 3,
            },
            ellipsize: match ellipsize {
                Ellipsize::None => (0, 0),
                Ellipsize::Start(l) => {
                    let (k, v) = limit_bits(l);
                    (1 + k * 3, v)
                }
                Ellipsize::Middle(l) => {
                    let (k, v) = limit_bits(l);
                    (2 + k * 3, v)
                }
                Ellipsize::End(l) => {
                    let (k, v) = limit_bits(l);
                    (3 + k * 3, v)
                }
            },
        }
    }
}

pub struct HudFonts {
    font_system: FontSystem,
    swash_cache: SwashCache,
    layout_cache: HashMap<LayoutKey, CachedLayout>,
    /// Always `true` in production; tests flip it to get the uncached reference path.
    layout_cache_enabled: bool,
    loaded_files: usize,
    used_system_fallback: bool,
    sans_serif_family: String,
    loaded_families: HashSet<String>,
}

impl HudFonts {
    /// Loads targeted `%WINDIR%\Fonts` TTFs via `fontdb::Database::load_font_file`,
    /// falling back to `load_system_fonts()` only if no target font loaded.
    pub fn new() -> Self {
        let windir = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let fonts_dir = windir.join("Fonts");

        let mut db = fontdb::Database::new();
        let cached_fonts = load_cached_target_font_bytes(&fonts_dir);
        let mut loaded_files = 0usize;
        for bytes in cached_fonts {
            let src_arc: Arc<dyn AsRef<[u8]> + Sync + Send> = bytes;
            let ids = db.load_font_source(fontdb::Source::Binary(src_arc));
            if !ids.is_empty() {
                loaded_files += 1;
            }
        }

        let mut used_system_fallback = false;
        if db.is_empty() {
            db.load_system_fonts();
            used_system_fallback = true;
        }

        let mut loaded_families = HashSet::new();
        for face in db.faces() {
            for (family_name, _) in &face.families {
                loaded_families.insert(family_name.clone());
            }
        }

        let sans_serif_family = if loaded_families.contains("Segoe UI") {
            "Segoe UI".to_owned()
        } else if loaded_families.contains("Arial") {
            "Arial".to_owned()
        } else if loaded_families.contains("Tahoma") {
            "Tahoma".to_owned()
        } else {
            loaded_families
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "Segoe UI".to_owned())
        };
        db.set_sans_serif_family(&sans_serif_family);

        let locale = detect_windows_locale_name().unwrap_or_else(|| "en-US".to_owned());
        let font_system = FontSystem::new_with_locale_and_db(locale, db);
        let swash_cache = SwashCache::new();

        Self {
            font_system,
            swash_cache,
            layout_cache: HashMap::new(),
            layout_cache_enabled: true,
            loaded_files,
            used_system_fallback,
            sans_serif_family,
            loaded_families,
        }
    }

    pub const fn loaded_files(&self) -> usize {
        self.loaded_files
    }

    pub const fn used_system_fallback(&self) -> bool {
        self.used_system_fallback
    }

    pub fn sans_serif_family(&self) -> &str {
        &self.sans_serif_family
    }

    fn build_attrs<'a>(&'a self, style: &'a TextStyle) -> Attrs<'a> {
        let family = if !style.family.is_empty() && self.loaded_families.contains(style.family) {
            Family::Name(style.family)
        } else {
            Family::SansSerif
        };
        Attrs::new()
            .family(family)
            .weight(style.weight.to_cosmic_weight())
            .style(Style::Normal)
            .color(Color::rgba(
                style.color[0],
                style.color[1],
                style.color[2],
                style.color[3],
            ))
    }

    fn shape_buffer(
        &mut self,
        text: &str,
        style: TextStyle,
        max_width: Option<f32>,
        align: Align,
        wrap: Wrap,
        ellipsize: Ellipsize,
    ) -> Buffer {
        let (size_px, line_height_px) = effective_metrics(&style);
        let metrics = Metrics::new(size_px, line_height_px);
        let mut buffer = Buffer::new(&mut self.font_system, metrics);
        buffer.set_wrap(wrap);
        buffer.set_ellipsize(ellipsize);
        buffer.set_size(sanitize_max_width(max_width), None);
        let attrs = self.build_attrs(&style);
        buffer.set_text(text, &attrs, Shaping::Advanced, Some(align));
        buffer.shape_until_scroll(&mut self.font_system, false);
        buffer
    }

    /// Takes the shaped layout for these inputs out of the cache (or shapes it on a miss).
    /// Hand it back with `release_layout` so the next identical call skips shaping.
    fn acquire_layout(
        &mut self,
        text: &str,
        style: TextStyle,
        max_width: Option<f32>,
        align: Align,
        wrap: Wrap,
        ellipsize: Ellipsize,
    ) -> (LayoutKey, CachedLayout) {
        let key = LayoutKey::new(text, &style, max_width, align, wrap, ellipsize);
        if self.layout_cache_enabled
            && let Some(hit) = self.layout_cache.remove(&key)
        {
            return (key, hit);
        }
        let buffer = self.shape_buffer(text, style, max_width, align, wrap, ellipsize);
        (
            key,
            CachedLayout {
                buffer,
                metrics: None,
            },
        )
    }

    fn release_layout(&mut self, key: LayoutKey, layout: CachedLayout) {
        if !self.layout_cache_enabled {
            return;
        }
        if self.layout_cache.len() >= LAYOUT_CACHE_CAP {
            self.layout_cache.clear();
        }
        self.layout_cache.insert(key, layout);
    }

    fn layout_metrics(&mut self, layout: &mut CachedLayout) -> TextMetricsBox {
        if let Some(m) = layout.metrics {
            return m;
        }
        let m = self.inspect_buffer_metrics(&layout.buffer);
        layout.metrics = Some(m);
        m
    }

    fn inspect_buffer_metrics(&mut self, buffer: &Buffer) -> TextMetricsBox {
        let mut width = 0.0f32;
        let mut height = 0.0f32;
        let mut line_count = 0usize;
        let mut ink_min_y: Option<i32> = None;
        let mut ink_max_y: Option<i32> = None;

        for run in buffer.layout_runs() {
            if !is_safe_draw_coord(run.line_y) {
                continue;
            }
            line_count += 1;
            width = width.max(run.line_w);
            height = height.max(run.line_top + run.line_height);
            for glyph in run.glyphs {
                if !is_safe_draw_coord(glyph.x) || !is_safe_draw_coord(run.line_y + glyph.y) {
                    continue;
                }
                let pg = glyph.physical((0.0, run.line_y), 1.0);
                if let Some(img) = self
                    .swash_cache
                    .get_image(&mut self.font_system, pg.cache_key)
                    && img.placement.width > 0
                    && img.placement.height > 0
                {
                    let top = pg.y - img.placement.top;
                    let bottom = top + img.placement.height as i32;
                    ink_min_y = Some(ink_min_y.map_or(top, |cur| cur.min(top)));
                    ink_max_y = Some(ink_max_y.map_or(bottom, |cur| cur.max(bottom)));
                }
            }
        }

        let (visual_top_offset, visual_height) = match (ink_min_y, ink_max_y) {
            (Some(min_y), Some(max_y)) => (min_y as f32, (max_y - min_y).max(0) as f32),
            _ => (0.0, 0.0),
        };

        TextMetricsBox {
            width,
            height,
            visual_top_offset,
            visual_height,
            line_count,
        }
    }

    /// Measures single- or multi-line text using `Shaping::Advanced` and `SwashCache` tight ink bounds.
    pub fn measure_text(
        &mut self,
        text: &str,
        style: TextStyle,
        max_width: Option<f32>,
        wrap: Wrap,
        ellipsize: Ellipsize,
    ) -> TextMetricsBox {
        if text.is_empty() {
            return TextMetricsBox::default();
        }
        let (key, mut layout) =
            self.acquire_layout(text, style, max_width, Align::Left, wrap, ellipsize);
        let metrics = self.layout_metrics(&mut layout);
        self.release_layout(key, layout);
        metrics
    }

    fn measure_single_line_width(&mut self, text: &str, style: TextStyle) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        let (key, layout) =
            self.acquire_layout(text, style, None, Align::Left, Wrap::None, Ellipsize::None);
        let width = layout
            .buffer
            .layout_runs()
            .fold(0.0f32, |acc, run| acc.max(run.line_w));
        self.release_layout(key, layout);
        width
    }

    /// Normalizes whitespace and truncates `text` on UTF-8 char boundaries with `"..."`
    /// so its shaped width fits within `max_width` (matching Python `_truncate_line`).
    pub fn truncate_line(&mut self, text: &str, style: TextStyle, max_width: f32) -> String {
        let clean = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if clean.is_empty() {
            return String::new();
        }
        if self.measure_single_line_width(&clean, style) <= max_width {
            return clean;
        }

        let boundaries: Vec<usize> = clean
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(clean.len()))
            .collect();
        let ellipsis = "...";
        let mut lo = 1usize;
        let mut hi = boundaries.len().saturating_sub(1);
        let mut best = ellipsis.to_owned();

        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let end = boundaries[mid];
            let cand = format!("{}{}", clean[..end].trim_end(), ellipsis);
            if self.measure_single_line_width(&cand, style) <= max_width {
                best = cand;
                lo = mid + 1;
            } else {
                hi = mid - 1;
            }
        }
        best
    }

    /// Greedy word wrap across `\n`-separated paragraphs with a global `max_lines` cap,
    /// ellipsizing the final allowed line if any text overflows (`src/nav_hud.py::_wrap_lines`).
    pub fn wrap_lines(
        &mut self,
        text: &str,
        style: TextStyle,
        max_width: f32,
        max_lines: usize,
    ) -> Vec<String> {
        if max_lines == 0 {
            return Vec::new();
        }

        let normalized = text.replace('\r', "");
        let paragraphs: Vec<String> = normalized
            .split('\n')
            .filter(|p| !p.trim().is_empty())
            .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();

        let mut out: Vec<String> = Vec::new();
        for (p_idx, para) in paragraphs.iter().enumerate() {
            let mut remaining = para.clone();
            while !remaining.is_empty() && out.len() < max_lines {
                if out.len() == max_lines - 1 {
                    let mut rest_parts = vec![remaining];
                    rest_parts.extend(paragraphs[p_idx + 1..].iter().cloned());
                    let rest_all = rest_parts.join(" ");
                    out.push(self.truncate_line(&rest_all, style, max_width));
                    return out;
                }

                if self.measure_single_line_width(&remaining, style) <= max_width {
                    out.push(remaining);
                    break;
                }

                let words: Vec<&str> = remaining.split(' ').collect();
                let mut line = String::new();
                let mut idx = 0usize;
                while idx < words.len() {
                    let cand = if line.is_empty() {
                        words[idx].to_owned()
                    } else {
                        format!("{line} {}", words[idx])
                    };
                    if self.measure_single_line_width(&cand, style) <= max_width {
                        line = cand;
                        idx += 1;
                    } else {
                        break;
                    }
                }

                if line.is_empty() {
                    // Single token wider than max_width -> split strictly at char boundaries.
                    let boundaries: Vec<usize> = remaining
                        .char_indices()
                        .map(|(i, _)| i)
                        .chain(std::iter::once(remaining.len()))
                        .collect();
                    let mut lo = 1usize;
                    let mut hi = boundaries.len().saturating_sub(1);
                    let mut best_end = boundaries.get(1).copied().unwrap_or(remaining.len());
                    while lo <= hi {
                        let mid = lo + (hi - lo) / 2;
                        let end = boundaries[mid];
                        if self.measure_single_line_width(&remaining[..end], style) <= max_width {
                            best_end = end;
                            lo = mid + 1;
                        } else {
                            hi = mid - 1;
                        }
                    }
                    line = remaining[..best_end].to_owned();
                    remaining = remaining[best_end..].trim().to_owned();
                } else {
                    remaining = words[idx..].join(" ").trim().to_owned();
                }

                out.push(line);
            }
            if out.len() >= max_lines {
                break;
            }
        }

        out
    }

    fn rasterize_buffer_pass(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        buffer: &Buffer,
        origin_x: f32,
        origin_y: f32,
        color: [u8; 4],
    ) {
        if color[3] == 0 || !is_safe_draw_coord(origin_x) || !is_safe_draw_coord(origin_y) {
            return;
        }
        let pw = pixmap.width() as i32;
        let ph = pixmap.height() as i32;
        if pw <= 0 || ph <= 0 {
            return;
        }
        let pixels = pixmap.pixels_mut();

        for run in buffer.layout_runs() {
            let line_origin_y = origin_y + run.line_y;
            if !is_safe_draw_coord(line_origin_y) {
                continue;
            }
            for glyph in run.glyphs {
                let gx = origin_x + glyph.x;
                let gy = line_origin_y + glyph.y;
                if !is_safe_draw_coord(gx) || !is_safe_draw_coord(gy) {
                    continue;
                }
                let pg = glyph.physical((origin_x, line_origin_y), 1.0);
                let Some(img) = self
                    .swash_cache
                    .get_image(&mut self.font_system, pg.cache_key)
                else {
                    continue;
                };
                let gw = img.placement.width as i32;
                let gh = img.placement.height as i32;
                if gw <= 0 || gh <= 0 {
                    continue;
                }
                let gx0 = pg.x + img.placement.left;
                let gy0 = pg.y - img.placement.top;

                match img.content {
                    SwashContent::Mask => {
                        for row in 0..gh {
                            let dy = gy0 + row;
                            if dy < 0 || dy >= ph {
                                continue;
                            }
                            let row_off = (dy as usize) * (pw as usize);
                            let src_row = (row as usize) * (gw as usize);
                            for col in 0..gw {
                                let dx = gx0 + col;
                                if dx < 0 || dx >= pw {
                                    continue;
                                }
                                let cov = img.data[src_row + col as usize];
                                if cov == 0 {
                                    continue;
                                }
                                let src_a = ((color[3] as u16 * cov as u16 + 127) / 255) as u8;
                                if src_a == 0 {
                                    continue;
                                }
                                blend_source_over_pixel(
                                    &mut pixels[row_off + dx as usize],
                                    color[0],
                                    color[1],
                                    color[2],
                                    src_a,
                                );
                            }
                        }
                    }
                    SwashContent::Color => {
                        for row in 0..gh {
                            let dy = gy0 + row;
                            if dy < 0 || dy >= ph {
                                continue;
                            }
                            let row_off = (dy as usize) * (pw as usize);
                            let src_row = (row as usize) * (gw as usize) * 4;
                            for col in 0..gw {
                                let dx = gx0 + col;
                                if dx < 0 || dx >= pw {
                                    continue;
                                }
                                let idx = src_row + (col as usize) * 4;
                                let ca = img.data[idx + 3];
                                let src_a = ((color[3] as u16 * ca as u16 + 127) / 255) as u8;
                                if src_a == 0 {
                                    continue;
                                }
                                blend_source_over_pixel(
                                    &mut pixels[row_off + dx as usize],
                                    img.data[idx],
                                    img.data[idx + 1],
                                    img.data[idx + 2],
                                    src_a,
                                );
                            }
                        }
                    }
                    SwashContent::SubpixelMask => {
                        for row in 0..gh {
                            let dy = gy0 + row;
                            if dy < 0 || dy >= ph {
                                continue;
                            }
                            let row_off = (dy as usize) * (pw as usize);
                            let src_row = (row as usize) * (gw as usize) * 3;
                            for col in 0..gw {
                                let dx = gx0 + col;
                                if dx < 0 || dx >= pw {
                                    continue;
                                }
                                let idx = src_row + (col as usize) * 3;
                                let cov = ((img.data[idx] as u16
                                    + img.data[idx + 1] as u16
                                    + img.data[idx + 2] as u16)
                                    / 3) as u8;
                                if cov == 0 {
                                    continue;
                                }
                                let src_a = ((color[3] as u16 * cov as u16 + 127) / 255) as u8;
                                if src_a == 0 {
                                    continue;
                                }
                                blend_source_over_pixel(
                                    &mut pixels[row_off + dx as usize],
                                    color[0],
                                    color[1],
                                    color[2],
                                    src_a,
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// Renders shaped text onto `pixmap` using premultiplied `SourceOver` compositing
    /// and optional shadow/outline halo effects.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        text: &str,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        align: TextAlign,
        wrap: Wrap,
        ellipsize: Ellipsize,
        style: TextStyle,
        effect: TextEffect,
    ) -> TextMetricsBox {
        if text.is_empty() || !is_safe_draw_coord(x) || !is_safe_draw_coord(y) {
            return TextMetricsBox::default();
        }
        let max_width = sanitize_max_width(max_width);
        let cosmic_align = if max_width.is_some() {
            align.to_cosmic()
        } else {
            Align::Left
        };
        let (key, mut layout) =
            self.acquire_layout(text, style, max_width, cosmic_align, wrap, ellipsize);
        let metrics = self.layout_metrics(&mut layout);
        self.draw_layout(
            pixmap,
            &layout.buffer,
            metrics,
            x,
            y,
            max_width,
            align,
            style,
            effect,
        );
        self.release_layout(key, layout);
        metrics
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_layout(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        buffer: &Buffer,
        metrics: TextMetricsBox,
        x: f32,
        y: f32,
        max_width: Option<f32>,
        align: TextAlign,
        style: TextStyle,
        effect: TextEffect,
    ) {
        let draw_x = if max_width.is_none() {
            match align {
                TextAlign::Left => x,
                TextAlign::Center => x - metrics.width * 0.5,
                TextAlign::Right => x - metrics.width,
            }
        } else {
            x
        };
        if !is_safe_draw_coord(draw_x) {
            return;
        }

        match effect {
            TextEffect::None => {}
            TextEffect::Shadow {
                offset_x,
                offset_y,
                color,
            } => {
                self.rasterize_buffer_pass(
                    pixmap,
                    buffer,
                    draw_x + offset_x as f32,
                    y + offset_y as f32,
                    color,
                );
            }
            TextEffect::Outline { radius_px, color } => {
                let r = radius_px.clamp(0, 6);
                let max_d2 = r * r + 1;
                for dy in -r..=r {
                    for dx in -r..=r {
                        if (dx == 0 && dy == 0) || (dx * dx + dy * dy > max_d2) {
                            continue;
                        }
                        self.rasterize_buffer_pass(
                            pixmap,
                            buffer,
                            draw_x + dx as f32,
                            y + dy as f32,
                            color,
                        );
                    }
                }
            }
        }

        self.rasterize_buffer_pass(pixmap, buffer, draw_x, y, style.color);
    }

    /// Renders pre-wrapped lines onto `pixmap` spaced by `style.line_height_px`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text_lines(
        &mut self,
        pixmap: &mut PixmapMut<'_>,
        lines: &[String],
        x: f32,
        y: f32,
        max_width: Option<f32>,
        align: TextAlign,
        style: TextStyle,
        effect: TextEffect,
    ) -> TextMetricsBox {
        if lines.is_empty() || !is_safe_draw_coord(x) || !is_safe_draw_coord(y) {
            return TextMetricsBox::default();
        }
        let max_width = sanitize_max_width(max_width);
        let mut combined = TextMetricsBox::default();
        for (i, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let ly = y + (i as f32) * style.line_height_px;
            if !is_safe_draw_coord(ly) {
                continue;
            }
            let m = self.draw_text(
                pixmap,
                line,
                x,
                ly,
                max_width,
                align,
                Wrap::None,
                Ellipsize::None,
                style,
                effect,
            );
            combined.width = combined.width.max(m.width);
            combined.line_count += 1;
        }
        combined.height = (lines.len() as f32) * style.line_height_px;
        combined
    }
}

impl Default for HudFonts {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn blend_source_over_pixel(
    dst: &mut PremultipliedColorU8,
    src_r: u8,
    src_g: u8,
    src_b: u8,
    src_a: u8,
) {
    let sa = src_a as u16;
    let sr = (src_r as u16 * sa + 127) / 255;
    let sg = (src_g as u16 * sa + 127) / 255;
    let sb = (src_b as u16 * sa + 127) / 255;

    let inv_a = 255 - sa;
    let out_a = (sa + (dst.alpha() as u16 * inv_a + 127) / 255).min(255) as u8;
    let out_r = (sr + (dst.red() as u16 * inv_a + 127) / 255)
        .min(out_a as u16) as u8;
    let out_g = (sg + (dst.green() as u16 * inv_a + 127) / 255)
        .min(out_a as u16) as u8;
    let out_b = (sb + (dst.blue() as u16 * inv_a + 127) / 255)
        .min(out_a as u16) as u8;

    if let Some(pm) = PremultipliedColorU8::from_rgba(out_r, out_g, out_b, out_a) {
        *dst = pm;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::Pixmap;

    fn assert_premultiplied_invariant(pixmap: &Pixmap) {
        for px in pixmap.pixels() {
            let a = px.alpha();
            assert!(
                px.red() <= a && px.green() <= a && px.blue() <= a,
                "premultiplied invariant violated: rgba=({}, {}, {}, {})",
                px.red(),
                px.green(),
                px.blue(),
                a
            );
        }
    }

    fn ink_bounds_and_count(pixmap: &Pixmap) -> (usize, Option<(u32, u32, u32, u32)>) {
        let w = pixmap.width();
        let mut count = 0usize;
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0u32;
        let mut max_y = 0u32;

        for (idx, px) in pixmap.pixels().iter().enumerate() {
            if px.alpha() > 0 {
                count += 1;
                let x = (idx as u32) % w;
                let y = (idx as u32) / w;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
        let bounds = (count > 0).then_some((min_x, min_y, max_x, max_y));
        (count, bounds)
    }

    #[test]
    fn targeted_windows_font_load_avoids_system_scan() {
        let fonts = HudFonts::new();
        assert!(
            !fonts.used_system_fallback(),
            "expected targeted %WINDIR%\\Fonts load without system scan"
        );
        assert!(
            fonts.loaded_files() >= 5,
            "expected at least 5 target fonts loaded, got {}",
            fonts.loaded_files()
        );
        assert_eq!(fonts.sans_serif_family(), "Segoe UI");
    }

    #[test]
    fn latin_diacritics_and_symbols_render_premultiplied() {
        let mut fonts = HudFonts::new();
        let text = "Marqué : Coffre précieux • Étage différent ! (Sous-sol (B1) → Surface (G)) à é è ê ë î ï ô ù û ü ç ñ ö ä å ø À É È Ü Ç Ñ Ö Ä Å Ø … ↓ ↑ ↕";
        let style = TextStyle::new(15.0, FontWeightRole::Semibold, [248, 250, 252, 255]);
        let metrics = fonts.measure_text(text, style, None, Wrap::None, Ellipsize::None);
        assert!(metrics.width > 300.0);
        assert!(metrics.visual_height > 8.0);

        let mut pixmap = Pixmap::new(1000, 48).expect("pixmap");
        let mut pm_mut = pixmap.as_mut();
        fonts.draw_text(
            &mut pm_mut,
            text,
            8.0,
            8.0,
            None,
            TextAlign::Left,
            Wrap::None,
            Ellipsize::None,
            style,
            TextEffect::None,
        );
        assert_premultiplied_invariant(&pixmap);
        let (ink_accented, _) = ink_bounds_and_count(&pixmap);
        assert!(
            ink_accented > 400,
            "expected substantial inked pixels, got {ink_accented}"
        );

        // Compare against ASCII-only subset to verify diacritics & symbols actually add glyphs.
        let mut ascii_pm = Pixmap::new(1000, 48).expect("ascii pixmap");
        let mut ascii_mut = ascii_pm.as_mut();
        fonts.draw_text(
            &mut ascii_mut,
            "Marque : Coffre precieux",
            8.0,
            8.0,
            None,
            TextAlign::Left,
            Wrap::None,
            Ellipsize::None,
            style,
            TextEffect::None,
        );
        let (ink_ascii, _) = ink_bounds_and_count(&ascii_pm);
        assert!(ink_accented > ink_ascii * 2);
    }

    #[test]
    fn weight_roles_differentiate_regular_semibold_and_bold() {
        let mut fonts = HudFonts::new();
        let word = "Genshin";

        let mut render_weight = |weight: FontWeightRole| -> Vec<u8> {
            let mut pm = Pixmap::new(160, 40).expect("pixmap");
            let mut pm_mut = pm.as_mut();
            let style = TextStyle::new(18.0, weight, [255, 255, 255, 255]);
            fonts.draw_text(
                &mut pm_mut,
                word,
                8.0,
                6.0,
                None,
                TextAlign::Left,
                Wrap::None,
                Ellipsize::None,
                style,
                TextEffect::None,
            );
            pm.data().to_vec()
        };

        let reg = render_weight(FontWeightRole::Regular);
        let semi = render_weight(FontWeightRole::Semibold);
        let bold = render_weight(FontWeightRole::Bold);
        assert_ne!(reg, semi, "Regular and Semibold bitmaps should differ");
        assert_ne!(semi, bold, "Semibold and Bold bitmaps should differ");
        assert_ne!(reg, bold, "Regular and Bold bitmaps should differ");
    }

    #[test]
    fn truncate_and_multipara_wrap_respect_limits_and_utf8() {
        let mut fonts = HudFonts::new();
        let style = TextStyle::new(12.0, FontWeightRole::Regular, [255, 255, 255, 255])
            .with_line_height(16.0);

        let long_accented = "Région : Plaine de Windrise — Coffre précieux sur le toit de la maison au nord-est près de la statue des Sept éléments";
        let truncated = fonts.truncate_line(long_accented, style, 160.0);
        assert!(truncated.ends_with("..."));
        let trunc_w = fonts
            .measure_text(&truncated, style, None, Wrap::None, Ellipsize::None)
            .width;
        assert!(
            trunc_w <= 160.5,
            "truncated width {trunc_w} exceeded max_width 160"
        );

        let multi = "Étape 1 : Grimper la falaise à l'ouest.\nÉtape 2 : Utiliser l'élément Anémo pour l'activer.\nÉtape 3 : Sauter dans le niveau souterrain B1.\nÉtape 4 : Ouvrir le coffre précieux et récupérer l'Oculus.";
        let wrapped = fonts.wrap_lines(multi, style, 180.0, 5);
        assert!(
            wrapped.len() <= 5 && wrapped.len() >= 4,
            "unexpected wrapped line count: {}",
            wrapped.len()
        );
        for line in &wrapped {
            let lw = fonts
                .measure_text(line, style, None, Wrap::None, Ellipsize::None)
                .width;
            assert!(lw <= 180.5, "line '{line}' exceeded 180px: {lw}");
        }
        assert!(wrapped.last().is_some_and(|l| l.ends_with("...")));
    }

    #[test]
    fn outline_and_shadow_expand_ink_bounds() {
        let mut fonts = HudFonts::new();
        let style = TextStyle::new(16.0, FontWeightRole::Bold, [255, 255, 255, 255]);

        let mut plain_pm = Pixmap::new(180, 48).expect("plain");
        let mut plain_mut = plain_pm.as_mut();
        fonts.draw_text(
            &mut plain_mut,
            "Teyvat",
            12.0,
            10.0,
            None,
            TextAlign::Left,
            Wrap::None,
            Ellipsize::None,
            style,
            TextEffect::None,
        );

        let mut out_pm = Pixmap::new(180, 48).expect("outline");
        let mut out_mut = out_pm.as_mut();
        fonts.draw_text(
            &mut out_mut,
            "Teyvat",
            12.0,
            10.0,
            None,
            TextAlign::Left,
            Wrap::None,
            Ellipsize::None,
            style,
            TextEffect::Outline {
                radius_px: 1,
                color: [0, 0, 0, 220],
            },
        );
        assert_premultiplied_invariant(&out_pm);

        let (plain_cnt, plain_box) = ink_bounds_and_count(&plain_pm);
        let (out_cnt, out_box) = ink_bounds_and_count(&out_pm);
        assert!(out_cnt > plain_cnt);
        let (px0, py0, px1, py1) = plain_box.expect("plain ink");
        let (ox0, oy0, ox1, oy1) = out_box.expect("outline ink");
        assert!(ox0 < px0 && oy0 < py0 && ox1 > px1 && oy1 > py1);
    }

    #[test]
    fn outlier_and_non_finite_coordinates_do_not_panic() {
        let mut fonts = HudFonts::new();
        let style = TextStyle::new(14.0, FontWeightRole::Regular, [255, 255, 255, 255]);
        let mut pm = Pixmap::new(64, 64).expect("pixmap");
        let mut pm_mut = pm.as_mut();

        for (x, y, max_w) in [
            (1.0e10_f32, 100.0_f32, None),
            (-1.0e10_f32, 100.0_f32, Some(120.0)),
            (10.0, f32::INFINITY, None),
            (10.0, f32::NEG_INFINITY, Some(f32::INFINITY)),
            (f32::NAN, 10.0, Some(f32::NAN)),
            (10.0, 10.0, Some(f32::NAN)),
            (10.0, 10.0, Some(f32::INFINITY)),
        ] {
            let m = fonts.draw_text(
                &mut pm_mut,
                "Xin chào Teyvat",
                x,
                y,
                max_w,
                TextAlign::Left,
                Wrap::None,
                Ellipsize::None,
                style,
                TextEffect::Shadow {
                    offset_x: 1,
                    offset_y: 1,
                    color: [0, 0, 0, 200],
                },
            );
            assert!(m.width.is_finite() && m.height.is_finite());

            let lines = vec!["Dòng 1".to_owned(), "Dòng 2".to_owned()];
            let ml = fonts.draw_text_lines(
                &mut pm_mut,
                &lines,
                x,
                y,
                max_w,
                TextAlign::Left,
                style,
                TextEffect::None,
            );
            assert!(ml.width.is_finite() && ml.height.is_finite());
        }
    }

    // ---- HW3 characterization: output of draw/measure/truncate/wrap must be a pure
    // function of the inputs, whatever the call history of the HudFonts instance. ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            // splitmix64
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    fn random_text(rng: &mut Rng) -> String {
        const POOL: &[&str] = &[
            "a", "b", "e", "i", "o", "W", "M", "N", "0", "7", " ", " ", ".", "-", "É", "ç", "ü",
            "ñ", "è", "ø", "→", "•", "…", "漢", "字", "の", "\t",
        ];
        let len = rng.below(48);
        (0..len).map(|_| POOL[rng.below(POOL.len())]).collect()
    }

    #[derive(Clone)]
    struct Case {
        text: String,
        style: TextStyle,
        max_width: Option<f32>,
        align: TextAlign,
        wrap: Wrap,
        ellipsize: Ellipsize,
        effect: TextEffect,
    }

    fn mk_case(text: &str, size: f32, weight: FontWeightRole) -> Case {
        Case {
            text: text.to_owned(),
            style: TextStyle::new(size, weight, [240, 230, 220, 255]),
            max_width: None,
            align: TextAlign::Left,
            wrap: Wrap::None,
            ellipsize: Ellipsize::None,
            effect: TextEffect::None,
        }
    }

    fn case_table() -> Vec<Case> {
        let mut v = vec![
            mk_case("", 14.0, FontWeightRole::Regular),
            mk_case("N", 20.0, FontWeightRole::Bold),
        ];
        let mut n = mk_case("N", 20.0, FontWeightRole::Bold);
        n.max_width = Some(20.0);
        n.align = TextAlign::Center;
        n.effect = TextEffect::Shadow {
            offset_x: 1,
            offset_y: 1,
            color: [0, 0, 0, 200],
        };
        v.push(n);
        v.push(mk_case(
            "Floor B1 label ascii 123",
            13.0,
            FontWeightRole::Semibold,
        ));
        v.push(mk_case(
            "Marqué : Coffre précieux • Étage différent → ñ ç è",
            15.0,
            FontWeightRole::Regular,
        ));
        v.push(mk_case(
            "漢字 ひらがな mixed CJK",
            14.0,
            FontWeightRole::Regular,
        ));
        let mut c = mk_case(
            "Right aligned label no width",
            12.0,
            FontWeightRole::Regular,
        );
        c.align = TextAlign::Right;
        v.push(c);
        let mut c = mk_case("Centered label no width", 12.0, FontWeightRole::Regular);
        c.align = TextAlign::Center;
        c.effect = TextEffect::Outline {
            radius_px: 1,
            color: [0, 0, 0, 220],
        };
        v.push(c);
        let mut c = mk_case(
            "A fairly long line that wraps at word level inside narrow bounds twice",
            12.0,
            FontWeightRole::Regular,
        );
        c.max_width = Some(150.0);
        c.wrap = Wrap::Word;
        v.push(c);
        let mut c = mk_case(
            "Ellipsized long text should be cut at the end by cosmic text itself",
            12.0,
            FontWeightRole::Regular,
        );
        c.max_width = Some(140.0);
        c.ellipsize = Ellipsize::End(cosmic_text::EllipsizeHeightLimit::Lines(1));
        v.push(c);
        let mut c = mk_case("NaN width", 12.0, FontWeightRole::Regular);
        c.max_width = Some(f32::NAN);
        v.push(c);
        let mut c = mk_case("Custom line height", 12.0, FontWeightRole::Regular);
        c.style = c.style.with_line_height(30.0);
        v.push(c);
        let mut c = mk_case("Other family", 12.0, FontWeightRole::Regular);
        c.style = c.style.with_family("Arial");
        v.push(c);
        v
    }

    type CaseOut = (Vec<u8>, [u32; 4], usize, [u32; 4], usize);

    fn bits(m: TextMetricsBox) -> ([u32; 4], usize) {
        (
            [
                m.width.to_bits(),
                m.height.to_bits(),
                m.visual_top_offset.to_bits(),
                m.visual_height.to_bits(),
            ],
            m.line_count,
        )
    }

    fn run_case(fonts: &mut HudFonts, c: &Case) -> CaseOut {
        let mut pm = Pixmap::new(420, 90).expect("pixmap");
        let drawn = {
            let mut pm_mut = pm.as_mut();
            fonts.draw_text(
                &mut pm_mut,
                &c.text,
                10.0,
                12.0,
                c.max_width,
                c.align,
                c.wrap,
                c.ellipsize,
                c.style,
                c.effect,
            )
        };
        let measured = fonts.measure_text(&c.text, c.style, c.max_width, c.wrap, c.ellipsize);
        let (db, dl) = bits(drawn);
        let (mb, ml) = bits(measured);
        (pm.data().to_vec(), db, dl, mb, ml)
    }

    #[test]
    fn hw3_draw_and_measure_are_pure_across_call_history() {
        let table = case_table();
        // Oracle: a fresh instance per case (nothing can be reused from earlier calls).
        let expected: Vec<CaseOut> = table
            .iter()
            .map(|c| run_case(&mut HudFonts::new(), c))
            .collect();
        // One shared instance: cold pass, then two warm passes in different orders.
        let mut shared = HudFonts::new();
        for pass in 0..3 {
            let order: Vec<usize> = if pass == 1 {
                (0..table.len()).rev().collect()
            } else {
                (0..table.len()).collect()
            };
            for i in order {
                let got = run_case(&mut shared, &table[i]);
                assert!(got == expected[i], "case {i} pass {pass} diverged");
            }
        }
        // sanity: the table really inks something
        assert!(expected[1].0.iter().any(|b| *b != 0));
        assert!(expected[0].0.iter().all(|b| *b == 0));
        assert_eq!(expected[0].1, [0; 4]);
    }

    #[test]
    fn hw3_truncate_measure_wrap_are_pure_across_call_history() {
        let mut rng = Rng(0x00C0_FFEE_1234_5678);
        let style = TextStyle::new(12.0, FontWeightRole::Regular, [255; 4]).with_line_height(16.0);
        let mut shared = HudFonts::new();
        let mut inputs: Vec<(String, f32)> = vec![
            (String::new(), 100.0),
            ("   \t ".to_owned(), 100.0),
            ("short".to_owned(), 500.0),
            ("x".repeat(60), 120.0),
            (
                "Région : Plaine de Windrise — Coffre précieux sur le toit".to_owned(),
                160.0,
            ),
            ("漢字漢字漢字漢字漢字漢字漢字".to_owned(), 60.0),
            ("anything".to_owned(), 0.0),
            ("anything".to_owned(), -5.0),
        ];
        for _ in 0..24 {
            let w = 20.0 + rng.below(240) as f32;
            inputs.push((random_text(&mut rng), w));
        }
        type Round = (String, ([u32; 4], usize), Vec<String>);
        let mut first_round: Vec<Round> = Vec::new();
        for round in 0..2 {
            for (k, (text, w)) in inputs.iter().enumerate() {
                let t = shared.truncate_line(text, style, *w);
                let m = bits(shared.measure_text(text, style, None, Wrap::None, Ellipsize::None));
                let wr = shared.wrap_lines(text, style, *w, 4);
                if round == 0 {
                    // Oracle: fresh instance.
                    let mut fresh = HudFonts::new();
                    assert_eq!(
                        t,
                        fresh.truncate_line(text, style, *w),
                        "truncate {text:?} w={w}"
                    );
                    assert!(
                        m == bits(fresh.measure_text(
                            text,
                            style,
                            None,
                            Wrap::None,
                            Ellipsize::None
                        )),
                        "measure {text:?}"
                    );
                    assert_eq!(
                        wr,
                        fresh.wrap_lines(text, style, *w, 4),
                        "wrap {text:?} w={w}"
                    );
                    first_round.push((t, m, wr));
                } else {
                    let (t0, m0, w0) = &first_round[k];
                    assert_eq!(&t, t0, "warm truncate {text:?} w={w}");
                    assert!(&m == m0, "warm measure {text:?}");
                    assert_eq!(&wr, w0, "warm wrap {text:?} w={w}");
                }
            }
        }
    }

    #[test]
    fn hw3_random_draws_are_stable_between_repeats() {
        let mut rng = Rng(0xDEAD_BEEF_0BAD_F00D);
        let mut fonts = HudFonts::new();
        for i in 0..24 {
            let mut c = mk_case(
                &random_text(&mut rng),
                [10.0, 12.0, 16.0, 20.0][rng.below(4)],
                [
                    FontWeightRole::Regular,
                    FontWeightRole::Semibold,
                    FontWeightRole::Bold,
                ][rng.below(3)],
            );
            c.align = [TextAlign::Left, TextAlign::Center, TextAlign::Right][rng.below(3)];
            c.max_width = [None, Some(80.0), Some(200.0)][rng.below(3)];
            c.wrap = [Wrap::None, Wrap::Word, Wrap::WordOrGlyph][rng.below(3)];
            let first = run_case(&mut fonts, &c);
            let second = run_case(&mut fonts, &c);
            let fresh = run_case(&mut HudFonts::new(), &c);
            assert!(first == second, "random case {i} unstable on repeat");
            assert!(
                first == fresh,
                "random case {i} differs from fresh instance"
            );
        }
    }

    #[test]
    #[ignore = "benchmark; run with --release -- --ignored --nocapture --test-threads=1"]
    fn bench_hw3_text_layout() {
        use std::time::Instant;
        const ITERS: usize = 10_000;
        const SAMPLES: usize = 7;

        fn report(name: &str, f: &mut dyn FnMut()) {
            for _ in 0..500 {
                f();
            }
            let mut ns: Vec<f64> = (0..SAMPLES)
                .map(|_| {
                    let t = Instant::now();
                    for _ in 0..ITERS {
                        f();
                    }
                    t.elapsed().as_nanos() as f64 / ITERS as f64
                })
                .collect();
            ns.sort_by(|a, b| a.total_cmp(b));
            println!(
                "{name:<34} median {:>10.0} ns/iter  min {:>10.0} ns/iter",
                ns[SAMPLES / 2],
                ns[0]
            );
        }

        // Paired in one process: cache on / cache off (old path), alternating, twice each.
        for (tag, enabled) in [
            ("cached", true),
            ("UNCACHED", false),
            ("cached", true),
            ("UNCACHED", false),
        ] {
            println!("--- {tag} ---");
            let mut fonts = HudFonts::new();
            fonts.layout_cache_enabled = enabled;
            bench_workloads(&mut fonts, &|n, f| report(n, f));
        }
    }

    fn bench_workloads(fonts: &mut HudFonts, report: &dyn Fn(&str, &mut dyn FnMut())) {
        use std::hint::black_box;
        let n_style = TextStyle::new(20.0, FontWeightRole::Bold, [255, 255, 255, 255]);
        let fx = TextEffect::Shadow {
            offset_x: 1,
            offset_y: 1,
            color: [0, 0, 0, 200],
        };
        let mut pm = Pixmap::new(64, 64).expect("pixmap");
        report("draw_text 'N' size20", &mut || {
            let mut m = pm.as_mut();
            black_box(fonts.draw_text(
                &mut m,
                black_box("N"),
                22.0,
                3.0,
                Some(20.0),
                TextAlign::Center,
                Wrap::None,
                Ellipsize::None,
                n_style,
                fx,
            ));
        });

        let l_style = TextStyle::new(13.0, FontWeightRole::Semibold, [240, 240, 240, 255]);
        let label30 = "Floor: Underground B1 level 12";
        let mut pm2 = Pixmap::new(320, 40).expect("pixmap");
        report("draw_text 30-char label", &mut || {
            let mut m = pm2.as_mut();
            black_box(fonts.draw_text(
                &mut m,
                black_box(label30),
                4.0,
                4.0,
                None,
                TextAlign::Left,
                Wrap::None,
                Ellipsize::None,
                l_style,
                TextEffect::None,
            ));
        });
        report("measure_text 30-char label", &mut || {
            black_box(fonts.measure_text(
                black_box(label30),
                l_style,
                None,
                Wrap::None,
                Ellipsize::None,
            ));
        });

        let long60 = "Région Plaine de Windrise : Coffre précieux sur le toit de la maison";
        report("truncate_line 60-char @160px", &mut || {
            black_box(fonts.truncate_line(black_box(long60), l_style, 160.0));
        });
    }

    // ---- HW3 cache tests: cached path vs the uncached reference path (flag off). ----

    fn uncached_fonts() -> HudFonts {
        let mut f = HudFonts::new();
        f.layout_cache_enabled = false;
        f
    }

    #[test]
    fn hw3_cached_matches_uncached_reference_cold_and_warm() {
        let mut table = case_table();
        let mut rng = Rng(0x1357_9BDF_2468_ACE0);
        for _ in 0..16 {
            let mut c = mk_case(
                &random_text(&mut rng),
                [11.0, 14.0, 18.0][rng.below(3)],
                FontWeightRole::Regular,
            );
            c.align = [TextAlign::Left, TextAlign::Center, TextAlign::Right][rng.below(3)];
            c.max_width = [None, Some(90.0), Some(240.0)][rng.below(3)];
            c.wrap = [Wrap::None, Wrap::Word][rng.below(2)];
            table.push(c);
        }
        let mut reference = uncached_fonts();
        let expected: Vec<CaseOut> = table.iter().map(|c| run_case(&mut reference, c)).collect();
        assert!(
            reference.layout_cache.is_empty(),
            "disabled cache must stay empty"
        );

        let mut cached = HudFonts::new();
        for pass in 0..3 {
            for (i, c) in table.iter().enumerate() {
                assert!(
                    run_case(&mut cached, c) == expected[i],
                    "cached diverged: case {i} pass {pass}"
                );
            }
        }
        assert!(!cached.layout_cache.is_empty());
        assert!(cached.layout_cache.len() <= LAYOUT_CACHE_CAP);
    }

    #[test]
    fn hw3_truncate_and_wrap_match_uncached_reference() {
        let style = TextStyle::new(13.0, FontWeightRole::Semibold, [255; 4]);
        let mut reference = uncached_fonts();
        let mut cached = HudFonts::new();
        let texts = [
            "Région Plaine de Windrise : Coffre précieux sur le toit de la maison",
            "Floor: Underground B1",
            "漢字漢字漢字漢字漢字漢字漢字漢字",
            "",
        ];
        for round in 0..3 {
            for t in texts {
                for w in [0.0, 40.0, 160.0, 400.0] {
                    assert_eq!(
                        cached.truncate_line(t, style, w),
                        reference.truncate_line(t, style, w),
                        "truncate round {round} {t:?} {w}"
                    );
                    assert_eq!(
                        cached.wrap_lines(t, style, w, 3),
                        reference.wrap_lines(t, style, w, 3),
                        "wrap round {round} {t:?} {w}"
                    );
                }
            }
        }
    }

    #[test]
    fn hw3_key_covers_every_layout_input_no_collisions() {
        // Same text, one input varied at a time, interleaved so a key collision would serve
        // the wrong layout. Each variant must equal the uncached reference.
        let base = mk_case(
            "Collision probe text with several words",
            14.0,
            FontWeightRole::Regular,
        );
        let mut variants: Vec<Case> = vec![base.clone()];
        let mut v = base.clone();
        v.style.size_px = 22.0;
        variants.push(v);
        let mut v = base.clone();
        v.style.weight = FontWeightRole::Bold;
        variants.push(v);
        let mut v = base.clone();
        v.style = v.style.with_line_height(40.0);
        variants.push(v);
        let mut v = base.clone();
        v.style = v.style.with_family("Arial");
        variants.push(v);
        let mut v = base.clone();
        v.style.color = [10, 200, 30, 255];
        variants.push(v);
        for w in [Some(60.0), Some(61.0), Some(300.0)] {
            let mut v = base.clone();
            v.max_width = w;
            v.wrap = Wrap::Word;
            variants.push(v);
        }
        let mut v = base.clone();
        v.max_width = Some(60.0);
        v.wrap = Wrap::Glyph;
        variants.push(v);
        for a in [TextAlign::Center, TextAlign::Right] {
            let mut v = base.clone();
            v.max_width = Some(300.0);
            v.align = a;
            variants.push(v);
        }
        for e in [
            Ellipsize::End(cosmic_text::EllipsizeHeightLimit::Lines(1)),
            Ellipsize::End(cosmic_text::EllipsizeHeightLimit::Lines(2)),
            Ellipsize::Start(cosmic_text::EllipsizeHeightLimit::Lines(1)),
            Ellipsize::Middle(cosmic_text::EllipsizeHeightLimit::Height(20.0)),
            Ellipsize::Middle(cosmic_text::EllipsizeHeightLimit::Height(21.0)),
        ] {
            let mut v = base.clone();
            v.max_width = Some(120.0);
            v.wrap = Wrap::Word;
            v.ellipsize = e;
            variants.push(v);
        }

        let mut reference = uncached_fonts();
        let expected: Vec<CaseOut> = variants
            .iter()
            .map(|c| run_case(&mut reference, c))
            .collect();
        // Layout-relevant variants must really differ from the base (otherwise the probe is vacuous).
        for i in [1usize, 2, 3] {
            assert!(expected[i].0 != expected[0].0 || expected[i].1 != expected[0].1);
        }

        let mut cached = HudFonts::new();
        for pass in 0..3 {
            for i in (0..variants.len()).rev().chain(0..variants.len()) {
                assert!(
                    run_case(&mut cached, &variants[i]) == expected[i],
                    "variant {i} pass {pass} served a wrong layout"
                );
            }
        }
        // colour must not split layouts: base and colour variant share one shaped entry.
        let mut probe = HudFonts::new();
        run_case(&mut probe, &variants[0]);
        let n = probe.layout_cache.len();
        run_case(&mut probe, &variants[5]);
        assert_eq!(
            probe.layout_cache.len(),
            n,
            "colour must not be part of the key"
        );
    }

    #[test]
    fn hw3_eviction_is_bounded_and_results_stay_exact() {
        let style = TextStyle::new(12.0, FontWeightRole::Regular, [255; 4]);
        let mut reference = uncached_fonts();
        let mut cached = HudFonts::new();
        let total = LAYOUT_CACHE_CAP * 2 + 37;
        for i in 0..total {
            let text = format!("entry number {i} É");
            let a = cached.measure_text(&text, style, None, Wrap::None, Ellipsize::None);
            let b = reference.measure_text(&text, style, None, Wrap::None, Ellipsize::None);
            assert!(bits(a) == bits(b), "entry {i}");
            assert!(cached.layout_cache.len() <= LAYOUT_CACHE_CAP);
        }
        // Re-query the whole range (older ones were evicted, recent ones may hit).
        for i in (0..total).rev() {
            let text = format!("entry number {i} É");
            let a = cached.measure_text(&text, style, None, Wrap::None, Ellipsize::None);
            let b = reference.measure_text(&text, style, None, Wrap::None, Ellipsize::None);
            assert!(bits(a) == bits(b), "re-query entry {i}");
        }
        assert!(cached.layout_cache.len() <= LAYOUT_CACHE_CAP);
        assert!(!cached.layout_cache.is_empty());
    }
}
