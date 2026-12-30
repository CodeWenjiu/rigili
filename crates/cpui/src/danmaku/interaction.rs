use cpui::{Color, Font, IconName, Rect, Response, Theme, Ui};

use super::{Item, Renderer, Scene};
use crate::{feed::format_count, timed::Timed};

const LIKE_GAP: f32 = 6.;
const LIKE_FONT: f32 = 12.;
const LIKE_SPACING: f32 = 4.;

#[derive(Clone, Copy)]
pub(super) struct Hit {
    pub(super) uid: u64,
    time: f64,
    rect: Rect,
}

impl Item {
    pub(super) fn hit(&self, x: f32, width: f32, time: f64) -> Hit {
        Hit {
            uid: self.uid,
            time,
            rect: Rect::new(
                x,
                self.top,
                width,
                self.font_size * super::raster::LINE_HEIGHT,
            ),
        }
    }
}

fn near(rect: Rect, (x, y): (f32, f32)) -> bool {
    x >= rect.x - 4. && x <= rect.right() + 4. && y >= rect.y - 2. && y <= rect.bottom() + 2.
}

fn like_bounds(text: Rect, pane: Rect, count_width: f32) -> Rect {
    // CPUI's small link button adds a font-sized icon + 2, a gap and 2px padding per side.
    let width = count_width.ceil() + (LIKE_FONT + 2.) + LIKE_SPACING * 0.75 + 4.;
    let rightmost = (pane.w - width).max(0.);
    let x = if text.right() + LIKE_GAP <= rightmost {
        text.right() + LIKE_GAP
    } else if text.x >= width + LIKE_GAP {
        text.x - LIKE_GAP - width
    } else {
        rightmost
    };
    Rect::new(x, text.y, width, text.h)
}

impl Renderer {
    fn hit(&self, point: (f32, f32)) -> Option<Hit> {
        let state = self
            .worker
            .signal
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state
            .presented
            .iter()
            .rev()
            .copied()
            .find(|hit| near(hit.rect, point))
    }
}

impl Scene {
    pub(crate) fn pinned(&self) -> bool {
        self.pin.is_some()
    }

    fn software_hit(&self, width: f32, point: (f32, f32)) -> Option<Hit> {
        self.active.iter().rev().find_map(|item| {
            let x = item.x(width, item.width, self.seconds);
            let hit = item.hit(x, item.width, self.seconds);
            (item.pinned_at.is_none() && near(hit.rect, point)).then_some(hit)
        })
    }

    fn set_pin(&mut self, next: Option<Hit>) -> bool {
        if self.pin.map(|p| p.uid) == next.map(|p| p.uid) {
            return false;
        }
        if let Some(old) = self.pin.take()
            && let Some(item) = self.active.iter_mut().find(|item| item.uid == old.uid)
            && let Some(frozen) = item.pinned_at.take()
        {
            item.start += (self.seconds - frozen).max(0.);
        }
        if let Some(hit) = next
            && let Some(item) = self.active.iter_mut().find(|item| item.uid == hit.uid)
        {
            item.pinned_at = Some(hit.time);
            self.pin = Some(hit);
        }
        self.revision = self.revision.wrapping_add(1);
        true
    }

    pub(crate) fn interact(
        &mut self,
        ui: &mut Ui<'_>,
        video: &Response,
        enabled: bool,
        renderer: Option<&Renderer>,
    ) -> bool {
        let pointer = ui.pointer();
        let moved = self.pointer != pointer;
        self.pointer = pointer;
        let pane = video.rect();
        let Some((x, y)) = pointer.filter(|_| enabled && !ui.input().cancel) else {
            return self.set_pin(None);
        };
        let point = (x - pane.x, y - pane.y);
        let input = ui.input();
        if self.pin.is_some_and(|pin| {
            (pane.contains(x, y)
                && (near(pin.rect, point) || self.like_bounds.is_some_and(|r| near(r, point))))
                || (!input.pressed && (input.down || input.released || !moved))
        }) {
            return false;
        }
        let hit = if moved && video.hovered() && (!input.down || input.pressed) {
            match renderer {
                Some(renderer) => renderer.hit(point),
                None => self.software_hit(pane.w, point),
            }
        } else {
            None
        };
        self.set_pin(hit)
    }

    pub(crate) fn pinned_ui(
        &mut self,
        ui: &mut Ui<'_>,
        pane: Rect,
        timed: &Timed,
    ) -> Option<(u64, u32)> {
        self.like_bounds = None;
        let pin = self.pin?;
        let item = self.active.iter().find(|item| item.uid == pin.uid)?;
        let rect = pin.rect;
        let theme = ui.theme();
        let scale = theme.text_scale;
        ui.key(("pinned-danmaku", item.uid), |ui| {
            // CPUI owns the selection highlight. The original strip stays in its renderer.
            ui.row()
                .absolute()
                .left(rect.x)
                .top(rect.y)
                .size(item.width.max(rect.w).ceil() + 2., rect.h)
                .children(|ui| {
                    ui.text(item.text.as_ref())
                        .text_size(item.font_size / scale)
                        .line_height(rect.h / scale)
                        .text_color(Color::hex(0).alpha(0.))
                        .w_fill()
                        .truncate()
                        .selectable();
                });
            if item.id == 0 {
                return None;
            }
            let (count, liked, pending) = timed.reaction(item.id, item.likes);
            let label = format_count(u64::from(count));
            let count_width = ui.font_system().measure(Font::ui(LIKE_FONT), &label);
            let button = like_bounds(rect, pane, count_width);
            self.like_bounds = Some(button);
            ui.row()
                .absolute()
                .left(button.x)
                .top(button.y)
                .size(button.w, button.h)
                .items_center()
                .children(|ui| {
                    let button_theme = Theme {
                        accent: if liked {
                            theme.accent
                        } else {
                            Color::hex(0xffffff)
                        },
                        accent_hover: if liked {
                            theme.accent_hover
                        } else {
                            theme.accent
                        },
                        spacing: LIKE_SPACING,
                        control_height_sm: button.h,
                        font_size_sm: LIKE_FONT,
                        ..theme
                    };
                    ui.with_theme(button_theme, |ui| {
                        ui.button(label)
                            .small()
                            .link()
                            .icon(IconName::ThumbsUp)
                            .w_fill()
                            .aria_label(if liked {
                                "取消赞弹幕"
                            } else {
                                "点赞弹幕"
                            })
                            .disabled(pending)
                            .clicked()
                            .then_some((item.id, item.likes))
                    })
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{danmaku::draw_items, preferences::Style};
    use rigili_bilibili::{Danmaku, DanmakuMode};

    fn message(id: u64, time: f64) -> Danmaku {
        Danmaku {
            id,
            time,
            mode: DanmakuMode::Scroll,
            text: "测试弹幕".into(),
            color: 0xffffff,
            font_size: 25,
            mid_hash: None,
            likes: 17,
        }
    }

    struct Probe {
        scene: Scene,
        timed: Timed,
        like: Option<(u64, u32)>,
        video_clicks: usize,
        enabled: bool,
    }

    impl Probe {
        fn new(messages: Vec<Danmaku>) -> Self {
            Self {
                scene: Scene::default(),
                timed: Timed::fixture(messages),
                like: None,
                video_clicks: 0,
                enabled: true,
            }
        }
    }

    impl cpui::App for Probe {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().fill().p(12).children(|ui| {
                ui.stack().fill().overflow_hidden().children(|ui| {
                    let video = ui
                        .custom_area(0, cpui::Sizing::FILL, cpui::Sizing::FILL)
                        .track_pointer()
                        .response();
                    let pane = video.rect();
                    self.scene
                        .update(pane, &Style::default(), &self.timed, ui.font_system());
                    self.scene.interact(ui, &video, self.enabled, None);
                    if let Some(like) = self.scene.pinned_ui(ui, pane, &self.timed) {
                        self.like = Some(like);
                    }
                    self.video_clicks += usize::from(video.clicked());
                });
            });
        }
    }

    #[test]
    fn like_button_hugs_the_strip_and_switches_sides_only_when_needed() -> anyhow::Result<()> {
        for (likes, on_right) in [(0, true), (12_345_678, false)] {
            let mut msg = message(91, 0.);
            msg.likes = likes;
            let mut app = Probe::new(vec![msg]);
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(664., 384., 1.)?;
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let item = &app.scene.active[0];
            let space = 45.;
            app.scene.seconds =
                item.duration * f64::from((item.width + space) / (640. + item.width));
            ctx.input.pointer = Some((12. + 640. - space - 10., 23.));
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let text = app.scene.pin.ok_or_else(|| anyhow::anyhow!("no pin"))?.rect;
            let button = ctx
                .accessibility()
                .nodes
                .into_iter()
                .find(|(_, n)| n.label() == Some("点赞弹幕"))
                .and_then(|(_, n)| n.bounds())
                .ok_or_else(|| anyhow::anyhow!("missing like button"))?;
            let (edge, gap, direction) = if on_right {
                (text.right(), button.x0 as f32 - 12. - text.right(), 1.)
            } else {
                (text.x, 12. + text.x - button.x1 as f32, -1.)
            };
            assert!((gap - LIKE_GAP).abs() < 1.);
            assert!((button.y0 as f32 - 12. - text.y).abs() < 1.);
            ctx.input.pointer = Some((12. + edge + direction * LIKE_GAP * 0.5, 23.));
            ctx.frame(&mut screen, &mut app);
            assert!(app.scene.pinned());
            crate::tests::click_label(&mut ctx, &mut screen, &mut app, "点赞弹幕")?;
            assert_eq!(app.like, Some((91, likes)));
            assert_eq!(app.video_clicks, 0);
        }
        Ok(())
    }

    #[test]
    fn full_width_strip_keeps_the_like_button_on_the_same_line() {
        let pane = Rect::new(12., 12., 640., 360.);
        let text = Rect::new(-20., 35., 720., 22.);
        let button = like_bounds(text, pane, 15.);
        assert_eq!(button.right(), pane.w);
        assert_eq!(button.y, text.y);
        assert_eq!(button.h, text.h);
    }

    #[test]
    fn hover_promotes_only_one_strip_and_resumes_at_the_same_position() -> anyhow::Result<()> {
        let mut app = Probe::new(vec![message(91, 0.), message(92, 0.)]);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(664., 384., 1.)?;
        ctx.input.pointer = Some((332., 23.));
        ctx.frame(&mut screen, &mut app);
        app.scene.seconds = 4.;
        ctx.frame(&mut screen, &mut app);
        assert!(
            !app.scene.pinned(),
            "passive pointer must not catch passing strips"
        );
        ctx.input.pointer = Some((331., 23.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.scene
                .active
                .iter()
                .filter(|i| i.pinned_at.is_some())
                .count(),
            1
        );
        let x = app
            .scene
            .pin
            .ok_or_else(|| anyhow::anyhow!("no pin"))?
            .rect
            .x;
        let mut draws = Vec::new();
        draw_items(&app.scene.active, 0.4, |item, alpha| {
            draws.push((item.id, alpha));
        });
        assert_eq!(draws, [(92, 0.4), (91, 1.)]);
        app.scene.seconds = 12.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.scene.active.len(), 1);
        let frozen = &app.scene.active[0];
        assert_eq!(frozen.x(640., frozen.width, 12.), x);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| { matches!(n.label(), Some("复制弹幕" | "复制")) })
        );
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "点赞弹幕")?;
        assert_eq!(app.like, Some((91, 17)));
        assert_eq!(app.video_clicks, 0);
        ctx.input.pointer = Some((24., 220.));
        ctx.frame(&mut screen, &mut app);
        assert!(!app.scene.pinned());
        let item = &app.scene.active[0];
        assert!((item.x(640., item.width, 12.) - x).abs() < 0.01);
        app.scene.seconds = 15.99;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scene.visible());
        app.scene.seconds = 16.;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.scene.visible());
        Ok(())
    }

    #[test]
    fn dragging_a_selection_keeps_the_strip_pinned_and_a_seek_releases_it() -> anyhow::Result<()> {
        let mut app = Probe::new(vec![message(5, 0.)]);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(664., 384., 1.)?;
        app.scene.seconds = 4.;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((332., 23.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let rect = app.scene.pin.ok_or_else(|| anyhow::anyhow!("no pin"))?.rect;
        ctx.input.pointer = Some((12. + rect.x + rect.w * 0.5, 23.));
        (ctx.input.down, ctx.input.pressed) = (true, true);
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((490., 130.));
        ctx.frame(&mut screen, &mut app);
        assert!(app.scene.pinned());
        (ctx.input.down, ctx.input.released) = (false, true);
        ctx.frame(&mut screen, &mut app);
        ctx.input.keys.push(cpui::Key::Copy);
        let output = ctx.frame(&mut screen, &mut app);
        assert_eq!(output.clipboard.as_deref(), Some("弹幕"));
        assert_eq!(app.video_clicks, 0);
        app.scene.advance(
            &rigili_player::PlayerStatus {
                seek_id: 1,
                time_pos: 30.,
                ..Default::default()
            },
            std::time::Instant::now(),
        );
        ctx.frame(&mut screen, &mut app);
        assert!(!app.scene.pinned() && !app.scene.visible());
        Ok(())
    }

    #[test]
    fn live_strip_has_no_like_action_and_focus_loss_releases_it() -> anyhow::Result<()> {
        let mut app = Probe::new(vec![message(0, 0.)]);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(664., 384., 1.)?;
        app.scene.seconds = 4.;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let before = screen.snapshot().pixels.clone();
        ctx.input.pointer = Some((332., 23.));
        ctx.frame(&mut screen, &mut app);
        assert!(app.scene.pinned());
        assert!(
            before == screen.snapshot().pixels,
            "selection layer must be transparent"
        );
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("点赞弹幕"))
        );
        app.enabled = false;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.scene.pinned());
        Ok(())
    }

    #[test]
    fn pinned_lane_stays_reserved_only_for_the_same_group_until_release() -> anyhow::Result<()> {
        let fixed = Danmaku {
            mode: DanmakuMode::Top,
            ..message(4, 8.)
        };
        let mut app = Probe::new(vec![message(1, 0.), message(2, 5.), fixed, message(3, 10.)]);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(664., 54., 1.)?;
        app.scene.seconds = 4.;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        ctx.input.pointer = Some((332., 23.));
        ctx.frame(&mut screen, &mut app);
        app.scene.seconds = 9.;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scene.pinned());
        assert_eq!(app.scene.active.len(), 2);
        assert_eq!(app.scene.active[1].id, 4);
        ctx.input.pointer = None;
        ctx.frame(&mut screen, &mut app);
        app.scene.seconds = 10.;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(
            app.scene
                .active
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            [1, 4, 3]
        );
        Ok(())
    }

    #[test]
    fn a_dense_burst_cannot_evict_an_admitted_strip() -> anyhow::Result<()> {
        let messages = std::iter::once(message(1, 0.))
            .chain((2..=502).map(|id| message(id, 0.1)))
            .collect();
        let mut app = Probe::new(messages);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(664., 54., 1.)?;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        for seconds in [0.2, 4., 7.99] {
            app.scene.seconds = seconds;
            ctx.frame(&mut screen, &mut app);
            assert_eq!(app.scene.active.len(), 1);
            assert_eq!(app.scene.active[0].id, 1);
        }
        app.scene.seconds = 8.;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.scene.visible());
        Ok(())
    }
}
