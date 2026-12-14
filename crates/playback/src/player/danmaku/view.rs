use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::component::ActiveTheme;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::state::DanmakuState;

const LINE_HEIGHT: f32 = 1.2;
const PLL_DEADBAND: f64 = 0.012;
const PLL_GAIN: f64 = 3.0;
const PLL_MIN_RATIO: f64 = 0.65;
const PLL_MAX_RATIO: f64 = 1.5;
const HARD_RESYNC_SECONDS: f64 = 2.5;

pub(super) struct DanmakuFrame {
    items: Vec<DanmakuItem>,
    clock: DanmakuClock,
    font_family: SharedString,
    opacity: f32,
    enabled: bool,
    synced_revision: Option<u64>,
    shaped: HashMap<u64, ShapedDanmaku>,
    rendered: HashMap<u64, (f32, f32)>,
}

struct DanmakuItem {
    uid: u64,
    id: u64,
    text: SharedString,
    font_size: f32,
    color: u32,
    is_up: bool,
    top: f32,
    start: f64,
    scroll_seconds: f64,
    scroll: bool,
}

#[derive(Clone, Copy)]
pub(super) struct DanmakuClock {
    media_time: f64,
    at: Instant,
    speed: f64,
    rate: f64,
    playing: bool,
}

impl DanmakuClock {
    pub(super) fn paused_at(time: f64) -> Self {
        Self {
            media_time: time,
            at: Instant::now(),
            speed: 1.,
            rate: 0.,
            playing: false,
        }
    }

    pub(super) fn playing(self) -> bool {
        self.playing
    }

    pub(super) fn speed(self) -> f64 {
        self.speed.max(0.01)
    }

    pub(super) fn set_playing(&mut self, playing: bool) {
        let now = Instant::now();
        self.media_time = self.time_at(now);
        self.at = now;
        self.playing = playing;
        self.rate = if playing { self.speed() } else { 0. };
    }

    pub(super) fn time(self) -> f64 {
        self.time_at(Instant::now())
    }

    pub(super) fn time_at(self, now: Instant) -> f64 {
        if self.playing {
            self.media_time + now.saturating_duration_since(self.at).as_secs_f64() * self.rate
        } else {
            self.media_time
        }
    }

    pub(super) fn anchor(&mut self, time: f64, speed: f64, playing: bool, at: Instant) {
        let base = speed.max(0.01);
        self.media_time = time;
        self.at = at;
        self.speed = base;
        self.rate = if playing { base } else { 0. };
        self.playing = playing;
    }

    pub(super) fn follow(&mut self, time: f64, speed: f64, playing: bool, at: Instant) -> bool {
        let base = speed.max(0.01);
        let current = self.time_at(at);
        if !playing {
            if self.playing {
                self.media_time = current;
                self.at = at;
                self.speed = base;
                self.rate = 0.;
                self.playing = false;
                return true;
            }
            if (time - current).abs() > HARD_RESYNC_SECONDS {
                self.anchor(time, base, false, at);
                return true;
            }
            self.speed = base;
            return false;
        }

        let err = time - current;
        if err.abs() > HARD_RESYNC_SECONDS {
            self.anchor(time, base, true, at);
            return true;
        }

        let next_rate = if err.abs() < PLL_DEADBAND {
            base
        } else {
            (base + err * PLL_GAIN).clamp(base * PLL_MIN_RATIO, base * PLL_MAX_RATIO)
        };
        let changed = !self.playing
            || (base - self.speed).abs() > 1e-3
            || (next_rate - self.rate).abs() > 0.01;
        if changed {
            self.media_time = current;
            self.at = at;
            self.speed = base;
            self.rate = next_rate;
            self.playing = true;
        }
        changed
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ShapeKey {
    font_size: f32,
    color: u32,
    opacity: f32,
    up: bool,
    badge: Hsla,
    badge_foreground: Hsla,
}

struct ShapedDanmaku {
    key: ShapeKey,
    width: f32,
    outline: ShapedLine,
    main: ShapedLine,
}

impl DanmakuFrame {
    pub(super) fn new(font_family: SharedString) -> Self {
        Self {
            items: Vec::new(),
            clock: DanmakuClock::paused_at(0.),
            font_family,
            opacity: 1.,
            enabled: true,
            synced_revision: None,
            shaped: HashMap::new(),
            rendered: HashMap::new(),
        }
    }

    pub(super) fn sync(
        &mut self,
        state: &DanmakuState,
        time: f64,
        speed: f64,
        playing: bool,
    ) {
        let settings = state.settings();
        self.enabled = settings.enabled;
        self.opacity = settings.opacity.clamp(0.05, 1.);
        self.clock.follow(
            time,
            speed.max(0.01),
            playing && settings.enabled,
            Instant::now(),
        );

        let revision = state.revision();
        if self.synced_revision == Some(revision) {
            return;
        }
        self.synced_revision = Some(revision);

        self.items.clear();
        if settings.enabled {
            self.items
                .extend(state.active().iter().filter(|item| item.frozen.is_none()).map(
                    |item| DanmakuItem {
                        uid: item.uid,
                        id: item.id,
                        text: item.text.clone(),
                        font_size: item.font_size,
                        color: item.color,
                        is_up: item.is_up,
                        top: item.position.1,
                        start: item.start,
                        scroll_seconds: item.scroll_seconds,
                        scroll: item.scroll,
                    },
                ));
        }

        if !self.shaped.is_empty() || !self.rendered.is_empty() {
            let active: HashSet<u64> = state.active().iter().map(|item| item.uid).collect();
            self.shaped.retain(|uid, _| active.contains(uid));
            self.rendered.retain(|uid, _| active.contains(uid));
        }
    }

    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.shaped.clear();
        self.rendered.clear();
        self.synced_revision = None;
        self.clock.playing = false;
    }

    pub(super) fn rendered_geometry(&self, uid: u64) -> Option<(f32, f32)> {
        self.rendered.get(&uid).copied()
    }

    pub(super) fn jump_to(&mut self, time: f64) {
        let speed = self.clock.speed();
        let playing = self.clock.playing;
        self.clock.anchor(time, speed, playing, Instant::now());
    }

    pub(super) fn element(frame: Rc<RefCell<Self>>) -> AnyElement {
        canvas(
            move |_, _, _| {},
            move |bounds, _, window, cx| paint(&frame, bounds, window, cx),
        )
        .absolute()
        .size_full()
        .into_any_element()
    }
}

fn paint(
    frame: &Rc<RefCell<DanmakuFrame>>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let started = Instant::now();
    let mut frame = frame.borrow_mut();
    if !frame.enabled {
        return;
    }

    let area = bounds;
    let width = f32::from(area.size.width);
    if width <= 0. {
        return;
    }
    let scale = window.scale_factor().max(1.0);
    let now = frame.clock.time();
    let theme = cx.theme();
    let badge = theme.primary;
    let badge_foreground = theme.primary_foreground;
    let DanmakuFrame {
        items,
        clock,
        font_family,
        opacity,
        shaped,
        rendered,
        ..
    } = &mut *frame;
    let animating = clock.playing && items.iter().any(|item| item.scroll);

    // Moving text over video does not benefit from RGB subpixel glyphs and would
    // otherwise quadruple atlas uploads and CPU rasterization across x subpixels.
    let previous_text_mode = cx.text_rendering_mode();
    cx.set_text_rendering_mode(TextRenderingMode::Grayscale);

    // Deferred draws land on the compositor overlay above the native video and
    // the info panel, and a canvas does not clip its own paint, so the layer
    // needs an explicit mask to stay inside the player.
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for item in items.iter() {
            let _ = item.id;
            let key = ShapeKey {
                font_size: item.font_size,
                color: item.color,
                opacity: *opacity,
                up: item.is_up,
                badge,
                badge_foreground,
            };
            let shaped = shaped.entry(item.uid).or_insert_with(|| {
                shape(item.text.clone(), key, font_family, window)
            });
            if shaped.key != key {
                *shaped = shape(item.text.clone(), key, font_family, window);
            }

            let raw_x = if item.scroll {
                scroll_x(width, shaped.width, item.start, now, item.scroll_seconds)
            } else {
                (width - shaped.width) / 2.
            };
            let x = (raw_x * scale).round() / scale;
            rendered.insert(item.uid, (x, shaped.width));
            if x > width || x + shaped.width < 0. {
                continue;
            }

            let line_height = px(item.font_size * LINE_HEIGHT);
            for (dx, dy) in [(-1., 0.), (1., 0.), (0., -1.), (0., 1.)] {
                let _ = shaped.outline.paint(
                    glyph_origin(area, x + dx, item.top + dy),
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            let _ = shaped.main.paint(
                glyph_origin(area, x, item.top),
                line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    });

    cx.set_text_rendering_mode(previous_text_mode);

    if animating {
        window.request_animation_frame();
    }

    let elapsed = started.elapsed();
    if elapsed > Duration::from_millis(4) {
        rigili_monitor::monitor!("danmaku", "paint {elapsed:?} ({} active)", items.len());
    }
}

fn shape(
    text: SharedString,
    key: ShapeKey,
    font_family: &SharedString,
    window: &mut Window,
) -> ShapedDanmaku {
    let font_size = px(key.font_size);
    let main_color: Hsla = rgb(key.color).into();
    let main_color = main_color.opacity(key.opacity);
    let outline_color: Hsla = rgb(super::outline_color_rgb(key.color)).into();
    let outline_color = outline_color.opacity(key.opacity * 0.85);
    let main_font = font(font_family.clone());
    let (outline, main) = if key.up {
        let prefix = " UP ";
        let run_text = SharedString::from(format!("{prefix}{text}"));
        let outline = window.text_system().shape_line(
            run_text.clone(),
            font_size,
            &[
                TextRun {
                    len: prefix.len(),
                    font: main_font.clone(),
                    color: Hsla::transparent_black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                },
                TextRun {
                    len: run_text.len() - prefix.len(),
                    font: main_font.clone(),
                    color: outline_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                },
            ],
            None,
        );
        let main = window.text_system().shape_line(
            run_text.clone(),
            font_size,
            &[
                TextRun {
                    len: prefix.len(),
                    font: main_font.clone(),
                    color: key.badge_foreground.opacity(key.opacity),
                    background_color: Some(key.badge.opacity(key.opacity)),
                    underline: None,
                    strikethrough: None,
                },
                TextRun {
                    len: run_text.len() - prefix.len(),
                    font: main_font,
                    color: main_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                },
            ],
            None,
        );
        (outline, main)
    } else {
        let outline = window.text_system().shape_line(
            text.clone(),
            font_size,
            &[run(&text, font_family, outline_color)],
            None,
        );
        let main = window.text_system().shape_line(
            text.clone(),
            font_size,
            &[run(&text, font_family, main_color)],
            None,
        );
        (outline, main)
    };
    ShapedDanmaku {
        key,
        width: f32::from(main.width()),
        outline,
        main,
    }
}

fn run(text: &str, font_family: &SharedString, color: Hsla) -> TextRun {
    TextRun {
        len: text.len(),
        font: font(font_family.clone()),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }
}

pub(super) fn scroll_x(
    width: f32,
    text_width: f32,
    start: f64,
    now: f64,
    scroll_seconds: f64,
) -> f32 {
    let elapsed = (now - start).max(0.) as f32;
    width - elapsed / scroll_seconds as f32 * (width + text_width)
}

fn glyph_origin(bounds: Bounds<Pixels>, x: f32, top: f32) -> Point<Pixels> {
    point(bounds.left() + px(x), bounds.top() + px(top))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};
    use std::{cell::RefCell, rc::Rc, sync::Arc};

    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        Bounds, Context, IntoElement, Render, TestAppContext, Window, WindowBounds, WindowOptions,
        div, point, px, size,
    };
    use rigili_bilibili::{Danmaku, DanmakuMode};

    use super::{DanmakuClock, DanmakuFrame, glyph_origin, scroll_x};
    use crate::settings::DanmakuSettings;

    #[test]
    fn scrolling_crosses_the_whole_video() {
        assert!((scroll_x(1000., 200., 10., 10., 8.) - 1000.).abs() < 0.01);
        assert!((scroll_x(1000., 200., 10., 14., 8.) - 400.).abs() < 0.01);
        assert!((scroll_x(1000., 200., 10., 18., 8.) + 200.).abs() < 0.01);
    }

    #[test]
    fn danmaku_are_painted_inside_the_video_bounds() {
        let bounds = Bounds::new(point(px(120.), px(48.)), size(px(800.), px(450.)));
        assert_eq!(glyph_origin(bounds, 10., 20.), point(px(130.), px(68.)));
    }

    #[test]
    fn the_clock_stays_continuous_across_jitter_and_speed_changes_and_snaps_on_large_seeks() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            rate: 1.,
            playing: true,
        };

        // Small jitter slews rate gently without jumping the rendered position.
        let t1 = at + Duration::from_millis(100);
        let before = clock.time_at(t1);
        clock.follow(10.06, 1., true, t1);
        assert!((clock.time_at(t1) - before).abs() < 1e-9);
        assert!(clock.rate < 1.0 && clock.rate >= 0.5);

        // Switching to 3x hold speed must not teleport even if target_time lags behind.
        let t2 = t1 + Duration::from_millis(50);
        let before_hold = clock.time_at(t2);
        clock.follow(before_hold - 0.18, 3., true, t2);
        assert!((clock.time_at(t2) - before_hold).abs() < 1e-9);
        assert!(clock.rate >= 1.5 && clock.rate < 3.0);

        // Releasing back to 1x must also preserve exact position continuity.
        let t3 = t2 + Duration::from_millis(100);
        let before_release = clock.time_at(t3);
        clock.follow(before_release + 0.15, 1., true, t3);
        assert!((clock.time_at(t3) - before_release).abs() < 1e-9);
        assert!(clock.rate > 1.0 && clock.rate <= 1.75);

        // Large external discontinuity (> 2.5s) still hard-resyncs.
        clock.follow(20., 1., true, t3);
        assert!((clock.time_at(t3) - 20.).abs() < 1e-6);
    }

    #[test]
    fn pausing_freezes_the_projected_clock_without_snapping_to_stale_samples() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            rate: 1.,
            playing: true,
        };
        let paused = at + Duration::from_millis(50);
        // Even if the engine sample trails by 40ms, pausing freezes at 10.05s.
        clock.follow(10.01, 1., false, paused);
        assert!((clock.time_at(paused + Duration::from_secs(2)) - 10.05).abs() < 1e-6);
    }

    struct Harness {
        frame: Rc<RefCell<DanmakuFrame>>,
    }

    impl Render for Harness {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(DanmakuFrame::element(self.frame.clone()))
        }
    }

    #[gpui_kit::test]
    fn paints_an_uploader_badge(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        let mid = 123_456_789;
        let mut state = super::DanmakuState::with_settings(
            DanmakuSettings::default(),
            "sans".into(),
        );
        state.set_up_mid(mid);
        state.set_sorted(Arc::new(vec![Danmaku {
            id: 1,
            time: 0.,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: Some(rigili_bilibili::hash_mid(mid)),
            text: "hello".into(),
        }]));
        state.update(0.5, 640., 360.);
        let uid = state.active()[0].uid;

        let frame = Rc::new(RefCell::new(DanmakuFrame::new("sans".into())));
        frame.borrow_mut().sync(&state, 0.5, 1., true);

        let harness_frame = frame.clone();
        let (window, _harness) = cx.update(move |cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |_, cx| cx.new(move |_| Harness { frame: harness_frame }),
            )
            .expect("open danmaku window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .expect("render uploader danmaku");

        assert!(
            frame.borrow().rendered_geometry(uid).is_some(),
            "an uploader danmaku must paint with its badge"
        );
    }

    #[gpui_kit::test]
    fn paints_a_scrolling_danmaku(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        let mut state = super::DanmakuState::with_settings(
            DanmakuSettings::default(),
            "sans".into(),
        );
        state.set_sorted(Arc::new(vec![Danmaku {
            id: 1,
            time: 0.,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0x00ff_ffff,
            likes: 0,
            mid_hash: None,
            text: "hello\nworld".into(),
        }]));
        state.update(0.5, 640., 360.);
        let uid = state.active()[0].uid;

        let frame = Rc::new(RefCell::new(DanmakuFrame::new("sans".into())));
        frame.borrow_mut().sync(&state, 0.5, 1., true);
        assert_eq!(frame.borrow().items.len(), 1);

        let harness_frame = frame.clone();
        let (window, _harness) = cx.update(move |cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(500.), px(300.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |_, cx| cx.new(move |_| Harness { frame: harness_frame }),
            )
            .expect("open danmaku window")
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
        })
        .expect("render danmaku");

        assert!(
            frame.borrow().rendered_geometry(uid).is_some(),
            "a painted danmaku must expose where it landed"
        );
    }
}
