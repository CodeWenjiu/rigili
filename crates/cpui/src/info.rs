use cpui::{Color, Shortcut, Ui};
use rigili_bilibili::UgcSeason;

use crate::{Action, Target, source::Source};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum Group {
    Parts,
    Season,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) enum Selection {
    Intro,
    Group(Group, Option<usize>),
    Related(usize),
}

pub(crate) struct Rows<'a> {
    source: &'a Source,
    pub(crate) season: Option<&'a UgcSeason>,
    parts: bool,
}

impl<'a> Rows<'a> {
    pub(crate) fn new(source: &'a Source) -> Self {
        Self {
            source,
            parts: source.parts.len() > 1,
            season: source
                .detail
                .as_ref()
                .and_then(|detail| detail.view.ugc_season.as_ref())
                .filter(|season| season.has_episodes()),
        }
    }

    fn related_start(&self) -> usize {
        1 + usize::from(self.parts) + usize::from(self.season.is_some())
    }

    pub(crate) fn len(&self) -> usize {
        self.related_start() + self.source.related().len()
    }

    pub(crate) fn at(&self, row: usize) -> Selection {
        match row {
            0 => Selection::Intro,
            1 if self.parts => Selection::Group(Group::Parts, None),
            _ if row < self.related_start() => Selection::Group(Group::Season, None),
            _ => Selection::Related(row - self.related_start()),
        }
    }

    pub(crate) fn index(&self, selection: Selection) -> usize {
        match selection {
            Selection::Intro => 0,
            Selection::Group(Group::Parts, _) => 1,
            Selection::Group(Group::Season, _) => 1 + usize::from(self.parts),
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

    fn group_len(&self, group: Group) -> usize {
        match group {
            Group::Parts if self.parts => self.source.parts.len(),
            Group::Parts => 0,
            Group::Season => self.season.map_or(0, |season| {
                season
                    .sections
                    .iter()
                    .flat_map(|section| &section.episodes)
                    .filter(|ep| !ep.bvid.is_empty())
                    .count()
            }),
        }
    }

    fn clamp(&self, selection: Selection) -> Selection {
        match selection {
            Selection::Group(group, index) => match self.group_len(group).checked_sub(1) {
                None => Selection::Intro,
                Some(last) => Selection::Group(group, index.map(|i| i.min(last))),
            },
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

    fn item(&self, selection: Selection) -> Option<(String, Target)> {
        match selection {
            Selection::Related(i) => {
                let video = self.source.related().get(i)?;
                Some((
                    video.title.clone(),
                    crate::source::video_target(video.bvid.clone(), video.cid),
                ))
            }
            Selection::Group(Group::Parts, Some(i)) => self.source.parts.get(i).cloned(),
            Selection::Group(Group::Season, Some(i)) => {
                let ep = *self.season?.episodes().get(i)?;
                Some((
                    ep.display_title().to_owned(),
                    Target::Video {
                        bvid: ep.bvid.clone(),
                        cid: ep.cid,
                        start: None,
                    },
                ))
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Browser {
    selected: Option<Selection>,
    active: bool,
    reveal: bool,
}

impl Browser {
    pub(crate) fn active(&self) -> bool {
        self.active
    }

    pub(crate) fn jump(&mut self, selection: Selection) {
        self.selected = Some(selection);
        self.active = true;
        self.reveal = true;
    }

    pub(crate) fn refresh(
        &mut self,
        source: &mut Source,
        detail: rigili_bilibili::VideoDetail,
    ) -> bool {
        let part = match self.selected {
            Some(Selection::Group(Group::Parts, Some(index))) => {
                source.parts.get(index).map(|(_, target)| target.clone())
            }
            _ => None,
        };
        if !source.update_detail(detail) {
            return false;
        }
        let rows = Rows::new(source);
        if let Some(selection) = self.selected {
            let index =
                part.and_then(|target| source.parts.iter().position(|(_, item)| *item == target));
            let selection = index.map_or(selection, |i| Selection::Group(Group::Parts, Some(i)));
            self.selected = Some(rows.clamp(selection));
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
            if let Selection::Group(group, None) = selected {
                self.jump(Selection::Group(
                    group,
                    Some(rows.current(group).unwrap_or(0)),
                ));
            }
        } else if key('h') || back {
            if let Selection::Group(group, Some(_)) = selected {
                self.jump(Selection::Group(group, None));
            } else if back {
                self.active = false;
            }
        } else if key('n') {
            let (title, target) = rows.item(selected)?;
            return Some(Action::Queue(title, target));
        } else if ui.shortcut_pressed(Shortcut::new('o').shift()) {
            return Some(Action::NewTab(rows.item(selected)?.1));
        } else if key('o') {
            if let Selection::Group(group, Some(i)) = selected
                && rows.current(group) == Some(i)
            {
                return None;
            }
            return Some(Action::Open(rows.item(selected)?.1));
        } else {
            return None;
        }
        ui.request_repaint();
        None
    }
}
