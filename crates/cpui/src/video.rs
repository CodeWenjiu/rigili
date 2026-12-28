use std::{
    cell::Cell,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{Color, Font, Frame, Key, Rect, Shortcut, Sizing, Ui};

use rigili_player::{PlaybackPhase, Player, PlayerStatus, VideoFrame, VideoSize};

use crate::{danmaku, preferences::Style, surface::Surface, timed::Timed};

pub(crate) const PAINT_TAG: u32 = 1;

#[derive(Default)]
pub(crate) struct Video {
    surface: Option<Surface>,
    fallback: bool,
    frame: Option<VideoFrame>,
    size: Option<VideoSize>,
    revision: u64,
    seconds: f64,
    hold: Option<Hold>,
    caption: Cell<Option<CaptionLayout>>,
    gesture: CaptionGesture,
    overlay: bool,
    cpu_danmaku: bool,
    style_key: [u64; 6],
}

struct Hold {
    since: Instant,
    previous: f64,
    active: bool,
}

#[derive(PartialEq, Debug)]
enum Effect {
    Seek,
    Speed(f64),
}

fn right_key(
    hold: &mut Option<Hold>,
    now: Instant,
    pressed: bool,
    down: bool,
    focused: bool,
    speed: f64,
) -> Option<Effect> {
    if pressed && focused && hold.is_none() {
        *hold = Some(Hold {
            since: now,
            previous: speed,
            active: false,
        });
    }
    let current = hold.as_mut()?;
    if !focused || !down {
        let previous = current.active.then_some(current.previous);
        *hold = None;
        return previous
            .map(Effect::Speed)
            .or_else(|| focused.then_some(Effect::Seek));
    }
    if !current.active && now.duration_since(current.since) >= Duration::from_millis(250) {
        current.active = true;
        return Some(Effect::Speed(4.));
    }
    None
}

impl Video {
    pub(crate) fn attach(&mut self, ui: &Ui<'_>, player: &Player) {
        if !self.fallback && self.surface.is_none() {
            if let Ok(surface) = Surface::new(ui, player) {
                let waker = ui.waker();
                player.set_native_frame_wake(Arc::new(move || waker.wake()));
                self.surface = Some(surface);
                player.redraw();
            } else {
                self.fallback = true;
            }
        }
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.frame.is_some() || self.surface.as_ref().is_some_and(Surface::has_frame)
    }

    pub(crate) fn dragging_caption(&self) -> bool {
        matches!(self.gesture, CaptionGesture::Drag { .. })
    }

    pub(crate) fn like_down(&self) -> bool {
        self.surface.as_ref().is_some_and(Surface::like_down)
    }

    pub(crate) fn detach(&mut self, player: &Player) {
        if let Some(hold) = self.hold.take()
            && hold.active
        {
            player.set_speed(hold.previous);
        }
        self.caption.set(None);
        self.gesture.cancel();
        player.clear_native_frame_wake();
        if let Some(mut surface) = self.surface.take() {
            surface.disable(player);
        }
        self.frame = None;
        self.size = None;
        self.cpu_danmaku = false;
        self.overlay = false;
        self.revision = self.revision.wrapping_add(1);
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        player: &Player,
        status: &PlayerStatus,
        timed: &Timed,
        style: &mut Style,
        interactive: bool,
    ) -> bool {
        self.attach(ui, player);
        let seconds = status.time_pos;
        let enabled = timed.danmaku
            && style.opacity > 0.
            && seconds.is_finite()
            && status.video_size.is_some()
            && matches!(
                status.phase,
                PlaybackPhase::Playing | PlaybackPhase::Buffering
            );
        let visible = enabled && timed.visible(seconds).next().is_some();
        let native = self
            .surface
            .as_mut()
            .is_some_and(|surface| surface.prepare_danmaku(visible));
        let cpu_danmaku = visible && !native;
        let caption = timed.caption(seconds);
        let overlay = caption.is_some() || cpu_danmaku;
        let style_key = [
            u64::from(style.opacity.to_bits()),
            u64::from(style.font_scale.to_bits()),
            style.scroll_seconds.to_bits(),
            u64::from(style.area_ratio.to_bits()),
            u64::from(style.x.to_bits()),
            u64::from(style.y.to_bits()),
        ];
        if self.size != status.video_size
            || self.overlay != overlay
            || self.cpu_danmaku != cpu_danmaku
            || self.style_key != style_key
            || (self.seconds != seconds && overlay)
        {
            self.revision = self.revision.wrapping_add(1);
        }
        self.style_key = style_key;
        self.cpu_danmaku = cpu_danmaku;
        self.overlay = overlay;
        self.seconds = seconds;
        self.size = status.video_size;
        let response = ui
            .custom_area(PAINT_TAG, Sizing::FILL, Sizing::FILL)
            .revision(self.revision)
            .response();
        let area = fit(response.rect(), self.size);
        let scale = ui.scale_factor();
        let mapped = area.w > 0. && area.h > 0.;
        if !mapped || self.size.is_none() || caption.is_none() {
            self.caption.set(None);
        }
        let enabled_input = interactive && ui.window_focused();
        let video_input = self.gesture.video_input(
            ui,
            &response,
            enabled_input,
            self.caption.get().filter(|layout| layout.matches(area)),
            style,
        );
        if mapped {
            player.set_viewport(VideoSize::new(
                (area.w * scale).round() as u32,
                (area.h * scale).round() as u32,
            ));
        } else {
            ui.request_repaint();
        }
        if let Some(surface) = &mut self.surface {
            if surface
                .present(player, (area.x, area.y, area.w, area.h))
                .is_err()
            {
                self.detach(player);
                self.fallback = true;
                ui.request_repaint();
            } else {
                surface.sync_danmaku(
                    (native && enabled && mapped).then_some(area),
                    scale,
                    status,
                    timed,
                    style,
                );
            }
        }
        if self.fallback
            && let Some(mut frame) = player.take_frame()
        {
            for pixel in frame.data.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
            self.frame = Some(frame);
            self.revision = self.revision.wrapping_add(1);
            ui.request_repaint();
        }
        let pressed =
            interactive && ui.shortcut_pressed(Shortcut::new(Key::Right)) && status.duration > 0.;
        let down = self.surface.as_ref().is_some_and(Surface::right_down);
        match right_key(
            &mut self.hold,
            Instant::now(),
            pressed,
            down,
            interactive && ui.window_focused(),
            status.speed,
        ) {
            Some(Effect::Seek) => player.seek(seconds + 5.),
            Some(Effect::Speed(speed)) => player.set_speed(speed),
            None => {}
        }
        let delay = if self.hold.is_some() {
            16
        } else if status.paused || status.phase == PlaybackPhase::Ended {
            250
        } else if self.fallback {
            12
        } else {
            50
        };
        ui.request_repaint_after(Duration::from_millis(delay));
        if video_input && response.clicked() && !response.double_clicked() {
            player.toggle_pause();
        }
        video_input && response.double_clicked()
    }

    pub(crate) fn paint(&self, frame: &mut Frame<'_>, rect: Rect, timed: &Timed, style: &Style) {
        self.caption.set(None);
        let black = Color::hex(0);
        if self.size.is_none() || self.surface.is_none() && self.frame.is_none() {
            frame.rect(rect, black);
            return;
        }
        let area = fit(rect, self.size);
        let video = frame.covered(area, 0.);
        frame.rect_except(rect, 0., black, video);
        if let Some(pixels) = &self.frame {
            frame.pixels_scaled(area, pixels.width, pixels.height, &pixels.data, area);
        }
        if self.cpu_danmaku {
            danmaku::paint(frame, area, timed, self.seconds, style);
        }
        if let Some(caption) = timed.caption(self.seconds) {
            self.caption
                .set(CaptionLayout::paint(frame, area, caption, style));
        }
    }
}

const LINE_HEIGHT: f32 = 28.;

#[derive(Clone, Copy)]
struct CaptionLayout {
    area: Rect,
    widths: [f32; 3],
    count: usize,
    center: f32,
    top: f32,
}

impl CaptionLayout {
    fn new(area: Rect, widths: [f32; 3], count: usize, style: &Style) -> Self {
        let width = widths.into_iter().fold(0., f32::max);
        let (left, top) = caption_origin(area, width, count, style.x, style.y);
        Self {
            area,
            widths,
            count,
            center: left + width / 2.,
            top,
        }
    }

    fn paint(frame: &mut Frame<'_>, area: Rect, caption: &str, style: &Style) -> Option<Self> {
        if area.w <= 0. || area.h <= 0. {
            return None;
        }
        let font = Font::ui(21.);
        let lines = caption.lines().rev().take(3);
        let mut widths = [0.; 3];
        let mut count = 0;
        for line in lines.clone() {
            widths[count] = frame.measure(font, line.trim()).min(area.w);
            count += 1;
        }
        let layout = Self::new(area, widths, count, style);
        for (i, line) in lines.enumerate() {
            let row = layout.row(i);
            if row.w <= 0. {
                continue;
            }
            frame.rect_clipped(
                Rect::new(row.x - 5., row.y, row.w + 10., row.h),
                3.,
                Color::hex(0).alpha(0.7),
                area,
            );
            frame.text(
                font,
                (row.x, row.y + 22.),
                line.trim(),
                Color::hex(0xffffff),
                area,
            );
        }
        Some(layout)
    }

    fn matches(self, area: Rect) -> bool {
        let a = self.area;
        (a.x, a.y, a.w, a.h) == (area.x, area.y, area.w, area.h)
    }

    fn row(self, i: usize) -> Rect {
        let width = self.widths[i];
        Rect::new(
            self.center - width / 2.,
            self.top + (self.count - 1 - i) as f32 * LINE_HEIGHT,
            width,
            LINE_HEIGHT,
        )
    }

    fn hit(self, (x, y): (f32, f32)) -> bool {
        let inside = |r: Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
        inside(self.area) && (0..self.count).any(|i| inside(self.row(i)))
    }

    fn position(self, (x, y): (f32, f32), (dx, dy): (f32, f32)) -> (f32, f32) {
        let area = self.area;
        let width = self.widths.into_iter().fold(0., f32::max);
        let (left, top) = caption_origin(
            area,
            width,
            self.count,
            (x - dx - area.x) / area.w,
            (y - dy - area.y) / area.h,
        );
        (
            (left - area.x + width / 2.) / area.w,
            (top - area.y) / area.h,
        )
    }
}

#[derive(Default)]
enum CaptionGesture {
    #[default]
    Idle,
    Drag {
        offset: (f32, f32),
        last: (f32, f32),
    },
    Cancelled,
}

impl CaptionGesture {
    fn cancel(&mut self) {
        if matches!(self, Self::Drag { .. }) {
            *self = Self::Cancelled;
        }
    }

    fn video_input(
        &mut self,
        ui: &mut Ui<'_>,
        response: &cpui::Response,
        enabled: bool,
        layout: Option<CaptionLayout>,
        style: &mut Style,
    ) -> bool {
        let input = ui.input();
        let pointer = ui.pointer();
        let enabled = enabled && !input.cancel;
        let down = input.down && !input.released;
        let released = input.released;
        if input.pressed {
            *self = Self::Idle;
            if enabled
                && (response.pressed() || response.clicked() || response.double_clicked())
                && let (Some(layout), Some(point)) = (layout, pointer)
                && layout.hit(point)
            {
                *self = Self::Drag {
                    offset: (point.0 - layout.center, point.1 - layout.top),
                    last: point,
                };
            }
        }
        if matches!(self, Self::Idle) {
            if enabled
                && response.hovered()
                && let (Some(layout), Some(point)) = (layout, pointer)
                && layout.hit(point)
            {
                ui.set_cursor(cpui::CursorIcon::Grab);
            }
            return enabled;
        }
        if !enabled || layout.is_none() || pointer.is_none() {
            self.cancel();
        } else if let (Self::Drag { offset, last }, Some(layout), Some(point)) =
            (&mut *self, layout, pointer)
            && (down || released)
            && point != *last
        {
            *last = point;
            (style.x, style.y) = layout.position(point, *offset);
            ui.request_repaint();
        }
        if !down {
            *self = Self::Idle;
        } else if matches!(self, Self::Drag { .. }) {
            ui.set_cursor(cpui::CursorIcon::Grabbing);
        }
        false
    }
}

fn caption_origin(area: Rect, width: f32, lines: usize, x: f32, y: f32) -> (f32, f32) {
    let margin = ((area.w - width) * 0.5).clamp(0., 5.);
    let left = (area.w * x - width * 0.5).clamp(margin, (area.w - width - margin).max(margin));
    let top = (area.h * y).clamp(0., (area.h - lines as f32 * LINE_HEIGHT).max(0.));
    (area.x + left, area.y + top)
}

fn fit(rect: Rect, size: Option<VideoSize>) -> Rect {
    let Some(size) = size.filter(|s| s.width > 0 && s.height > 0) else {
        return rect;
    };
    let scale = (rect.w / size.width as f32).min(rect.h / size.height as f32);
    let w = (scale * size.width as f32).round();
    let h = (scale * size.height as f32).round();
    Rect::new(
        (rect.x + (rect.w - w) / 2.).round(),
        (rect.y + (rect.h - h) / 2.).round(),
        w,
        h,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_press_seeks_hold_restores_and_focus_loss_cancels() {
        let mut hold = None;
        let start = Instant::now();
        let mut key = |ms, press, down, focus| {
            right_key(
                &mut hold,
                start + Duration::from_millis(ms),
                press,
                down,
                focus,
                1.5,
            )
        };
        assert_eq!(key(0, true, true, true), None);
        assert_eq!(key(90, false, false, true), Some(Effect::Seek));
        assert_eq!(key(100, true, true, true), None);
        assert_eq!(key(349, true, true, true), None);
        assert_eq!(key(350, false, true, true), Some(Effect::Speed(4.)));
        assert_eq!(key(380, true, true, true), None);
        assert_eq!(key(420, false, false, true), Some(Effect::Speed(1.5)));
        assert_eq!(key(500, true, true, true), None);
        assert_eq!(key(510, false, false, false), None);
    }

    #[test]
    fn captions_use_video_relative_center_and_top_and_stay_inside() {
        let area = Rect::new(10., 20., 400., 200.);
        assert_eq!(caption_origin(area, 100., 2, 0.25, 0.5), (60., 120.));
        assert_eq!(caption_origin(area, 100., 2, 1., 1.), (305., 164.));
        assert_eq!(caption_origin(area, 400., 1, 0., 0.), (10., 20.));
    }

    #[test]
    fn caption_hit_uses_each_visible_line_and_clips_to_video() {
        let area = fit(
            Rect::new(20., 40., 640., 480.),
            Some(VideoSize::new(1920, 1080)),
        );
        let style = Style {
            x: 0.,
            y: 0.,
            ..Style::default()
        };
        let layout = CaptionLayout::new(area, [40., 0., 200.], 3, &style);
        assert!(layout.hit((30., 110.)));
        assert!(!layout.hit((24., 110.)));
        assert!(!layout.hit((125., 99.)));
        assert!(!layout.hit((125., 140.)));
        assert!(!layout.hit((30., 160.)));
        assert!(layout.hit((125., 160.)));
        let tiny = CaptionLayout::new(Rect::new(0., 0., 32., 10.), [32., 32., 0.], 2, &style);
        assert!(tiny.hit((1., 9.)));
        assert!(!tiny.hit((1., 10.)));
        assert_eq!(tiny.position((100., 100.), (0., 0.)), (0.5, 0.));
    }

    #[test]
    fn drag_preserves_grab_offset_and_clamps_the_whole_caption() {
        let area = fit(
            Rect::new(20., 40., 640., 480.),
            Some(VideoSize::new(1920, 1080)),
        );
        let layout = CaptionLayout::new(area, [40., 200., 0.], 2, &Style::default());
        let offset = (-10., 35.);
        assert_eq!(layout.position((170., 315.), offset), (0.25, 0.5));
        assert_eq!(layout.position((0., 0.), offset), (105. / 640., 0.));
        assert_eq!(
            layout.position((800., 600.), offset),
            (535. / 640., 304. / 360.)
        );
    }

    #[test]
    fn subtitle_gestures_consume_clicks_and_cancel_until_release() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Probe {
            gesture: CaptionGesture,
            layout: Option<CaptionLayout>,
            style: Style,
            blocked: bool,
            clicks: usize,
        }
        impl cpui::App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let response = ui
                    .custom_area(PAINT_TAG, Sizing::FILL, Sizing::FILL)
                    .response();
                if self.gesture.video_input(
                    ui,
                    &response,
                    !self.blocked,
                    self.layout,
                    &mut self.style,
                ) && (response.clicked() || response.double_clicked())
                {
                    self.clicks += 1;
                }
            }
            fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
                self.layout = CaptionLayout::paint(
                    frame,
                    fit(rect, Some(VideoSize::new(16, 9))),
                    "long caption\nHi",
                    &self.style,
                );
            }
        }
        let mut app = Probe::default();
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(480., 360., 1.)?;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let layout = app
            .layout
            .ok_or_else(|| anyhow::anyhow!("caption not painted"))?;
        let point = (layout.center, layout.top + 10.);
        ctx.input.pointer = Some(point);
        for _ in 0..2 {
            (ctx.input.pressed, ctx.input.down) = (true, true);
            ctx.frame(&mut screen, &mut app);
            assert!(matches!(app.gesture, CaptionGesture::Drag { .. }));
            (ctx.input.released, ctx.input.down) = (true, false);
            ctx.frame(&mut screen, &mut app);
            assert!(matches!(app.gesture, CaptionGesture::Idle));
        }
        assert_eq!(app.style, Style::default());
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((point.0 + 48., point.1 - 54.));
        ctx.frame(&mut screen, &mut app);
        assert!((app.style.x - 0.6).abs() < 0.001);
        let moved = app.style;
        app.blocked = true;
        ctx.frame(&mut screen, &mut app);
        app.blocked = false;
        ctx.input.pointer = Some(point);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.style, moved);
        assert_eq!(app.clicks, 0);
        ctx.input.pointer = Some((30., 30.));
        (ctx.input.pressed, ctx.input.down) = (true, true);
        ctx.frame(&mut screen, &mut app);
        (ctx.input.released, ctx.input.down) = (true, false);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.clicks, 1);
        Ok(())
    }

    #[test]
    fn letterbox_uses_logical_window_coordinates() {
        let bounds = Rect::new(20., 40., 640., 480.);
        let wide = fit(bounds, Some(VideoSize::new(1920, 1080)));
        assert_eq!((wide.x, wide.y, wide.w, wide.h), (20., 100., 640., 360.));
        let tall = fit(bounds, Some(VideoSize::new(720, 1280)));
        assert_eq!((tall.x, tall.y, tall.w, tall.h), (205., 40., 270., 480.));
    }
}
