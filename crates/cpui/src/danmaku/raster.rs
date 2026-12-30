use std::{collections::HashSet, path::Path};

use cosmic_text::{
    Attrs, AttrsList, Color, Ellipsize, Family, FontSystem, Hinting, LayoutLine, ShapeBuffer,
    ShapeLine, Shaping, SwashCache, SwashContent, Wrap, fontdb,
};
use fontconfig::{CharSet, FC_FAMILY, Fontconfig, Pattern};

use super::{atlas::ATLAS_WIDTH, common::outline_color_rgb};

pub(super) const LINE_HEIGHT: f32 = 1.2;
const PAD_X: u32 = 2;
const PAD_Y: u32 = 4;
const SWASH_RESET_THRESHOLD: usize = 2048;

pub(super) fn stroke_radius(font_size: f32) -> f32 {
    (font_size * 0.1).clamp(1., 1.8)
}

pub(super) struct RasterizedStrip<'a> {
    pub(super) pixels: &'a [u8],
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) logical_width: f32,
    pub(super) pad_x: f32,
    pub(super) pad_y: f32,
}

pub(super) struct StripRasterizer {
    font_system: FontSystem,
    swash: SwashCache,
    shape_line: ShapeLine,
    shape_scratch: ShapeBuffer,
    layout_lines: Vec<LayoutLine>,
    pixels: Vec<u8>,
    alpha_mask: Vec<u8>,
    stroke_mask: Vec<u8>,
    primary_family: String,
    ascent_ratio: f32,
    descent_ratio: f32,
    fontconfig: Option<Fontconfig>,
    fallback_queries: HashSet<char>,
    glyph_draws: usize,
}

fn load_face(db: &mut fontdb::Database, path: &Path, index: i32) -> Option<fontdb::ID> {
    // Fontconfig packs a variable font's named instance into the upper bits.
    let index = index as u32 & 0xffff;
    if db.faces().any(|face| {
        face.index == index
            && matches!(&face.source,
            fontdb::Source::File(file) | fontdb::Source::SharedFile(file, _) if file == path)
    }) {
        return None;
    }
    let mut collection = fontdb::Database::new();
    collection.load_font_file(path).ok()?;
    let face = collection.faces().find(|face| face.index == index)?;
    Some(db.push_face_info(face.clone()))
}

fn load_fallback(db: &mut fontdb::Database, fc: &Fontconfig, ch: char) -> Option<fontdb::ID> {
    let mut charset = CharSet::new(fc).ok()?;
    charset.add_char(ch).ok()?;
    let mut pattern = Pattern::new(fc).ok()?;
    pattern.add_string(FC_FAMILY, c"sans-serif").ok()?;
    pattern.add_charset(charset).ok()?;
    let font = pattern.font_match().ok()?;
    load_face(
        db,
        Path::new(font.filename().ok()?),
        font.face_index().unwrap_or_default(),
    )
}

impl StripRasterizer {
    pub(super) fn new() -> Self {
        let mut db = fontdb::Database::new();
        let mut fontconfig = Fontconfig::new();
        let primary_face = fontconfig.as_ref().and_then(|fc| {
            let font = fc.find("sans-serif", None).ok()?;
            load_face(&mut db, &font.path, font.index.unwrap_or_default())
        });
        let primary_face = primary_face.or_else(|| {
            fontconfig = None;
            db.load_system_fonts();
            db.query(&fontdb::Query {
                families: &[Family::SansSerif],
                ..Default::default()
            })
            .or_else(|| db.faces().next().map(|face| face.id))
        });
        let primary_family = primary_face
            .and_then(|id| db.face(id))
            .and_then(|face| face.families.first())
            .map(|(name, _)| name.clone())
            .unwrap_or_default();
        db.set_sans_serif_family(&primary_family);

        let mut font_system = FontSystem::new_with_locale_and_db("zh-CN".to_owned(), db);
        let (ascent_ratio, descent_ratio) = primary_face
            .and_then(|id| font_system.get_font(id, fontdb::Weight::NORMAL))
            .map(|font| {
                let metrics = font.as_swash().metrics(&[]);
                let units = f32::from(metrics.units_per_em).max(1.0);
                (metrics.ascent / units, metrics.descent.abs() / units)
            })
            .unwrap_or((0.85, 0.15));
        let empty_attrs = Attrs::new();
        let shape_line = ShapeLine::new(
            &mut font_system,
            "",
            &AttrsList::new(&empty_attrs),
            Shaping::Basic,
            4,
        );
        Self {
            font_system,
            swash: SwashCache::new(),
            shape_line,
            shape_scratch: ShapeBuffer::default(),
            layout_lines: Vec::with_capacity(1),
            pixels: Vec::new(),
            alpha_mask: Vec::new(),
            stroke_mask: Vec::new(),
            primary_family,
            ascent_ratio,
            descent_ratio,
            fontconfig,
            fallback_queries: HashSet::new(),
            glyph_draws: 0,
        }
    }

    pub(super) fn clear_glyph_cache(&mut self) {
        self.swash = SwashCache::new();
        self.fallback_queries.clear();
        self.glyph_draws = 0;
    }

    pub(super) fn rasterize(
        &mut self,
        text: &str,
        font_size: f32,
        scale: f32,
        color_rgb: u32,
        is_up: bool,
    ) -> Option<RasterizedStrip<'_>> {
        if text.is_empty() || font_size <= 0.0 || scale <= 0.0 || self.font_system.db().is_empty() {
            return None;
        }
        if self.glyph_draws >= SWASH_RESET_THRESHOLD {
            self.clear_glyph_cache();
        }

        let main_color = Color::rgb(
            ((color_rgb >> 16) & 0xff) as u8,
            ((color_rgb >> 8) & 0xff) as u8,
            (color_rgb & 0xff) as u8,
        );
        let prefix = " UP ";
        let has_breaks = text.contains(['\n', '\r']);
        let owned;
        let line_text = if is_up || has_breaks {
            let mut buf = String::with_capacity(text.len() + if is_up { prefix.len() } else { 0 });
            if is_up {
                buf.push_str(prefix);
            }
            if has_breaks {
                for ch in text.chars() {
                    buf.push(if matches!(ch, '\n' | '\r') { ' ' } else { ch });
                }
            } else {
                buf.push_str(text);
            }
            owned = buf;
            owned.as_str()
        } else {
            text
        };

        let base_attrs = Attrs::new()
            .family(Family::Name(&self.primary_family))
            .color(main_color);
        let mut attrs_list = AttrsList::new(&base_attrs);
        if is_up {
            let badge_attrs = Attrs::new()
                .family(Family::Name(&self.primary_family))
                .color(Color::rgb(255, 255, 255));
            attrs_list.add_span(0..prefix.len(), &badge_attrs);
        }

        let physical_font_size = font_size * scale;
        let physical_line_height = (font_size * LINE_HEIGHT * scale).round().max(1.0);

        self.shape_and_layout(line_text, &attrs_list, physical_font_size);
        // One matching face often covers an entire run. Reshape before querying the next cluster.
        while self.load_missing_face(line_text) {
            self.shape_and_layout(line_text, &attrs_list, physical_font_size);
        }

        let stroke_radius = (stroke_radius(font_size) * scale).clamp(1.0, 4.0);
        let stroke_r = (stroke_radius + 0.5).floor() as i32;
        let pad_x = (stroke_r as u32 + 2).max(PAD_X);
        let pad_y = (stroke_r as u32 + 2).max(PAD_Y);

        let line = self.layout_lines.first()?;
        // cosmic-text's `LayoutLine::w` stays unhinted even when `Hinting::Enabled`
        // rounds per-glyph advances upward, so measure the actual laid-out ink right edge.
        let mut max_right = line.w;
        for glyph in &line.glyphs {
            max_right = max_right.max(glyph.x + glyph.w);
            let physical = glyph.physical((0.0, 0.0), 1.0);
            if let Some(image) = self
                .swash
                .get_image(&mut self.font_system, physical.cache_key)
                && image.placement.width > 0
            {
                let ink_right =
                    (physical.x + image.placement.left + image.placement.width as i32) as f32;
                max_right = max_right.max(ink_right);
            }
        }
        let logical_width = max_right / scale;
        let width = ((max_right.ceil() as u32) + pad_x * 2).clamp(1, ATLAS_WIDTH);
        let height = (physical_line_height as u32) + pad_y * 2;
        if height == 0 {
            return None;
        }

        let pixel_count = (width as usize) * (height as usize);
        self.pixels.clear();
        self.pixels.resize(pixel_count * 4, 0);
        self.alpha_mask.clear();
        self.alpha_mask.resize(pixel_count, 0);
        self.stroke_mask.clear();
        self.stroke_mask.resize(pixel_count, 0);

        let ascent = self.ascent_ratio * physical_font_size;
        let descent = self.descent_ratio * physical_font_size;
        let padding_top = (physical_line_height - ascent - descent) * 0.5;
        let baseline_y = (pad_y as f32 + padding_top + ascent).round() as i32;

        let w_usize = width as usize;
        let stride = w_usize * 4;
        let max_x = width as i32;
        let max_y = height as i32;

        for glyph in &line.glyphs {
            if is_up && glyph.start < prefix.len() {
                continue;
            }
            let physical = glyph.physical((pad_x as f32, 0.0), 1.0);
            let Some(image) = self
                .swash
                .get_image(&mut self.font_system, physical.cache_key)
            else {
                continue;
            };
            let gx = physical.x + image.placement.left;
            let gy = baseline_y + physical.y - image.placement.top;
            let gw = image.placement.width as i32;
            let gh = image.placement.height as i32;
            if gw <= 0 || gh <= 0 {
                continue;
            }
            match image.content {
                SwashContent::Mask => {
                    for row in 0..gh {
                        let dy = gy + row;
                        if dy < 0 || dy >= max_y {
                            continue;
                        }
                        let src_row = (row * gw) as usize;
                        let dst_row = dy as usize * w_usize;
                        for col in 0..gw {
                            let dx = gx + col;
                            if dx < 0 || dx >= max_x {
                                continue;
                            }
                            let alpha = image.data[src_row + col as usize];
                            let slot = &mut self.alpha_mask[dst_row + dx as usize];
                            if alpha > *slot {
                                *slot = alpha;
                            }
                        }
                    }
                }
                SwashContent::Color => {
                    for row in 0..gh {
                        let dy = gy + row;
                        if dy < 0 || dy >= max_y {
                            continue;
                        }
                        let src_row = (row * gw) as usize * 4;
                        let dst_row = dy as usize * w_usize;
                        for col in 0..gw {
                            let dx = gx + col;
                            if dx < 0 || dx >= max_x {
                                continue;
                            }
                            let alpha = image.data[src_row + col as usize * 4 + 3];
                            let slot = &mut self.alpha_mask[dst_row + dx as usize];
                            if alpha > *slot {
                                *slot = alpha;
                            }
                        }
                    }
                }
                SwashContent::SubpixelMask => {}
            }
        }

        dilate_circular(
            &self.alpha_mask,
            &mut self.stroke_mask,
            max_x,
            max_y,
            stroke_radius,
            stroke_r,
        );
        paint_outline(
            &self.stroke_mask,
            &mut self.pixels,
            outline_color_rgb(color_rgb),
        );

        if is_up {
            let prefix_end = line
                .glyphs
                .iter()
                .filter(|glyph| glyph.start < prefix.len())
                .map(|glyph| glyph.x + glyph.w)
                .fold(0.0f32, f32::max);
            let bg_x0 = pad_x as usize;
            let bg_x1 = (pad_x + prefix_end.ceil() as u32).min(width) as usize;
            let bg_y0 = pad_y as usize;
            let bg_y1 = (pad_y + physical_line_height as u32).min(height) as usize;
            fill_premultiplied_rect(
                &mut self.pixels,
                w_usize,
                bg_x0..bg_x1,
                bg_y0..bg_y1,
                [0xfb, 0x72, 0x99, 0xff],
            );
        }

        for glyph in &line.glyphs {
            let physical = glyph.physical((pad_x as f32, 0.0), 1.0);
            let color = glyph.color_opt.unwrap_or(main_color);
            let Some(image) = self
                .swash
                .get_image(&mut self.font_system, physical.cache_key)
            else {
                continue;
            };
            self.glyph_draws = self.glyph_draws.saturating_add(1);
            let gx = physical.x + image.placement.left;
            let gy = baseline_y + physical.y - image.placement.top;
            let gw = image.placement.width as i32;
            let gh = image.placement.height as i32;
            if gw <= 0 || gh <= 0 {
                continue;
            }

            match image.content {
                SwashContent::Mask => {
                    let r = color.r() as u32;
                    let g = color.g() as u32;
                    let b = color.b() as u32;
                    for row in 0..gh {
                        let dy = gy + row;
                        if dy < 0 || dy >= max_y {
                            continue;
                        }
                        let src_row = (row * gw) as usize;
                        let dst_row = dy as usize * stride;
                        for col in 0..gw {
                            let dx = gx + col;
                            if dx < 0 || dx >= max_x {
                                continue;
                            }
                            let alpha = image.data[src_row + col as usize] as u32;
                            if alpha == 0 {
                                continue;
                            }
                            let dst_idx = dst_row + dx as usize * 4;
                            blend_premultiplied_over(
                                &mut self.pixels[dst_idx..dst_idx + 4],
                                (r * alpha + 127) / 255,
                                (g * alpha + 127) / 255,
                                (b * alpha + 127) / 255,
                                alpha,
                            );
                        }
                    }
                }
                SwashContent::Color => {
                    for row in 0..gh {
                        let dy = gy + row;
                        if dy < 0 || dy >= max_y {
                            continue;
                        }
                        let src_row = (row * gw) as usize * 4;
                        let dst_row = dy as usize * stride;
                        for col in 0..gw {
                            let dx = gx + col;
                            if dx < 0 || dx >= max_x {
                                continue;
                            }
                            let src_idx = src_row + col as usize * 4;
                            let alpha = image.data[src_idx + 3] as u32;
                            if alpha == 0 {
                                continue;
                            }
                            let r = (image.data[src_idx] as u32 * alpha + 127) / 255;
                            let g = (image.data[src_idx + 1] as u32 * alpha + 127) / 255;
                            let b = (image.data[src_idx + 2] as u32 * alpha + 127) / 255;
                            let dst_idx = dst_row + dx as usize * 4;
                            blend_premultiplied_over(
                                &mut self.pixels[dst_idx..dst_idx + 4],
                                r,
                                g,
                                b,
                                alpha,
                            );
                        }
                    }
                }
                SwashContent::SubpixelMask => {}
            }
        }

        Some(RasterizedStrip {
            pixels: &self.pixels,
            width,
            height,
            logical_width,
            pad_x: pad_x as f32,
            pad_y: pad_y as f32,
        })
    }

    fn load_missing_face(&mut self, text: &str) -> bool {
        let (Some(fc), Some(line)) = (&self.fontconfig, self.layout_lines.first()) else {
            return false;
        };
        line.glyphs
            .iter()
            .filter(|glyph| glyph.glyph_id == 0)
            .filter_map(|glyph| text.get(glyph.start..glyph.end))
            .flat_map(str::chars)
            .any(|ch| {
                self.fallback_queries.insert(ch)
                    && load_fallback(self.font_system.db_mut(), fc, ch).is_some()
            })
    }

    fn shape_and_layout(&mut self, text: &str, attrs: &AttrsList, physical_font_size: f32) {
        self.shape_line
            .build(&mut self.font_system, text, attrs, Shaping::Advanced, 4);
        self.layout_lines.clear();
        self.shape_line.layout_to_buffer(
            &mut self.shape_scratch,
            physical_font_size,
            None,
            Wrap::None,
            Ellipsize::None,
            None,
            &mut self.layout_lines,
            None,
            Hinting::Enabled,
        );
    }
}

fn dilate_circular(src: &[u8], dst: &mut [u8], width: i32, height: i32, radius: f32, r: i32) {
    let mut kernel = [(0i32, 0i32, 0u32); 81];
    let mut kernel_len = 0usize;
    for oy in -r..=r {
        for ox in -r..=r {
            let dist = ((ox * ox + oy * oy) as f32).sqrt();
            let weight = ((radius + 0.5 - dist).clamp(0.0, 1.0) * 255.0).round() as u32;
            if weight > 0 && kernel_len < kernel.len() {
                kernel[kernel_len] = (ox, oy, weight);
                kernel_len += 1;
            }
        }
    }

    let w = width as usize;
    for y in 0..height {
        let row = y as usize * w;
        for x in 0..width {
            let a = src[row + x as usize] as u32;
            if a == 0 {
                continue;
            }
            for &(ox, oy, weight) in &kernel[..kernel_len] {
                let nx = x + ox;
                let ny = y + oy;
                if nx < 0 || nx >= width || ny < 0 || ny >= height {
                    continue;
                }
                let cov = ((a * weight + 127) / 255) as u8;
                let slot = &mut dst[ny as usize * w + nx as usize];
                if cov > *slot {
                    *slot = cov;
                }
            }
        }
    }
}

fn paint_outline(mask: &[u8], pixels: &mut [u8], outline_rgb: u32) {
    let r = (outline_rgb >> 16) & 0xff;
    let g = (outline_rgb >> 8) & 0xff;
    let b = outline_rgb & 0xff;
    for (index, &cov) in mask.iter().enumerate() {
        if cov == 0 {
            continue;
        }
        let sa = u32::from(cov);
        let dst = index * 4;
        pixels[dst] = ((r * sa + 127) / 255) as u8;
        pixels[dst + 1] = ((g * sa + 127) / 255) as u8;
        pixels[dst + 2] = ((b * sa + 127) / 255) as u8;
        pixels[dst + 3] = sa as u8;
    }
}

fn fill_premultiplied_rect(
    pixels: &mut [u8],
    stride_px: usize,
    xs: std::ops::Range<usize>,
    ys: std::ops::Range<usize>,
    rgba: [u8; 4],
) {
    let a = rgba[3] as u32;
    let premul = [
        ((rgba[0] as u32 * a + 127) / 255) as u8,
        ((rgba[1] as u32 * a + 127) / 255) as u8,
        ((rgba[2] as u32 * a + 127) / 255) as u8,
        rgba[3],
    ];
    for y in ys {
        let row = y * stride_px * 4;
        for x in xs.clone() {
            let idx = row + x * 4;
            pixels[idx..idx + 4].copy_from_slice(&premul);
        }
    }
}

#[inline]
fn blend_premultiplied_over(dst: &mut [u8], sr: u32, sg: u32, sb: u32, sa: u32) {
    if sa == 255 {
        dst[0] = sr as u8;
        dst[1] = sg as u8;
        dst[2] = sb as u8;
        dst[3] = 255;
        return;
    }
    let inv = 255 - sa;
    dst[0] = (sr + (dst[0] as u32 * inv + 127) / 255).min(255) as u8;
    dst[1] = (sg + (dst[1] as u32 * inv + 127) / 255).min(255) as u8;
    dst[2] = (sb + (dst[2] as u32 * inv + 127) / 255).min(255) as u8;
    dst[3] = (sa + (dst[3] as u32 * inv + 127) / 255).min(255) as u8;
}

#[cfg(test)]
mod tests {
    use super::StripRasterizer;

    #[test]
    fn unknown_characters_do_not_load_every_font_or_repeat_lookups() {
        let mut raster = StripRasterizer::new();
        let before = raster.font_system.db().len();
        for _ in 0..2 {
            raster
                .rasterize("\u{10ffff}\u{10ffff}", 18., 1., 0xffffff, false)
                .expect("strip");
            assert!(raster.font_system.db().len() <= before + 1);
            if raster.fontconfig.is_some() {
                assert_eq!(raster.fallback_queries.len(), 1);
            }
        }
        raster.clear_glyph_cache();
        assert!(raster.fallback_queries.is_empty());
    }

    #[test]
    fn resolves_color_emoji_clusters_after_an_unknown_character() {
        let mut raster = StripRasterizer::new();
        if !raster.fontconfig.as_ref().is_some_and(|fc| {
            fc.find("emoji", None)
                .is_ok_and(|font| font.name == "Noto Color Emoji")
        }) {
            return;
        }
        raster
            .rasterize("\u{10ffff}", 18., 1., 0xffffff, false)
            .expect("missing glyph");
        let strip = raster
            .rasterize("👩‍💻", 18., 1.75, 0xffffff, false)
            .expect("emoji");
        assert!(
            strip
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|&[r, g, b, _]| r != g || r != b)
        );
        let glyphs = &raster.layout_lines[0].glyphs;
        assert_eq!(glyphs.len(), 1);
        assert_ne!(glyphs[0].glyph_id, 0);
    }

    #[test]
    fn default_outline_has_a_solid_core_and_a_soft_outer_edge() {
        let mut mask = [0; 49];
        mask[24] = 255;
        let mut outline = [0; 49];
        let radius = super::stroke_radius(18.);
        super::dilate_circular(
            &mask,
            &mut outline,
            7,
            7,
            radius,
            (radius + 0.5).floor() as i32,
        );
        for step in [1, 7] {
            assert_eq!(outline[24 + step], 255);
            assert!((1..255).contains(&outline[24 + 2 * step]));
            assert_eq!(outline[24 + 3 * step], 0);
        }
        assert!(super::stroke_radius(9.) < radius);
    }

    #[test]
    fn rasterizes_cjk_danmaku_with_system_fonts() {
        let mut raster = StripRasterizer::new();
        let strip = raster
            .rasterize("前方高能预警", 17.5, 1.75, 0x00ff_ffff, false)
            .expect("strip");
        assert!(strip.width > 50);
        assert!(strip.height > 20);
        assert!(strip.logical_width > 40.0);
        assert!(strip.pixels.iter().skip(3).step_by(4).any(|&a| a > 128));
        assert!(
            raster.layout_lines[0]
                .glyphs
                .iter()
                .all(|glyph| glyph.glyph_id != 0)
        );
    }

    #[test]
    fn rasterizes_uploader_badge_background() {
        let mut raster = StripRasterizer::new();
        let strip = raster
            .rasterize("hello", 17.5, 1.0, 0x00ff_ffff, true)
            .expect("strip");
        let has_pink = strip
            .pixels
            .as_chunks::<4>()
            .0
            .contains(&[0xfb, 0x72, 0x99, 0xff]);
        assert!(has_pink, "UP badge background must be painted");
    }

    #[test]
    fn flattens_line_breaks_without_panicking() {
        let mut raster = StripRasterizer::new();
        let strip = raster
            .rasterize("hello\nworld\r\n!", 17.5, 1.0, 0x00ff_ffff, false)
            .expect("strip");
        assert!(strip.width > 20);
    }

    #[test]
    fn outlines_bright_text_in_black_and_dark_text_in_white() {
        let mut raster = StripRasterizer::new();

        let white_strip = raster
            .rasterize("弹幕", 17.5, 1.0, 0x00ff_ffff, false)
            .expect("white strip");
        let has_black_outline = white_strip
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|&[r, g, b, a]| a > 100 && r < 16 && g < 16 && b < 16);
        assert!(has_black_outline, "bright text must receive a dark outline");

        let black_strip = raster
            .rasterize("弹幕", 17.5, 1.0, 0x0000_0000, false)
            .expect("black strip");
        let has_white_outline = black_strip
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|&[r, g, b, a]| a > 100 && r == a && g == a && b == a);
        assert!(has_white_outline, "dark text must receive a light outline");

        let red_strip = raster
            .rasterize("前方高能", 17.5, 1.0, 0x00fe_0302, false)
            .expect("red strip");
        let red_has_black_outline = red_strip
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .any(|&[r, g, b, a]| a > 100 && r < 16 && g < 16 && b < 16);
        assert!(
            red_has_black_outline,
            "Bilibili red danmaku must keep a black outline"
        );
    }

    #[test]
    fn long_cjk_danmaku_is_never_clipped_at_the_right_edge_under_hidpi_hinting() {
        let mut raster = StripRasterizer::new();
        let text = "即使是苏联当年的核武器也就只能移平小国，最后还是比生产力";
        for scale in [1.0f32, 1.25, 1.5, 1.75, 2.0] {
            let strip = raster
                .rasterize(text, 17.5, scale, 0x00ff_ffff, false)
                .expect("strip");
            let w = strip.width as usize;
            let h = strip.height as usize;
            let right_edge_opaque = (0..h).any(|y| strip.pixels[(y * w + (w - 1)) * 4 + 3] > 0);
            assert!(
                !right_edge_opaque,
                "rightmost pixel column was clipped at scale {scale} (width {w})"
            );
        }
    }
}
