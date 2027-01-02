use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{IconName, Ui};
use rigili_bilibili::{CdnProbe, Client};
use rigili_player::{AudioState, PlaybackPhase, PlayerStatus};

use super::{Playback, reopen_tracks};
use crate::{
    request::Stream,
    source::{CdnRoutes, CdnTrack, Source},
};

const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const PROBE_INTERVAL: Duration = Duration::from_secs(15);

pub(super) enum Event {
    Toggle,
    Select(CdnTrack, Option<usize>),
}

pub(super) fn failed_track(
    status: &PlayerStatus,
    live: bool,
    quality: usize,
    audio: usize,
) -> Option<CdnTrack> {
    status.error.as_ref()?;
    Some(if !live && status.audio_state == AudioState::Failed {
        CdnTrack::Audio(audio)
    } else {
        CdnTrack::Video(quality)
    })
}

impl Playback {
    pub(super) fn toggle_cdn(&mut self, ui: &mut Ui<'_>) {
        if self.cdn.take().is_none() {
            self.cdn = Some(Panel::default());
        }
        ui.request_repaint();
    }

    pub(super) fn choose_cdn(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        track: CdnTrack,
        choice: Option<usize>,
    ) {
        let (Some(player), Some(source)) = (&self.engine, &mut self.source) else {
            return;
        };
        if ![CdnTrack::Video(self.quality), CdnTrack::Audio(self.audio)].contains(&track)
            || self.live_switch.is_some()
        {
            return;
        }
        let previous = source.cdn(track).map(CdnRoutes::current);
        if !source.select_cdn(track, choice) {
            return;
        }
        ui.request_repaint();
        let status = player.status();
        let live = source.live.is_some();
        let failed = failed_track(&status, live, self.quality, self.audio);
        let ended_live = live && status.phase == PlaybackPhase::Ended;
        if failed != Some(track) && !ended_live && (choice.is_none() || choice == previous) {
            return;
        }
        self.recovery = Default::default();
        if choice.is_none()
            && failed == Some(track)
            && source
                .cdn(track)
                .is_some_and(|routes| routes.urls().len() > 1)
        {
            self.recover(ui, client);
        } else if failed.is_none()
            && let CdnTrack::Audio(index) = track
        {
            player.replace_audio(&source.audios[index].1);
        } else {
            if live {
                self.timed.restart_live_clock();
            }
            reopen_tracks(player, source, self.quality, self.audio, &status);
        }
    }
}

#[derive(Default)]
pub(super) struct Panel {
    video: Option<Section>,
    audio: Option<Section>,
}

impl Panel {
    pub(super) fn show(
        &mut self,
        ui: &mut Ui<'_>,
        source: &Source,
        status: &PlayerStatus,
        (quality, audio): (usize, usize),
        switching: bool,
        interactive: bool,
    ) -> Option<Event> {
        let mut event = None;
        ui.row().w_fill().p(12).items_center().children(|ui| {
            ui.text("CDN 线路").w_fill();
            if ui
                .button("关闭")
                .small()
                .ghost()
                .aria_label("关闭线路面板")
                .clicked()
                || (interactive && crate::back::page(ui))
            {
                event = Some(Event::Toggle);
            }
        });
        ui.separator();
        if switching {
            self.video = None;
            ui.column().w_fill().p(12).children(|ui| {
                ui.text("正在切换直播清晰度…").muted();
            });
            return event;
        }
        let live = source.live.is_some();
        let failed = failed_track(status, live, quality, audio);
        let now = Instant::now();
        ui.scroll().fill().p(12).gap(8).children(|ui| {
            ui.row().w_fill().items_center().children(|ui| {
                ui.text(phase(status)).w_fill().text_sm();
                if !live {
                    ui.text(format_args!("视频缓存约 {:.1} 秒", buffered_ahead(status)))
                        .text_sm()
                        .muted();
                }
            });
            for (slot, track, title, bytes) in [
                (
                    &mut self.video,
                    CdnTrack::Video(quality),
                    if live { "直播" } else { "视频" },
                    status.video_downloaded,
                ),
                (
                    &mut self.audio,
                    CdnTrack::Audio(audio),
                    "音频",
                    status.audio_downloaded,
                ),
            ] {
                let Some(routes) = source.cdn(track) else {
                    *slot = None;
                    continue;
                };
                if slot
                    .as_ref()
                    .is_some_and(|section| !Arc::ptr_eq(&section.urls, routes.urls()))
                {
                    *slot = None;
                }
                let section = slot.get_or_insert_with(|| Section::new(track, routes, now));
                section
                    .rate
                    .sample(now, status.stream_id, routes.current(), bytes);
                if interactive && !matches!(event, Some(Event::Toggle)) {
                    section.probe(ui, now);
                } else {
                    section.scan = None;
                }
                if let Some(selected) = ui.key(title, |ui| {
                    section.show(ui, routes, title, failed == Some(track))
                }) {
                    event = Some(selected);
                }
            }
            ui.text("点击线路可固定，选「自动」可在播放失败时换线。")
                .text_size(12)
                .muted();
            ui.text("首字节耗时约每 15 秒更新一次，供选线参考。")
                .text_size(12)
                .muted();
        });
        if interactive {
            ui.request_repaint_after(SAMPLE_INTERVAL);
        }
        event
    }
}

fn phase(status: &PlayerStatus) -> &'static str {
    if status.error.is_some() {
        return "播放失败";
    }
    match status.phase {
        PlaybackPhase::Idle => "等待播放",
        PlaybackPhase::Loading => "加载中",
        PlaybackPhase::Buffering => "缓冲中",
        PlaybackPhase::Playing if status.paused => "已暂停",
        PlaybackPhase::Playing => "播放中",
        PlaybackPhase::Ended => "已结束",
    }
}

fn buffered_ahead(status: &PlayerStatus) -> f64 {
    status
        .buffered
        .iter()
        .filter(|range| {
            range.start.is_finite() && range.start <= status.time_pos && range.end.is_finite()
        })
        .map(|range| range.end - status.time_pos)
        .fold(0., f64::max)
}

type Measurement = Result<Duration, &'static str>;
type Scan = Stream<(usize, Measurement), Result<(), &'static str>>;

struct Node {
    host: String,
    latency: Option<Measurement>,
}

struct Section {
    track: CdnTrack,
    urls: Arc<[String]>,
    nodes: Vec<Node>,
    scan: Option<Scan>,
    next: Instant,
    rate: Rate,
}

impl Section {
    fn new(track: CdnTrack, routes: &CdnRoutes, now: Instant) -> Self {
        Self {
            track,
            urls: Arc::clone(routes.urls()),
            nodes: routes
                .urls()
                .iter()
                .map(|url| Node {
                    host: CdnProbe::host(url).unwrap_or_else(|| "未知主机".into()),
                    latency: None,
                })
                .collect(),
            scan: None,
            next: now + Duration::from_millis(350),
            rate: Rate::default(),
        }
    }

    fn probe(&mut self, ui: &mut Ui<'_>, now: Instant) {
        if let Some(scan) = &mut self.scan {
            let done = scan.poll();
            for (index, result) in scan.drain() {
                self.nodes[index].latency = Some(result);
            }
            if let Some(result) = done {
                if let Err(error) = result {
                    for node in &mut self.nodes {
                        node.latency = Some(Err(error));
                    }
                }
                self.scan = None;
                self.next = now + PROBE_INTERVAL;
            }
        } else if self.next > now {
            ui.request_repaint_after(self.next - now);
        } else {
            let urls = Arc::clone(&self.urls);
            self.scan = Some(Stream::new(ui, urls.len(), |updates| async move {
                let probe = CdnProbe::new().map_err(|_| "探测不可用")?;
                for (index, url) in urls.iter().enumerate() {
                    if index != 0 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                    if !updates.publish([(index, probe.measure(url).await)]) {
                        break;
                    }
                }
                Ok(())
            }));
        }
    }

    fn show(
        &self,
        ui: &mut Ui<'_>,
        routes: &CdnRoutes,
        title: &str,
        failed: bool,
    ) -> Option<Event> {
        let theme = ui.theme();
        let mut event = None;
        ui.row().w_fill().items_center().gap(6).children(|ui| {
            ui.text(title);
            ui.text(format_args!("下载 {}", self.rate.label()))
                .text_sm()
                .muted()
                .w_fill();
            if ui
                .button("自动")
                .small()
                .when(!routes.manual(), |button| {
                    button.ghost().icon(IconName::Check)
                })
                .aria_label(format_args!("{title}自动选线"))
                .clicked()
            {
                event = Some(Event::Select(self.track, None));
            }
        });
        for (i, node) in self.nodes.iter().enumerate() {
            let current = routes.current() == i;
            let label = if i == 0 {
                "主线路".into()
            } else {
                format!("备用 {i}")
            };
            let (_, response) = ui
                .column()
                .w_fill()
                .p(8)
                .gap(3)
                .rounded(6)
                .bg(if current {
                    theme.background.mix(theme.accent, 0.12)
                } else {
                    theme.surface
                })
                .hover(|style| style.bg(theme.background.mix(theme.accent, 0.2)))
                .children_with_response(|ui| {
                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                        ui.text(label).text_sm();
                        let state = match (current, routes.manual(), failed) {
                            (false, _, _) => "",
                            (true, _, true) => "点击重试",
                            (true, true, _) => "已固定",
                            (true, false, _) => "当前",
                        };
                        ui.text(state)
                            .text_size(12)
                            .text_color(theme.accent)
                            .w_fill();
                        let latency = match node.latency {
                            Some(Ok(time)) => format!("首字节 {} ms", time.as_millis()),
                            Some(Err(error)) => error.into(),
                            None => "探测中…".into(),
                        };
                        ui.text(latency).text_size(12).muted();
                    });
                    ui.text(&node.host).text_size(12).w_fill();
                });
            if response.clicked() {
                event = Some(Event::Select(self.track, Some(i)));
            }
        }
        event
    }
}

#[derive(Default)]
struct Rate {
    last: Option<(Instant, u64, usize, u64)>,
    bytes_per_second: Option<f64>,
}

impl Rate {
    fn sample(&mut self, now: Instant, stream: u64, node: usize, bytes: Option<u64>) {
        let Some(bytes) = bytes else {
            *self = Self::default();
            return;
        };
        self.bytes_per_second = if let Some((start, id, previous, baseline)) = self.last
            && id == stream
            && previous == node
            && baseline <= bytes
        {
            let elapsed = now.duration_since(start);
            if elapsed < SAMPLE_INTERVAL {
                return;
            }
            Some((bytes - baseline) as f64 / elapsed.as_secs_f64())
        } else {
            None
        };
        self.last = Some((now, stream, node, bytes));
    }

    fn label(&self) -> String {
        match self.bytes_per_second {
            Some(n) if n >= 1048576. => format!("{:.2} MiB/s", n / 1048576.),
            Some(n) if n >= 1024. => format!("{:.1} KiB/s", n / 1024.),
            Some(n) => format!("{n:.0} B/s"),
            None => "—".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use cpui::Shortcut;
    use rigili_player::BufferedRange;

    use super::*;
    use crate::{player::tests::offline_player, request::Job, tests::click_label};

    fn status(app: &crate::Desktop) -> Arc<PlayerStatus> {
        app.playback.engine.as_ref().expect("engine").status()
    }

    #[tokio::test]
    async fn live_cdn_button_pins_then_recovers_in_the_smallest_window() -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut app = offline_player()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let primary = format!("http://{}/main.flv", listener.local_addr()?);
        let backup = format!("http://{}/live.flv?token=hidden", listener.local_addr()?);
        app.playback
            .queue
            .open(crate::Target::Live(42), false, None);
        app.playback.timed.danmaku = false;
        app.playback.source = Some(
            crate::source::live_source(
                42,
                rigili_bilibili::LivePlayback {
                    current_qn: 400,
                    qualities: Vec::new(),
                    urls: vec![primary.clone(), backup.clone()],
                },
            )
            .map_err(anyhow::Error::msg)?,
        );
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(720., 440., 1.)?;
        ctx.input.pointer = Some((20., 60.));
        ctx.frame(&mut screen, &mut app);
        click_label(&mut ctx, &mut screen, &mut app, "CDN 线路")?;
        ctx.frame(&mut screen, &mut app);
        let panel = app.playback.cdn.as_mut().expect("panel");
        assert!(panel.audio.is_none());
        panel.video.as_mut().expect("video").next += Duration::from_secs(60);
        click_label(&mut ctx, &mut screen, &mut app, "备用 1")?;
        let source = app.playback.source.as_ref().expect("live source");
        assert_eq!(source.videos[0].1, backup);
        assert!(source.cdn(CdnTrack::Video(0)).expect("routes").manual());
        assert_eq!(status(&app).stream_id, 1);
        assert_eq!(status(&app).time_pos, 0.);
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut peer, _) = listener.accept().await?;
            let expected = b"GET /live.flv?token=hidden ";
            let mut request = vec![0; expected.len()];
            peer.read_exact(&mut request).await?;
            assert_eq!(request, expected);
            peer.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await?;
            while status(&app).error.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, std::io::Error>(())
        })
        .await??;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(status(&app).stream_id, 1);
        click_label(&mut ctx, &mut screen, &mut app, "直播自动选线")?;
        let source = app.playback.source.as_ref().expect("live source");
        assert_eq!(source.videos[0].1, primary);
        assert!(!source.cdn(CdnTrack::Video(0)).expect("routes").manual());
        assert_eq!(status(&app).stream_id, 2);
        Ok(())
    }

    #[test]
    fn reconnecting_after_live_eof_does_not_carry_over_the_forced_pause() {
        let mut status = PlayerStatus {
            phase: PlaybackPhase::Ended,
            paused: true,
            ..Default::default()
        };
        assert!(!crate::player::paused_on_reopen(&status, true));
        assert!(crate::player::paused_on_reopen(&status, false));
        status.phase = PlaybackPhase::Playing;
        assert!(crate::player::paused_on_reopen(&status, true));
    }

    #[test]
    fn rates_distinguish_idle_and_unknown_and_reset_when_the_input_changes() {
        let mut rate = Rate::default();
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        rate.sample(start, 1, 0, Some(100));
        rate.sample(start + Duration::from_millis(800), 1, 0, Some(300));
        assert_eq!(rate.label(), "—");
        rate.sample(at(2), 1, 0, Some(2148));
        assert_eq!(rate.label(), "1.0 KiB/s");
        rate.sample(at(3), 1, 0, Some(2148));
        assert_eq!(rate.label(), "0 B/s");
        for (second, stream, node, count) in [
            (4, 1, 1, Some(3000)),
            (5, 2, 1, Some(4000)),
            (6, 2, 1, Some(10)),
            (7, 2, 1, None),
        ] {
            rate.sample(at(second), stream, node, count);
            assert_eq!(rate.label(), "—");
        }
    }

    #[test]
    fn cached_seconds_exclude_gaps_and_invalid_ranges() {
        let mut status = PlayerStatus {
            time_pos: 10.,
            buffered: vec![
                BufferedRange {
                    start: 8.,
                    end: 12.5,
                },
                BufferedRange {
                    start: 20.,
                    end: 50.,
                },
                BufferedRange {
                    start: 2.,
                    end: f64::INFINITY,
                },
            ],
            ..Default::default()
        };
        assert_eq!(buffered_ahead(&status), 2.5);
        status.time_pos = 16.;
        assert_eq!(buffered_ahead(&status), 0.);
    }

    #[test]
    fn cdn_panel_streams_results_and_pins_without_reopening_the_current_route() -> anyhow::Result<()>
    {
        let mut app = offline_player()?;
        let mut ctx = cpui::Context::new(cpui::Theme {
            motion: 0.,
            ..crate::theme()
        });
        let mut screen = cpui::Offscreen::new(1120., 720., 1.)?;
        ctx.input.pointer = Some((20., 20.));
        ctx.frame(&mut screen, &mut app);
        ctx.input.push_shortcut(Shortcut::new('g'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.playback.cdn.is_none());
        app.playback.source = Some(Source::cdn_fixture());
        let before = status(&app).stream_id;
        ctx.input.push_shortcut(Shortcut::new('g'));
        ctx.frame(&mut screen, &mut app);
        let panel = app.playback.cdn.as_mut().expect("panel opened");
        for section in [&mut panel.video, &mut panel.audio] {
            let section = section.as_mut().expect("separate track");
            let (done, task) = Job::controlled();
            let (sender, scan) = Scan::fixture(2, task);
            sender.send((0, Ok(Duration::from_millis(42))))?;
            sender.send((1, Err("请求超时")))?;
            done.send(Ok(()))?;
            section.scan = Some(scan);
        }
        ctx.frame(&mut screen, &mut app);
        let tree = ctx.accessibility();
        for label in [
            "v1.invalid",
            "v2.invalid",
            "a1.invalid",
            "a2.invalid",
            "首字节 42 ms",
            "请求超时",
        ] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, n)| n.value() == Some(label) || n.label() == Some(label)),
                "{label}"
            );
        }
        let manual = |app: &crate::Desktop, track| {
            app.playback
                .source
                .as_ref()
                .expect("source")
                .cdn(track)
                .expect("track")
                .manual()
        };
        click_label(&mut ctx, &mut screen, &mut app, "v1.invalid")?;
        assert!(manual(&app, CdnTrack::Video(0)));
        assert!(!manual(&app, CdnTrack::Audio(0)));
        click_label(&mut ctx, &mut screen, &mut app, "a1.invalid")?;
        assert!(manual(&app, CdnTrack::Audio(0)));
        click_label(&mut ctx, &mut screen, &mut app, "视频自动选线")?;
        assert!(!manual(&app, CdnTrack::Video(0)));
        assert!(manual(&app, CdnTrack::Audio(0)));
        assert_eq!(status(&app).stream_id, before);
        ctx.input.push_shortcut(Shortcut::new('b'));
        ctx.frame(&mut screen, &mut app);
        assert!(app.playback.cdn.is_none());
        assert!(manual(&app, CdnTrack::Audio(0)));
        Ok(())
    }
}
