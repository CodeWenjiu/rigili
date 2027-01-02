use std::{sync::Arc, time::Duration};

use cpui::{Align, Bitmap, Place, Rect, Side, Sizing, Ui};
use rigili_bilibili::{Chapter, Client, VideoShot, VideoShotFrame};
use rigili_player::PlayerStatus;

use super::clock;
use crate::{Covers, request::Resource, source::Source};

// CPUI maps the slider's endpoints to the centers of its 16px thumb.
const THUMB_RADIUS: f32 = 8.;
const SEEK_HEIGHT: f32 = 24.;

fn seek_time(rect: Rect, x: f32, duration: f64) -> f64 {
    let span = (rect.w - 2. * THUMB_RADIUS).max(1.);
    let offset = (x - rect.x - THUMB_RADIUS).clamp(0., span);
    f64::from(offset) * duration / f64::from(span)
}

fn buffered_fractions(status: &PlayerStatus) -> impl Iterator<Item = (f32, f32)> + '_ {
    let duration = status.duration;
    status.buffered.iter().filter_map(move |range| {
        if !duration.is_finite()
            || duration <= 0.
            || !range.start.is_finite()
            || !range.end.is_finite()
        {
            return None;
        }
        let start = (range.start / duration).clamp(0., 1.) as f32;
        let end = (range.end / duration).clamp(0., 1.) as f32;
        (start < end).then_some((start, end))
    })
}

pub(super) fn mini(ui: &mut Ui<'_>, status: &PlayerStatus, chapters: &[Chapter]) {
    paint(ui, status, chapters, status.time_pos, true);
}

fn paint(ui: &mut Ui<'_>, status: &PlayerStatus, chapters: &[Chapter], time: f64, mini: bool) {
    let height = if mini { 2. } else { SEEK_HEIGHT };
    ui.canvas(Sizing::FILL, height)
        .pointer_events_none()
        .paint(|p| {
            let (width, _) = p.size();
            let inset = if mini { 0. } else { THUMB_RADIUS };
            let span = width - 2. * inset;
            if span <= 0. {
                return;
            }
            let played = (time / status.duration).clamp(0., 1.) as f32 * span;
            let thickness = if mini { height } else { 4. };
            let y = (height - thickness) / 2.;
            let theme = *p.theme();
            let buffered = theme.muted.mix(theme.foreground, 0.38);
            if mini
                && chapters
                    .first()
                    .is_some_and(|chapter| chapter.start < status.duration)
            {
                p.rect(
                    Rect::new(0., 0., width, height),
                    theme.muted.mix(theme.foreground, 0.13),
                );
            }
            for (start, end) in buffered_fractions(status) {
                let left = (start * span).max(played + inset);
                let right = end * span;
                if right > left {
                    p.rect(
                        Rect::new(inset + left, y, right - left, thickness),
                        buffered,
                    );
                }
            }
            if mini && played > 0. {
                p.rect(Rect::new(0., 0., played, height), theme.accent);
            }
            let gap = if mini { 2. } else { 3. };
            let track = if mini { height } else { 6. };
            let mut last = 0.;
            for boundary in chapters
                .iter()
                .flat_map(|chapter| [chapter.start, chapter.end])
            {
                let x = (boundary / status.duration) as f32 * span;
                if x >= span - gap {
                    break;
                }
                if x - last < gap * 2. || (!mini && (x - played).abs() < THUMB_RADIUS + gap / 2.) {
                    continue;
                }
                last = x;
                p.rect(
                    Rect::new(inset + x - gap / 2., (height - track) / 2., gap, track),
                    theme.background,
                );
            }
        });
}

fn chapter_title(chapters: &[Chapter], time: f64, duration: f64) -> Option<&str> {
    let at = time.min(duration.next_down());
    let chapter = chapters.get(chapters.partition_point(|chapter| chapter.end <= at))?;
    let title = chapter.title.trim();
    (chapter.start <= at && !title.is_empty()).then_some(title)
}

pub(super) fn storyboard<'a>(
    ui: &Ui<'_>,
    client: &Arc<Client>,
    covers: &mut Covers,
    source: &Source,
    shots: &'a mut Resource<u64, VideoShot>,
    time: f64,
) -> Option<(VideoShotFrame<'a>, Bitmap)> {
    if source.cid == 0 || source.bvid.is_empty() || source.live.is_some() {
        return None;
    }
    let frame = shots
        .load(ui, client, &source.cid, |client, cid| {
            let bvid = source.bvid.clone();
            async move { client.videoshot(&bvid, cid).await }
        })
        .value()?
        .frame_at(time)?;
    Some((frame, covers.storyboard(ui, frame)?))
}

fn preview(
    ui: &mut Ui<'_>,
    rect: Rect,
    x: f32,
    time: f64,
    title: Option<&str>,
    image: Option<(VideoShotFrame<'_>, Bitmap)>,
) {
    let width = title.map_or(80., |title| {
        let font = cpui::Font::ui(ui.theme().font_size_sm);
        (ui.font_system().measure(font, title).ceil() + 24.).clamp(80., 320.)
    });
    let image = image.and_then(|(frame, sheet)| {
        let max_height = (rect.y - if title.is_some() { 60. } else { 42. }).min(120.);
        let scale =
            ((rect.w - 16.).min(192.) / frame.width as f32).min(max_height / frame.height as f32);
        let w = (frame.width as f32 * scale).round();
        let h = (frame.height as f32 * scale).round();
        (w >= 1. && h >= 1.).then_some((frame, sheet, w, h))
    });
    let width = rect.w.min(
        image
            .as_ref()
            .map_or(width, |(_, _, w, _)| width.max(w + 16.)),
    );
    let left = (x - width / 2.).clamp(rect.x, rect.x + (rect.w - width));
    ui.overlay(Place::Anchored {
        anchor: Rect::new(left, rect.y, width, rect.h),
        side: Side::Top,
        align: Align::Start,
    })
    .w(width)
    .px(8)
    .py(4)
    .gap(2)
    .items_center()
    .rounded_md()
    .bg_surface()
    .bordered()
    .children(|ui| {
        if let Some((frame, sheet, w, h)) = image {
            let columns = frame.sprite_width / frame.width;
            let rows = frame.sprite_height / frame.height;
            let left = (frame.x / frame.width) as f32 * w;
            let top = (frame.y / frame.height) as f32 * h;
            ui.stack().size(w, h).overflow_hidden().children(|ui| {
                ui.image(&sheet)
                    .size(w * columns as f32, h * rows as f32)
                    .offset(-left, -top);
            });
        }
        if let Some(title) = title {
            ui.text(title)
                .text_sm()
                .w_fill()
                .truncate()
                .text_align(Align::Center);
        }
        ui.text(clock(time)).text_sm().font_semibold();
    });
    ui.request_repaint_after(Duration::from_millis(33));
}

pub(super) fn bar<'a>(
    ui: &mut Ui<'_>,
    status: &PlayerStatus,
    chapters: &[Chapter],
    scrub: &mut Option<f64>,
    image: impl FnOnce(&Ui<'_>, f64) -> Option<(VideoShotFrame<'a>, Bitmap)>,
) -> (Option<f64>, bool) {
    let mut time = scrub.unwrap_or(status.time_pos).clamp(0., status.duration);
    let slider = ui.stack().w_fill().min_w(0).h(SEEK_HEIGHT).children(|ui| {
        let theme = ui.theme();
        let response = ui.with_theme(
            cpui::Theme {
                muted: theme.muted.mix(theme.foreground, 0.13),
                ..theme
            },
            |ui| {
                ui.slider(&mut time, 0.0..=status.duration)
                    .w_fill()
                    .min_h(SEEK_HEIGHT)
                    .aria_label("播放进度")
                    .response()
            },
        );
        paint(ui, status, chapters, time, false);
        response
    });
    let pending = scrub.take();
    if ui.input().cancel {
        return (None, false);
    }
    let rect = slider.rect();
    let pointer = ui.pointer().map(|(x, _)| x);
    let position = pointer.map(|x| seek_time(rect, x, status.duration));
    let active = slider.hovered() || slider.pressed();
    if active
        && rect.w > 0.
        && let (Some(x), Some(at)) = (pointer, position)
    {
        let frame = image(ui, at.min(status.duration.next_down()));
        preview(
            ui,
            rect,
            x,
            at,
            chapter_title(chapters, at, status.duration),
            frame,
        );
    }
    let seek = if slider.released() {
        position.or(pending)
    } else if slider.pressed() {
        *scrub = Some(time);
        None
    } else {
        slider.changed().then_some(time)
    };
    (seek, active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rigili_player::BufferedRange;

    #[test]
    fn buffered_ranges_preserve_gaps_and_ignore_invalid_data() {
        let mut status = PlayerStatus {
            duration: 100.,
            buffered: vec![
                BufferedRange {
                    start: -3.,
                    end: 25.,
                },
                BufferedRange {
                    start: 40.,
                    end: 40.,
                },
                BufferedRange {
                    start: 60.,
                    end: 55.,
                },
                BufferedRange {
                    start: f64::NAN,
                    end: 70.,
                },
                BufferedRange {
                    start: 0.,
                    end: f64::INFINITY,
                },
                BufferedRange {
                    start: 75.,
                    end: 130.,
                },
                BufferedRange {
                    start: 125.,
                    end: 150.,
                },
            ],
            ..PlayerStatus::default()
        };
        assert_eq!(
            buffered_fractions(&status).collect::<Vec<_>>(),
            [(0., 0.25), (0.75, 1.)]
        );
        for duration in [0., -1., f64::INFINITY, f64::NAN] {
            status.duration = duration;
            assert_eq!(buffered_fractions(&status).next(), None);
        }
    }

    #[test]
    fn seek_preview_matches_thumb_centers_and_clamps_outside_drag() {
        let rect = Rect::new(50., 80., 216., 24.);
        for (x, seconds) in [
            (0., 0.),
            (58., 0.),
            (108., 900.),
            (158., 1800.),
            (258., 3600.),
            (500., 3600.),
        ] {
            assert_eq!(seek_time(rect, x, 3600.), seconds);
        }
    }

    #[test]
    fn fullscreen_mini_track_distinguishes_played_buffered_and_empty() -> anyhow::Result<()> {
        struct Mini(PlayerStatus, Vec<Chapter>);
        impl cpui::App for Mini {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.overlay(Place::Edge(cpui::Side::Bottom))
                    .w(200)
                    .gap(0)
                    .children(|ui| {
                        mini(ui, &self.0, &self.1);
                    });
            }
        }
        let mut app = Mini(
            PlayerStatus {
                duration: 100.,
                time_pos: 25.,
                buffered: vec![
                    BufferedRange {
                        start: 10.,
                        end: 50.,
                    },
                    BufferedRange {
                        start: 75.,
                        end: 90.,
                    },
                ],
                ..PlayerStatus::default()
            },
            Vec::new(),
        );
        let mut screen = cpui::Offscreen::new(300., 60., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let row = &screen.snapshot().pixels[59 * 300..];
        assert_ne!(row[30], row[70]);
        assert_ne!(row[70], row[120]);
        assert_eq!(row[70], row[160]);
        assert_eq!(row[120], row[250]);
        app.1 = chapters();
        ctx.frame(&mut screen, &mut app);
        let row = &screen.snapshot().pixels[59 * 300..];
        assert_ne!(row[60], row[70]);
        assert_ne!(row[140], row[130]);
        Ok(())
    }

    #[derive(Default)]
    struct Probe {
        chapters: Vec<Chapter>,
        scrub: Option<f64>,
        seeks: Vec<f64>,
        images: Option<Images>,
    }

    struct Images {
        source: Source,
        client: Arc<Client>,
        covers: Covers,
        shots: Resource<u64, VideoShot>,
    }

    impl cpui::App for Probe {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let status = PlayerStatus {
                duration: 100.,
                time_pos: 15.,
                ..PlayerStatus::default()
            };
            ui.column().fill().gap(0).children(|ui| {
                let space = ui.window_size().1 - 56.;
                ui.row().w_fill().h(space).children(|_| {});
                if let (Some(seek), _) =
                    bar(ui, &status, &self.chapters, &mut self.scrub, |ui, time| {
                        let images = self.images.as_mut()?;
                        storyboard(
                            ui,
                            &images.client,
                            &mut images.covers,
                            &images.source,
                            &mut images.shots,
                            time,
                        )
                    })
                {
                    self.seeks.push(seek);
                }
            });
        }
    }

    fn chapters() -> Vec<Chapter> {
        [
            (0., 30., "开场"),
            (40., 70., "镜头背后的故事"),
            (70., f64::INFINITY, "尾声"),
        ]
        .into_iter()
        .map(|(start, end, title)| Chapter {
            start,
            end,
            title: title.into(),
        })
        .collect()
    }

    #[test]
    fn hover_tracks_tiles_across_rows_and_sheets_without_seeking() -> anyhow::Result<()> {
        let shots = VideoShot {
            columns: 2,
            rows: 2,
            frame_width: 160,
            frame_height: 90,
            image: vec!["//i0.hdslb.com/a.jpg".into(), "//i0.hdslb.com/b.jpg".into()],
            index: vec![0., 20., 40., 60., 80.],
        };
        let mut covers = Covers::new()?;
        let colors = [0xe04444u32, 0x51b743, 0x4078de, 0xffd059, 0x39bfd4];
        for (index, url) in shots.image.iter().enumerate() {
            let pixels = image::RgbaImage::from_fn(320, 180, |x, y| {
                let tile = (x / 160 + 2 * (y / 90)) as usize;
                let [_, r, g, b] = colors[(index * 4 + tile).min(4)].to_be_bytes();
                image::Rgba([r, g, b, 255])
            });
            let sheet = Bitmap::from_rgba(320, 180, pixels.into_raw())
                .ok_or_else(|| anyhow::anyhow!("invalid fixture"))?;
            covers.seed_storyboard(url, sheet);
        }
        let mut app = Probe {
            chapters: chapters(),
            images: Some(Images {
                source: Source {
                    cid: 1,
                    bvid: "BV1".into(),
                    ..Default::default()
                },
                client: Arc::new(Client::with_data_dir(None)?),
                covers,
                shots: Resource::ready(1, shots),
            }),
            ..Default::default()
        };
        let mut screen = cpui::Offscreen::new(516., 260., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        for _ in 0..2 {
            ctx.frame(&mut screen, &mut app);
        }
        for (x, color) in [8., 158., 283., 358., 508.].into_iter().zip(colors) {
            ctx.input.pointer = Some((x, 216.));
            for _ in 0..2 {
                ctx.frame(&mut screen, &mut app);
            }
            let visible = &screen.snapshot().pixels[..204 * 516];
            let has_color = |rgb| visible.iter().any(|p| p & 0xffffff == rgb);
            assert!(has_color(color), "missing {color:x} at x={x}");
            assert!(
                !colors
                    .iter()
                    .any(|&other| other != color && has_color(other))
            );
            if x == 283. {
                let nodes = ctx.accessibility().nodes;
                for text in ["镜头背后的故事", "00:55"] {
                    assert!(nodes.iter().any(|(_, node)| node.value() == Some(text)));
                }
            }
        }
        assert!(app.seeks.is_empty());
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.pressed = false;
        ctx.input.pointer = Some((283., 216.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(
            screen
                .snapshot()
                .pixels
                .iter()
                .any(|p| p & 0xffffff == colors[2])
        );
        assert!(app.seeks.is_empty());
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.seeks, [55.]);
        if let Some(images) = &mut app.images {
            images.source = Source::default();
        }
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(
            !screen
                .snapshot()
                .pixels
                .iter()
                .any(|p| colors.contains(&(p & 0xffffff)))
        );
        Ok(())
    }

    #[test]
    fn chapter_titles_follow_intervals_and_stop_at_the_playable_end() {
        let mut chapters = chapters();
        assert_eq!(chapter_title(&[], 0., 100.), None);
        assert_eq!(chapter_title(&chapters, 0., 100.), Some("开场"));
        assert_eq!(chapter_title(&chapters, 30., 100.), None);
        assert_eq!(chapter_title(&chapters, 39.99, 100.), None);
        for time in [40., 69.99] {
            assert_eq!(chapter_title(&chapters, time, 100.), Some("镜头背后的故事"));
        }
        assert_eq!(chapter_title(&chapters, 70., 70.), Some("镜头背后的故事"));
        assert_eq!(chapter_title(&chapters, 70., 100.), Some("尾声"));
        assert_eq!(chapter_title(&chapters, 100., 100.), Some("尾声"));
        chapters[0].title = "  ".into();
        assert_eq!(chapter_title(&chapters, 15., 100.), None);
    }

    #[test]
    fn chapter_gaps_are_visual_only() -> anyhow::Result<()> {
        let mut app = Probe::default();
        let mut screen = cpui::Offscreen::new(516., 120., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        for _ in 0..2 {
            ctx.frame(&mut screen, &mut app);
        }
        let before = screen.snapshot().pixels.to_vec();
        app.chapters = chapters();
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let after = &screen.snapshot().pixels;
        assert_eq!(before[..64 * 516], after[..64 * 516]);
        let row = &after[76 * 516..];
        for x in [158, 208, 358] {
            assert_ne!(row[x - 4], row[x]);
            assert_ne!(row[x + 4], row[x]);
        }
        ctx.input.pointer = Some((283., 76.));
        for _ in 0..2 {
            ctx.frame(&mut screen, &mut app);
        }
        let nodes = ctx.accessibility().nodes;
        assert!(nodes.iter().any(|(_, node)| node.value() == Some("00:55")));
        assert!(
            nodes
                .iter()
                .any(|(_, node)| node.value() == Some("镜头背后的故事"))
        );
        assert!(
            !nodes
                .iter()
                .any(|(_, node)| node.role() == cpui::accesskit::Role::Button)
        );
        for x in [283., 353., 358., 363.] {
            ctx.input.pointer = Some((x, 76.));
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.frame(&mut screen, &mut app);
        }
        assert_eq!(app.seeks, [55., 69., 70., 71.]);
        Ok(())
    }

    #[test]
    fn hover_is_read_only_and_drag_commits_once_on_release() -> anyhow::Result<()> {
        let mut app = Probe::default();
        let mut screen = cpui::Offscreen::new(480., 120., 1.)?;
        let mut ctx = cpui::Context::new(crate::theme());
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        let before = screen.snapshot().pixels[..60 * 480].to_vec();
        ctx.input.pointer = Some((240., 76.));
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(
            before.as_slice() != &screen.snapshot().pixels[..60 * 480],
            "hover preview was not drawn above the track"
        );
        assert!(app.scrub.is_none() && app.seeks.is_empty());
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_some_and(|t| (t - 50.).abs() < 2.));
        ctx.input.pressed = false;
        ctx.input.pointer = Some((340., 76.));
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_some_and(|t| t > 70.));
        assert!(app.seeks.is_empty());
        ctx.input.down = false;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_none());
        assert_eq!(app.seeks.len(), 1);
        assert!((70.0..85.0).contains(&app.seeks[0]));
        ctx.input.pointer = Some((150., 76.));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.frame(&mut screen, &mut app);
        ctx.input.down = false;
        ctx.input.cancel = true;
        ctx.frame(&mut screen, &mut app);
        assert!(app.scrub.is_none());
        assert_eq!(app.seeks.len(), 1);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.seeks.len(), 2);
        assert!(app.seeks[1] < 40.);
        Ok(())
    }
}
