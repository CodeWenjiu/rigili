use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use gpui_kit::prelude::*;
use gpui_kit::*;

use super::state::DanmakuState;

const LINE_HEIGHT: f32 = 1.2;
// The engine reports its clock about every 100ms, and that sample can be a
// whole frame stale, so re-anchoring on every pump reads as the layer twitching.
const RESYNC_SECONDS: f64 = 0.25;
// Danmaku sit on arbitrary video frames, so the glyphs need their own dark edge
// to stay legible where the background happens to share their colour.
const OUTLINE_OFFSETS: [(f32, f32); 4] = [(-1., 0.), (1., 0.), (0., -1.), (0., 1.)];

pub(super) struct DanmakuFrame {
    items: Vec<DanmakuItem>,
    clock: DanmakuClock,
    font_family: SharedString,
    scroll_seconds: f64,
    opacity: f32,
    enabled: bool,
    shaped: HashMap<u64, ShapedDanmaku>,
    rendered: HashMap<u64, f32>,
}

struct DanmakuItem {
    id: u64,
    text: SharedString,
    font_size: f32,
    color: u32,
    top: f32,
    start: f64,
    scroll: bool,
}

#[derive(Clone, Copy)]
struct DanmakuClock {
    media_time: f64,
    at: Instant,
    speed: f64,
    playing: bool,
}

impl DanmakuClock {
    fn time(self) -> f64 {
        self.time_at(Instant::now())
    }

    fn time_at(self, now: Instant) -> f64 {
        if self.playing {
            self.media_time + now.saturating_duration_since(self.at).as_secs_f64() * self.speed
        } else {
            self.media_time
        }
    }

    fn anchor(&mut self, time: f64, speed: f64, playing: bool, at: Instant) {
        self.media_time = time;
        self.at = at;
        self.speed = speed;
        self.playing = playing;
    }

    fn follow(&mut self, time: f64, speed: f64, playing: bool, at: Instant) {
        if playing != self.playing || (speed - self.speed).abs() > 1e-3 || !playing {
            self.anchor(time, speed, playing, at);
            return;
        }
        if (time - self.time_at(at)).abs() > RESYNC_SECONDS {
            self.anchor(time, speed, playing, at);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ShapeKey {
    font_size: f32,
    color: u32,
    opacity: f32,
}

struct ShapedDanmaku {
    key: ShapeKey,
    width: f32,
    main: ShapedLine,
    outline: ShapedLine,
}

impl DanmakuFrame {
    pub(super) fn new(font_family: SharedString) -> Self {
        Self {
            items: Vec::new(),
            clock: DanmakuClock {
                media_time: 0.,
                at: Instant::now(),
                speed: 1.,
                playing: false,
            },
            font_family,
            scroll_seconds: 8.,
            opacity: 1.,
            enabled: true,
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
        self.scroll_seconds = settings.scroll_seconds.max(0.1);
        self.opacity = settings.opacity.clamp(0.05, 1.);
        self.clock.follow(
            time,
            speed.max(0.01),
            playing && settings.enabled,
            Instant::now(),
        );

        self.items.clear();
        if settings.enabled {
            self.items
                .extend(state.active().iter().filter(|item| item.frozen.is_none()).map(
                    |item| DanmakuItem {
                        id: item.id,
                        text: item.text.clone(),
                        font_size: item.font_size,
                        color: item.color,
                        top: item.position.1,
                        start: item.start,
                        scroll: item.scroll,
                    },
                ));
        }

        let active: HashSet<u64> = state.active().iter().map(|item| item.id).collect();
        self.shaped.retain(|id, _| active.contains(id));
        self.rendered.retain(|id, _| active.contains(id));
    }

    pub(super) fn clear(&mut self) {
        self.items.clear();
        self.shaped.clear();
        self.rendered.clear();
        self.clock.playing = false;
    }

    pub(super) fn rendered_x(&self, id: u64) -> Option<f32> {
        self.rendered.get(&id).copied()
    }

    pub(super) fn jump_to(&mut self, time: f64) {
        let speed = self.clock.speed.max(0.01);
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
    let now = frame.clock.time();
    let DanmakuFrame {
        items,
        clock,
        font_family,
        scroll_seconds,
        opacity,
        shaped,
        rendered,
        ..
    } = &mut *frame;
    let animating = clock.playing && items.iter().any(|item| item.scroll);

    // Deferred draws land on the compositor overlay above the native video and
    // the info panel, and a canvas does not clip its own paint, so the layer
    // needs an explicit mask to stay inside the player.
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for item in items.iter() {
            let key = ShapeKey {
                font_size: item.font_size,
                color: item.color,
                opacity: *opacity,
            };
            let shaped = shaped.entry(item.id).or_insert_with(|| {
                shape(item.text.clone(), key, font_family, window)
            });
            if shaped.key != key {
                *shaped = shape(item.text.clone(), key, font_family, window);
            }

            let x = if item.scroll {
                scroll_x(width, shaped.width, item.start, now, *scroll_seconds)
            } else {
                (width - shaped.width) / 2.
            };
            rendered.insert(item.id, x);
            if x > width || x + shaped.width < 0. {
                continue;
            }

            let line_height = px(item.font_size * LINE_HEIGHT);
            for (dx, dy) in OUTLINE_OFFSETS {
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
    let outline_color = Hsla::black().opacity(key.opacity);
    let main = window.text_system().shape_line(
        text.clone(),
        font_size,
        &[run(&text, font_family, main_color)],
        None,
    );
    let outline = window.text_system().shape_line(
        text.clone(),
        font_size,
        &[run(&text, font_family, outline_color)],
        None,
    );
    ShapedDanmaku {
        key,
        width: f32::from(main.width()),
        main,
        outline,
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

fn scroll_x(width: f32, text_width: f32, start: f64, now: f64, scroll_seconds: f64) -> f32 {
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
    fn the_clock_ignores_engine_sampling_jitter_but_follows_a_seek() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            playing: true,
        };

        let late = at + Duration::from_millis(100);
        clock.follow(10.06, 1., true, late);
        assert_eq!(clock.at, at);
        assert!((clock.time_at(late) - 10.1).abs() < 1e-6);

        clock.follow(12., 1., true, late);
        assert_eq!(clock.at, late);
        assert!((clock.time_at(late) - 12.).abs() < 1e-6);
    }

    #[test]
    fn pausing_freezes_the_projected_clock() {
        let at = Instant::now();
        let mut clock = DanmakuClock {
            media_time: 10.,
            at,
            speed: 1.,
            playing: true,
        };
        let paused = at + Duration::from_millis(50);
        clock.follow(10.05, 1., false, paused);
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
            text: "hello\nworld".into(),
        }]));
        state.update(0.5, 640., 360.);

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
            frame.borrow().rendered_x(1).is_some(),
            "a painted danmaku must expose where it landed"
        );
    }
}
