use std::sync::Arc;
use std::time::Instant;

use cpui::{CursorIcon, Ui};
use rigili_bilibili::{Client, Danmaku, DanmakuMode, LiveDanmaku, SubtitleFile, SubtitleTrack};
use tokio::sync::mpsc;

use crate::source::Source;
use crate::{Job, Load, Target};

const SEGMENT: f64 = 360.;
const MAX_SCROLL_SECONDS: f64 = 30.;
const MAX_ACTIVE: usize = 120;
const MAX_LIVE: usize = 600;
const MAX_CHARS: usize = 100;

#[derive(Clone, Copy, Default, Hash, PartialEq, Eq)]
enum Playback {
    #[default]
    None,
    Video(u64, u64),
    Live(u64),
}

impl Playback {
    fn from_source(source: &Source, target: &Target) -> Self {
        match target {
            Target::Live(room) if *room != 0 => Self::Live(*room),
            Target::Video { .. } | Target::Season(_) | Target::Episode(_) if source.cid != 0 => {
                Self::Video(source.aid, source.cid)
            }
            _ => Self::None,
        }
    }
}

pub(crate) struct Timed {
    pub(crate) danmaku: bool,
    pub(crate) subtitles: bool,
    pub(crate) scroll_seconds: f64,
    playback: Playback,
    languages: Load<Languages>,
    feed: Feed,
    composer: Composer,
}

impl Default for Timed {
    fn default() -> Self {
        Self {
            danmaku: true,
            subtitles: false,
            scroll_seconds: 8.,
            playback: Playback::None,
            languages: Load::Idle,
            feed: Feed::default(),
            composer: Composer::default(),
        }
    }
}

impl Timed {
    fn switch(&mut self, playback: Playback) {
        if self.playback != playback {
            *self = Self {
                playback,
                danmaku: self.danmaku,
                subtitles: self.subtitles,
                scroll_seconds: self.scroll_seconds,
                ..Self::default()
            };
        }
    }

    pub(crate) fn tick(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        target: &Target,
        seconds: f64,
    ) {
        self.switch(Playback::from_source(source, target));
        match self.playback {
            Playback::None => {}
            Playback::Live(room) => {
                if !self.danmaku {
                    self.feed.live = None;
                    self.feed.items.clear();
                } else if seconds.is_finite() {
                    self.feed.tick_live(ui, client, room, seconds.max(0.));
                }
            }
            Playback::Video(aid, cid) => {
                self.composer.poll();
                if self.subtitles {
                    self.request_languages(ui, client, source);
                }
                self.languages.poll();
                if let Load::Ready(languages) = &mut self.languages {
                    languages.tick(ui, client, self.subtitles);
                }
                if !self.danmaku {
                    self.feed.pending = None;
                } else if aid != 0 && seconds.is_finite() {
                    self.feed.tick_video(ui, client, aid, cid, seconds.max(0.));
                }
            }
        }
    }

    fn request_languages(&mut self, ui: &Ui<'_>, client: &Arc<Client>, source: &Source) {
        if !matches!(self.languages, Load::Idle) || source.bvid.is_empty() {
            return;
        }
        let client = Arc::clone(client);
        let bvid = source.bvid.clone();
        let cid = source.cid;
        let episode = source.episode;
        self.languages = Load::Pending(Job::new(ui, async move {
            let info = client.player_info(&bvid, cid, episode).await.ok()?;
            Some(Languages::new(info.subtitle.tracks().cloned()))
        }));
    }

    pub(crate) fn caption(&self, seconds: f64) -> Option<&str> {
        if !self.subtitles {
            return None;
        }
        let Load::Ready(languages) = &self.languages else {
            return None;
        };
        let Load::Ready(file) = &languages.file else {
            return None;
        };
        let text = file.cue_at(seconds)?.content.trim();
        (!text.is_empty()).then_some(text)
    }

    pub(crate) fn visible(&self, seconds: f64) -> impl Iterator<Item = &Danmaku> {
        let items = &self.feed.items;
        let end = if self.danmaku && seconds.is_finite() {
            items.partition_point(|item| item.time <= seconds)
        } else {
            0
        };
        items[end.saturating_sub(MAX_ACTIVE)..end]
            .iter()
            .filter(move |item| {
                let duration = match item.mode {
                    DanmakuMode::Top | DanmakuMode::Bottom => 4.,
                    _ => self.scroll_seconds,
                };
                item.time > seconds - duration
            })
    }

    pub(crate) fn bar(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        seconds: f64,
    ) -> bool {
        if !matches!(self.playback, Playback::Video(aid, cid) if (aid, cid) == (source.aid, source.cid))
        {
            ui.spacer();
            return false;
        }
        ui.switch(&mut self.danmaku, "弹幕").tooltip("切换弹幕  D");
        self.composer.ui(ui, client, source, seconds, true)
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        seconds: f64,
    ) -> Option<f64> {
        let mut seek = None;
        ui.key(("timed", self.playback), |ui| {
            ui.column().w_fill().h_fill().p(12).gap(8).children(|ui| {
                let live = match self.playback {
                    Playback::Video(aid, cid) if (aid, cid) == (source.aid, source.cid) => {
                        self.request_languages(ui, client, source);
                        self.subtitle_picker(ui);
                        ui.separator();
                        false
                    }
                    Playback::Live(_) => true,
                    _ => {
                        ui.text("当前播放不支持在线字幕和弹幕").text_sm().muted();
                        return;
                    }
                };
                seek = self.feed.ui(ui, &mut self.danmaku, live, seconds);
                if !live {
                    ui.separator();
                    self.composer.ui(ui, client, source, seconds, false);
                }
            });
        });
        seek
    }

    fn subtitle_picker(&mut self, ui: &mut Ui<'_>) {
        ui.column().w_fill().gap(6).children(|ui| {
            ui.switch(&mut self.subtitles, "字幕")
                .tooltip("切换字幕  T");
            match &mut self.languages {
                Load::Pending(_) => {
                    ui.text("正在获取字幕…").text_sm().muted();
                }
                Load::Failed => {
                    if ui.button("重新获取字幕").small().outline().clicked() {
                        self.languages = Load::Idle;
                        ui.request_repaint();
                    }
                }
                Load::Ready(languages) if !languages.tracks.is_empty() => {
                    let mut selected = self.subtitles.then_some(languages.selected);
                    let options: Vec<_> = std::iter::once((None, "关闭"))
                        .chain(
                            languages
                                .tracks
                                .iter()
                                .enumerate()
                                .map(|(i, track)| (Some(i), track.label())),
                        )
                        .collect();
                    if ui
                        .select(&mut selected, &options)
                        .small()
                        .w_fill()
                        .aria_label("字幕语言")
                        .changed()
                    {
                        languages.select(selected, &mut self.subtitles);
                        ui.request_repaint();
                    }
                }
                _ => {
                    ui.text("暂无字幕").text_sm().muted();
                }
            }
        });
        if self.subtitles
            && let Load::Ready(languages) = &mut self.languages
        {
            match &languages.file {
                Load::Failed => {
                    if ui.button("字幕加载失败，重试").small().outline().clicked() {
                        languages.file = Load::Idle;
                        ui.request_repaint();
                    }
                }
                Load::Pending(_) => {
                    ui.text("正在加载字幕…").text_sm().muted();
                }
                _ => {}
            }
        }
    }
}

struct Languages {
    tracks: Vec<SubtitleTrack>,
    selected: usize,
    file: Load<SubtitleFile>,
}

impl Languages {
    fn new(tracks: impl Iterator<Item = SubtitleTrack>) -> Self {
        let tracks: Vec<_> = tracks
            .filter(|track| subtitle_url_allowed(&track.url()))
            .collect();
        Self {
            selected: SubtitleTrack::default_index(&tracks).unwrap_or_default(),
            tracks,
            file: Load::Idle,
        }
    }

    fn select(&mut self, selection: Option<usize>, enabled: &mut bool) {
        *enabled = selection.is_some();
        if let Some(index) = selection
            && index != self.selected
        {
            self.selected = index;
            self.file = Load::Idle;
        }
    }

    fn tick(&mut self, ui: &Ui<'_>, client: &Arc<Client>, enabled: bool) {
        self.file.poll();
        if enabled
            && matches!(self.file, Load::Idle)
            && let Some(track) = self.tracks.get(self.selected)
        {
            let client = Arc::clone(client);
            let url = track.url();
            self.file = Load::Pending(Job::new(
                ui,
                async move { client.subtitle(&url).await.ok() },
            ));
        }
    }
}

fn subtitle_url_allowed(url: &str) -> bool {
    let Some((host, _)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return false;
    };
    host.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        && [
            ".hdslb.com",
            ".bilibili.com",
            ".bilivideo.com",
            ".bilivideo.cn",
        ]
        .iter()
        .any(|suffix| host.ends_with(suffix))
}

#[derive(Default)]
struct Feed {
    items: Vec<Danmaku>,
    loaded: Vec<u32>,
    failed: Vec<u32>,
    pending: Option<(u32, Job<Option<Vec<Danmaku>>>)>,
    live: Option<Live>,
}

fn segment_at(seconds: f64) -> u32 {
    ((seconds / SEGMENT) as u32).saturating_add(1)
}

fn displayable(mode: DanmakuMode) -> bool {
    matches!(
        mode,
        DanmakuMode::Scroll | DanmakuMode::Reverse | DanmakuMode::Top | DanmakuMode::Bottom
    )
}

impl Feed {
    fn window(&mut self, current: u32) {
        let keep = |index: &u32| index.abs_diff(current) <= 1;
        if self.loaded.iter().any(|i| !keep(i)) {
            self.loaded.retain(keep);
            self.items.retain(|item| keep(&segment_at(item.time)));
        }
        self.failed.retain(keep);
        if self.pending.as_ref().is_some_and(|(i, _)| !keep(i)) {
            self.pending = None;
        }
    }

    fn insert(&mut self, index: u32, items: Vec<Danmaku>) {
        let start = self
            .items
            .partition_point(|item| segment_at(item.time) < index);
        self.items.splice(start..start, items);
        self.loaded.push(index);
    }

    fn next_segment(&self, seconds: f64) -> Option<u32> {
        [
            seconds,
            (seconds - MAX_SCROLL_SECONDS).max(0.),
            seconds + 15.,
        ]
        .into_iter()
        .map(segment_at)
        .find(|i| !self.loaded.contains(i) && !self.failed.contains(i))
    }

    fn tick_video(&mut self, ui: &Ui<'_>, client: &Arc<Client>, aid: u64, cid: u64, seconds: f64) {
        let current = segment_at(seconds);
        self.window(current);
        if let Some((index, job)) = &mut self.pending {
            let Some(result) = job.poll() else { return };
            let index = *index;
            self.pending = None;
            match result {
                Some(items) => self.insert(index, items),
                None => self.failed.push(index),
            }
        }
        let Some(index) = self.next_segment(seconds) else {
            return;
        };
        let client = Arc::clone(client);
        let job = Job::new(ui, async move {
            let mut items = client.danmaku_segment(cid, aid, index).await.ok()?;
            items.retain(|item| segment_at(item.time) == index && displayable(item.mode));
            items.sort_by(|a, b| a.time.total_cmp(&b.time));
            Some(items)
        });
        self.pending = Some((index, job));
    }

    fn tick_live(&mut self, ui: &Ui<'_>, client: &Arc<Client>, room: u64, seconds: f64) {
        let live = self
            .live
            .get_or_insert_with(|| Live::new(ui, Arc::clone(client), room));
        live.first += Self::drain_live(&mut self.items, &mut live.inbox, seconds);
    }

    fn drain_live(
        items: &mut Vec<Danmaku>,
        inbox: &mut mpsc::Receiver<(Instant, LiveDanmaku)>,
        seconds: f64,
    ) -> usize {
        let mut removed = 0;
        if items.last().is_some_and(|item| item.time > seconds) {
            removed = items.len();
            items.clear();
        }
        for _ in 0..MAX_LIVE {
            let Ok((received, item)) = inbox.try_recv() else {
                break;
            };
            if received.elapsed().as_secs_f64() >= MAX_SCROLL_SECONDS || !displayable(item.mode) {
                continue;
            }
            items.push(Danmaku {
                id: 0,
                time: seconds,
                mode: item.mode,
                font_size: item.font_size,
                color: item.color,
                likes: 0,
                mid_hash: None,
                text: item.text,
            });
        }
        let excess = items.len().saturating_sub(MAX_LIVE);
        items.drain(..excess);
        removed + excess
    }

    fn ui(&mut self, ui: &mut Ui<'_>, enabled: &mut bool, live: bool, seconds: f64) -> Option<f64> {
        let mut locate = false;
        ui.row()
            .w_fill()
            .flex_wrap()
            .items_center()
            .gap(6)
            .children(|ui| {
                ui.switch(enabled, if live { "直播弹幕" } else { "弹幕" })
                    .tooltip("切换弹幕  D");
                ui.text(format_args!("{} 条", self.items.len()))
                    .text_sm()
                    .muted();
                ui.spacer();
                if !live && !self.items.is_empty() {
                    locate = ui.button("定位当前").small().ghost().clicked();
                }
            });
        if *enabled
            && !self.failed.is_empty()
            && ui
                .button("部分弹幕加载失败，重试")
                .small()
                .outline()
                .clicked()
        {
            self.failed.clear();
            ui.request_repaint();
        }
        if self.items.is_empty() {
            let label = if !*enabled {
                "弹幕已关闭"
            } else if live {
                "等待直播弹幕…"
            } else if self.pending.is_some() {
                "正在加载弹幕…"
            } else {
                "暂无弹幕"
            };
            ui.text(label).text_sm().muted();
            ui.spacer();
            return None;
        }
        let current = (!live)
            .then(|| self.items.partition_point(|item| item.time <= seconds))
            .and_then(|end| end.checked_sub(1));
        let mut seek = None;
        let first = self.live.as_ref().map_or(0, |live| live.first);
        let list = ui
            .list(self.items.len())
            .row_height(32)
            .fill()
            .scrollbar_gutter();
        let list = if live { list.stick_to_end() } else { list };
        let list = list
            .row_key(|i| {
                let item = &self.items[i];
                (
                    item.id,
                    item.time.to_bits(),
                    if item.id == 0 { first + i } else { 0 },
                )
            })
            .show(|ui, i| {
                let item = &self.items[i];
                let theme = ui.theme();
                let row = ui.row().w_fill().h(32).gap(8).px(6).items_center();
                let row = if current == Some(i) {
                    row.bg(theme.muted)
                } else if live {
                    row
                } else {
                    row.hover(|s| s.bg(theme.muted))
                };
                let (_, response) = row.children_with_response(|ui| {
                    let time = item.time as u64;
                    ui.text(format_args!("{:02}:{:02}", time / 60, time % 60))
                        .text_sm()
                        .tabular_nums(true)
                        .muted();
                    ui.text(&item.text)
                        .text_sm()
                        .truncate()
                        .w_fill()
                        .tooltip(&item.text);
                });
                if !live && response.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if !live && response.clicked() {
                    seek = Some(item.time);
                }
            });
        if locate {
            ui.scroll_to_row(&list, current.unwrap_or_default());
        }
        seek
    }
}

struct Live {
    _watch: Job<()>,
    inbox: mpsc::Receiver<(Instant, LiveDanmaku)>,
    first: usize,
}

impl Live {
    fn new(ui: &Ui<'_>, client: Arc<Client>, room: u64) -> Self {
        let (tx, inbox) = mpsc::channel(MAX_LIVE);
        let waker = ui.waker();
        let watch = Job::new(ui, async move {
            // Drain the API's unbounded channel even when playback is hidden.
            let (sender, mut batches) = mpsc::unbounded_channel::<Vec<LiveDanmaku>>();
            tokio::select! {
                _ = client.watch_live_danmaku(room, sender) => {}
                _ = async {
                    while let Some(batch) = batches.recv().await {
                        let now = Instant::now();
                        for item in batch {
                            if tx.try_send((now, item)).is_err() {
                                break;
                            }
                        }
                        waker.wake();
                    }
                } => {}
            }
        });
        Self {
            _watch: watch,
            inbox,
            first: 0,
        }
    }
}

#[derive(Default)]
struct Composer {
    account: Option<u64>,
    draft: String,
    post: Option<Job<bool>>,
    sent: Option<bool>,
}

impl Composer {
    fn poll(&mut self) {
        if let Some(ok) = self.post.as_mut().and_then(Job::poll) {
            self.finish(ok);
        }
    }

    fn finish(&mut self, ok: bool) {
        self.post = None;
        self.sent = Some(ok);
        if ok {
            self.draft.clear();
        }
    }

    fn can_send(&self, count: usize, seconds: f64) -> bool {
        self.account.is_some()
            && self.post.is_none()
            && (1..=MAX_CHARS).contains(&count)
            && seconds.is_finite()
            && seconds >= 0.
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        seconds: f64,
        inline: bool,
    ) -> bool {
        let account = client.account_uid().ok();
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
        if account.is_none() {
            ui.text("登录后可发送弹幕").text_sm().muted().truncate();
            return false;
        }
        let sending = self.post.is_some();
        let (focused, submitted) = ui.key(("danmaku-input", account), |ui| {
            let input = ui
                .text_input(&mut self.draft)
                .w_fill()
                .placeholder("发一条弹幕，回车发送")
                .disabled(sending)
                .response();
            if input.changed() {
                self.sent = None;
            }
            (
                input.focused(),
                input.submitted() && ui.input().preedit.is_empty(),
            )
        });
        let message = self.draft.trim();
        let count = message.chars().count();
        let valid = self.can_send(count, seconds);
        let send = ui
            .row()
            .when(!inline, |row| row.w_fill().flex_wrap())
            .items_center()
            .gap(6)
            .children(|ui| {
                if !inline {
                    ui.text(format_args!("{count}/{MAX_CHARS}"))
                        .text_sm()
                        .muted();
                }
                if let Some(ok) = self.sent {
                    ui.text(if ok { "已发送" } else { "发送失败" }).text_sm();
                }
                if !inline {
                    ui.spacer();
                }
                ui.button(if sending { "发送中…" } else { "发送" })
                    .primary()
                    .small()
                    .loading(sending)
                    .disabled(!valid)
                    .clicked()
            });
        if (send || submitted) && valid {
            let client = Arc::clone(client);
            let cid = source.cid;
            let bvid = source.bvid.clone();
            let message = message.replace(['\n', '\r'], " ");
            self.sent = None;
            self.post = Some(Job::new(ui, async move {
                client.account_uid().ok() == account
                    && client
                        .post_danmaku(cid, &bvid, &message, seconds)
                        .await
                        .is_ok()
            }));
            ui.request_repaint();
        }
        focused || self.post.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rigili_bilibili::SubtitleLine;

    fn item(time: f64) -> Danmaku {
        Danmaku {
            id: 1,
            time,
            mode: DanmakuMode::Scroll,
            font_size: 25,
            color: 0xffffff,
            likes: 0,
            mid_hash: None,
            text: "测试".into(),
        }
    }

    #[test]
    fn closing_subtitles_preserves_track_and_only_switching_languages_reloads() {
        let mut languages = Languages {
            tracks: vec![SubtitleTrack::default(), SubtitleTrack::default()],
            selected: 1,
            file: Load::Ready(SubtitleFile { body: vec![] }),
        };
        let mut enabled = true;
        languages.select(None, &mut enabled);
        assert!(!enabled);
        assert_eq!(languages.selected, 1);
        languages.select(Some(1), &mut enabled);
        assert!(enabled && matches!(languages.file, Load::Ready(_)));
        languages.select(Some(0), &mut enabled);
        assert!(enabled && matches!(languages.file, Load::Idle));
        assert_eq!(languages.selected, 0);
    }

    #[test]
    fn chooses_preferred_approved_track_and_obeys_cue_boundaries() {
        let track = |lan: &str, url: &str| SubtitleTrack {
            lan: lan.into(),
            subtitle_url: url.into(),
            ..SubtitleTrack::default()
        };
        let mut languages = Languages::new(
            [
                track("zh", "https://i0.hdslb.com.example.org/sub"),
                track("zh", "https://example.org?x=.hdslb.com/sub"),
                track("zh", "http://i0.hdslb.com/sub"),
                track("en", "//i0.hdslb.com/sub"),
                track("zh", "https://aisubtitle.hdslb.com/sub"),
            ]
            .into_iter(),
        );
        assert_eq!(languages.tracks.len(), 2);
        assert_eq!(languages.selected, 1);
        languages.file = Load::Ready(SubtitleFile {
            body: vec![
                SubtitleLine {
                    from: 1.,
                    to: 2.,
                    content: " 一 ".into(),
                },
                SubtitleLine {
                    from: 2.,
                    to: 3.,
                    content: "二".into(),
                },
                SubtitleLine {
                    from: 4.,
                    to: 5.,
                    content: "  ".into(),
                },
            ],
        });
        let mut timed = Timed {
            languages: Load::Ready(languages),
            ..Timed::default()
        };
        assert_eq!(timed.caption(1.), None);
        timed.subtitles = true;
        assert_eq!(timed.caption(2.), Some("二"));
        assert_eq!(timed.caption(1.), Some("一"));
        assert_eq!(timed.caption(3.), None);
        assert_eq!(timed.caption(4.), None);
    }

    #[test]
    fn loads_current_first_preserves_cross_boundary_items_and_evicts_on_seek() {
        let mut timed = Timed::default();
        let feed = &mut timed.feed;
        assert_eq!(feed.next_segment(360.), Some(2));
        feed.insert(2, vec![item(360.), item(362.)]);
        assert_eq!(feed.next_segment(361.), Some(1));
        feed.insert(1, vec![item(353.), item(359.)]);
        assert_eq!(feed.next_segment(361.), None);
        assert_eq!(feed.next_segment(719.), Some(3));
        feed.failed.push(3);
        assert_eq!(feed.next_segment(719.), None);
        assert_eq!(
            timed.visible(361.).map(|d| d.time).collect::<Vec<_>>(),
            [359., 360.]
        );
        assert_eq!(timed.visible(353.).count(), 1);
        timed.feed.window(8);
        assert!(timed.feed.items.is_empty());
        assert!(timed.feed.failed.is_empty());
        assert_eq!(timed.feed.next_segment(361.), Some(2));
    }

    #[test]
    fn changing_scroll_speed_does_not_shorten_fixed_messages() {
        let mut timed = Timed::default();
        timed.feed.items = vec![item(0.), item(0.)];
        timed.feed.items[1].mode = DanmakuMode::Top;
        timed.scroll_seconds = 2.;
        assert_eq!(
            timed.visible(3.).map(|d| d.mode).collect::<Vec<_>>(),
            [DanmakuMode::Top]
        );
        timed.scroll_seconds = 24.;
        assert_eq!(timed.visible(20.).count(), 1);
    }

    #[test]
    fn only_newest_active_rows_are_visible() {
        let mut timed = Timed::default();
        timed.feed.items = (0..=MAX_ACTIVE).map(|i| item(i as f64 / 100.)).collect();
        assert_eq!(timed.visible(2.).count(), MAX_ACTIVE);
        assert_eq!(timed.visible(2.).next().map(|d| d.time), Some(0.01));
        assert_eq!(timed.visible(f64::NAN).count(), 0);
        timed.danmaku = false;
        assert_eq!(timed.visible(2.).count(), 0);
        assert!(!displayable(DanmakuMode::Advanced));
        assert!(!displayable(DanmakuMode::Code));
    }

    #[test]
    fn resets_data_and_drafts_on_new_part_or_room_but_keeps_preferences() {
        let mut timed = Timed {
            danmaku: false,
            subtitles: true,
            ..Timed::default()
        };
        let source = Source {
            aid: 1,
            cid: 2,
            ..Source::default()
        };
        let video = Playback::from_source(&source, &Target::Episode(3));
        timed.switch(video);
        timed.composer.draft = "待发送".into();
        timed.languages = Load::Failed;
        timed.switch(video);
        assert_eq!(timed.composer.draft, "待发送");
        timed.switch(Playback::Video(1, 4));
        assert!(timed.composer.draft.is_empty());
        assert!(matches!(timed.languages, Load::Idle));
        timed.switch(Playback::Live(1));
        timed.feed.items.push(item(8.));
        timed.switch(Playback::Live(2));
        assert!(timed.feed.items.is_empty());
        assert!(timed.subtitles && !timed.danmaku);
        assert!(matches!(
            Playback::from_source(&source, &Target::Local(String::new())),
            Playback::None
        ));
    }

    #[test]
    fn live_inbox_uses_playback_time_and_caps_history() {
        let (tx, mut rx) = mpsc::channel(1);
        let message = LiveDanmaku {
            text: "直播".into(),
            mode: DanmakuMode::Top,
            font_size: 20,
            color: 12,
        };
        assert!(tx.try_send((Instant::now(), message)).is_ok());
        let mut items = vec![item(1.); MAX_LIVE];
        assert_eq!(Feed::drain_live(&mut items, &mut rx, 9.), 1);
        assert_eq!(items.len(), MAX_LIVE);
        assert_eq!(
            items.last().map(|d| (d.time, d.text.as_str(), d.color)),
            Some((9., "直播", 12))
        );
        assert_eq!(Feed::drain_live(&mut items, &mut rx, 0.), MAX_LIVE);
        assert!(items.is_empty());
    }

    #[test]
    fn validates_send_and_keeps_failed_drafts() {
        let mut composer = Composer {
            draft: "弹".repeat(MAX_CHARS),
            ..Composer::default()
        };
        assert!(!composer.can_send(1, 0.));
        composer.account = Some(1);
        assert!(!composer.can_send(0, 0.));
        assert!(!composer.can_send(MAX_CHARS + 1, 0.));
        assert!(!composer.can_send(1, f64::NAN));
        assert!(composer.can_send(composer.draft.chars().count(), 0.));
        composer.finish(false);
        assert!(!composer.draft.is_empty());
        composer.finish(true);
        assert!(composer.draft.is_empty());
    }
}
