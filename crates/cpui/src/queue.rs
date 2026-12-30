use std::sync::Arc;

use cpui::{Color, CursorIcon, IconName, Key, Rect, Shortcut, Sizing, Ui};
use rigili_bilibili::{ApiError, Client};

use crate::info::{Browser, Group, Rows};
use crate::player::SIDEBAR_FOCUS_WIDTH;
use crate::source::Source;
use crate::tooltip::{self, Hint};
use crate::{
    Action, Panel, Target,
    request::{Load, Resource},
};

type Entry = (String, Target);
const LOADING: &str = "正在加载…";
const FAILED: &str = "加载失败";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Sound {
    pub(crate) volume: f64,
    pub(crate) muted: bool,
    pub(crate) paused: bool,
}

impl Default for Sound {
    fn default() -> Self {
        Self {
            volume: 100.,
            muted: false,
            paused: false,
        }
    }
}

struct Tab {
    id: u64,
    sound: Sound,
    target: Target,
    title: String,
    resume: Option<f64>,
    playlist: Playlist,
    nav: Navigation,
    info: Browser,
}

impl Tab {
    fn indicators(&self, audio: bool) -> String {
        let mut suffix = String::new();
        if audio {
            suffix.push('♫');
        }
        let future = self.playlist.future_len();
        if future > 0 {
            if audio {
                suffix.push(' ');
            }
            suffix.push_str(&format!("+{future}"));
        }
        suffix
    }
}

#[derive(Default)]
pub(crate) struct Queue {
    tabs: Vec<Tab>,
    next_id: u64,
    revealed_tab: Option<u64>,
    active: usize,
    pending: Playlist,
    author: Resource<String, u64>,
}

impl Queue {
    pub(crate) fn open(&mut self, target: Target, new_tab: bool, previous_seconds: Option<f64>) {
        self.author.invalidate();
        if new_tab || self.tabs.is_empty() {
            self.remember(previous_seconds);
            let mut playlist = std::mem::take(&mut self.pending);
            let title = playlist.open(&target).to_owned();
            self.active = (self.active + 1).min(self.tabs.len());
            self.next_id += 1;
            self.tabs.insert(
                self.active,
                Tab {
                    id: self.next_id,
                    sound: Sound::default(),
                    target,
                    title,
                    resume: None,
                    playlist,
                    nav: Navigation::default(),
                    info: Browser::default(),
                },
            );
        } else {
            let tab = &mut self.tabs[self.active];
            let same_archive = matches!((tab.target.video_ids(), target.video_ids()),
                (Some((a, _)), Some((b, _)))
                    if !a.is_empty() && a == b);
            let title = tab.playlist.open(&target);
            if !same_archive || matches!(tab.title.as_str(), LOADING | FAILED) {
                title.clone_into(&mut tab.title);
            }
            if !same_archive {
                tab.info = Browser::default();
            }
            tab.target = target;
            tab.resume = None;
            tab.sound.paused = false;
            tab.nav.selected = None;
            tab.nav.top = None;
        }
    }

    pub(crate) fn open_or_select(
        &mut self,
        target: Target,
        new_tab: bool,
        previous_seconds: Option<f64>,
        source: Option<&Source>,
    ) -> bool {
        if new_tab
            && let Some(index) = self.tabs.iter().position(|tab| {
                same_tab(&tab.target, &target)
                    || tab
                        .playlist
                        .current
                        .is_some_and(|i| same_tab(&tab.playlist.nodes[i].entry.1, &target))
            })
        {
            return self.select(index, previous_seconds);
        }
        if !new_tab
            && matches!(target, Target::Episode(_))
            && let Some(source) = source
            && let Some(entry) = source.parts.iter().find(|(_, part)| *part == target)
            && let Some(tab) = self.tabs.get_mut(self.active)
            && let Some(index) = tab.playlist.current
            && tab.playlist.find(&target).is_none()
        {
            tab.playlist.nodes[index].entry.clone_from(entry);
        }
        self.open(target, new_tab, previous_seconds);
        true
    }

    pub(crate) fn id(&self) -> Option<u64> {
        self.tabs.get(self.active).map(|tab| tab.id)
    }

    pub(crate) fn target(&self, id: u64) -> Option<&Target> {
        self.tabs
            .iter()
            .find(|tab| tab.id == id)
            .map(|tab| &tab.target)
    }

    pub(crate) fn contains(&self, id: u64) -> bool {
        self.target(id).is_some()
    }

    pub(crate) fn sound(&self) -> Sound {
        self.tabs
            .get(self.active)
            .map(|tab| tab.sound)
            .unwrap_or_default()
    }

    pub(crate) fn set_sound(&mut self, sound: Sound) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.sound = sound;
        }
    }

    pub(crate) fn finish_background(&mut self, id: u64, seconds: Option<f64>) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == id) {
            tab.resume = seconds;
        }
    }

    pub(crate) fn current(&self) -> Option<&Target> {
        self.tabs.get(self.active).map(|tab| &tab.target)
    }

    pub(crate) fn resume(&self) -> Option<f64> {
        self.tabs.get(self.active)?.resume
    }

    pub(crate) fn resolved(&mut self, source: &Source) {
        let Some(tab) = self.tabs.get_mut(self.active) else {
            return;
        };
        if let Some(episode) = source.episode {
            tab.target = Target::Episode(episode.ep_id);
        } else if source.cid != 0 {
            match &mut tab.target {
                Target::Video { bvid, cid, .. } if *bvid == source.bvid => *cid = source.cid,
                Target::History { bvid, .. } if *bvid == source.bvid => {
                    tab.target = crate::source::video_target(std::mem::take(bvid), source.cid);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn title(&mut self, name: &str) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            name.clone_into(&mut tab.title);
            if let Some(index) = tab.playlist.current {
                name.clone_into(&mut tab.playlist.nodes[index].entry.0);
            }
        }
    }

    pub(crate) fn load_failed(&mut self) {
        if self.active_title() == Some(LOADING) {
            self.title(FAILED);
        }
    }

    fn remember(&mut self, seconds: Option<f64>) {
        if let Some(tab) = self.tabs.get_mut(self.active)
            && !matches!(tab.target, Target::Live(_))
            && let Some(seconds) = seconds.filter(|s| s.is_finite() && *s >= 0.)
        {
            tab.resume = Some(seconds);
        }
    }

    fn select(&mut self, index: usize, seconds: Option<f64>) -> bool {
        if index == self.active || index >= self.tabs.len() {
            return false;
        }
        self.remember(seconds);
        self.active = index;
        self.author.invalidate();
        true
    }

    fn close(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        self.tabs.remove(index);
        if index < self.active {
            self.active -= 1;
        } else if index == self.active {
            self.active = index.min(self.tabs.len().saturating_sub(1));
            self.author.invalidate();
            return true;
        }
        false
    }

    pub(crate) fn active_title(&self) -> Option<&str> {
        self.tabs.get(self.active).map(|tab| tab.title.as_str())
    }

    pub(crate) fn future_len(&self) -> usize {
        self.tabs
            .get(self.active)
            .map_or(0, |tab| tab.playlist.future_len())
    }

    pub(crate) fn tabs(
        &mut self,
        ui: &mut Ui<'_>,
        seconds: Option<f64>,
        playing: impl Fn(u64) -> bool,
    ) -> bool {
        let mut next = self.active;
        let mut closed = None;
        let theme = ui.theme();
        ui.scroll()
            .flex_row()
            .scrollbar(cpui::Scrollbar::Never)
            .w_fill()
            .min_w(0)
            .h_fill()
            .gap(0)
            .children(|ui| {
                for (index, tab) in self.tabs.iter().enumerate() {
                    ui.key(tab.id, |ui| {
                        let active = index == self.active;
                        let indicators = tab.indicators(playing(tab.id));
                        let (title, response) = ui
                            .row()
                            .w(200)
                            .h_fill()
                            .pl(12)
                            .pr(2)
                            .gap(6)
                            .items_center()
                            .when(active, |tab| {
                                tab.bg(theme.background.mix(cpui::Color::hex(0), 0.42))
                            })
                            .hover(|s| s.bg(theme.surface))
                            .children_with_response(|ui| {
                                let title = ui
                                    .text(&tab.title)
                                    .w_fill()
                                    .truncate()
                                    .text_size(14)
                                    .response();
                                ui.text(indicators).text_size(12).text_color(theme.accent);
                                if tooltip::small_button(
                                    ui,
                                    "关闭标签页",
                                    IconName::Close,
                                    |b| b.response(),
                                )
                                .hint(ui, "关闭标签页")
                                .clicked()
                                {
                                    closed = Some(index);
                                }
                                ui.column().w(1).h_fill().bg(theme.border).children(|_| {});
                                title
                            });
                        title.hint_for(ui, &response, &tab.title);
                        if active && self.revealed_tab != Some(tab.id) {
                            ui.scroll_into_view(&response);
                            self.revealed_tab = Some(tab.id);
                        }
                        if response.hovered() {
                            ui.set_cursor(CursorIcon::Pointer);
                        }
                        if response.middle_clicked() {
                            closed = Some(index);
                        } else if response.clicked() {
                            next = index;
                        }
                    });
                }
            });
        if let Some(index) = closed {
            ui.request_repaint();
            return self.close(index);
        }
        if self.select(next, seconds) {
            ui.request_repaint();
            return true;
        }
        false
    }

    pub(crate) fn tab_shortcuts(&mut self, ui: &mut Ui<'_>, seconds: Option<f64>) -> bool {
        let count = self.tabs.len();
        if count == 0 {
            return false;
        }
        if ui.shortcut_pressed(Shortcut::new('w').ctrl()) {
            ui.request_repaint();
            return self.close(self.active);
        }
        let backward = ui.shortcut_pressed(Shortcut::new(Key::Tab).shift());
        if count < 2 || !(backward || ui.shortcut_pressed(Shortcut::new(Key::Tab))) {
            return false;
        }
        ui.take_key(Key::Tab);
        let next = if backward {
            self.active.checked_sub(1).unwrap_or(count - 1)
        } else {
            (self.active + 1) % count
        };
        ui.request_repaint();
        self.select(next, seconds)
    }

    pub(crate) fn enqueue(&mut self, title: String, target: Target) {
        let playlist = self
            .tabs
            .get_mut(self.active)
            .map_or(&mut self.pending, |tab| &mut tab.playlist);
        playlist.append((title, target));
    }

    pub(crate) fn step(&self, source: &Source, parts: bool, forward: bool) -> Option<Target> {
        if parts {
            let rows = Rows::new(source);
            if let Some(i) = rows.current(Group::Season)
                && self.current()?.video_ids()?.0 == source.bvid
            {
                return rows.adjacent_in_season(i, forward);
            }
            let i = self.position(source, &source.parts)?;
            let next = if forward { i + 1 } else { i.checked_sub(1)? };
            return Some(source.parts.get(next)?.1.clone());
        }
        let playlist = self
            .tabs
            .get(self.active)
            .map_or(&self.pending, |tab| &tab.playlist);
        let index = match playlist.current {
            Some(i) if forward => playlist.child(i, true)?,
            Some(i) => playlist.parent(i)?,
            None if forward => 0,
            None => return None,
        };
        Some(playlist.nodes.get(index)?.entry.1.clone())
    }

    pub(crate) fn advance(&self, source: &Source) -> Option<Target> {
        if matches!(self.current()?, Target::Live(_)) {
            return None;
        }
        self.step(source, true, true)
            .or_else(|| self.step(source, false, true))
    }

    fn position(&self, source: &Source, entries: &[Entry]) -> Option<usize> {
        let find = |item| entries.iter().position(|(_, t)| media(t) == Some(item));
        let current = match self.current()? {
            Target::History { bvid, .. } if *bvid == source.bvid => Media::Video(bvid, source.cid),
            target => media(target)?,
        };
        if let Some(i) = find(current) {
            return Some(i);
        }
        match current {
            Media::Video(bvid, 0) if bvid == source.bvid => find(Media::Video(bvid, source.cid)),
            Media::Video(bvid, _) => find(Media::Video(bvid, 0)),
            _ => None,
        }
    }

    pub(crate) fn previous_pressed(ui: &Ui<'_>) -> bool {
        ui.shortcut_pressed(Shortcut::new(',').shift()) || ui.shortcut_pressed(Shortcut::new('<'))
    }

    pub(crate) fn step_shortcut(&self, ui: &Ui<'_>, source: &Source) -> Option<Action> {
        if Self::previous_pressed(ui) {
            return self.step(source, false, false).map(Action::Open);
        }
        for (key, symbol, parts, forward) in [
            ('[', '{', true, false),
            (']', '}', true, true),
            ('.', '>', false, true),
        ] {
            if ui.shortcut_pressed(Shortcut::new(key).shift())
                || ui.shortcut_pressed(Shortcut::new(symbol))
            {
                return self.step(source, parts, forward).map(Action::Open);
            }
        }
        None
    }

    pub(crate) fn panel_shortcuts(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        panel: &mut Panel,
        expanded: &mut bool,
    ) -> Option<Action> {
        let author = source.author();
        let pressed = |key| ui.shortcut_pressed(Shortcut::new(key));
        let open_author = pressed('a');
        if let Some(key) = ['p', 'x', 'c', 'v', '[', ']']
            .into_iter()
            .find(|&c| pressed(c))
            && !matches!(self.current(), Some(Target::Live(_)))
        {
            switch_panel(panel, expanded, key);
            ui.request_repaint();
        }
        if !*expanded || *panel != Panel::Details {
            self.author.invalidate();
            return author
                .filter(|&id| open_author && id != 0)
                .map(|id| Action::Open(Target::Space(id)));
        }
        let selected = self.tabs.get(self.active)?.info.related();
        let Some(video) = selected.and_then(|i| source.related().get(i)) else {
            self.author.invalidate();
            let mid = author.filter(|&id| open_author && id != 0)?;
            return Some(Action::Open(Target::Space(mid)));
        };
        let bvid = &video.bvid;
        if open_author && video.owner.mid != 0 {
            self.author.invalidate();
            return Some(Action::Open(Target::Space(video.owner.mid)));
        }
        if !open_author && self.author.key() != Some(bvid) {
            self.author.invalidate();
            return None;
        }
        let mid = match self.author.load(ui, client, bvid, |client, id| async move {
            let view = client.view(&id).await?;
            if view.bvid != id || view.owner.mid == 0 {
                return Err(ApiError::InvalidResponse("视频作者信息不匹配".into()));
            }
            Ok(view.owner.mid)
        }) {
            Load::Ready(mid) => Some(*mid),
            Load::Failed(_) => None,
            _ => return None,
        };
        self.author.invalidate();
        mid.map(|id| Action::Open(Target::Space(id)))
    }

    pub(crate) fn info(&mut self) -> Option<(&mut Browser, &Playlist)> {
        let tab = self.tabs.get_mut(self.active)?;
        Some((&mut tab.info, &tab.playlist))
    }

    pub(crate) fn navigating(&self, panel: Panel) -> bool {
        self.tabs.get(self.active).is_some_and(|tab| match panel {
            Panel::Details => tab.info.active(),
            Panel::Playlist => tab.nav.active,
            _ => false,
        })
    }

    pub(crate) fn playlist_ui(&mut self, ui: &mut Ui<'_>, interactive: bool) -> Option<Action> {
        let tab = self.tabs.get_mut(self.active)?;
        let nav = &mut tab.nav;
        let playlist = &mut tab.playlist;
        let mut reveal = nav.sync(playlist.visible.len(), playlist.playing());
        if interactive && nav.active && crate::back::page(ui) {
            nav.active = false;
            ui.request_repaint();
        }
        if interactive
            && let Some(key) = ['i', 'j', 'k', 'h', 'l']
                .into_iter()
                .find(|&key| (key == 'i' || nav.active) && ui.shortcut_pressed(Shortcut::new(key)))
        {
            nav.navigate(key, playlist);
            if key == 'i' && nav.active {
                ui.clear_focus();
            }
            ui.request_repaint();
            reveal = true;
        }
        let choice = ui.key(("player-playlist", tab.id), |ui| {
            ui.column()
                .fill()
                .min_w(0)
                .min_h(0)
                .overflow_hidden()
                .px(5)
                .gap(4)
                .children(|ui| {
                    ui.row().w_fill().p(8).items_center().children(|ui| {
                        let hint = if nav.active {
                            "H/L 分支 · J/K 选择 · O 播放"
                        } else {
                            "单击选中 · 双击播放 · I 导航"
                        };
                        ui.text(hint).text_sm().muted().w_fill().truncate();
                        if playlist.future_len() > 0
                            && ui
                                .button("清空后续")
                                .small()
                                .ghost()
                                .disabled(!interactive)
                                .clicked()
                        {
                            playlist.clear_future();
                            nav.selected = playlist.playing();
                            nav.reveal = true;
                            ui.request_repaint();
                        }
                    });
                    if playlist.visible.is_empty() {
                        ui.column().fill().center().children(|ui| {
                            ui.text("播放列表为空").muted();
                        });
                        return None;
                    }
                    nav.show(ui, playlist, reveal)
                })
        });
        let (index, command) = choice.filter(|_| interactive)?;
        let (_, target) = playlist.entry(index)?;
        match command {
            Command::Select => {
                nav.active = true;
                nav.selected = Some(index);
                nav.reveal = true;
                ui.clear_focus();
                ui.request_repaint();
                None
            }
            Command::Play => Some(Action::Open(target.clone())),
            Command::NewTab => Some(Action::NewTab(target.clone())),
            Command::ToggleBranch => {
                let node = playlist.visible[index];
                nav.selected = playlist.horizontal(index, playlist.nodes[node].collapsed);
                nav.reveal = true;
                ui.request_repaint();
                None
            }
            Command::Remove => {
                if playlist.remove(index) {
                    nav.selected = playlist.playing();
                    nav.reveal = true;
                    ui.request_repaint();
                }
                None
            }
        }
    }
}

pub(crate) fn sync_scroll(
    ui: &mut Ui<'_>,
    list: &cpui::Response,
    top: &mut Option<(usize, f32)>,
    reveal: bool,
    selected: Option<usize>,
) {
    let mounted = ui.scroll_metrics(list).is_some();
    if reveal || (!mounted && top.is_none()) {
        match selected {
            Some(0) => ui.set_top_row(list, 0, 0.),
            Some(row) => ui.scroll_to_row(list, row),
            None => {}
        }
    } else if mounted {
        *top = Some(ui.top_row(list));
    } else if let Some((row, offset)) = *top {
        ui.set_top_row(list, row, offset);
    }
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Media<'a> {
    Video(&'a str, u64),
    Episode(u64),
    Season(u64),
    Live(u64),
    Local(&'a str),
}

fn media(target: &Target) -> Option<Media<'_>> {
    Some(match target {
        Target::Video { bvid, cid, .. } | Target::History { bvid, cid } => Media::Video(bvid, *cid),
        Target::Episode(id) => Media::Episode(*id),
        Target::Season(id) => Media::Season(*id),
        Target::Live(id) => Media::Live(*id),
        Target::Local(path) => Media::Local(path),
        _ => return None,
    })
}

fn same_tab(left: &Target, right: &Target) -> bool {
    match (media(left), media(right)) {
        (Some(Media::Video(a, _)), Some(Media::Video(b, _))) => a == b,
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

struct Node {
    entry: Entry,
    depth: usize,
    preferred: bool,
    collapsed: bool,
    track: Track,
}

#[derive(Default)]
pub(crate) struct Playlist {
    // Preorder keeps each branch contiguous even when its rows are hidden.
    nodes: Vec<Node>,
    current: Option<usize>,
    visible: Vec<usize>,
    last_lane: usize,
}

impl Playlist {
    fn entry(&self, row: usize) -> Option<&Entry> {
        Some(&self.nodes[*self.visible.get(row)?].entry)
    }

    pub(crate) fn upcoming_position(&self, target: &Target) -> Option<usize> {
        let current = self.current?;
        let index =
            (current + 1..self.end(current)).find(|&i| same_tab(&self.nodes[i].entry.1, target))?;
        self.visible.binary_search(&index).ok()
    }

    fn parent(&self, index: usize) -> Option<usize> {
        let depth = self.nodes[index].depth;
        self.nodes[..index].iter().rposition(|n| n.depth < depth)
    }

    fn end(&self, index: usize) -> usize {
        let depth = self.nodes[index].depth;
        (index + 1..self.nodes.len())
            .find(|&i| self.nodes[i].depth <= depth)
            .unwrap_or(self.nodes.len())
    }

    fn child(&self, index: usize, preferred: bool) -> Option<usize> {
        let first = index + 1;
        let depth = self.nodes[index].depth + 1;
        if self.nodes.get(first)?.depth != depth {
            return None;
        }
        if !preferred || self.nodes[first].preferred {
            return Some(first);
        }
        (first + 1..self.end(index))
            .find(|&i| self.nodes[i].depth == depth && self.nodes[i].preferred)
            .or(Some(first))
    }

    fn rebuild(&mut self) {
        // In reverse preorder, each pending sibling group needs one line back to its parent.
        let mut pending = Vec::new();
        self.last_lane = 0;
        for node in self.nodes.iter_mut().rev() {
            while pending.last().is_some_and(|&depth| depth > node.depth) {
                pending.pop();
            }
            let fork = pending.last() == Some(&node.depth);
            node.track = Track {
                lane: pending.len(),
                fork,
            };
            self.last_lane = self.last_lane.max(node.track.lane);
            if !fork {
                pending.push(node.depth);
            }
        }
        self.visible.clear();
        let mut i = 0;
        while i < self.nodes.len() {
            self.visible.push(i);
            i = if self.nodes[i].collapsed {
                self.end(i)
            } else {
                i + 1
            };
        }
    }

    fn future_len(&self) -> usize {
        self.current.map_or(0, |i| self.end(i) - i - 1)
    }

    fn clear_future(&mut self) {
        if let Some(i) = self.current {
            let end = self.end(i);
            self.nodes.drain(i + 1..end);
            self.nodes[i].collapsed = false;
            self.rebuild();
        }
    }

    fn playing(&self) -> Option<usize> {
        self.visible.binary_search(&self.current?).ok()
    }

    fn find(&self, target: &Target) -> Option<usize> {
        let item = media(target)?;
        self.nodes
            .iter()
            .position(|n| media(&n.entry.1) == Some(item))
    }

    fn open(&mut self, target: &Target) -> &str {
        let index = if let Some(i) = self.find(target) {
            i
        } else if let Some(i) = self.current
            && same_tab(&self.nodes[i].entry.1, target)
        {
            self.nodes[i].entry.1 = target.clone();
            i
        } else {
            self.insert(self.current, (LOADING.into(), target.clone()))
        };
        self.current = Some(index);
        self.nodes[index].collapsed = false;
        let mut child = index;
        while let Some(parent) = self.parent(child) {
            self.nodes[parent].collapsed = false;
            if !self.nodes[child].preferred {
                let end = self.end(parent);
                let depth = self.nodes[child].depth;
                for node in &mut self.nodes[parent + 1..end] {
                    if node.depth == depth {
                        node.preferred = false;
                    }
                }
                self.nodes[child].preferred = true;
            }
            child = parent;
        }
        self.rebuild();
        let title = &mut self.nodes[index].entry.0;
        if title.trim().is_empty() || title == FAILED {
            LOADING.clone_into(title);
        }
        title
    }

    fn append(&mut self, entry: Entry) {
        if media(&entry.1).is_none() || self.find(&entry.1).is_some() {
            return;
        }
        let mut parent = self
            .current
            .or_else(|| (!self.nodes.is_empty()).then_some(0));
        while let Some(child) = parent.and_then(|i| self.child(i, true)) {
            parent = Some(child);
        }
        self.insert(parent, entry);
        self.rebuild();
    }

    fn insert(&mut self, parent: Option<usize>, entry: Entry) -> usize {
        let (index, depth) = if let Some(i) = parent {
            let i = self.make_room(i);
            self.nodes[i].collapsed = false;
            (self.end(i), self.nodes[i].depth + 1)
        } else {
            for node in &mut self.nodes {
                node.depth += 1;
            }
            (0, 0)
        };
        let preferred = index == 0 || self.nodes[index - 1].depth < depth;
        self.nodes.insert(
            index,
            Node {
                entry,
                depth,
                preferred,
                collapsed: false,
                track: Track::default(),
            },
        );
        index
    }

    fn make_room(&mut self, parent: usize) -> usize {
        if self.nodes.len() < 500 {
            return parent;
        }
        let victim = (1..self.nodes.len())
            .find(|&i| i != parent && Some(i) != self.current && self.child(i, false).is_none());
        let index = if let Some(leaf) = victim {
            leaf
        } else if parent != 0
            && self.current.is_some_and(|i| i != 0)
            && self.end(1) == self.nodes.len()
        {
            for node in &mut self.nodes[1..] {
                node.depth -= 1;
            }
            0
        } else {
            return parent;
        };
        self.nodes.remove(index);
        if let Some(current) = &mut self.current
            && index < *current
        {
            *current -= 1;
        }
        parent - usize::from(index < parent)
    }

    fn contains_current(&self, index: usize) -> bool {
        self.current
            .is_some_and(|i| i >= index && i < self.end(index))
    }

    fn remove(&mut self, row: usize) -> bool {
        let Some(&index) = self.visible.get(row) else {
            return false;
        };
        if self.contains_current(index) {
            return false;
        }
        let end = self.end(index);
        if let Some(current) = &mut self.current
            && *current >= end
        {
            *current -= end - index;
        }
        self.nodes.drain(index..end);
        self.rebuild();
        true
    }

    fn horizontal(&mut self, row: usize, right: bool) -> Option<usize> {
        let index = *self.visible.get(row)?;
        let child = self.child(index, false);
        if child.is_some() && self.nodes[index].collapsed == right {
            if right || self.current == Some(index) || !self.contains_current(index) {
                self.nodes[index].collapsed = !right;
                self.rebuild();
            }
            return Some(row);
        }
        let next = if right { child } else { self.parent(index) }?;
        self.visible.binary_search(&next).ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Command {
    Select,
    Play,
    NewTab,
    ToggleBranch,
    Remove,
}

fn switch_panel(panel: &mut Panel, expanded: &mut bool, key: char) {
    use Panel::*;
    let next = match key {
        'p' => {
            *expanded = !*expanded;
            return;
        }
        'x' => Details,
        'c' => Comments,
        'v' => Playlist,
        '[' if *panel == Playlist => Comments,
        '[' if *panel == Comments => Details,
        ']' if *panel == Details => Comments,
        ']' if *panel == Comments => Playlist,
        _ => return,
    };
    *expanded = !*expanded || *panel != next;
    *panel = next;
}

#[derive(Default)]
struct Navigation {
    active: bool,
    selected: Option<usize>,
    reveal: bool,
    top: Option<(usize, f32)>,
}

impl Navigation {
    fn sync(&mut self, count: usize, playing: Option<usize>) -> bool {
        let mut reveal = std::mem::take(&mut self.reveal);
        if count == 0 {
            self.selected = None;
            self.active = false;
            self.top = None;
        } else if self.active {
            if let Some(index) = self.selected {
                self.selected = Some(index.min(count - 1));
            } else {
                self.selected = Some(playing.unwrap_or(0));
                reveal = true;
            }
        }
        reveal
    }

    fn navigate(&mut self, key: char, playlist: &mut Playlist) {
        if key == 'i' {
            self.active = !self.active && !playlist.visible.is_empty();
            if self.active {
                self.selected = Some(playlist.playing().unwrap_or(0));
            }
            return;
        }
        let Some(i) = self.selected else { return };
        match key {
            'h' | 'l' => {
                if let Some(next) = playlist.horizontal(i, key == 'l') {
                    self.selected = Some(next);
                }
            }
            'j' => self.selected = Some((i + 1).min(playlist.visible.len() - 1)),
            'k' => self.selected = Some(i.saturating_sub(1)),
            _ => {}
        }
    }

    fn show(
        &mut self,
        ui: &mut Ui<'_>,
        playlist: &Playlist,
        reveal: bool,
    ) -> Option<(usize, Command)> {
        let playing = playlist.playing();
        let selected = self.selected.filter(|_| self.active);
        let mut choice = None;
        let list = ui
            .list(playlist.visible.len())
            .row_height(40)
            .fill()
            .scrollbar_gutter()
            .row_key(|i| playlist.entry(i).and_then(|e| media(&e.1)))
            .show(|ui, i| {
                let index = playlist.visible[i];
                let node = &playlist.nodes[index];
                let branch = Branch {
                    track: node.track,
                    last_lane: playlist.last_lane,
                    root: node.depth == 0,
                    collapsed: playlist.child(index, false).map(|_| node.collapsed),
                    removable: !playlist.contains_current(index),
                };
                if let Some(command) = row(
                    ui,
                    &node.entry.0,
                    playing == Some(i),
                    selected == Some(i),
                    branch,
                ) {
                    choice = Some((i, command));
                }
            });
        sync_scroll(ui, &list, &mut self.top, reveal, selected.or(playing));
        if choice.is_some() {
            return choice;
        }
        let i = selected?;
        if ui.shortcut_pressed(Shortcut::new('o')) {
            Some((i, Command::Play))
        } else if ui.shortcut_pressed(Shortcut::new(Key::Delete)) {
            Some((i, Command::Remove))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Track {
    lane: usize,
    fork: bool,
}

struct Branch {
    track: Track,
    last_lane: usize,
    root: bool,
    collapsed: Option<bool>,
    removable: bool,
}

impl Branch {
    fn graph(&self, ui: &mut Ui<'_>, playing: bool) {
        let theme = ui.theme();
        let colors = [
            theme.accent,
            Color::hex(0x53b8e8),
            theme.success,
            theme.warning,
        ];
        let last = colors.len() - 1;
        let x = |lane: usize| 10. + 13. * lane.min(last) as f32;
        ui.canvas(x(self.last_lane) + 10., Sizing::FILL)
            .pointer_events_none()
            .paint(|p| {
                let (_, h) = p.size();
                let y = h / 2.;
                let lane = self.track.lane.min(last);
                let cx = x(lane);
                let color = colors[lane];
                let line = color.alpha(0.65);
                for (i, rail) in colors.iter().enumerate().take(lane) {
                    p.line((x(i), 0.), (x(i), h), 1.6, rail.alpha(0.65));
                }
                if self.track.lane > last {
                    for step in 0..5 {
                        let start = h * step as f32 / 5.;
                        p.line((cx, start), (cx, start + h / 10.), 1.6, line);
                    }
                } else if self.track.fork {
                    let mut path = cpui::Path::new();
                    let from = x(lane - 1);
                    path.move_to(from, 0.)
                        .cubic_to(from, y * 0.6, cx, y * 0.4, cx, y);
                    p.stroke_path(&path, cpui::StrokeStyle::new(1.6), line);
                } else if !self.root {
                    p.line((cx, 0.), (cx, y), 1.6, line);
                }
                if self.collapsed == Some(false) && self.track.lane <= last {
                    p.line((cx, y), (cx, h), 1.6, line);
                }
                if playing {
                    p.rounded(Rect::new(cx - 8., y - 8., 16., 16.), 8., theme.accent);
                    let mut play = cpui::Path::new();
                    play.move_to(cx - 2., y - 4.)
                        .line_to(cx + 4., y)
                        .line_to(cx - 2., y + 4.)
                        .close();
                    p.fill_path(&play, cpui::FillRule::NonZero, theme.background);
                } else {
                    p.rounded(Rect::new(cx - 4., y - 4., 8., 8.), 4., color);
                }
            });
    }
}

fn branch_button(ui: &mut Ui<'_>, visible: bool, label: &str, icon: IconName, hint: &str) -> bool {
    // CPUI compares paint nodes by position. Keep the same slots when playback moves to another row.
    if !visible {
        ui.canvas(0, 0).pointer_events_none().paint(|_| {});
        return false;
    }
    let theme = ui.theme();
    let size = theme.control_height_sm;
    let button = ui
        .canvas(size, size)
        .rounded(theme.radius)
        .keys(&[Key::Enter, Key::Space])
        .aria_role(cpui::accesskit::Role::Button)
        .aria_label(label)
        .paint(|p| {
            let color = if p.response().hovered() || p.response().focused() {
                p.rounded(Rect::new(0., 0., size, size), theme.radius, theme.surface);
                theme.foreground
            } else {
                theme.muted_foreground
            };
            let pad = (size - 14.) / 2.;
            p.icon(icon, Rect::new(pad, pad, 14., 14.), color);
        })
        .hint(ui, hint);
    if button.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    button.clicked()
        || ui.key_pressed_on(&button, Key::Enter)
        || ui.key_pressed_on(&button, Key::Space)
}

fn row(
    ui: &mut Ui<'_>,
    title: &str,
    playing: bool,
    selected: bool,
    branch: Branch,
) -> Option<Command> {
    let theme = ui.theme();
    let mut row = ui
        .row()
        .fill()
        .min_w(0)
        .overflow_hidden()
        .pl(5)
        .pr(8)
        .gap(4)
        .items_center()
        .rounded_md();
    if playing {
        row = row.bg(theme.background.mix(theme.accent, 0.12));
    } else {
        row = row.hover(|s| s.bg(theme.muted));
    }
    if selected {
        row = row.border(SIDEBAR_FOCUS_WIDTH, theme.accent);
    }
    row.children(|ui| {
        let (_, response) = ui
            .row()
            .fill()
            .min_w(0)
            .overflow_hidden()
            .items_center()
            .gap(4)
            .children_with_response(|ui| {
                branch.graph(ui, playing);
                ui.text(title)
                    .text_sm()
                    .w_fill()
                    .truncate()
                    .when(playing, |t| t.text_color(theme.accent));
            });
        if response.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
            response.hint(ui, title);
        }
        let (label, icon) = if branch.collapsed == Some(true) {
            ("展开分支", IconName::ChevronRight)
        } else {
            ("折叠分支", IconName::ChevronDown)
        };
        let toggle = branch_button(
            ui,
            branch.collapsed.is_some() && (playing || branch.removable),
            label,
            icon,
            label,
        );
        let remove = branch_button(
            ui,
            branch.removable,
            "移除分支",
            IconName::Close,
            "从播放列表移除此分支  Delete",
        );
        if remove {
            Some(Command::Remove)
        } else if toggle {
            Some(Command::ToggleBranch)
        } else if response.middle_clicked() {
            Some(Command::NewTab)
        } else if response.clicked() && (playing || !response.double_clicked()) {
            Some(Command::Select)
        } else if response.clicked() {
            Some(Command::Play)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video(cid: u64, start: Option<f64>) -> Target {
        Target::Video {
            bvid: "BV1".into(),
            cid,
            start,
        }
    }

    #[test]
    fn tabs_restore_progress_independently_and_replace_only_the_active_target() {
        let mut queue = Queue::default();
        queue.open(video(1, None), false, None);
        queue.title("第一集");
        queue.open(video(1, None), true, Some(12.5));
        assert_eq!(queue.resume(), None);
        assert!(queue.select(0, Some(33.)));
        assert_eq!(queue.resume(), Some(12.5));
        assert_eq!(queue.tabs[0].title, "第一集");
        assert!(!queue.select(0, Some(9.)));
        assert!(queue.select(1, None));
        assert_eq!(queue.resume(), Some(33.));
        queue.open(Target::Episode(2), false, Some(40.));
        assert_eq!(queue.tabs.len(), 2);
        assert_eq!(queue.resume(), None);
        assert!(queue.close(1));
        assert_eq!(queue.resume(), Some(12.5));
    }

    #[test]
    fn parts_keep_the_archive_title_and_browser_until_the_next_archive() {
        let mut queue = Queue::default();
        queue.open(video(1, None), false, None);
        queue.title("分集教程");
        queue.tabs[0].info.jump(crate::info::Selection::Related(3));
        queue.open(video(2, None), false, None);
        assert_eq!(queue.active_title(), Some("分集教程"));
        assert_eq!(queue.tabs[0].info.related(), Some(3));

        let next = crate::source::video_target("BV2".into(), 21);
        queue.enqueue("下一部教程".into(), next.clone());
        queue.open(next, false, None);
        assert_eq!(queue.active_title(), Some("下一部教程"));
        assert_eq!(queue.tabs[0].info.selected(), None);
        queue.load_failed();
        assert_eq!(queue.active_title(), Some("下一部教程"));
        queue.open(video(2, None), false, None);
        assert_eq!(queue.active_title(), Some("分集教程"));
        assert!(!queue.tabs[0].info.active());
    }

    #[test]
    fn queued_titles_survive_open_and_episode_replacement_uses_the_new_name() {
        let mut queue = Queue::default();
        queue.enqueue("第一集".into(), Target::Episode(1));
        queue.open(Target::Episode(1), true, None);
        assert_eq!(queue.active_title(), Some("第一集"));
        let source = Source {
            parts: vec![("第二集".into(), Target::Episode(2))],
            ..Source::default()
        };
        queue.open_or_select(Target::Episode(2), false, None, Some(&source));
        assert_eq!(queue.active_title(), Some("第二集"));
        queue.open(Target::Episode(3), false, None);
        assert_eq!(queue.active_title(), Some(LOADING));
        queue.load_failed();
        assert_eq!(queue.active_title(), Some(FAILED));
    }

    #[test]
    fn closing_background_tabs_never_reloads_and_last_close_clears_current() {
        let mut queue = Queue::default();
        for id in 1..=3 {
            queue.open(Target::Episode(id), true, Some(id as f64));
        }
        assert!(queue.select(1, Some(7.)));
        assert!(!queue.close(0));
        assert_eq!(queue.current(), Some(&Target::Episode(2)));
        assert!(queue.close(0));
        assert_eq!(queue.current(), Some(&Target::Episode(3)));
        assert_eq!(queue.resume(), Some(7.));
        assert!(queue.close(0));
        assert_eq!(queue.current(), None);
        assert_eq!(queue.resume(), None);
    }

    #[test]
    fn history_pins_the_resolved_part_and_reuses_the_same_video_tab() {
        let mut queue = Queue::default();
        let history = Target::History {
            bvid: "BV1".into(),
            cid: 99,
        };
        queue.enqueue("视频".into(), history.clone());
        queue.open(history.clone(), false, None);
        assert_eq!(queue.active_title(), Some("视频"));
        assert_eq!(queue.current(), Some(&history));
        let source = Source {
            bvid: "BV1".into(),
            cid: 11,
            parts: vec![
                ("P1".into(), video(11, None)),
                ("P2".into(), video(22, None)),
            ],
            ..Source::default()
        };
        assert_eq!(queue.step(&source, true, true), Some(video(22, None)));
        queue.resolved(&source);
        assert_eq!(queue.current(), Some(&video(11, None)));
        assert!(!queue.open_or_select(video(0, None), true, None, None));
        assert!(!queue.open_or_select(history, true, None, None));
        assert_eq!(queue.tabs.len(), 1);
    }

    #[test]
    fn parts_use_resolved_cid_and_episode_identity_without_wrapping() {
        let mut queue = Queue::default();
        let mut source = Source {
            bvid: "BV1".into(),
            cid: 2,
            parts: (1..=3).map(|i| (i.to_string(), video(i, None))).collect(),
            ..Source::default()
        };
        queue.open(video(0, Some(15.)), false, None);
        assert_eq!(queue.step(&source, true, false), Some(video(1, None)));
        assert_eq!(queue.step(&source, true, true), Some(video(3, None)));
        source.parts = vec![
            ("一".into(), Target::Episode(4)),
            ("二".into(), Target::Episode(8)),
        ];
        queue.open(Target::Season(9), false, None);
        assert_eq!(queue.step(&source, true, true), None);
        queue.open(Target::Episode(8), false, None);
        assert_eq!(queue.step(&source, true, false), Some(Target::Episode(4)));
        assert_eq!(queue.step(&source, true, true), None);
    }

    #[test]
    fn season_and_redirect_pin_the_playing_episode_and_keep_the_original_tab_alias() {
        let source = Source {
            episode: Some(rigili_bilibili::EpisodeId {
                season_id: 9,
                ep_id: 11,
            }),
            parts: (10..=12)
                .map(|id| (id.to_string(), Target::Episode(id)))
                .collect(),
            ..Source::default()
        };
        for entry in [Target::Season(9), video(0, None)] {
            let mut queue = Queue::default();
            queue.open(entry.clone(), false, None);
            queue.resolved(&source);
            assert_eq!(queue.current(), Some(&Target::Episode(11)));
            assert_eq!(queue.step(&source, true, false), Some(Target::Episode(10)));
            assert_eq!(queue.step(&source, true, true), Some(Target::Episode(12)));
            assert!(!queue.open_or_select(entry, true, None, Some(&source)));
            assert!(!queue.open_or_select(Target::Episode(11), true, None, Some(&source)));
            assert_eq!(queue.tabs.len(), 1);
        }
    }

    #[test]
    fn removal_tracks_playback_and_keeps_selection_in_bounds() {
        let mut playlist = Playlist::default();
        playlist.open(&Target::Episode(1));
        playlist.append(("二".into(), Target::Episode(2)));
        playlist.append(("三".into(), Target::Episode(3)));
        playlist.open(&Target::Episode(4));
        assert_eq!(playlist.playing(), Some(3));
        assert!(!playlist.remove(0));
        assert!(!playlist.remove(3));
        assert!(!playlist.remove(9));
        assert!(playlist.remove(1));
        assert_eq!(playlist.visible, [0, 1]);
        assert_eq!(playlist.playing(), Some(1));
        let mut nav = Navigation {
            active: true,
            selected: Some(3),
            ..Navigation::default()
        };
        nav.sync(playlist.visible.len(), playlist.playing());
        assert_eq!(nav.selected, Some(1));
        nav.sync(0, None);
        assert_eq!(nav.selected, None);
        assert!(!nav.active);
    }

    #[test]
    fn new_tabs_insert_on_the_right_and_reuse_the_existing_video() {
        let mut queue = Queue::default();
        assert!(queue.open_or_select(video(1, None), true, None, None));
        queue.enqueue("下一集".into(), Target::Episode(2));
        assert!(queue.open_or_select(Target::Episode(3), true, Some(12.), None));
        assert_eq!(queue.step(&Source::default(), false, true), None);
        assert!(queue.open_or_select(video(2, Some(8.)), true, Some(5.), None));
        assert_eq!(queue.resume(), Some(12.));
        assert!(!queue.open_or_select(video(1, None), true, Some(15.), None));
        assert_eq!(
            queue.step(&Source::default(), false, true),
            Some(Target::Episode(2))
        );
        queue.open(Target::Episode(4), true, None);
        assert_eq!(queue.active, 1);
        assert_eq!(queue.tabs.len(), 3);
        assert_eq!(queue.tabs[2].target, Target::Episode(3));
        assert!(queue.close(1));
        assert_eq!(queue.resume(), Some(5.));
        assert!(!queue.close(4));
    }

    #[test]
    fn panel_keys_follow_xcv_without_wrapping_or_opening_at_the_boundary() {
        let mut panel = Panel::Details;
        let mut expanded = false;
        for (key, expected, visible) in [
            ('[', Panel::Details, false),
            (']', Panel::Comments, true),
            (']', Panel::Playlist, true),
            ('v', Panel::Playlist, false),
            (']', Panel::Playlist, false),
            ('[', Panel::Comments, true),
            ('[', Panel::Details, true),
            ('x', Panel::Details, false),
            ('p', Panel::Details, true),
            ('c', Panel::Comments, true),
            ('v', Panel::Playlist, true),
        ] {
            switch_panel(&mut panel, &mut expanded, key);
            assert_eq!((panel, expanded), (expected, visible));
        }
    }

    #[test]
    fn tab_label_preserves_audio_and_hidden_future_count() {
        let mut queue = Queue::default();
        queue.open(Target::Episode(1), false, None);
        queue.title("很长的节目标题不应挤掉后台音频状态和待播数量");
        queue.enqueue("二".into(), Target::Episode(2));
        queue.enqueue("三".into(), Target::Episode(3));
        let tab = &mut queue.tabs[0];
        tab.playlist.horizontal(0, false);
        assert_eq!(tab.playlist.visible, [0]);
        assert!(tab.indicators(true) == "♫ +2");
        assert!(!tab.indicators(false).contains('♫'));
        assert_eq!(queue.future_len(), 2);
    }

    #[test]
    fn clearing_future_preserves_history_siblings_and_current() {
        let mut queue = Queue::default();
        queue.open(Target::Episode(1), false, None);
        queue.enqueue("二".into(), Target::Episode(2));
        queue.enqueue("三".into(), Target::Episode(3));
        queue.open(Target::Episode(4), false, None);
        queue.open(Target::Episode(2), false, None);
        queue.open(Target::Episode(5), false, None);
        queue.open(Target::Episode(2), false, None);
        assert_eq!(queue.future_len(), 2);
        let list = &mut queue.tabs[0].playlist;
        list.horizontal(1, false);
        list.clear_future();
        assert_eq!(list.visible, [0, 1, 2]);
        assert_eq!(list.playing(), Some(1));
        assert_eq!(list.find(&Target::Episode(4)), Some(2));
        assert_eq!(queue.current(), Some(&Target::Episode(2)));
        assert_eq!(queue.future_len(), 0);
        let source = Source::default();
        assert_eq!(queue.step(&source, false, false), Some(Target::Episode(1)));
        assert_eq!(queue.step(&source, false, true), None);
    }

    #[test]
    fn branches_have_separate_playback_and_visible_selection_order() {
        let mut queue = Queue::default();
        let source = Source::default();
        queue.open(Target::Episode(1), false, None);
        queue.enqueue("二".into(), Target::Episode(2));
        queue.enqueue("三".into(), Target::Episode(3));
        queue.open(Target::Episode(4), false, None);
        assert_eq!(queue.step(&source, false, true), None);
        assert_eq!(queue.step(&source, false, false), Some(Target::Episode(1)));
        queue.open(Target::Episode(1), false, None);
        assert_eq!(queue.step(&source, false, true), Some(Target::Episode(4)));
        let playlist = &mut queue.tabs[0].playlist;
        assert_eq!(playlist.upcoming_position(&Target::Episode(1)), None);
        assert_eq!(playlist.upcoming_position(&Target::Episode(2)), Some(1));
        assert_eq!(playlist.upcoming_position(&Target::Episode(3)), Some(2));
        assert_eq!(playlist.horizontal(0, true), Some(1));
        assert_eq!(playlist.horizontal(1, false), Some(1));
        assert_eq!(playlist.upcoming_position(&Target::Episode(3)), None);
        assert_eq!(playlist.visible, [0, 1, 3]);
        assert_eq!(playlist.horizontal(1, true), Some(1));
        assert_eq!(playlist.visible, [0, 1, 2, 3]);
        assert_eq!(playlist.horizontal(1, true), Some(2));
        assert_eq!(playlist.horizontal(2, false), Some(1));
        queue.open(Target::Episode(2), false, None);
        assert_eq!(queue.step(&source, false, true), Some(Target::Episode(3)));
        queue.open(Target::Episode(1), false, None);
        assert_eq!(queue.step(&source, false, true), Some(Target::Episode(2)));
    }

    #[test]
    fn season_steps_through_parts_then_across_sections_without_wrapping() -> anyhow::Result<()> {
        let mut source = Source {
            bvid: "BV1".into(),
            cid: 11,
            ..Source::default()
        };
        let mut detail = rigili_bilibili::VideoDetail::default();
        detail.view.bvid = source.bvid.clone();
        detail.view.pages = serde_json::from_value(serde_json::json!([
            {"cid":11,"page":1,"duration":22}, {"cid":12,"page":2,"duration":22}
        ]))?;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "sections":[
                {"episodes":[{"bvid":"BV1","cid":11,"pages":null}, {"bvid":""}]},
                {"episodes":[{"bvid":"BV2","cid":21,"pages":[
                    {"cid":21,"page":1,"duration":15},
                    {"cid":22,"page":2,"duration":12}
                ]},{"bvid":"BV3","cid":31}]}
            ]
        }))?);
        let mut queue = Queue::default();
        let order = [
            video(11, None),
            video(12, None),
            crate::source::video_target("BV2".into(), 21),
            crate::source::video_target("BV2".into(), 22),
            crate::source::video_target("BV3".into(), 31),
        ];
        for (i, target) in order.iter().enumerate() {
            let (bvid, cid) = target.video_ids().expect("video fixture");
            source.bvid = bvid.into();
            source.cid = cid;
            detail.view.bvid = bvid.into();
            if i == 2 {
                let season = detail.view.ugc_season.as_mut().expect("season fixture");
                season.sections[0].episodes[0].pages = std::mem::take(&mut detail.view.pages);
            }
            assert!(source.update_detail(detail.clone()));
            queue.open(target.clone(), false, None);
            let next = queue.step(&source, true, true);
            assert_eq!(next.as_ref(), order.get(i + 1));
            assert_eq!(queue.step(&source, true, false).as_ref(), order[..i].last());
            if let Some(next) = next {
                assert!(Rows::new(&source).contains(&next));
            }
        }
        Ok(())
    }

    #[test]
    fn season_with_explicit_cids_does_not_repeat_the_same_parts() -> anyhow::Result<()> {
        let mut source = Source {
            bvid: "BV1".into(),
            cid: 1,
            ..Source::default()
        };
        let mut detail = rigili_bilibili::VideoDetail::default();
        detail.view.bvid = source.bvid.clone();
        detail.view.pages = serde_json::from_value(serde_json::json!([
            {"cid":1,"page":1,"duration":22}, {"cid":2,"page":2,"duration":22}
        ]))?;
        detail.view.ugc_season = Some(serde_json::from_value(serde_json::json!({
            "sections":[{"episodes":[{"bvid":"BV1","cid":2},{"bvid":"BV1","cid":1}]}]
        }))?);
        assert!(source.update_detail(detail));
        let mut queue = Queue::default();
        queue.open(video(1, None), false, None);
        assert_eq!(queue.step(&source, true, true), None);
        assert_eq!(queue.step(&source, true, false), Some(video(2, None)));
        Ok(())
    }

    #[test]
    fn next_part_and_next_queued_video_are_independent() {
        let mut queue = Queue::default();
        let source = Source {
            bvid: "BV1".into(),
            cid: 1,
            parts: (1..=2).map(|i| (i.to_string(), video(i, None))).collect(),
            ..Source::default()
        };
        queue.open(video(0, None), false, None);
        queue.enqueue("下一部".into(), Target::Episode(3));
        assert_eq!(queue.step(&source, true, true), Some(video(2, None)));
        assert_eq!(queue.step(&source, false, true), Some(Target::Episode(3)));
        queue.open(video(2, None), false, None);
        assert_eq!(queue.step(&source, true, true), None);
        assert_eq!(queue.step(&source, false, true), Some(Target::Episode(3)));
    }

    #[test]
    fn episode_changes_do_not_fork_away_from_the_next_queued_video() {
        let mut queue = Queue::default();
        let source = Source {
            parts: (1..=2)
                .map(|i| (i.to_string(), Target::Episode(i)))
                .collect(),
            ..Source::default()
        };
        queue.open(Target::Episode(1), false, None);
        queue.enqueue("下一部".into(), video(0, None));
        assert_eq!(queue.step(&source, true, true), Some(Target::Episode(2)));
        assert!(queue.open_or_select(Target::Episode(2), false, None, Some(&source)));
        assert_eq!(queue.step(&source, false, true), Some(video(0, None)));
        assert_eq!(queue.step(&source, true, false), Some(Target::Episode(1)));
    }

    #[test]
    fn trimming_old_history_keeps_the_playing_row_and_parent() {
        let mut playlist = Playlist::default();
        for id in 1..=501 {
            playlist.open(&Target::Episode(id));
        }
        assert_eq!(playlist.nodes.len(), 500);
        assert_eq!(playlist.nodes[0].entry.1, Target::Episode(2));
        assert_eq!(playlist.playing(), Some(499));
        assert_eq!(playlist.parent(499), Some(498));
        assert_eq!(playlist.last_lane, 0);
        assert!(playlist.nodes.iter().all(|node| !node.track.fork));
    }

    #[test]
    fn playlist_tracks_split_only_when_a_sibling_is_pending() {
        let mut playlist = Playlist::default();
        for id in [1, 2, 3, 4, 2, 5, 1, 6, 1, 7] {
            playlist.open(&Target::Episode(id));
        }
        let tracks = |list: &Playlist| {
            list.visible
                .iter()
                .map(|&i| {
                    let track = list.nodes[i].track;
                    (track.lane, track.fork)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            tracks(&playlist),
            [
                (0, false),
                (1, true),
                (2, true),
                (2, false),
                (1, false),
                (1, true),
                (0, false)
            ]
        );
        assert_eq!(playlist.horizontal(1, false), Some(1));
        assert_eq!(
            tracks(&playlist),
            [(0, false), (1, true), (1, true), (0, false)]
        );
        assert_eq!(playlist.last_lane, 2);
        assert!(playlist.remove(1));
        assert_eq!(tracks(&playlist), [(0, false), (1, true), (0, false)]);
        assert_eq!(playlist.last_lane, 1);
        assert_eq!(playlist.playing(), Some(2));
    }

    #[derive(Default)]
    struct Sidebar {
        queue: Queue,
        source: Source,
        panel: Panel,
        action: Option<Action>,
    }

    impl cpui::App for Sidebar {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if self.queue.tab_shortcuts(ui, None) {
                return;
            }
            if let Some(action) = self.queue.step_shortcut(ui, &self.source).or_else(|| {
                if self.panel == Panel::Playlist {
                    self.queue.playlist_ui(ui, true)
                } else {
                    self.queue
                        .info()?
                        .0
                        .input(ui, &crate::info::Rows::new(&self.source), true)
                }
            }) {
                assert!(self.action.replace(action).is_none());
            }
        }
    }

    #[test]
    fn playlist_titles_align_even_when_nested_forks_exceed_the_gutter() -> anyhow::Result<()> {
        let mut app = Sidebar {
            panel: Panel::Playlist,
            ..Sidebar::default()
        };
        for id in [1, 2, 3, 4, 5, 6, 5, 7, 4, 8, 3, 9, 2, 10, 1, 11] {
            app.queue.open(Target::Episode(id), false, None);
            app.queue.title(&format!("视频 {id}"));
        }
        assert_eq!(app.queue.tabs[0].playlist.last_lane, 5);
        let mut screen = cpui::Offscreen::new(340., 520., 1.75)?;
        let mut ctx = cpui::Context::new(crate::theme());
        for _ in 0..3 {
            ctx.frame(&mut screen, &mut app);
        }
        let check_titles = |ctx: &cpui::Context, count: usize| {
            let bounds: Vec<_> = ctx
                .accessibility()
                .nodes
                .into_iter()
                .filter(|(_, n)| n.value().is_some_and(|v| v.starts_with("视频 ")))
                .filter_map(|(_, n)| n.bounds())
                .collect();
            assert_eq!(bounds.len(), count);
            let left = bounds[0].x0;
            assert!(left < 80.);
            assert!(
                bounds
                    .iter()
                    .all(|r| (r.x0 - left).abs() < 1. && r.x1 - r.x0 > 160.)
            );
            left
        };
        let left = check_titles(&ctx, 11);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "折叠分支")?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(check_titles(&ctx, 3), left);
        crate::tests::click_label(&mut ctx, &mut screen, &mut app, "展开分支")?;
        ctx.frame(&mut screen, &mut app);
        assert_eq!(check_titles(&ctx, 11), left);
        assert_eq!(app.queue.current(), Some(&Target::Episode(11)));
        Ok(())
    }

    #[test]
    fn playlist_scroll_positions_stay_with_their_tabs() -> anyhow::Result<()> {
        let mut app = Sidebar {
            panel: Panel::Playlist,
            ..Sidebar::default()
        };
        let mut screen = cpui::Offscreen::new(340., 310., 1.25)?;
        let mut ctx = cpui::Context::new(crate::theme());
        let mut render = |app: &mut Sidebar, delta| {
            ctx.input.pointer = Some((150., 150.));
            ctx.input.scroll = delta;
            for _ in 0..3 {
                ctx.frame(&mut screen, app);
            }
        };
        let mut saved = Vec::new();
        for id in [1, 101] {
            app.queue.open(Target::Episode(id), true, None);
            for next in id + 1..id + 30 {
                app.queue
                    .enqueue(format!("第 {next} 集"), Target::Episode(next));
            }
            render(&mut app, 0.);
            render(&mut app, if id == 1 { 271. } else { 454. });
            saved.push(app.queue.tabs[app.queue.active].nav.top);
        }
        assert_ne!(saved[0], saved[1]);
        for (index, top) in saved.into_iter().enumerate() {
            assert!(app.queue.select(index, None));
            render(&mut app, 0.);
            assert_eq!(app.queue.tabs[index].nav.top, top);
        }
        Ok(())
    }

    #[test]
    fn playlist_click_selects_and_double_click_plays() -> anyhow::Result<()> {
        let mut target = cpui::Offscreen::new(480., 360., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Sidebar {
            panel: Panel::Playlist,
            ..Sidebar::default()
        };
        app.queue.open(Target::Episode(1), false, None);
        app.queue.enqueue("下一部".into(), Target::Episode(2));
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
        let bounds = ctx
            .accessibility()
            .nodes
            .into_iter()
            .find(|(_, node)| node.value() == Some("下一部"))
            .and_then(|(_, node)| node.bounds())
            .ok_or_else(|| anyhow::anyhow!("未找到播放列表第二行"))?;
        ctx.input.pointer = Some((
            ((bounds.x0 + bounds.x1) / 2.) as f32,
            ((bounds.y0 + bounds.y1) / 2.) as f32,
        ));
        let mut click = |app: &mut Sidebar| {
            (ctx.input.pressed, ctx.input.down) = (true, true);
            ctx.frame(&mut target, app);
            (ctx.input.released, ctx.input.down) = (true, false);
            ctx.frame(&mut target, app);
            app.action.take()
        };
        assert_eq!(click(&mut app), None);
        let nav = &app.queue.tabs[0].nav;
        assert!(nav.active);
        assert_eq!(nav.selected, Some(1));
        assert_eq!(app.queue.tabs[0].playlist.playing(), Some(0));
        assert_eq!(click(&mut app), Some(Action::Open(Target::Episode(2))));
        Ok(())
    }

    #[test]
    fn list_shortcuts_are_scoped_and_shift_does_not_also_play_in_place() -> anyhow::Result<()> {
        let mut target = cpui::Offscreen::new(480., 360., 1.)?;
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut app = Sidebar::default();
        let recommendation = crate::source::video_target("BV4".into(), 4);
        app.source.detail = Some(Arc::new(rigili_bilibili::VideoDetail {
            related: vec![rigili_bilibili::RecommendVideo {
                title: "推荐".into(),
                bvid: "BV4".into(),
                cid: 4,
                ..Default::default()
            }],
            ..Default::default()
        }));
        app.source.parts = (1..=3).map(|i| (i.to_string(), video(i, None))).collect();
        app.queue.open(Target::Episode(1), false, None);
        app.queue.open(video(2, None), true, None);
        app.queue.enqueue("下一部".into(), Target::Episode(3));
        ctx.frame(&mut target, &mut app);
        let mut press = |app: &mut Sidebar, key| {
            ctx.input.push_shortcut(key);
            ctx.frame(&mut target, app);
            app.action.take()
        };
        assert_eq!(press(&mut app, Shortcut::new('o')), None);
        for key in ['i', 'j', 'j'] {
            assert_eq!(press(&mut app, Shortcut::new(key)), None);
        }
        assert_eq!(
            press(&mut app, Shortcut::new('o')),
            Some(Action::Open(recommendation.clone()))
        );
        assert_eq!(
            press(&mut app, Shortcut::new('o').shift()),
            Some(Action::NewTab(recommendation.clone()))
        );
        assert_eq!(
            press(&mut app, Shortcut::new('n')),
            Some(Action::Queue("推荐".into(), recommendation.clone()))
        );
        assert_eq!(
            press(&mut app, Shortcut::new('[').shift()),
            Some(Action::Open(video(1, None)))
        );
        assert_eq!(
            press(&mut app, Shortcut::new(']').shift()),
            Some(Action::Open(video(3, None)))
        );
        assert_eq!(
            press(&mut app, Shortcut::new('.').shift()),
            Some(Action::Open(Target::Episode(3)))
        );
        app.panel = Panel::Playlist;
        assert_eq!(press(&mut app, Shortcut::new('i')), None);
        assert_eq!(press(&mut app, Shortcut::new('n')), None);
        assert_eq!(press(&mut app, Shortcut::new('o').shift()), None);
        assert_eq!(press(&mut app, Shortcut::new('l')), None);
        assert_eq!(
            press(&mut app, Shortcut::new('o')),
            Some(Action::Open(Target::Episode(3)))
        );
        assert_eq!(press(&mut app, Shortcut::new(Key::Delete)), None);
        assert_eq!(
            press(&mut app, Shortcut::new('o')),
            Some(Action::Open(video(2, None)))
        );
        assert_eq!(press(&mut app, Shortcut::new(Key::Tab)), None);
        assert_eq!(app.queue.current(), Some(&Target::Episode(1)));
        assert_eq!(press(&mut app, Shortcut::new(Key::Tab).shift()), None);
        assert_eq!(app.queue.current(), Some(&video(2, None)));
        assert_eq!(press(&mut app, Shortcut::new('w').ctrl()), None);
        assert_eq!(app.queue.current(), Some(&Target::Episode(1)));
        Ok(())
    }

    #[test]
    fn audio_and_background_identity_follow_tabs_not_indices() {
        let mut queue = Queue::default();
        queue.open(Target::Episode(1), false, None);
        let sound = Sound {
            volume: 28.,
            muted: true,
            paused: true,
        };
        queue.set_sound(sound);
        queue.open(Target::Episode(2), true, None);
        let id = queue.id().expect("second tab");
        assert_eq!(queue.sound(), Sound::default());
        assert!(queue.select(0, None));
        assert_eq!(queue.sound(), sound);
        queue.open(Target::Episode(3), true, None);
        queue.finish_background(id, Some(74.));
        assert_eq!(queue.resume(), None);
        assert!(queue.select(2, None));
        assert_eq!(queue.resume(), Some(74.));
        assert!(queue.close(2));
        assert!(!queue.contains(id));
    }

    #[test]
    fn live_and_invalid_positions_do_not_become_resume_points() {
        let mut queue = Queue::default();
        queue.open(Target::Live(1), false, None);
        queue.open(video(2, None), true, Some(12.));
        assert!(queue.select(0, Some(f64::NAN)));
        assert_eq!(queue.resume(), None);
        assert!(queue.select(1, Some(3.)));
        assert_eq!(queue.resume(), None);
        assert!(queue.select(0, Some(0.)));
        assert!(queue.select(1, None));
        assert_eq!(queue.resume(), Some(0.));
    }

    #[test]
    fn playlist_ignores_start_for_identity_but_preserves_it_for_playback() {
        let source = Source::default();
        let mut queue = Queue::default();
        queue.enqueue("一".into(), video(1, Some(20.)));
        queue.enqueue("重复".into(), video(1, None));
        queue.enqueue("二".into(), video(2, None));
        assert_eq!(queue.step(&source, false, true), Some(video(1, Some(20.))));
        queue.open(video(1, None), false, None);
        assert_eq!(queue.step(&source, false, false), None);
        assert_eq!(queue.step(&source, false, true), Some(video(2, None)));
        queue.open(video(2, None), false, None);
        assert_eq!(queue.step(&source, false, true), None);
        assert_eq!(queue.step(&source, false, false), Some(video(1, Some(20.))));
    }
}
