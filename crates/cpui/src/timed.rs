use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use cpui::{Align, IconName, Rect, Side, Ui};
use rigili_bilibili::{
    ApiError, Client, Danmaku, DanmakuMode, LiveDanmaku, PlayerInfo, SubtitleFile, SubtitleTrack,
};
use rigili_player::{PlaybackPhase, PlayerStatus};

use crate::tooltip::{self, Hint};
use crate::{
    Target,
    preferences::Style,
    request::{ApiAction, Job, Load, Resource, Stream},
    source::Source,
};

const SEGMENT: f64 = 360.;
const PREFETCH_SECONDS: f64 = 15.;
pub(crate) const FIXED_SECONDS: f64 = 4.;
const LIVE_INBOX_CAPACITY: usize = 600;
const MAX_CHARS: usize = 100;
const COMPOSER_WIDTH: f32 = 480.;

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

    fn matches_source(self, source: &Source) -> bool {
        match self {
            Self::None => false,
            Self::Live(room) => source.live.as_ref().is_some_and(|live| live.room == room),
            Self::Video(aid, cid) => cid != 0 && (aid, cid) == (source.aid, source.cid),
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
    reactions: Reactions,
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
            reactions: Reactions::default(),
        }
    }
}

impl Timed {
    #[cfg(test)]
    pub(crate) fn fixture(items: impl Into<Vec<Danmaku>>) -> Self {
        let mut timed = Self {
            playback: Playback::Video(0, 1),
            ..Self::default()
        };
        timed.feed.insert(1, items.into());
        timed
    }

    #[cfg(test)]
    pub(crate) fn with_subtitles(mut self, file: SubtitleFile) -> Self {
        self.subtitles = true;
        self.languages = Load::Ready(Languages {
            file: Load::Ready(file),
            ..Languages::new(std::iter::empty())
        });
        self
    }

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

    pub(crate) fn is_live(&self) -> bool {
        matches!(self.playback, Playback::Live(_))
    }

    pub(crate) fn toggle_danmaku(&mut self) {
        self.danmaku = !self.danmaku;
        if !self.danmaku {
            self.feed = Feed::default();
        }
    }

    pub(crate) fn restart_live_clock(&mut self) {
        if !self.is_live() {
            return;
        }
        self.feed.generation = self.feed.generation.wrapping_add(1);
        if let Some(live) = &mut self.feed.live {
            live.last_time = None;
            live.stream.drain().for_each(drop);
        }
        self.feed.messages = Messages::default();
    }

    pub(crate) fn tick(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &mut Source,
        target: &Target,
        status: &PlayerStatus,
    ) {
        let seconds = status.time_pos;
        self.switch(Playback::from_source(source, target));
        if let Some(Err(error)) = self.composer.poll() {
            let message = match error {
                ApiError::Bilibili { message, .. } | ApiError::Live(message) if self.is_live() => {
                    message
                }
                error => crate::library::failure(&error).into(),
            };
            ui.toast(message).danger();
        }
        let active = self.danmaku
            && seconds.is_finite()
            && matches!(
                status.phase,
                PlaybackPhase::Playing | PlaybackPhase::Buffering
            );
        match self.playback {
            Playback::None => {}
            Playback::Live(room) => {
                if status.phase == PlaybackPhase::Ended {
                    self.feed = Feed::default();
                } else if active {
                    self.feed
                        .tick_live(ui, client, room, seconds.max(0.), self.scroll_seconds);
                }
            }
            Playback::Video(aid, cid) => {
                if self.reactions.account.is_some() {
                    self.reactions.sync(client.account_uid().ok());
                    if let Some(Err(error)) = self.reactions.poll() {
                        ui.toast(crate::library::failure(&error)).danger();
                    }
                }
                self.request_languages(ui, client, source);
                if let Load::Ready(languages) = &mut self.languages {
                    languages.tick(ui, client, self.subtitles);
                }
                if active && aid != 0 {
                    self.feed
                        .tick_video(ui, client, aid, cid, status, self.scroll_seconds);
                }
            }
        }
    }

    pub(crate) fn reaction(&self, id: u64, initial_likes: u32) -> (u32, bool, bool) {
        let (likes, liked) = self
            .reactions
            .confirmed
            .get(&id)
            .copied()
            .unwrap_or((initial_likes, false));
        let pending = self
            .reactions
            .pending
            .as_ref()
            .is_some_and(|like| like.id == id);
        (likes, liked, pending)
    }

    pub(crate) fn toggle_like(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        id: u64,
        initial_likes: u32,
    ) {
        let Playback::Video(_, cid) = self.playback else {
            return;
        };
        if id == 0 || cid == 0 {
            return;
        }
        self.reactions.sync(client.account_uid().ok());
        let Some(account) = self.reactions.account else {
            ui.toast("请先登录再点赞弹幕");
            return;
        };
        if let Some(pending) = &self.reactions.pending {
            if pending.id != id {
                ui.toast("正在处理上一条弹幕的点赞，请稍后再试");
            }
            return;
        }
        let (likes, liked, _) = self.reaction(id, initial_likes);
        let next_liked = !liked;
        let client = Arc::clone(client);
        self.reactions.pending = Some(Like {
            id,
            likes,
            liked: next_liked,
            job: Job::new(ui, async move {
                if client.account_uid()? != account {
                    return Err(ApiError::InvalidResponse("登录状态已改变".into()));
                }
                client.danmaku_thumbup(cid, id, next_liked).await
            }),
        });
        ui.request_repaint();
    }

    fn request_languages(&mut self, ui: &Ui<'_>, client: &Arc<Client>, source: &mut Source) {
        if matches!(self.languages, Load::Idle)
            && let Some(info) = &source.subtitles
        {
            self.languages = Load::Ready(Languages::new(info.tracks().cloned()));
        } else if !source.bvid.is_empty() {
            self.languages.load(ui, client, |client| {
                let bvid = source.bvid.clone();
                let cid = source.cid;
                let episode = source.episode;
                async move {
                    let info = client.player_info(&bvid, cid, episode).await?;
                    Ok(Languages::from_retry(info))
                }
            });
        } else {
            self.languages.poll();
        }
        if let Load::Ready(languages) = &mut self.languages
            && let Some(info) = languages.recovered.take()
        {
            source.set_player_info(info);
        }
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

    pub(crate) fn visible(&self, seconds: f64) -> (Batch, impl Iterator<Item = &Danmaku>) {
        let messages = &self.feed.messages;
        let now = if self.danmaku && seconds.is_finite() {
            seconds
        } else {
            f64::NEG_INFINITY
        };
        let (scroll_end, scrolling) = visible_range(&messages.scrolling, now, self.scroll_seconds);
        let (fixed_end, fixed) = visible_range(&messages.fixed, now, FIXED_SECONDS);
        let batch = Batch {
            generation: self.feed.generation,
            end: messages.discarded + scroll_end + fixed_end,
        };
        (batch, scrolling.chain(fixed))
    }

    pub(crate) fn focus_composer(&mut self, ui: &mut Ui<'_>, client: &Client) {
        if self.playback == Playback::None || self.composer.post.is_pending() {
            return;
        }
        if !client.account_uid().is_ok_and(|id| id != 0) {
            ui.toast("请先登录再发送弹幕");
            return;
        }
        self.composer.focus_requested = true;
    }

    pub(crate) fn composing(&self) -> bool {
        self.composer.focus_requested || self.composer.active || self.composer.post.is_pending()
    }

    pub(crate) fn composer_row(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        seconds: f64,
    ) {
        if !self.playback.matches_source(source) {
            return;
        }
        ui.row().w_fill().justify_center().children(|ui| {
            ui.row()
                .w_fill()
                .max_w(COMPOSER_WIDTH)
                .items_center()
                .gap(6)
                .children(|ui| {
                    self.composer.ui(ui, client, self.playback, source, seconds);
                });
        });
    }

    pub(crate) fn bar(
        &mut self,
        ui: &mut Ui<'_>,
        style: &mut Style,
        composer: Option<(&Arc<Client>, &Source, f64)>,
    ) -> bool {
        if self.playback == Playback::None {
            ui.spacer();
            return false;
        }
        let composer = composer.filter(|(_, source, _)| self.playback.matches_source(source));
        let align = if composer.is_some() {
            Align::Start
        } else {
            Align::Center
        };
        ui.row()
            .w_fill()
            .min_w(0)
            .when(composer.is_some(), |row| row.px(12))
            .justify_center()
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .max_w(COMPOSER_WIDTH)
                    .gap(6)
                    .items_center()
                    .justify_center()
                    .children(|ui| {
                        if OverlayIcon::Danmaku.button(ui, self.danmaku).clicked() {
                            self.toggle_danmaku();
                            ui.request_repaint();
                        }
                        let settings = tooltip::icon(ui, "弹幕设置", IconName::Settings);
                        let popup = crate::back::popup(ui, |ui| {
                            ui.popover(&settings)
                                .side(Side::Top)
                                .align(align)
                                .w(296)
                                .children(|ui| danmaku_settings(ui, style))
                        });
                        if let Some((client, source, seconds)) = composer {
                            self.composer.ui(ui, client, self.playback, source, seconds);
                        }
                        popup.is_some()
                    })
            })
    }

    pub(crate) fn has_subtitles(&self) -> bool {
        self.languages.value().is_some_and(|l| !l.tracks.is_empty())
    }

    pub(crate) fn subtitle_button(&mut self, ui: &mut Ui<'_>, style: &mut Style) -> bool {
        if !self.has_subtitles() && !matches!(self.languages, Load::Pending(_) | Load::Failed(_)) {
            return false;
        }
        let button = OverlayIcon::Subtitle.button(ui, self.subtitles);
        crate::back::popup(ui, |ui| {
            ui.popover(&button)
                .side(Side::Top)
                .align(Align::End)
                .w(240)
                .children(|ui| match &mut self.languages {
                    Load::Ready(languages) => languages.ui(ui, &mut self.subtitles, style),
                    Load::Failed(_) => {
                        if ui.button("重新获取字幕").small().ghost().clicked() {
                            self.languages.invalidate();
                            ui.request_repaint();
                        }
                    }
                    _ => {
                        ui.text("正在获取字幕…").text_sm().muted();
                    }
                })
        })
        .is_some()
    }
}

fn danmaku_settings(ui: &mut Ui<'_>, style: &mut Style) {
    let detailed = ui.local("detailed", || false);
    ui.with_theme(ui.theme().compact(), |ui| {
        ui.column()
            .w_fill()
            .gap(if detailed { 6 } else { 12 })
            .children(|ui| {
                if detailed {
                    style.danmaku_sliders(ui);
                } else {
                    style.danmaku_presets(ui);
                }
            });
    });
    ui.separator();
    if ui
        .button(if detailed {
            "常用选项"
        } else {
            "精细调节"
        })
        .small()
        .ghost()
        .clicked()
    {
        ui.local_mut("detailed", || false, |value| *value = !detailed);
        ui.request_repaint();
    }
}

enum OverlayIcon {
    Danmaku,
    Subtitle,
}

impl OverlayIcon {
    fn button(self, ui: &mut Ui<'_>, enabled: bool) -> cpui::Response {
        let (label, key) = match self {
            Self::Danmaku if enabled => ("关闭弹幕", "D"),
            Self::Danmaku => ("开启弹幕", "D"),
            Self::Subtitle => ("字幕", "T"),
        };
        let theme = ui.theme();
        let color = if enabled {
            theme.accent
        } else {
            theme.muted_foreground
        };
        ui.stack().size(32, 32).center().children(|ui| {
            let response = ui
                .button("")
                .ghost()
                .w(32)
                .aria_label(label)
                .response()
                .hint(ui, format_args!("{label}  {key}"));
            ui.canvas(20, 20).pointer_events_none().paint(|p| {
                match self {
                    Self::Danmaku => {
                        p.icon(IconName::MessageSquare, Rect::new(0., 0., 20., 20.), color);
                        if enabled {
                            p.line((6., 7.), (14., 7.), 1.4, color);
                            p.line((6., 10.5), (11., 10.5), 1.4, color);
                        }
                    }
                    Self::Subtitle => {
                        let mut outline = cpui::Path::new();
                        outline.rounded_rect(Rect::new(2., 4., 16., 12.), 3.);
                        p.stroke_path(&outline, cpui::StrokeStyle::new(1.5), color);
                        let text = if enabled { color } else { color.alpha(0.4) };
                        p.line((5.5, 8.5), (14.5, 8.5), 1.5, text);
                        p.line((5.5, 12.), (8., 12.), 1.5, text);
                        p.line((11., 12.), (14.5, 12.), 1.5, text);
                    }
                }
                if !enabled {
                    p.line((3., 3.), (17., 17.), 1.6, color);
                }
            });
            response
        })
    }
}

struct Languages {
    tracks: Vec<SubtitleTrack>,
    selected: usize,
    file: Load<SubtitleFile>,
    recovered: Option<PlayerInfo>,
}

impl Languages {
    fn from_retry(info: PlayerInfo) -> Self {
        let mut languages = Self::new(info.subtitle.tracks().cloned());
        languages.recovered = Some(info);
        languages
    }

    fn new(tracks: impl Iterator<Item = SubtitleTrack>) -> Self {
        let tracks: Vec<_> = tracks
            .filter(|track| subtitle_url_allowed(&track.url()))
            .collect();
        Self {
            selected: SubtitleTrack::default_index(&tracks).unwrap_or_default(),
            tracks,
            file: Load::Idle,
            recovered: None,
        }
    }

    fn ui(&mut self, ui: &mut Ui<'_>, enabled: &mut bool, style: &mut Style) {
        if *enabled && ui.local("position", || false) {
            if ui
                .button("返回字幕列表")
                .icon(IconName::ArrowLeft)
                .small()
                .ghost()
                .clicked()
            {
                ui.local_mut("position", || false, |open| *open = false);
                ui.request_repaint();
            }
            style.subtitle_position(ui);
            return;
        }
        let current = enabled.then_some(self.selected);
        let row_height = ui.theme().row_height;
        let rows = self.tracks.len() + 1;
        let visible = rows.min((240. / row_height) as usize);
        ui.scroll()
            .w_fill()
            .h(visible as f32 * row_height)
            .gap(0)
            .when(rows > visible, |list| {
                list.scrollbar(cpui::Scrollbar::Auto).scrollbar_gutter()
            })
            .children(|ui| {
                for selection in std::iter::once(None).chain((0..self.tracks.len()).map(Some)) {
                    let label = selection.map_or("关闭", |i| self.tracks[i].label());
                    if ui.menu_item(label).checked(selection == current).clicked() {
                        self.select(selection, enabled);
                        ui.close_popover();
                        ui.request_repaint();
                    }
                }
            });
        if *enabled {
            match self.file {
                Load::Failed(_) => {
                    if ui.button("字幕加载失败，重试").small().ghost().clicked() {
                        self.file.invalidate();
                        ui.request_repaint();
                    }
                }
                Load::Pending(_) => {
                    ui.text("正在加载字幕…").text_sm().muted();
                }
                _ => {}
            }
            ui.separator();
            let adjust = ui.row().w_fill().items_center().children(|ui| {
                ui.text("可直接拖动字幕").text_sm().muted();
                ui.spacer();
                ui.button("字幕位置").small().ghost().clicked()
            });
            if adjust {
                ui.local_mut("position", || false, |open| *open = true);
                ui.request_repaint();
            }
        }
    }

    fn select(&mut self, selection: Option<usize>, enabled: &mut bool) {
        *enabled = selection.is_some();
        if let Some(index) = selection
            && index != self.selected
        {
            self.selected = index;
            self.file.invalidate();
        }
    }

    fn tick(&mut self, ui: &Ui<'_>, client: &Arc<Client>, enabled: bool) {
        if enabled && let Some(track) = self.tracks.get(self.selected) {
            self.file.load(ui, client, |client| {
                let url = track.url();
                async move { client.subtitle(&url).await }
            });
        } else {
            self.file.poll();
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Batch {
    generation: u64,
    end: usize,
}

#[derive(Default)]
struct Feed {
    generation: u64,
    messages: Messages,
    fetched: Vec<u32>,
    segment: Resource<u32, Vec<Danmaku>>,
    position: (u64, u64, f64),
    live: Option<Live>,
}

#[derive(Default)]
struct Messages {
    scrolling: VecDeque<Danmaku>,
    fixed: VecDeque<Danmaku>,
    discarded: usize,
}

fn segment_at(seconds: f64) -> u32 {
    ((seconds / SEGMENT) as u32).saturating_add(1)
}

fn lifetime(mode: DanmakuMode, scroll_seconds: f64) -> Option<f64> {
    match mode {
        DanmakuMode::Scroll | DanmakuMode::Reverse => Some(scroll_seconds),
        DanmakuMode::Top | DanmakuMode::Bottom => Some(FIXED_SECONDS),
        DanmakuMode::Advanced | DanmakuMode::Code => None,
    }
}

fn visible_range(
    items: &VecDeque<Danmaku>,
    seconds: f64,
    duration: f64,
) -> (usize, impl Iterator<Item = &Danmaku>) {
    let start = items.partition_point(|item| item.time <= seconds - duration);
    let end = items.partition_point(|item| item.time <= seconds);
    (end, items.range(start..end))
}

impl Messages {
    fn queue(&mut self, mode: DanmakuMode) -> &mut VecDeque<Danmaku> {
        match mode {
            DanmakuMode::Top | DanmakuMode::Bottom => &mut self.fixed,
            _ => &mut self.scrolling,
        }
    }

    fn expire(&mut self, seconds: f64, scroll_seconds: f64) {
        for (queue, duration) in [
            (&mut self.scrolling, scroll_seconds),
            (&mut self.fixed, FIXED_SECONDS),
        ] {
            while queue
                .front()
                .is_some_and(|item| item.time <= seconds - duration)
            {
                queue.pop_front();
                self.discarded += 1;
            }
            if queue.capacity() > 4 * queue.len().max(64) {
                queue.shrink_to(queue.len() * 2);
            }
        }
    }
}

impl Feed {
    fn video_window(&mut self, status: &PlayerStatus, scroll_seconds: f64) -> [u32; 3] {
        let (stream, seek, previous) = self.position;
        let mut seconds = status.time_pos.max(0.);
        if (stream, seek) != (status.stream_id, status.seek_id) && seconds < previous {
            *self = Self {
                generation: self.generation.wrapping_add(1),
                ..Self::default()
            };
        } else {
            seconds = seconds.max(previous);
        }
        self.position = (status.stream_id, status.seek_id, seconds);
        self.messages.expire(seconds, scroll_seconds);
        let current = segment_at(seconds);
        let next_start = f64::from(current) * SEGMENT;
        let window = [
            current,
            segment_at((seconds - scroll_seconds.max(FIXED_SECONDS)).max(0.)),
            if status.duration > 0. && next_start >= status.duration {
                current
            } else {
                segment_at(seconds + PREFETCH_SECONDS)
            },
        ];
        self.fetched.retain(|i| window.contains(i));
        if self.segment.key().is_some_and(|i| !window.contains(i)) {
            self.segment.invalidate();
        }
        window
    }

    fn insert(&mut self, index: u32, items: Vec<Danmaku>) {
        self.generation = self.generation.wrapping_add(1);
        if self.fetched.iter().any(|&other| other > index) {
            for item in items.into_iter().rev() {
                self.messages.queue(item.mode).push_front(item);
            }
        } else {
            for item in items {
                self.messages.queue(item.mode).push_back(item);
            }
        }
        self.fetched.push(index);
    }

    fn tick_video(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        aid: u64,
        cid: u64,
        status: &PlayerStatus,
        scroll_seconds: f64,
    ) {
        let window = self.video_window(status, scroll_seconds);
        let seconds = self.position.2;
        while let Some(index) = self
            .segment
            .key()
            .copied()
            .or_else(|| window.into_iter().find(|i| !self.fetched.contains(i)))
        {
            let segment = self
                .segment
                .load(ui, client, &index, |client, index| async move {
                    let mut items = client.danmaku_segment(cid, aid, index).await?;
                    items.retain(|item| {
                        segment_at(item.time) == index
                            && lifetime(item.mode, scroll_seconds)
                                .is_some_and(|duration| item.time > seconds - duration)
                    });
                    items.sort_by(|a, b| a.time.total_cmp(&b.time));
                    Ok(items)
                });
            let items = match segment {
                Load::Ready(items) => std::mem::take(items),
                Load::Failed(_) => Vec::new(),
                _ => break,
            };
            self.segment.invalidate();
            self.insert(index, items);
            self.messages.expire(seconds, scroll_seconds);
        }
    }

    fn tick_live(
        &mut self,
        ui: &Ui<'_>,
        client: &Arc<Client>,
        room: u64,
        seconds: f64,
        scroll_seconds: f64,
    ) {
        let live = self
            .live
            .get_or_insert_with(|| Live::new(ui, Arc::clone(client), room));
        live.drain(&mut self.messages, seconds, scroll_seconds);
    }
}

struct Live {
    stream: Stream<(Instant, LiveDanmaku)>,
    last_time: Option<f64>,
}

impl Live {
    fn new(ui: &Ui<'_>, client: Arc<Client>, room: u64) -> Self {
        let stream = Stream::new(ui, LIVE_INBOX_CAPACITY, |updates| async move {
            let _ = client
                .watch_live_danmaku(room, |batch| {
                    let now = Instant::now();
                    updates.publish(batch.into_iter().map(|item| (now, item)))
                })
                .await;
        });
        Self {
            stream,
            last_time: None,
        }
    }

    fn drain(&mut self, messages: &mut Messages, seconds: f64, scroll_seconds: f64) {
        messages.expire(seconds, scroll_seconds);
        if self.last_time.is_some_and(|last| seconds <= last) {
            return;
        }
        self.last_time = Some(seconds);
        for (received, item) in self.stream.drain() {
            let Some(duration) = lifetime(item.mode, scroll_seconds) else {
                continue;
            };
            if received.elapsed().as_secs_f64() >= duration {
                continue;
            }
            messages.queue(item.mode).push_back(Danmaku {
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
    }
}

#[derive(Default)]
struct Reactions {
    account: Option<u64>,
    confirmed: HashMap<u64, (u32, bool)>,
    pending: Option<Like>,
}

struct Like {
    id: u64,
    likes: u32,
    liked: bool,
    job: Job<Result<(), ApiError>>,
}

impl Reactions {
    fn sync(&mut self, account: Option<u64>) {
        let account = account.filter(|id| *id != 0);
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
    }

    fn poll(&mut self) -> Option<Result<(), ApiError>> {
        let result = self.pending.as_mut()?.job.poll()?;
        let like = self.pending.take()?;
        if result.is_ok() {
            let likes = if like.liked {
                like.likes.saturating_add(1)
            } else {
                like.likes.saturating_sub(1)
            };
            self.confirmed.insert(like.id, (likes, like.liked));
        }
        Some(result)
    }
}

#[derive(Default)]
struct Composer {
    account: Option<u64>,
    draft: String,
    focus_requested: bool,
    active: bool,
    post: ApiAction<()>,
    sent: Option<bool>,
}

impl Composer {
    fn poll(&mut self) -> Option<Result<(), ApiError>> {
        let result = self.post.poll()?;
        self.sent = Some(result.is_ok());
        if result.is_ok() {
            self.draft.clear();
        }
        Some(result)
    }

    fn can_send(&self, playback: Playback, count: usize, seconds: f64) -> bool {
        self.account.is_some()
            && !self.post.is_pending()
            && (1..=MAX_CHARS).contains(&count)
            && match playback {
                Playback::Video(_, cid) => cid != 0 && seconds.is_finite() && seconds >= 0.,
                Playback::Live(room) => room != 0,
                Playback::None => false,
            }
    }

    fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        playback: Playback,
        source: &Source,
        seconds: f64,
    ) {
        let focus = std::mem::take(&mut self.focus_requested) && !self.post.is_pending();
        let account = client.account_uid().ok().filter(|id| *id != 0);
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
        if account.is_none() && !matches!(playback, Playback::Live(_)) {
            return;
        }
        let sending = self.post.is_pending();
        let (focused, submitted) = ui.key(("danmaku-input", playback, account), |ui| {
            let input = ui
                .text_input(&mut self.draft)
                .w_fill()
                .placeholder(if account.is_none() {
                    "登录后可发送直播弹幕"
                } else {
                    "发一条弹幕，回车发送"
                })
                .disabled(sending || account.is_none())
                .response();
            if input.changed() {
                self.sent = None;
            }
            if focus {
                ui.focus(&input);
            }
            (
                input.focused() || focus,
                input.submitted() && ui.input().preedit.is_empty(),
            )
        });
        let message = self.draft.trim();
        let count = message.chars().count();
        let valid = self.can_send(playback, count, seconds);
        let send = ui.row().items_center().gap(6).children(|ui| {
            if count > MAX_CHARS {
                ui.text(format_args!("{count}/{MAX_CHARS}"))
                    .text_sm()
                    .muted();
            }
            if let Some(ok) = self.sent {
                ui.text(if ok { "已发送" } else { "发送失败" }).text_sm();
            }
            ui.button(if sending { "发送中…" } else { "发送" })
                .primary()
                .small()
                .loading(sending)
                .disabled(!valid)
                .response()
        });
        self.active = focused || send.pressed();
        if (send.clicked() || submitted) && valid {
            let bvid = source.bvid.clone();
            let message = message.replace(['\n', '\r'], " ");
            self.sent = None;
            self.post.request(ui, client, |client| async move {
                if Some(client.account_uid()?) != account {
                    return Err(ApiError::InvalidResponse("登录状态已改变".into()));
                }
                match playback {
                    Playback::Live(room) => client.post_live_danmaku(room, &message).await,
                    Playback::Video(_, cid) => {
                        client.post_danmaku(cid, &bvid, &message, seconds).await
                    }
                    Playback::None => Err(ApiError::InvalidResponse("当前播放不支持弹幕".into())),
                }
            });
            ui.request_repaint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rigili_bilibili::SubtitleLine;

    fn pending_like(
        id: u64,
        likes: u32,
        liked: bool,
    ) -> (Like, std::sync::mpsc::Sender<Result<(), ApiError>>) {
        let (tx, job) = Job::controlled();
        (
            Like {
                id,
                likes,
                liked,
                job,
            },
            tx,
        )
    }

    #[tokio::test]
    async fn danmaku_likes_only_change_on_success() {
        let mut timed = Timed::default();
        timed.switch(Playback::Video(1, 2));
        timed.reactions.sync(Some(42));
        let (like, send) = pending_like(9, 7, true);
        timed.reactions.pending = Some(like);
        assert_eq!(timed.reaction(9, 7), (7, false, true));
        assert_eq!(timed.reaction(8, 2), (2, false, false));
        assert!(timed.reactions.poll().is_none());
        assert!(send.send(Ok(())).is_ok());
        assert!(matches!(timed.reactions.poll(), Some(Ok(()))));
        assert_eq!(timed.reaction(9, 7), (8, true, false));

        let (unlike, send) = pending_like(9, 8, false);
        timed.reactions.pending = Some(unlike);
        assert!(
            send.send(Err(ApiError::InvalidResponse(String::new())))
                .is_ok()
        );
        assert!(matches!(timed.reactions.poll(), Some(Err(_))));
        assert_eq!(timed.reaction(9, 7), (8, true, false));

        let (unlike, send) = pending_like(9, 8, false);
        timed.reactions.pending = Some(unlike);
        assert!(send.send(Ok(())).is_ok());
        assert!(matches!(timed.reactions.poll(), Some(Ok(()))));
        assert_eq!(timed.reaction(9, 7), (7, false, false));
    }

    #[tokio::test]
    async fn switching_account_or_video_discards_danmaku_reactions() {
        let mut timed = Timed::default();
        timed.switch(Playback::Video(1, 2));
        timed.reactions.sync(Some(42));
        for switch_account in [true, false] {
            timed.reactions.confirmed.insert(9, (8, true));
            let (like, send) = pending_like(10, 0, true);
            timed.reactions.pending = Some(like);
            if switch_account {
                timed.reactions.sync(Some(43));
            } else {
                timed.switch(Playback::Video(1, 3));
            }
            assert!(send.send(Ok(())).is_err());
            assert_eq!(timed.reaction(9, 7), (7, false, false));
            assert_eq!(timed.reaction(10, 0), (0, false, false));
        }
    }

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
    fn subtitle_retry_restores_chapters_without_changing_playback_start() -> anyhow::Result<()> {
        struct Retry(Timed, Arc<Client>, Source);
        impl cpui::App for Retry {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.0.request_languages(ui, &self.1, &mut self.2);
            }
        }
        let info = serde_json::from_str(
            r#"{"last_play_time":9000,"view_points":[{"type":2,"content":"开场"}]}"#,
        )?;
        let (send, job) = Job::controlled();
        let mut app = Retry(
            Timed::default(),
            Arc::new(Client::with_data_dir(None)?),
            Source::default(),
        );
        app.0.languages = Load::Pending(job);
        app.2.bvid = "BV1".into();
        app.2.start = Some(3.);
        assert!(send.send(Ok(Languages::from_retry(info))).is_ok());
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(100., 50., 1.)?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.2.chapters[0].title, "开场");
        assert!(app.2.subtitles.is_some());
        assert_eq!(app.2.start, Some(3.));
        Ok(())
    }

    #[test]
    fn subtitle_popup_selects_tracks_and_keeps_position_separate() -> anyhow::Result<()> {
        #[derive(Default)]
        struct Bar {
            timed: Timed,
            style: Style,
            open: bool,
        }
        impl cpui::App for Bar {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().fill().p(12).children(|ui| {
                    ui.spacer();
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.spacer();
                        self.open = self.timed.subtitle_button(ui, &mut self.style);
                    });
                });
            }
        }
        let mut app = Bar::default();
        let mut theme = crate::theme();
        theme.motion = 0.;
        let mut ctx = cpui::Context::new(theme);
        let mut screen =
            cpui::Offscreen::with_fonts(400., 440., 1.75, &crate::options(true).fonts)?;
        app.timed.switch(Playback::Video(1, 2));
        app.timed.languages = Load::Ready(Languages::new(std::iter::empty()));
        ctx.frame(&mut screen, &mut app);
        assert!(
            !ctx.accessibility()
                .nodes
                .iter()
                .any(|(_, n)| n.label() == Some("字幕"))
        );
        app.timed.languages = Load::Ready(Languages::new(
            [
                "中文（简体）",
                "English",
                "中文（繁體）",
                "日本語",
                "Deutsch",
                "Français",
                "Español",
                "Italiano",
                "한국어",
                "Português",
                "Bahasa Indonesia",
                "ภาษาไทย",
            ]
            .into_iter()
            .map(|name| SubtitleTrack {
                lan_doc: name.into(),
                subtitle_url: "//i0.hdslb.com/sub".into(),
                ..Default::default()
            }),
        ));
        ctx.frame(&mut screen, &mut app);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "字幕")?;
        ctx.frame(&mut screen, &mut app);
        assert!(app.open && !app.timed.subtitles);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "English")?;
        ctx.frame(&mut screen, &mut app);
        assert!(!app.open && app.timed.subtitles);
        assert_eq!(app.timed.languages.value().map(|l| l.selected), Some(1));
        app.style.y = 0.3;
        app.style.font_scale = 1.5;
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "字幕")?;
        ctx.frame(&mut screen, &mut app);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "字幕位置")?;
        ctx.frame(&mut screen, &mut app);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "恢复默认位置")?;
        assert_eq!(app.style.y, Style::default().y);
        assert_eq!(app.style.font_scale, 1.5);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "返回字幕列表")?;
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "关闭")?;
        assert!(!app.timed.subtitles && app.timed.danmaku);
        assert_eq!(app.timed.languages.value().map(|l| l.selected), Some(1));
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "字幕")?;
        ctx.input.pointer = Some((240., 280.));
        ctx.frame(&mut screen, &mut app);
        ctx.input.scroll = 400.;
        ctx.frame(&mut screen, &mut app);
        ctx.frame(&mut screen, &mut app);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "ภาษาไทย")?;
        assert_eq!(app.timed.languages.value().map(|l| l.selected), Some(11));
        Ok(())
    }

    #[test]
    fn closing_subtitles_preserves_track_and_only_switching_languages_reloads() {
        let mut languages = Languages {
            tracks: vec![SubtitleTrack::default(), SubtitleTrack::default()],
            selected: 1,
            file: Load::Ready(SubtitleFile { body: vec![] }),
            recovered: None,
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

    fn position(seconds: f64, seek: u64) -> PlayerStatus {
        PlayerStatus {
            time_pos: seconds,
            seek_id: seek,
            ..PlayerStatus::default()
        }
    }

    #[test]
    fn segment_request_survives_a_boundary_but_leaves_with_its_playback_window() {
        let mut feed = Feed {
            segment: Resource::ready(1, vec![item(359.)]),
            ..Feed::default()
        };
        feed.video_window(&position(361., 0), 8.);
        assert_eq!(feed.segment.key(), Some(&1));
        feed.video_window(&position(369., 0), 8.);
        assert!(feed.segment.key().is_none());
        assert!(feed.segment.value().is_none());
    }

    #[test]
    fn loads_current_first_and_preserves_only_active_cross_boundary_messages() {
        let mut timed = Timed::default();
        assert_eq!(timed.feed.video_window(&position(360., 0), 8.), [2, 1, 2]);
        timed.feed.insert(2, vec![item(360.), item(362.)]);
        timed.feed.insert(1, vec![item(353.), item(359.)]);
        timed.feed.video_window(&position(361., 0), 8.);
        assert_eq!(
            timed.visible(361.).1.map(|d| d.time).collect::<Vec<_>>(),
            [359., 360.]
        );
        assert_eq!(timed.feed.messages.scrolling.len(), 3);
        let batch = timed.visible(361.).0;
        timed.feed.video_window(&position(368., 0), 8.);
        assert_eq!(timed.feed.fetched, [2]);
        assert_eq!(timed.feed.messages.scrolling.len(), 1);
        assert_ne!(timed.visible(368.).0, batch);
        assert_eq!(timed.feed.video_window(&position(705., 0), 8.), [2, 2, 3]);
        assert!(timed.feed.messages.scrolling.is_empty());
        timed.feed.insert(3, vec![item(720.)]);
        timed.feed.video_window(&position(721., 0), 8.);
        assert_eq!(timed.feed.fetched, [2, 3]);
        assert_eq!(timed.visible(721.).1.count(), 1);
    }

    #[test]
    fn only_rewind_invalidates_the_current_segment() {
        let mut timed = Timed::fixture([item(10.), item(80.)]);
        timed.feed.video_window(&position(20., 0), 8.);
        assert_eq!(timed.feed.messages.scrolling.len(), 1);
        timed.feed.video_window(&position(19.9, 0), 8.);
        timed.feed.video_window(&position(70., 1), 8.);
        assert_eq!(timed.feed.fetched, [1]);
        let next = timed.feed.video_window(&position(10., 2), 8.);
        assert_eq!(next[0], 1);
        assert!(timed.feed.fetched.is_empty());
        assert!(timed.feed.messages.scrolling.is_empty());
        timed.feed.insert(1, vec![item(10.), item(80.)]);
        assert_eq!(timed.visible(10.).1.count(), 1);
        timed.feed.video_window(&position(3000., 3), 8.);
        assert!(timed.feed.messages.scrolling.is_empty());
        assert!(timed.feed.fetched.is_empty());
    }

    #[test]
    fn two_hours_of_playback_keep_only_active_and_upcoming_messages() {
        let mut timed = Timed::default();
        let mut fetched = 0;
        let mut peak = 0;
        for second in 0..7200 {
            let status = PlayerStatus {
                duration: 7200.,
                ..position(f64::from(second), 0)
            };
            let feed = &mut timed.feed;
            for segment in feed.video_window(&status, 8.) {
                if !feed.fetched.contains(&segment) {
                    fetched += 1;
                    let start = f64::from(segment - 1) * SEGMENT;
                    feed.insert(
                        segment,
                        (0..3600)
                            .map(|i| item(start + f64::from(i) / 10.))
                            .collect(),
                    );
                }
            }
            let queue = &feed.messages.scrolling;
            assert!(
                queue
                    .front()
                    .is_none_or(|item| item.time > status.time_pos - 8.)
            );
            peak = peak.max(queue.len());
        }
        assert_eq!(fetched, 20);
        assert_eq!(peak, 3829);
        assert_eq!(timed.feed.messages.scrolling.len(), 89);
        timed.composer.draft = "待发送".into();
        timed.toggle_danmaku();
        assert!(timed.feed.fetched.is_empty());
        assert_eq!(timed.feed.messages.scrolling.capacity(), 0);
        assert_eq!(timed.composer.draft, "待发送");
    }

    #[test]
    fn expires_each_mode_at_its_own_deadline_and_keeps_future_messages() {
        let mut timed = Timed::fixture([
            item(1.),
            Danmaku {
                mode: DanmakuMode::Top,
                ..item(2.)
            },
            Danmaku {
                mode: DanmakuMode::Bottom,
                ..item(3.)
            },
            Danmaku {
                mode: DanmakuMode::Reverse,
                ..item(4.)
            },
            item(300.),
        ]);
        let batch = timed.visible(5.).0;
        timed.feed.video_window(&position(6., 0), 8.);
        assert_eq!(timed.feed.messages.fixed.len(), 1);
        assert_eq!(timed.feed.messages.scrolling.len(), 3);
        assert_eq!(timed.visible(6.).0, batch);
        timed.feed.video_window(&position(12., 0), 8.);
        assert!(timed.feed.messages.fixed.is_empty());
        assert_eq!(timed.feed.messages.scrolling.len(), 1);
        assert_eq!(timed.feed.messages.scrolling[0].time, 300.);
        assert_eq!(timed.feed.fetched, [1]);
    }

    #[test]
    fn changing_scroll_speed_does_not_shorten_fixed_messages() {
        let mut timed = Timed::fixture([
            item(0.),
            Danmaku {
                mode: DanmakuMode::Top,
                ..item(0.)
            },
        ]);
        timed.scroll_seconds = 2.;
        assert_eq!(
            timed.visible(3.).1.map(|d| d.mode).collect::<Vec<_>>(),
            [DanmakuMode::Top]
        );
        timed.scroll_seconds = 24.;
        assert_eq!(timed.visible(20.).1.count(), 1);
    }

    #[test]
    fn density_never_shortens_the_visible_time_window() {
        let mut timed =
            Timed::fixture((0..=500).map(|i| item(i as f64 / 500.)).collect::<Vec<_>>());
        assert_eq!(timed.visible(2.).1.count(), 501);
        assert_eq!(timed.visible(2.).1.next().map(|d| d.time), Some(0.));
        assert_eq!(timed.visible(8.).1.count(), 500);
        assert_eq!(timed.visible(9.).1.count(), 0);
        assert_eq!(timed.visible(f64::NAN).1.count(), 0);
        timed.toggle_danmaku();
        assert_eq!(timed.visible(2.).1.count(), 0);
        assert!(lifetime(DanmakuMode::Advanced, 8.).is_none());
        assert!(lifetime(DanmakuMode::Code, 8.).is_none());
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
        timed.languages = Load::Failed(ApiError::InvalidResponse(String::new()));
        timed.switch(video);
        assert_eq!(timed.composer.draft, "待发送");
        timed.switch(Playback::Video(1, 4));
        assert!(timed.composer.draft.is_empty());
        assert!(matches!(timed.languages, Load::Idle));
        timed.switch(Playback::Live(1));
        timed.feed.messages.scrolling.push_back(item(8.));
        timed.composer.draft = "直播间草稿".into();
        timed.switch(Playback::Live(2));
        assert!(timed.feed.messages.scrolling.is_empty());
        assert!(timed.composer.draft.is_empty());
        assert!(timed.subtitles && !timed.danmaku);
        assert!(matches!(
            Playback::from_source(&source, &Target::Local(String::new())),
            Playback::None
        ));
    }

    fn live_fixture() -> (Live, std::sync::mpsc::SyncSender<(Instant, LiveDanmaku)>) {
        let (tx, stream) = Stream::fixture(LIVE_INBOX_CAPACITY, Job::pending());
        let live = Live {
            stream,
            last_time: None,
        };
        (live, tx)
    }

    #[tokio::test]
    async fn live_discards_stale_input_and_limits_queued_messages_while_paused() {
        let (mut live, tx) = live_fixture();
        let mut messages = Messages::default();
        let message = LiveDanmaku {
            text: "直播".into(),
            mode: DanmakuMode::Top,
            font_size: 20,
            color: 12,
        };
        let stale = Instant::now() - std::time::Duration::from_secs(5);
        assert!(tx.try_send((stale, message.clone())).is_ok());
        assert!(tx.try_send((Instant::now(), message.clone())).is_ok());
        live.drain(&mut messages, 9., 8.);
        assert_eq!(messages.fixed.len(), 1);
        assert_eq!(messages.fixed[0].time, 9.);
        for _ in 0..LIVE_INBOX_CAPACITY {
            assert!(tx.try_send((Instant::now(), message.clone())).is_ok());
            live.drain(&mut messages, 9., 8.);
        }
        assert_eq!(messages.fixed.len(), 1);
        assert!(tx.try_send((Instant::now(), message)).is_err());
        live.drain(&mut messages, 10., 8.);
        assert_eq!(messages.fixed.len(), LIVE_INBOX_CAPACITY + 1);
        live.drain(&mut messages, 13., 8.);
        assert_eq!(messages.fixed.len(), LIVE_INBOX_CAPACITY);
        live.drain(&mut messages, 14., 8.);
        assert!(messages.fixed.is_empty());
    }

    #[tokio::test]
    async fn switching_live_quality_restarts_the_timeline_without_rejoining() {
        let mut timed = Timed::default();
        timed.switch(Playback::Live(12));
        timed.composer.draft = "待发送".into();
        timed.feed.messages.scrolling.push_back(item(4.));
        let (live, tx) = live_fixture();
        timed.feed.live = Some(live);
        let message = |text: &str| {
            (
                Instant::now(),
                LiveDanmaku {
                    text: text.into(),
                    mode: DanmakuMode::Scroll,
                    font_size: 25,
                    color: 0xffffff,
                },
            )
        };
        assert!(tx.try_send(message("旧消息")).is_ok());
        let previous = timed.visible(4.).0;
        timed.restart_live_clock();
        assert!(timed.feed.messages.scrolling.is_empty());
        assert!(timed.visible(0.).0 != previous);
        assert_eq!(timed.composer.draft, "待发送");
        assert!(tx.try_send(message("新消息")).is_ok());
        let live = timed.feed.live.as_mut().expect("still subscribed");
        live.drain(&mut timed.feed.messages, 0., 8.);
        assert_eq!(timed.feed.messages.scrolling[0].text, "新消息");
    }

    #[test]
    fn inline_danmaku_bar_shrinks_and_stays_centered_on_wide_screens() -> anyhow::Result<()> {
        struct Bar(Timed, Arc<Client>, Source);
        impl cpui::App for Bar {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.row().w_fill().children(|ui| {
                    self.0
                        .bar(ui, &mut Style::default(), Some((&self.1, &self.2, 1.)));
                });
            }
        }
        let client = Arc::new(Client::with_data_dir(None)?);
        client.set_cookies([("DedeUserID".into(), "42".into())]);
        let source = Source {
            aid: 1,
            cid: 2,
            ..Default::default()
        };
        let mut timed = Timed::default();
        timed.switch(Playback::Video(source.aid, source.cid));
        let mut app = Bar(timed, client, source);
        for (width, scale) in [(300., 1.), (504., 1.), (1200., 1.75), (2160., 1.)] {
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(width, 56., scale)?;
            for _ in 0..3 {
                ctx.frame(&mut screen, &mut app);
            }
            let nodes = ctx.accessibility().nodes;
            let bounds = |text: &str| {
                nodes
                    .iter()
                    .find(|(_, node)| {
                        node.label() == Some(text) || node.placeholder() == Some(text)
                    })
                    .and_then(|(_, node)| node.bounds())
                    .ok_or_else(|| anyhow::anyhow!("missing {text}"))
            };
            let toggle = bounds("关闭弹幕")?;
            let settings = bounds("弹幕设置")?;
            let input = bounds("发一条弹幕，回车发送")?;
            let send = bounds("发送")?;
            let width = f64::from(width);
            let expected = (width - 24.).min(480.);
            assert!(
                (send.x1 - toggle.x0 - expected).abs() <= 1.,
                "{toggle:?} {send:?}"
            );
            assert!((toggle.x0 + send.x1 - width).abs() <= 1.);
            assert!(
                toggle.x1 < settings.x0
                    && settings.x1 < input.x0
                    && input.x0 < input.x1
                    && input.x1 < send.x0
            );
        }
        Ok(())
    }

    #[test]
    fn live_composer_is_visible_when_logged_out_and_can_focus_after_login() -> anyhow::Result<()> {
        struct LiveBar(Timed, Arc<Client>, bool, Source);
        impl cpui::App for LiveBar {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if ui.shortcut_pressed(cpui::Shortcut::new('/')) {
                    self.0.focus_composer(ui, &self.1);
                }
                if self.2 {
                    self.0.bar(
                        ui,
                        &mut Style::default(),
                        Some((&self.1, &self.3, f64::NAN)),
                    );
                } else {
                    self.0.composer_row(ui, &self.1, &self.3, f64::NAN);
                }
            }
        }
        for (width, inline) in [(320., false), (960., true)] {
            let source = crate::source::live_source(
                42,
                rigili_bilibili::LivePlayback {
                    urls: vec!["https://live.invalid/stream".into()],
                    ..Default::default()
                },
            )
            .map_err(anyhow::Error::msg)?;
            assert!(!Playback::Live(7).matches_source(&source));
            let mut app = LiveBar(
                Timed::default(),
                Arc::new(Client::with_data_dir(None)?),
                inline,
                source,
            );
            app.0.switch(Playback::Live(42));
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(width, 64., 1.)?;
            ctx.frame(&mut screen, &mut app);
            let tree = ctx.accessibility();
            assert!(tree.nodes.iter().any(|(_, node)| {
                node.placeholder() == Some("登录后可发送直播弹幕") && node.is_disabled()
            }));
            app.1.set_cookies([("DedeUserID".into(), "42".into())]);
            ctx.input.push_shortcut(cpui::Shortcut::new('/'));
            ctx.frame(&mut screen, &mut app);
            ctx.input.text = "直播测试".into();
            ctx.frame(&mut screen, &mut app);
            ctx.frame(&mut screen, &mut app);
            let tree = ctx.accessibility();
            assert!(
                tree.nodes.iter().any(|(id, node)| {
                    *id == tree.focus && node.value() == Some("直播测试")
                })
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|(_, node)| { node.label() == Some("发送") && !node.is_disabled() })
            );
        }
        Ok(())
    }

    #[test]
    fn validates_live_and_video_danmaku_before_sending() {
        let mut composer = Composer {
            draft: "弹".repeat(MAX_CHARS),
            ..Composer::default()
        };
        let video = Playback::Video(1, 2);
        let live = Playback::Live(1);
        assert!(!composer.can_send(video, 1, 0.));
        assert!(!composer.can_send(live, 1, 0.));
        composer.account = Some(1);
        for playback in [live, video] {
            assert!(!composer.can_send(playback, 0, 0.));
            assert!(!composer.can_send(playback, MAX_CHARS + 1, 0.));
            assert!(composer.can_send(playback, composer.draft.chars().count(), 0.));
        }
        assert!(!composer.can_send(video, 1, f64::NAN));
        assert!(composer.can_send(live, 1, f64::NAN));
        assert!(!composer.can_send(Playback::Live(0), 1, 0.));
        assert!(!composer.can_send(Playback::None, 1, 0.));
    }

    #[tokio::test]
    async fn live_composer_waits_for_ack_and_keeps_failed_drafts() {
        let mut timed = Timed::default();
        timed.switch(Playback::Live(42));
        timed.composer.account = Some(1);
        timed.composer.draft = "待发送".into();
        for ack in [Err(ApiError::InvalidResponse(String::new())), Ok(())] {
            let ok = ack.is_ok();
            let (tx, post) = ApiAction::controlled();
            timed.composer.post = post;
            assert!(!timed.composer.can_send(timed.playback, 3, 0.));
            assert!(timed.composer.poll().is_none());
            assert!(tx.send(ack).is_ok());
            assert_eq!(timed.composer.poll().map(|v| v.is_ok()), Some(ok));
            assert_eq!(timed.composer.sent, Some(ok));
            assert_eq!(timed.composer.draft.is_empty(), ok);
            assert!(!timed.composer.post.is_pending());
        }
    }
}
