use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use cpui::{Align, CursorIcon, IconName, Rect, Side, Ui};
use rigili_bilibili::{
    ApiError, Client, Danmaku, DanmakuMode, LiveDanmaku, SubtitleFile, SubtitleTrack,
};
use tokio::sync::mpsc;

use crate::tooltip::{self, Hint};
use crate::{Job, Load, Target, preferences::Style, source::Source};

const SEGMENT: f64 = 360.;
const MAX_SCROLL_SECONDS: f64 = 30.;
pub(crate) const FIXED_SECONDS: f64 = 4.;
const MAX_LIVE: usize = 600;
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

#[derive(Default)]
pub(crate) struct BarResponse {
    pub(crate) interacting: bool,
    pub(crate) show_list: bool,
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
        Self {
            feed: Feed {
                items: items.into(),
                ..Feed::default()
            },
            ..Self::default()
        }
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

    pub(crate) fn tick(
        &mut self,
        ui: &mut Ui<'_>,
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
                if self.reactions.account.is_some() {
                    self.reactions.sync(client.account_uid().ok());
                    if let Some(Err(error)) = self.reactions.poll() {
                        ui.toast(crate::library::failure(&error)).danger();
                    }
                }
                self.request_languages(ui, client, source);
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

    fn request_languages(&mut self, ui: &Ui<'_>, client: &Arc<Client>, source: &Source) {
        if !matches!(self.languages, Load::Idle) {
            return;
        }
        if let Some(info) = &source.subtitles {
            self.languages = Load::Ready(Languages::new(info.tracks().cloned()));
            return;
        }
        if source.bvid.is_empty() {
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

    pub(crate) fn visible(&self, seconds: f64) -> (Batch, impl Iterator<Item = &Danmaku>) {
        let items = &self.feed.items;
        let end = if self.danmaku && seconds.is_finite() {
            items.partition_point(|item| item.time <= seconds)
        } else {
            0
        };
        let batch = Batch {
            generation: self.feed.generation,
            end: self.feed.live.as_ref().map_or(0, |live| live.first) + end,
        };
        let from = seconds - self.scroll_seconds.max(FIXED_SECONDS);
        let start = items[..end].partition_point(|item| item.time <= from);
        let messages = items[start..end].iter().filter(move |item| {
            let duration = match item.mode {
                DanmakuMode::Top | DanmakuMode::Bottom => FIXED_SECONDS,
                _ => self.scroll_seconds,
            };
            item.time > seconds - duration
        });
        (batch, messages)
    }

    pub(crate) fn focus_composer(&mut self, ui: &mut Ui<'_>, client: &Client) {
        if !matches!(self.playback, Playback::Video(..)) || self.composer.post.is_some() {
            return;
        }
        if client.account_uid().is_err() {
            ui.toast("请先登录再发送弹幕");
            return;
        }
        self.composer.focus_requested = true;
    }

    pub(crate) fn composing(&self) -> bool {
        self.composer.focus_requested || self.composer.active || self.composer.post.is_some()
    }

    pub(crate) fn composer_row(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        seconds: f64,
    ) {
        ui.row().w_fill().justify_center().children(|ui| {
            ui.row()
                .w_fill()
                .max_w(COMPOSER_WIDTH)
                .items_center()
                .gap(6)
                .children(|ui| {
                    self.composer.ui(ui, client, source, seconds, true);
                });
        });
    }

    pub(crate) fn bar(
        &mut self,
        ui: &mut Ui<'_>,
        style: &mut Style,
        composer: Option<(&Arc<Client>, &Source, f64)>,
    ) -> BarResponse {
        if self.playback == Playback::None {
            ui.spacer();
            return BarResponse::default();
        }
        let composer = composer
            .filter(|(_, source, _)| self.playback == Playback::Video(source.aid, source.cid));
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
                            self.danmaku = !self.danmaku;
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
                            self.composer.ui(ui, client, source, seconds, true);
                        }
                        BarResponse {
                            interacting: popup.is_some(),
                            show_list: popup == Some(true),
                        }
                    })
            })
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
                    Playback::Video(aid, cid) if (aid, cid) == (source.aid, source.cid) => false,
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

    pub(crate) fn has_subtitles(&self) -> bool {
        self.languages.value().is_some_and(|l| !l.tracks.is_empty())
    }

    pub(crate) fn subtitle_button(&mut self, ui: &mut Ui<'_>, style: &mut Style) -> bool {
        if !self.has_subtitles() && !matches!(self.languages, Load::Pending(_) | Load::Failed) {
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
                    Load::Failed => {
                        if ui.button("重新获取字幕").small().ghost().clicked() {
                            self.languages = Load::Idle;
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

fn danmaku_settings(ui: &mut Ui<'_>, style: &mut Style) -> bool {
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
    let (toggle, show_list) = ui.row().w_fill().items_center().children(|ui| {
        let toggle = ui
            .button(if detailed {
                "常用选项"
            } else {
                "精细调节"
            })
            .small()
            .ghost()
            .clicked();
        ui.spacer();
        (toggle, ui.button("弹幕列表").small().ghost().clicked())
    });
    if toggle {
        ui.local_mut("detailed", || false, |value| *value = !detailed);
        ui.request_repaint();
    }
    if show_list {
        ui.close_popover();
    }
    show_list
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
                Load::Failed => {
                    if ui.button("字幕加载失败，重试").small().ghost().clicked() {
                        self.file = Load::Idle;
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Batch {
    generation: u64,
    end: usize,
}

#[derive(Default)]
struct Feed {
    generation: u64,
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
            self.generation = self.generation.wrapping_add(1);
            self.loaded.retain(keep);
            self.items.retain(|item| keep(&segment_at(item.time)));
        }
        self.failed.retain(keep);
        if self.pending.as_ref().is_some_and(|(i, _)| !keep(i)) {
            self.pending = None;
        }
    }

    fn insert(&mut self, index: u32, items: Vec<Danmaku>) {
        self.generation = self.generation.wrapping_add(1);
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
                    .response()
                    .hint(ui, "切换弹幕  D");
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
                let (text, response) = row.children_with_response(|ui| {
                    let time = item.time as u64;
                    ui.text(format_args!("{:02}:{:02}", time / 60, time % 60))
                        .text_sm()
                        .tabular_nums(true)
                        .muted();
                    ui.text(&item.text).text_sm().truncate().w_fill().response()
                });
                text.hint_for(ui, &response, &item.text);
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
    ) {
        let focus = std::mem::take(&mut self.focus_requested) && self.post.is_none();
        let account = client.account_uid().ok();
        if self.account != account {
            *self = Self {
                account,
                ..Self::default()
            };
        }
        if account.is_none() {
            if !inline {
                ui.text("登录后可发送弹幕").text_sm().muted().truncate();
            }
            return;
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
                    .response()
            });
        self.active = focused || send.pressed();
        if (send.clicked() || submitted) && valid {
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
        let (tx, result) = std::sync::mpsc::channel();
        let job = Job {
            result,
            task: tokio::spawn(std::future::pending()),
        };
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
            timed.visible(361.).1.map(|d| d.time).collect::<Vec<_>>(),
            [359., 360.]
        );
        assert_eq!(timed.visible(353.).1.count(), 1);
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
            timed.visible(3.).1.map(|d| d.mode).collect::<Vec<_>>(),
            [DanmakuMode::Top]
        );
        timed.scroll_seconds = 24.;
        assert_eq!(timed.visible(20.).1.count(), 1);
    }

    #[test]
    fn density_never_shortens_the_visible_time_window() {
        let mut timed = Timed::default();
        timed.feed.items = (0..=500).map(|i| item(i as f64 / 500.)).collect();
        assert_eq!(timed.visible(2.).1.count(), 501);
        assert_eq!(timed.visible(2.).1.next().map(|d| d.time), Some(0.));
        assert_eq!(timed.visible(8.).1.count(), 500);
        assert_eq!(timed.visible(9.).1.count(), 0);
        assert_eq!(timed.visible(f64::NAN).1.count(), 0);
        timed.danmaku = false;
        assert_eq!(timed.visible(2.).1.count(), 0);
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
