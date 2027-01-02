use cpui::{Color, Shortcut, Ui};
use rigili_bilibili::{UgcSeason, UgcSeasonEpisode, VideoPage};

use crate::source::{Source, part_label, video_target};
use crate::subscriptions::Button;
use crate::{Action, Target};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum Group {
    Parts,
    Season,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum Selection {
    Intro,
    Group(Group, Option<usize>),
    Part(usize, usize),
    Related(usize),
}

pub(crate) struct Rows<'a> {
    source: &'a Source,
    pub(crate) season: Option<&'a UgcSeason>,
}

impl<'a> Rows<'a> {
    pub(crate) fn new(source: &'a Source) -> Self {
        let season = source
            .detail
            .as_ref()
            .filter(|_| source.episode.is_none())
            .and_then(|detail| detail.view.ugc_season.as_ref())
            .filter(|season| {
                let mut episodes = season.iter_episodes();
                episodes.next().is_some() && (season.id != 0 || episodes.next().is_some())
            });
        Self { source, season }
    }

    pub(crate) fn group(&self) -> Option<Group> {
        if self.season.is_some() {
            Some(Group::Season)
        } else {
            (self.source.parts.len() > 1).then_some(Group::Parts)
        }
    }

    pub(crate) fn subscription_id(&self) -> Option<u64> {
        self.season.map(|s| s.id).filter(|&id| id != 0)
    }

    fn episodes(&self) -> impl Iterator<Item = &'a UgcSeasonEpisode> {
        self.season.into_iter().flat_map(UgcSeason::iter_episodes)
    }

    pub(crate) fn pages(
        &self,
        ep: &'a UgcSeasonEpisode,
    ) -> impl DoubleEndedIterator<Item = &'a VideoPage> {
        let mut pages = ep.pages.as_slice();
        if ep.bvid == self.source.bvid
            && let Some(detail) = &self.source.detail
            && detail.view.pages.len() >= pages.len()
        {
            pages = &detail.view.pages;
        }
        // 有些合集把同一视频的各个分 P 直接列成了不同集。
        if pages.len() > 1
            && self
                .episodes()
                .any(|other| other.bvid == ep.bvid && other.cid != ep.cid)
        {
            pages = &[];
        }
        pages.iter().filter(|page| page.cid != 0)
    }

    pub(crate) fn contains(&self, target: &Target) -> bool {
        if self.source.parts.iter().any(|(_, part)| part == target) {
            return true;
        }
        let Target::Video { bvid, cid, .. } = target else {
            return false;
        };
        self.episodes()
            .any(|ep| ep.bvid == *bvid && (ep.cid == *cid || self.pages(ep).any(|p| p.cid == *cid)))
    }

    pub(crate) fn adjacent_in_season(&self, i: usize, forward: bool) -> Option<Target> {
        let ep = self.episodes().nth(i)?;
        let delta = if forward { 1 } else { -1 };
        let cid = self.source.cid;
        if let Some(part) = self.pages(ep).position(|p| p.cid == cid)
            && let Some(next) = part.checked_add_signed(delta)
            && let Some(page) = self.pages(ep).nth(next)
        {
            return Some(video_target(ep.bvid.clone(), page.cid));
        }
        let next = self.episodes().nth(i.checked_add_signed(delta)?)?;
        let mut pages = self.pages(next);
        let page = if forward {
            pages.next()
        } else {
            pages.next_back()
        };
        let next_cid = page.map_or(next.cid, |p| p.cid);
        (next.bvid != ep.bvid || (next_cid != 0 && next_cid != cid))
            .then(|| video_target(next.bvid.clone(), next_cid))
    }

    fn related_start(&self) -> usize {
        1 + usize::from(self.group().is_some())
    }

    pub(crate) fn len(&self) -> usize {
        self.related_start() + self.source.related().len()
    }

    pub(crate) fn at(&self, row: usize) -> Selection {
        match row {
            0 => Selection::Intro,
            1 if let Some(group) = self.group() => Selection::Group(group, None),
            _ => Selection::Related(row - self.related_start()),
        }
    }

    pub(crate) fn index(&self, selection: Selection) -> usize {
        match selection {
            Selection::Intro => 0,
            Selection::Group(..) | Selection::Part(..) => 1,
            Selection::Related(index) => self.related_start() + index,
        }
    }

    pub(crate) fn current(&self, group: Group) -> Option<usize> {
        let source = self.source;
        match group {
            Group::Parts => source.parts.iter().position(|(_, target)| match target {
                Target::Video { cid, .. } => *cid == source.cid,
                Target::Episode(id) => source.episode.is_some_and(|ep| ep.ep_id == *id),
                _ => false,
            }),
            Group::Season => {
                self.season?
                    .current_episode_index(&source.bvid, source.aid, Some(source.cid))
            }
        }
    }

    pub(crate) fn current_part(&self, episode: usize) -> Option<usize> {
        let ep = self.episodes().nth(episode)?;
        self.pages(ep)
            .position(|p| p.cid == self.source.cid && ep.bvid == self.source.bvid)
    }

    fn clamp(&self, selection: Selection) -> Selection {
        match selection {
            Selection::Group(_, index) => {
                let Some(group) = self.group() else {
                    return Selection::Intro;
                };
                let len = match group {
                    Group::Parts => self.source.parts.len(),
                    Group::Season => self.episodes().count(),
                };
                Selection::Group(group, index.map(|i| i.min(len - 1)))
            }
            Selection::Part(i, part) => {
                if let Some(ep) = self.episodes().nth(i) {
                    let len = self.pages(ep).count();
                    if len > 1 {
                        return Selection::Part(i, part.min(len - 1));
                    }
                }
                self.clamp(Selection::Group(Group::Season, Some(i)))
            }
            Selection::Related(i) => self
                .source
                .related()
                .len()
                .checked_sub(1)
                .map_or(Selection::Intro, |last| Selection::Related(i.min(last))),
            Selection::Intro => Selection::Intro,
        }
    }

    fn step(&self, selection: Selection, delta: isize) -> Selection {
        if let Selection::Part(i, part) = selection {
            return self.clamp(Selection::Part(i, part.saturating_add_signed(delta)));
        }
        if let Selection::Group(group, Some(i)) = selection {
            return self.clamp(Selection::Group(
                group,
                Some(i.saturating_add_signed(delta)),
            ));
        }
        self.at(self
            .index(selection)
            .saturating_add_signed(delta)
            .min(self.len() - 1))
    }

    fn locate(&self, target: &Target, part: bool) -> Option<Selection> {
        match self.group()? {
            Group::Parts => {
                let i = self.source.parts.iter().position(|(_, t)| t == target)?;
                Some(Selection::Group(Group::Parts, Some(i)))
            }
            Group::Season => {
                let (bvid, cid) = target.video_ids()?;
                let i = self.season?.current_episode_index(bvid, 0, Some(cid))?;
                if part
                    && let Some(ep) = self.episodes().nth(i)
                    && let Some(p) = self.pages(ep).position(|page| page.cid == cid)
                {
                    return Some(Selection::Part(i, p));
                }
                Some(Selection::Group(Group::Season, Some(i)))
            }
        }
    }

    pub(crate) fn item(&self, selection: Selection) -> Option<(String, Target)> {
        match selection {
            Selection::Related(i) => {
                let video = self.source.related().get(i)?;
                Some((
                    video.title.clone(),
                    video_target(video.bvid.clone(), video.cid),
                ))
            }
            Selection::Group(Group::Parts, Some(i)) => self.source.parts.get(i).cloned(),
            Selection::Group(Group::Season, Some(i)) => {
                let ep = self.episodes().nth(i)?;
                let cid = self.pages(ep).next().map_or(ep.cid, |p| p.cid);
                Some((
                    ep.display_title().to_owned(),
                    video_target(ep.bvid.clone(), cid),
                ))
            }
            Selection::Part(i, part) => {
                let ep = self.episodes().nth(i)?;
                let page = self.pages(ep).nth(part)?;
                Some((
                    part_label(page).into_owned(),
                    video_target(ep.bvid.clone(), page.cid),
                ))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
enum Expansion {
    #[default]
    Playing,
    Episode(usize),
    Closed,
}

#[derive(Default)]
pub(crate) struct Browser {
    expansion: Expansion,
    selected: Option<Selection>,
    active: bool,
    reveal: bool,
}

impl Browser {
    #[cfg(test)]
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn expanded(&self, current: Option<usize>) -> Option<usize> {
        match self.expansion {
            Expansion::Playing => current,
            Expansion::Episode(i) => Some(i),
            Expansion::Closed => None,
        }
    }

    pub(crate) fn toggle_parts(&mut self, i: usize, open: bool) {
        self.expansion = if open {
            Expansion::Episode(i)
        } else {
            Expansion::Closed
        };
        self.jump(Selection::Group(Group::Season, Some(i)));
    }

    pub(crate) fn jump(&mut self, selection: Selection) {
        if let Selection::Part(i, _) = selection {
            self.expansion = Expansion::Episode(i);
        }
        self.selected = Some(selection);
        self.active = true;
        self.reveal = true;
    }

    pub(crate) fn refresh(
        &mut self,
        source: &mut Source,
        detail: rigili_bilibili::VideoDetail,
    ) -> bool {
        let target = match self.selected {
            Some(s @ (Selection::Group(_, Some(_)) | Selection::Part(..))) => {
                Rows::new(source).item(s).map(|(_, target)| target)
            }
            _ => None,
        };
        if !source.update_detail(detail) {
            return false;
        }
        let rows = Rows::new(source);
        if let Some(selection) = self.selected {
            let part = !matches!(selection, Selection::Group(Group::Season, _));
            let selection = target
                .and_then(|target| rows.locate(&target, part))
                .unwrap_or(selection);
            let selection = rows.clamp(selection);
            self.expansion = match selection {
                Selection::Part(i, _) => Expansion::Episode(i),
                Selection::Group(Group::Season, Some(i))
                    if matches!(self.expansion, Expansion::Episode(_)) =>
                {
                    Expansion::Episode(i)
                }
                _ => Expansion::Playing,
            };
            self.selected = Some(selection);
            self.reveal = self.active;
        }
        true
    }

    pub(crate) fn related(&self) -> Option<usize> {
        match self.selected {
            Some(Selection::Related(index)) if self.active => Some(index),
            _ => None,
        }
    }

    pub(crate) fn selected(&self) -> Option<Selection> {
        self.selected
    }

    pub(crate) fn take_reveal(&mut self) -> bool {
        std::mem::take(&mut self.reveal)
    }

    pub(crate) fn color(&self, ui: &Ui<'_>, interactive: bool) -> Color {
        let accent = ui.theme().accent;
        if self.active && interactive && ui.window_focused() {
            accent
        } else {
            accent.alpha(0.4)
        }
    }

    pub(crate) fn input(
        &mut self,
        ui: &mut Ui<'_>,
        rows: &Rows<'_>,
        subscription: Option<Button>,
        interactive: bool,
    ) -> Option<Action> {
        if rows.len() == 1 && self.selected.is_none() {
            return None;
        }
        self.selected = self.selected.map(|selected| rows.clamp(selected));
        if !interactive {
            return None;
        }
        if ui.input().pressed {
            self.active = false;
        }
        let key = |k| ui.shortcut_pressed(Shortcut::new(k));
        let back = crate::back::page(ui);
        let selected = self.selected.unwrap_or(Selection::Intro);
        if key('i') {
            if self.active {
                self.active = false;
            } else {
                self.jump(selected);
                ui.clear_focus();
            }
        } else if !self.active {
            return None;
        } else if key('j') || key('k') {
            self.jump(rows.step(selected, if key('j') { 1 } else { -1 }));
        } else if key('l') {
            match selected {
                Selection::Group(group, None) => self.jump(Selection::Group(
                    group,
                    Some(rows.current(group).unwrap_or(0)),
                )),
                Selection::Group(Group::Season, Some(i)) => {
                    if let Some(ep) = rows.episodes().nth(i)
                        && rows.pages(ep).nth(1).is_some()
                    {
                        self.jump(Selection::Part(i, rows.current_part(i).unwrap_or(0)));
                    }
                }
                _ => {}
            }
        } else if key('h') || back {
            if let Selection::Part(i, _) = selected {
                self.toggle_parts(i, false);
            } else if let Selection::Group(group, Some(_)) = selected {
                self.jump(Selection::Group(group, None));
            } else if back {
                self.active = false;
            }
        } else if key('z') && selected == Selection::Group(Group::Season, None) {
            return subscription?.action();
        } else if key('n') {
            let (title, target) = rows.item(selected)?;
            return Some(Action::Queue(title, target));
        } else if ui.shortcut_pressed(Shortcut::new('o').shift()) {
            return Some(Action::NewTab(rows.item(selected)?.1));
        } else if key('o') {
            match selected {
                Selection::Group(group, Some(i)) if rows.current(group) == Some(i) => return None,
                Selection::Part(i, p) if rows.current_part(i) == Some(p) => return None,
                _ => {}
            }
            return Some(Action::Open(rows.item(selected)?.1));
        } else {
            return None;
        }
        ui.request_repaint();
        None
    }
}
