use std::{
    cell::Cell,
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{Color, Font, Frame, Key, Rect, Shortcut, Sizing, Ui};

use rigili_player::{PlaybackPhase, Player, PlayerStatus, VideoFrame, VideoSize};

use crate::{cursor::Cursor, danmaku, preferences::Style, surface::Surface, timed::Timed};

pub(crate) const PAINT_TAG: u32 = 1;

pub(crate) struct VideoResponse {
    pub(crate) fullscreen: bool,
    pub(crate) toggle_playback: bool,
    pub(crate) like: Option<(u64, u32)>,
}

#[derive(Default)]
pub(crate) struct Video {
    surface: Option<Surface>,
    cursor: Option<Cursor>,
    window: Option<cpui::Window>,
    attached: bool,
    frame: Option<VideoFrame>,
    size: Option<VideoSize>,
    revision: u64,
    danmaku: danmaku::Scene,
    hold: Option<Hold>,
    caption: Cell<Option<CaptionLayout>>,
    gesture: CaptionGesture,
    caption_text: Option<Box<str>>,
    cpu_danmaku: Option<danmaku::CpuBands>,
    style: Style,
    damage: Vec<Rect>,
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
        if self.window.is_some_and(|window| window != ui.window()) {
            self.detach(player);
            self.surface = None;
            self.cursor = None;
        }
        if self.attached {
            return;
        }
        self.window = Some(ui.window());
        self.attached = true;
        let waker = ui.waker();
        player.set_frame_wake(Arc::new(move || waker.wake()));
        if self.surface.is_none() {
            self.surface = Surface::new(ui, &mut self.cursor).ok();
        }
        if let Some(surface) = &self.surface {
            surface.bind(player);
        }
        player.redraw();
    }

    pub(crate) fn has_frame(&self) -> bool {
        self.frame.is_some() || self.surface.as_ref().is_some_and(Surface::has_frame)
    }

    pub(crate) fn accelerating(&self) -> bool {
        self.hold.as_ref().is_some_and(|hold| hold.active)
    }

    pub(crate) fn dragging_caption(&self) -> bool {
        matches!(self.gesture, CaptionGesture::Drag { .. })
    }

    pub(crate) fn update_cursor(&mut self, ui: &mut Ui<'_>, idle: bool) {
        if let Some(cursor) = &mut self.cursor {
            cursor.update(ui, idle && !self.danmaku.pinned());
        }
    }

    pub(crate) fn like_down(&self) -> bool {
        self.surface.as_ref().is_some_and(Surface::like_down)
    }

    pub(crate) fn detach(&mut self, player: &Player) {
        if self.frame.is_some()
            || self.caption_text.is_some()
            || self.cpu_danmaku.is_some()
            || self
                .surface
                .as_ref()
                .is_some_and(|s| s.has_frame() && !s.has_backdrop())
        {
            self.revision = self.revision.wrapping_add(1);
        }
        if let Some(hold) = self.hold.take()
            && hold.active
        {
            player.set_speed(hold.previous);
        }
        self.caption.set(None);
        self.gesture.cancel();
        if let Some(cursor) = &mut self.cursor {
            cursor.restore();
        }
        player.clear_frame_wake();
        self.attached = false;
        if let Some(surface) = &mut self.surface {
            surface.detach(player);
        }
        self.frame = None;
        self.size = None;
        self.danmaku = danmaku::Scene::default();
        self.cpu_danmaku = None;
        self.damage.clear();
        self.caption_text = None;
    }

    pub(crate) fn idle(&self, ui: &mut Ui<'_>) {
        Self::input(ui);
        self.pane(ui);
    }

    fn input(ui: &mut Ui<'_>) -> cpui::Response {
        ui.canvas(Sizing::FILL, Sizing::FILL)
            .track_pointer()
            .paint(|_| {})
    }

    fn pane(&self, ui: &mut Ui<'_>) {
        ui.custom_area(PAINT_TAG, Sizing::FILL, Sizing::FILL)
            .revision(self.revision)
            .damage(&self.damage)
            .pointer_events_none();
    }

    fn update_caption(
        &mut self,
        pane: Rect,
        text: Option<&str>,
        style: &Style,
        fonts: &cpui::FontSystem,
    ) {
        let changed = self.caption_text.as_deref() != text;
        if !changed && self.style.x == style.x && self.style.y == style.y {
            return;
        }
        let area = fit(pane, self.size);
        let metrics = fonts.metrics(Font::ui(CAPTION_SIZE));
        for (caption, style) in [(self.caption_text.as_deref(), &self.style), (text, style)] {
            if let Some(caption) = caption {
                let lines = caption.lines().take(3).count();
                let (_, top) = caption_origin(area, 0., lines, style.x, style.y);
                let y = top + BASELINE - metrics.ascent - CAPTION_SIZE - 1.;
                let bottom = top
                    + (lines as f32 - 1.) * LINE_HEIGHT
                    + BASELINE
                    + metrics.descent
                    + CAPTION_SIZE
                    + 1.;
                self.damage
                    .push(Rect::new(area.x - pane.x, y - pane.y, area.w, bottom - y));
            }
        }
        if changed {
            self.caption_text = text.map(Into::into);
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        player: &Player,
        status: &PlayerStatus,
        timed: &Timed,
        style: &mut Style,
        interactive: bool,
    ) -> VideoResponse {
        self.attach(ui, player);
        let seconds = status.time_pos;
        let enabled = timed.danmaku
            && style.opacity > 0.
            && seconds.is_finite()
            && status.video_size.is_some()
            && match status.phase {
                PlaybackPhase::Playing | PlaybackPhase::Buffering => true,
                PlaybackPhase::Ended => !timed.is_live() && status.error.is_none(),
                _ => false,
            };
        self.damage.clear();
        let scroll_time = self.cpu_danmaku.and_then(|_| self.danmaku.scroll_time());
        if enabled {
            self.danmaku.advance(status, Instant::now());
        } else {
            self.danmaku = danmaku::Scene::default();
        }
        let caption = timed.caption(seconds);
        if self.size != status.video_size {
            self.revision = self.revision.wrapping_add(1);
        }
        self.size = status.video_size;
        if self.surface.is_none()
            && self.size.is_some()
            && let Some(frame) = player.take_frame()
        {
            self.frame = Some(frame);
            self.revision = self.revision.wrapping_add(1);
        }
        // Resolve input before submitting damage so dragging and pinning affect this frame.
        let response = Self::input(ui);
        let pane = response.rect();
        let area = fit(pane, self.size);
        let scale = ui.scale_factor();
        let mapped = pane.w > 0. && pane.h > 0.;
        let changed =
            enabled && mapped && self.danmaku.update(pane, style, timed, ui.font_system());
        let visible = mapped && self.danmaku.visible();
        let native = self
            .surface
            .as_mut()
            .is_some_and(|s| s.prepare_danmaku(visible));
        if !mapped || self.size.is_none() || caption.is_none() {
            self.caption.set(None);
        }
        let enabled_input = interactive && ui.window_focused();
        let layout = self.caption.get().filter(|layout| layout.matches(area));
        let video_input = self
            .gesture
            .video_input(ui, &response, enabled_input, layout, style);
        let over_caption = layout.zip(ui.pointer()).is_some_and(|(c, p)| c.hit(p));
        let renderer = self
            .surface
            .as_ref()
            .filter(|_| native)
            .and_then(Surface::danmaku_renderer);
        let pin_changed = self.danmaku.interact(
            ui,
            &response,
            visible && video_input && !over_caption,
            renderer,
        );
        let video_input = video_input && !self.danmaku.pinned() && !pin_changed;
        let cpu_danmaku = visible && !native;
        if self.cpu_danmaku.is_some() != cpu_danmaku
            || (cpu_danmaku && (changed || pin_changed || self.style.opacity != style.opacity))
        {
            let old = self.cpu_danmaku;
            self.cpu_danmaku = cpu_danmaku.then(|| self.danmaku.cpu_bands(ui.font_system()));
            for bands in [old, self.cpu_danmaku].into_iter().flatten() {
                self.damage.extend(bands.rects());
            }
        } else if let Some(bands) = self.cpu_danmaku
            && scroll_time != self.danmaku.scroll_time()
        {
            self.damage.extend(bands.scrolling);
        }
        self.update_caption(pane, caption, style, ui.font_system());
        self.style = *style;
        if cpu_danmaku && self.danmaku.animating() {
            ui.request_repaint();
        }
        if mapped {
            player.set_viewport(VideoSize::new(
                (pane.w * scale).round() as u32,
                (pane.h * scale).round() as u32,
            ));
        } else {
            ui.request_repaint();
        }
        if let Some(surface) = &mut self.surface {
            let covered = surface.covers(pane);
            let had_frame = surface.has_frame();
            if surface.present(player, pane).is_err() {
                self.surface = None;
                self.revision = self.revision.wrapping_add(1);
                ui.request_repaint();
            } else {
                if surface.covers(pane) != covered || surface.has_frame() != had_frame {
                    self.revision = self.revision.wrapping_add(1);
                    ui.request_repaint();
                }
                surface.sync_danmaku(
                    (native && enabled && mapped).then_some(&self.danmaku),
                    scale,
                    style,
                );
            }
        }
        self.pane(ui);
        let like = self.danmaku.pinned_ui(ui, pane, timed);
        let pressed = interactive
            && !timed.is_live()
            && ui.shortcut_pressed(Shortcut::new(Key::Right))
            && status.duration > 0.;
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
        } else {
            50
        };
        ui.request_repaint_after(Duration::from_millis(delay));
        VideoResponse {
            fullscreen: video_input && response.double_clicked(),
            toggle_playback: video_input && response.clicked() && !response.double_clicked(),
            like,
        }
    }

    pub(crate) fn paint(&self, frame: &mut Frame<'_>, rect: Rect) {
        let style = &self.style;
        self.caption.set(None);
        let black = Color::hex(0);
        if self.size.is_none() || !self.has_frame() {
            if !self.surface.as_ref().is_some_and(|s| s.covers(rect)) {
                frame.rect(rect, black);
            }
            return;
        }
        let area = fit(rect, self.size);
        if let Some(pixels) = &self.frame {
            let video = frame.covered(area, 0.);
            frame.rect_except(rect, 0., black, video);
            frame.pixels_scaled(area, pixels.width, pixels.height, &pixels.data, area);
        }
        if self.cpu_danmaku.is_some() {
            self.danmaku.paint(frame, rect, style);
        }
        if let Some(caption) = self.caption_text.as_deref() {
            self.caption
                .set(CaptionLayout::paint(frame, area, caption, style));
        }
    }
}

const CAPTION_SIZE: f32 = 21.;
const BASELINE: f32 = 22.;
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
        let font = Font::ui(CAPTION_SIZE);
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
                (row.x, row.y + BASELINE),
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
    use rigili_bilibili::{Danmaku, DanmakuMode, SubtitleFile, SubtitleLine};

    struct OverlayProbe {
        video: Video,
        player: Player,
        status: PlayerStatus,
        timed: Timed,
        style: Style,
        painted: u32,
    }

    impl OverlayProbe {
        fn new() -> Self {
            let messages = [
                DanmakuMode::Scroll,
                DanmakuMode::Reverse,
                DanmakuMode::Bottom,
            ];
            let timed = Timed::fixture(messages.map(|mode| Danmaku {
                mode,
                time: 0.,
                id: 1,
                font_size: 25,
                color: 0xffcc33,
                likes: 0,
                mid_hash: None,
                text: "测试弹幕 Test".into(),
            }))
            .with_subtitles(SubtitleFile {
                body: vec![
                    SubtitleLine {
                        from: 1.,
                        to: 2.,
                        content: "第一行\n字幕 Test\n第三行".into(),
                    },
                    SubtitleLine {
                        from: 2.,
                        to: 3.,
                        content: "短字幕".into(),
                    },
                ],
            });
            Self {
                video: Video {
                    frame: Some(VideoFrame {
                        width: 2,
                        height: 2,
                        data: [64, 96, 128, 255].repeat(4).into(),
                    }),
                    ..Video::default()
                },
                player: Player::new_software(),
                status: PlayerStatus {
                    phase: PlaybackPhase::Ended,
                    video_size: Some(VideoSize::new(16, 9)),
                    ..Default::default()
                },
                timed,
                style: Style::default(),
                painted: 0,
            }
        }
    }

    impl cpui::App for OverlayProbe {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.stack().fill().children(|ui| {
                self.video.ui(
                    ui,
                    &self.player,
                    &self.status,
                    &self.timed,
                    &mut self.style,
                    true,
                );
            });
        }

        fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
            let damage = frame.damage_rect();
            self.painted += damage.width * damage.height;
            self.video.paint(frame, rect);
        }
    }

    #[test]
    fn overlay_damage_matches_full_repaints_across_three_buffers() -> anyhow::Result<()> {
        let (mut app, mut reference) = (OverlayProbe::new(), OverlayProbe::new());
        let (mut ctx, mut full) = (
            cpui::Context::new(crate::theme()),
            cpui::Context::new(crate::theme()),
        );
        let mut screen = cpui::Offscreen::new_transparent(640., 480., 1.75)?.with_buffers(3);
        let mut expected = cpui::Offscreen::new_transparent(640., 480., 1.75)?;
        for (step, seconds) in [
            0.5, 0.5, 1., 1.1, 1.2, 1.3, 2., 2., 2., 3., 3.1, 4.5, 5., 5.1, 8.1, 1.5, 1.6, 2.2,
            3.3, 3.3,
        ]
        .into_iter()
        .enumerate()
        {
            for probe in [&mut app, &mut reference] {
                probe.painted = 0;
                probe.status.time_pos = seconds;
                match step {
                    8 => probe.style.opacity = 0.5,
                    10 => probe.style.font_scale = 1.5,
                    12 => probe.status.video_size = Some(VideoSize::new(9, 16)),
                    15 => probe.status.seek_id += 1,
                    16 => probe.timed.danmaku = false,
                    _ => {}
                }
            }
            for context in [&mut ctx, &mut full] {
                let input = &mut context.input;
                match step {
                    6 => {
                        input.pointer = Some((320., 358.));
                        (input.pressed, input.down) = (true, true);
                    }
                    7 => input.pointer = Some((80., 100.)),
                    8 => (input.released, input.down) = (true, false),
                    11 => input.pointer = Some((280., 16.)),
                    12 => input.pointer = None,
                    _ => {}
                }
            }
            ctx.frame(&mut screen, &mut app);
            expected.invalidate();
            full.frame(&mut expected, &mut reference);
            let actual = screen.snapshot();
            let target = expected.snapshot();
            let diff = actual
                .pixels
                .iter()
                .zip(&target.pixels)
                .position(|(a, b)| a != b);
            assert_eq!(diff, None, "step {step}");
            if matches!(step, 5 | 17 | 18) {
                assert!(
                    app.painted > 0 && app.painted < reference.painted / 2,
                    "step {step}, painted {}",
                    app.painted
                );
            }
            if step == 7 {
                assert!(app.video.dragging_caption() && app.style.y < 0.2);
            }
            assert_eq!(app.video.danmaku.pinned(), step == 11, "step {step}");
            if step == 19 {
                assert_eq!(app.painted, 0);
            }
        }
        Ok(())
    }

    #[test]
    fn switching_players_clears_the_old_frame_and_reconnects_offscreen() -> anyhow::Result<()> {
        struct Probe {
            video: Video,
            player: Player,
        }
        impl cpui::App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.video.attach(ui, &self.player);
                ui.custom_area(PAINT_TAG, Sizing::FILL, Sizing::FILL)
                    .revision(self.video.revision)
                    .response();
            }

            fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
                self.video.paint(frame, rect);
            }
        }
        let mut app = Probe {
            video: Video {
                size: Some(VideoSize::new(2, 2)),
                frame: Some(VideoFrame {
                    width: 2,
                    height: 2,
                    data: [64, 64, 64, 255].repeat(4).into(),
                }),
                caption_text: Some("上一条字幕".into()),
                ..Video::default()
            },
            player: Player::new_software(),
        };
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(160., 160., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert!(app.video.attached && app.video.has_frame());
        assert_eq!(screen.snapshot().pixels[0] & 0xffffff, 0x404040);
        app.video.detach(&app.player);
        assert!(!app.video.attached && !app.video.has_frame());
        assert!(app.video.caption_text.is_none() && app.video.caption.get().is_none());
        app.player = Player::new_software();
        ctx.frame(&mut screen, &mut app);
        assert!(app.video.attached && app.video.surface.is_none());
        assert!(screen.snapshot().pixels.iter().all(|p| p & 0xffffff == 0));
        Ok(())
    }

    #[test]
    fn short_press_seeks_hold_restores_and_focus_loss_cancels() {
        let mut video = Video::default();
        let start = Instant::now();
        let mut key = |ms, press, down, focus| {
            let effect = right_key(
                &mut video.hold,
                start + Duration::from_millis(ms),
                press,
                down,
                focus,
                1.5,
            );
            (effect, video.accelerating())
        };
        assert_eq!(key(0, true, true, true), (None, false));
        assert_eq!(key(90, false, false, true), (Some(Effect::Seek), false));
        assert_eq!(key(100, true, true, true), (None, false));
        assert_eq!(key(349, true, true, true), (None, false));
        assert_eq!(key(350, false, true, true), (Some(Effect::Speed(4.)), true));
        assert_eq!(key(380, true, true, true), (None, true));
        assert_eq!(
            key(420, false, false, true),
            (Some(Effect::Speed(1.5)), false)
        );
        assert_eq!(key(500, true, true, true), (None, false));
        assert_eq!(key(510, false, false, false), (None, false));
        assert_eq!(key(600, true, true, true), (None, false));
        assert_eq!(key(850, false, true, true), (Some(Effect::Speed(4.)), true));
        assert_eq!(
            key(860, false, true, false),
            (Some(Effect::Speed(1.5)), false)
        );
    }

    #[test]
    fn danmaku_paints_in_both_pairs_of_black_bars() -> anyhow::Result<()> {
        struct Probe {
            video: Video,
            timed: Timed,
        }

        impl cpui::App for Probe {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let area = ui
                    .custom_area(PAINT_TAG, Sizing::FILL, Sizing::FILL)
                    .response()
                    .rect();
                self.video.danmaku.advance(
                    &PlayerStatus {
                        paused: true,
                        time_pos: 1.,
                        ..Default::default()
                    },
                    Instant::now(),
                );
                self.video
                    .danmaku
                    .update(area, &Style::default(), &self.timed, ui.font_system());
            }

            fn paint(&mut self, _: u32, frame: &mut Frame<'_>, rect: Rect) {
                self.video.paint(frame, rect);
            }
        }

        let message = |mode| Danmaku {
            mode,
            time: 0.,
            id: 1,
            font_size: 25,
            color: 0xffffff,
            likes: 0,
            mid_hash: None,
            text: "TEST".into(),
        };
        for landscape in [true, false] {
            let (size, modes) = if landscape {
                (
                    VideoSize::new(16, 9),
                    [DanmakuMode::Top, DanmakuMode::Bottom],
                )
            } else {
                (
                    VideoSize::new(9, 16),
                    [DanmakuMode::Scroll, DanmakuMode::Reverse],
                )
            };
            let mut probe = Probe {
                video: Video {
                    size: Some(size),
                    cpu_danmaku: Some(danmaku::CpuBands::default()),
                    frame: Some(VideoFrame {
                        width: 2,
                        height: 2,
                        data: [64, 64, 64, 255].repeat(4).into(),
                    }),
                    ..Video::default()
                },
                timed: Timed::fixture(modes.map(message)),
            };
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(640., 480., 1.)?;
            ctx.frame(&mut screen, &mut probe);
            ctx.frame(&mut screen, &mut probe);
            let image = screen.snapshot();
            let mut bars = [0; 2];
            for (i, pixel) in image.pixels.iter().enumerate() {
                let (x, y) = (i % 640, i / 640);
                let (pos, begin, end) = if landscape {
                    (y, 60, 420)
                } else {
                    (x, 185, 455)
                };
                if (pos < begin || pos >= end) && pixel & 0xffffff > 0x808080 {
                    bars[usize::from(pos >= end)] += 1;
                }
            }
            assert!(bars.iter().all(|&count| count > 10), "{size:?}: {bars:?}");
            assert_eq!(image.pixels[0] & 0xffffff, 0);
            assert_eq!(image.pixels[240 * 640 + 320] & 0xffffff, 0x404040);
        }
        Ok(())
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
