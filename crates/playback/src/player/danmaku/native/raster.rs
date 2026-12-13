use std::sync::Arc;

use cosmic_text::{
    Attrs, AttrsList, Color, Ellipsize, Family, FontSystem, Hinting, LayoutLine, ShapeBuffer,
    ShapeLine, Shaping, SwashCache, SwashContent, Wrap, fontdb,
};

use super::atlas::ATLAS_WIDTH;

const LINE_HEIGHT: f32 = 1.2;
const PAD_X: u32 = 2;
const PAD_Y: u32 = 4;
const SWASH_RESET_THRESHOLD: usize = 2048;

struct StaticFont(&'static [u8]);

impl AsRef<[u8]> for StaticFont {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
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
    primary_family: String,
    ascent_ratio: f32,
    descent_ratio: f32,
    system_fonts_loaded: bool,
    glyph_draws: usize,
}

impl StripRasterizer {
    pub(super) fn new(font_family: &str) -> Self {
        let mut db = fontdb::Database::new();
        db.load_font_source(fontdb::Source::Binary(Arc::new(StaticFont(
            rigili_core::fonts::bytes(),
        ))));
        let primary_face = db.faces().next().map(|face| face.id);
        let embedded_family = db
            .faces()
            .next()
            .and_then(|face| face.families.first())
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| font_family.to_owned());
        db.set_sans_serif_family(&embedded_family);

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
            primary_family: embedded_family,
            ascent_ratio,
            descent_ratio,
            system_fonts_loaded: false,
            glyph_draws: 0,
        }
    }

    pub(super) fn clear_glyph_cache(&mut self) {
        self.swash = SwashCache::new();
        self.glyph_draws = 0;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn rasterize(
        &mut self,
        text: &str,
        font_size: f32,
        scale: f32,
        color_rgb: u32,
        is_up: bool,
        badge_bg: [u8; 4],
        badge_fg: [u8; 4],
    ) -> Option<RasterizedStrip<'_>> {
        if text.is_empty() || font_size <= 0.0 || scale <= 0.0 {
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
                .color(Color::rgb(badge_fg[0], badge_fg[1], badge_fg[2]));
            attrs_list.add_span(0..prefix.len(), &badge_attrs);
        }

        let physical_font_size = font_size * scale;
        let physical_line_height = (font_size * LINE_HEIGHT * scale).round().max(1.0);

        self.shape_and_layout(line_text, &attrs_list, physical_font_size);
        let has_missing = !self.system_fonts_loaded
            && self
                .layout_lines
                .first()
                .is_some_and(|line| line.glyphs.iter().any(|glyph| glyph.glyph_id == 0));
        if has_missing {
            self.font_system.db_mut().load_system_fonts();
            self.system_fonts_loaded = true;
            self.shape_and_layout(line_text, &attrs_list, physical_font_size);
        }

        let line = self.layout_lines.first()?;
        let logical_width = line.w / scale;
        let width = ((line.w.ceil() as u32) + PAD_X * 2)
            .clamp(1, ATLAS_WIDTH);
        let height = (physical_line_height as u32) + PAD_Y * 2;
        if height == 0 {
            return None;
        }

        let byte_len = (width as usize) * (height as usize) * 4;
        self.pixels.clear();
        self.pixels.resize(byte_len, 0);

        let ascent = self.ascent_ratio * physical_font_size;
        let descent = self.descent_ratio * physical_font_size;
        let padding_top = (physical_line_height - ascent - descent) * 0.5;
        let baseline_y = (PAD_Y as f32 + padding_top + ascent).round() as i32;

        if is_up {
            let prefix_end = line
                .glyphs
                .iter()
                .filter(|glyph| glyph.start < prefix.len())
                .map(|glyph| glyph.x + glyph.w)
                .fold(0.0f32, f32::max);
            let bg_x0 = PAD_X as usize;
            let bg_x1 = (PAD_X + prefix_end.ceil() as u32).min(width) as usize;
            let bg_y0 = PAD_Y as usize;
            let bg_y1 = (PAD_Y + physical_line_height as u32).min(height) as usize;
            fill_premultiplied_rect(
                &mut self.pixels,
                width as usize,
                bg_x0..bg_x1,
                bg_y0..bg_y1,
                badge_bg,
            );
        }

        let stride = width as usize * 4;
        let max_x = width as i32;
        let max_y = height as i32;

        for glyph in &line.glyphs {
            let physical = glyph.physical((PAD_X as f32, 0.0), 1.0);
            let color = glyph.color_opt.unwrap_or(main_color);
            let Some(image) = self.swash.get_image(&mut self.font_system, physical.cache_key)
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
            pad_x: PAD_X as f32,
            pad_y: PAD_Y as f32,
        })
    }

    fn shape_and_layout(&mut self, text: &str, attrs: &AttrsList, physical_font_size: f32) {
        self.shape_line.build(
            &mut self.font_system,
            text,
            attrs,
            Shaping::Advanced,
            4,
        );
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
    fn rasterizes_cjk_danmaku_with_bundled_font_only() {
        let mut raster = StripRasterizer::new("LXGW Neo XiHei");
        let strip = raster
            .rasterize("前方高能预警", 17.5, 1.75, 0x00ff_ffff, false, [0; 4], [255; 4])
            .expect("strip");
        assert!(strip.width > 50);
        assert!(strip.height > 20);
        assert!(strip.logical_width > 40.0);
        assert!(strip.pixels.iter().skip(3).step_by(4).any(|&a| a > 128));
        assert!(!raster.system_fonts_loaded);
    }

    #[test]
    fn rasterizes_uploader_badge_background() {
        let mut raster = StripRasterizer::new("LXGW Neo XiHei");
        let strip = raster
            .rasterize(
                "hello",
                17.5,
                1.0,
                0x00ff_ffff,
                true,
                [0xfb, 0x72, 0x99, 0xff],
                [0xff, 0xff, 0xff, 0xff],
            )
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
        let mut raster = StripRasterizer::new("LXGW Neo XiHei");
        let strip = raster
            .rasterize("hello\nworld\r\n!", 17.5, 1.0, 0x00ff_ffff, false, [0; 4], [255; 4])
            .expect("strip");
        assert!(strip.width > 20);
    }
}
