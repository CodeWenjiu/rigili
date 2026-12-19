use std::f32::consts::{FRAC_PI_2, PI};
use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::base::SelectableText;
use gpui_kit::component::button::*;
use gpui_kit::component::list::ListItem;
use gpui_kit::component::scroll::Scrollbar;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{RecommendVideo, VideoPage, avatar, thumbnail};
use rigili_core::client;
use rigili_core::video::{video_meta, video_title};
use rigili_core::{format_count, format_duration};

use super::coin::CoinDialog;
use super::favorite::FavoriteDialog;
use super::{
    INFO_WIDTH, InfoEvent, InfoPanel, InfoSelection, RELATED_THUMB_HEIGHT, RELATED_THUMB_WIDTH,
    SeasonRow, VideoDetails, dialog,
};
use crate::request::PlaybackSource;

const LIKE_TAP: Duration = Duration::from_millis(300);
const TRIPLE_HOLD: Duration = Duration::from_millis(2_000);
const TRIPLE_POP: Duration = Duration::from_millis(600);
const RING_STROKE: Pixels = px(2.);
const RING_STEP: f32 = 2.5;
const TITLE_LINES: usize = 2;
const SEASON_LIST_MAX_HEIGHT: Pixels = px(240.);

fn folded_title(title: &str, window: &Window, cx: &App) -> SharedString {
    if title.is_empty() {
        return SharedString::default();
    }
    let rem = window.rem_size();
    let font = Font {
        family: cx.theme().font_family.clone(),
        weight: FontWeight::MEDIUM,
        ..Default::default()
    };
    let run = TextRun {
        len: title.len(),
        font: font.clone(),
        color: cx.theme().foreground,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let mut wrapper = window.text_system().line_wrapper(font, rem);
    wrapper
        .truncate_wrapped_line(
            title.to_owned().into(),
            INFO_WIDTH - rem * 2.0,
            TITLE_LINES,
            "…",
            &[run],
            TruncateFrom::End,
        )
        .0
}

pub(super) struct LikePress {
    at: Instant,
    holding: bool,
    fired: bool,
}

impl LikePress {
    fn shows_ring(&self) -> bool {
        self.holding && !self.fired
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LikeClick {
    Triple,
    Like,
    Ignore,
}

fn like_click(press: Option<&LikePress>, now: Instant) -> LikeClick {
    let Some(press) = press else {
        return LikeClick::Like;
    };
    if press.fired {
        return LikeClick::Ignore;
    }
    let held = now.duration_since(press.at);
    if held >= TRIPLE_HOLD {
        LikeClick::Triple
    } else if held < LIKE_TAP {
        LikeClick::Like
    } else {
        // A hold abandoned before the ring fills is not a like.
        LikeClick::Ignore
    }
}

fn triple_pop_scale(delta: f32) -> f32 {
    if delta < 0.35 {
        1. + 0.25 * (delta / 0.35)
    } else if delta < 0.7 {
        1.25 - 0.29 * ((delta - 0.35) / 0.35)
    } else {
        0.96 + 0.04 * ((delta - 0.7) / 0.3)
    }
}

impl InfoPanel {
    pub(crate) fn begin_like_press(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.like_press.is_some() || self.details.is_none() {
            return;
        }
        self.like_press = None;
        if self.like.busy
            || self.triple_busy
            || !client::get(cx).is_ok_and(|client| client.has_session())
        {
            return;
        }
        let generation = self.like_press_generation.wrapping_add(1);
        self.like_press_generation = generation;
        self.like_press = Some(LikePress {
            at: Instant::now(),
            holding: false,
            fired: false,
        });
        cx.notify();
        self.like_hold = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(LIKE_TAP).await;
            let recognized = this
                .update_in(cx, |this, _, cx| {
                    if this.like_press_generation != generation {
                        return false;
                    }
                    let Some(press) = this.like_press.as_mut() else {
                        return false;
                    };
                    if press.holding || press.fired {
                        return false;
                    }
                    press.holding = true;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !recognized {
                return;
            }
            cx.background_executor()
                .timer(TRIPLE_HOLD.saturating_sub(LIKE_TAP))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.like_press_generation != generation {
                    return;
                }
                let Some(press) = this.like_press.as_mut() else {
                    return;
                };
                if press.fired {
                    return;
                }
                press.fired = true;
                cx.notify();
                this.triple(window, cx);
            });
        }));
    }

    pub(crate) fn finish_like_hold(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.like_press.is_none() {
            return false;
        }
        let Some(details) = self.details.clone() else {
            self.like_press = None;
            self.like_hold = None;
            cx.notify();
            return false;
        };
        let like = !self.like.active;
        self.finish_like_press(details.aid, like, window, cx);
        true
    }

    fn finish_like_press(
        &mut self,
        aid: u64,
        like: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.like_hold = None;
        let Some(press) = self.like_press.take() else {
            self.toggle_like(aid, like, cx);
            return;
        };
        match like_click(Some(&press), Instant::now()) {
            LikeClick::Triple => self.triple(window, cx),
            LikeClick::Like => self.toggle_like(aid, like, cx),
            LikeClick::Ignore => {}
        }
        cx.notify();
    }

    pub(super) fn start_triple_pop(&mut self, cx: &mut Context<Self>) {
        let generation = self.triple_pop_generation.wrapping_add(1);
        self.triple_pop_generation = generation;
        self.triple_pop = Some(generation);
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(TRIPLE_POP + Duration::from_millis(100))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.triple_pop == Some(generation) {
                    this.triple_pop = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn cancel_like_press(&mut self, cx: &mut Context<Self>) {
        if self.like_press.take().is_none() {
            return;
        }
        self.like_hold = None;
        cx.notify();
    }

    fn toggle_like(&mut self, aid: u64, like: bool, cx: &mut Context<Self>) {
        if self.like.busy || self.triple_busy {
            return;
        }
        cx.emit(InfoEvent::ToggleLike { aid, like });
    }

    pub(crate) fn toggle_description(&mut self, cx: &mut Context<Self>) {
        self.description_expanded = !self.description_expanded;
        if self.description_expanded {
            self.load_tags(cx);
        }
        cx.notify();
    }

    fn render_pages(&self, details: &VideoDetails, cx: &mut Context<Self>) -> AnyElement {
        let selected = details
            .pages
            .iter()
            .position(|page| Some(page.cid) == self.selected_cid);
        let count = match selected {
            Some(index) => format!("{}/{}", index + 1, details.pages.len()),
            None => format!("共 {} P", details.pages.len()),
        };
        let muted = cx.theme().muted_foreground;
        let radius = cx.theme().radius;
        let weak = cx.entity().downgrade();

        let rows = details.pages.iter().map(|page| {
            let cid = page.cid;
            let current = Some(cid) == self.selected_cid;
            let label = short_label(page);
            let duration = format_duration(page.duration);
            let panel = weak.clone();

            ListItem::new(("page", cid))
                .text_sm()
                .px_2()
                .py_1()
                .rounded(radius)
                .selected(current)
                .disabled(self.busy)
                .accessibility_label(label.clone())
                .on_click(move |_, _, cx| {
                    let _ = panel.update(cx, |_, cx| cx.emit(InfoEvent::SelectPage(cid)));
                })
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .child(div().text_xs().text_color(muted).child(duration)),
                )
        });

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("选集"),
                    )
                    .child(div().text_xs().text_color(muted).child(count)),
            )
            .child(v_flex().gap_1().children(rows))
            .into_any_element()
    }

    fn render_ugc_season(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.details.as_deref() else {
            return div().into_any_element();
        };
        let Some(season) = details.ugc_season.as_ref() else {
            return div().into_any_element();
        };
        let total = season.episodes().len();
        let selected = season.current_episode_index(&details.bvid, details.aid, self.selected_cid);
        let count = match selected {
            Some(index) => format!("{}/{}", index + 1, total),
            None => format!("共 {total} 集"),
        };
        let heading: SharedString = if season.title.is_empty() {
            "合集".into()
        } else {
            format!("合集 · {}", season.title).into()
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let primary = theme.primary;
        let radius = theme.radius;
        let related_active = self.related_focus.focused(window);
        let outer_selected = self.info_selection == Some(InfoSelection::Season { episode: None });
        let entered = matches!(
            self.info_selection,
            Some(InfoSelection::Season { episode: Some(_) })
        );
        let outline_color = if related_active {
            primary
        } else {
            primary.opacity(0.4)
        };

        v_flex()
            .child(
                v_flex()
                    .relative()
                    .my_2()
                    .p_2()
                    .gap_2()
                    .rounded(radius)
                    .when(outer_selected, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(radius)
                                .border_2()
                                .border_color(outline_color),
                        )
                    })
                    .when(entered, |this| {
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(radius)
                                .border_1()
                                .border_color(primary.opacity(0.35)),
                        )
                    })
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(heading),
                            )
                            .child(div().flex_shrink_0().text_xs().text_color(muted).child(count)),
                    )
                    .child(
                        div()
                            .relative()
                            .w_full()
                            .child(
                                list(
                                    self.season_list.clone(),
                                    cx.processor(Self::render_season_row),
                                )
                                .w_full()
                                .pr_3()
                                .max_h(SEASON_LIST_MAX_HEIGHT)
                                .with_sizing_behavior(ListSizingBehavior::Infer),
                            )
                            .child(Scrollbar::vertical(&self.season_list)),
                    ),
            )
            .child(div().h(px(1.)).w_full().bg(border))
            .into_any_element()
    }

    fn render_season_row(
        &mut self,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(entry) = self.season_rows.get(row) else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let primary = theme.primary;
        let radius = theme.radius;
        match entry {
            SeasonRow::Heading(title) => div()
                .px_2()
                .pt_1()
                .pb_1()
                .text_xs()
                .text_color(muted)
                .truncate()
                .child(title.clone())
                .into_any_element(),
            SeasonRow::Episode(ep_index) => {
                let ep_index = *ep_index;
                let Some(details) = self.details.as_deref() else {
                    return div().into_any_element();
                };
                let Some(season) = details.ugc_season.as_ref() else {
                    return div().into_any_element();
                };
                let episodes = season.episodes();
                let Some(episode) = episodes.get(ep_index).copied() else {
                    return div().into_any_element();
                };
                let current =
                    season.current_episode_index(&details.bvid, details.aid, self.selected_cid)
                        == Some(ep_index);
                let focused = self.info_selection
                    == Some(InfoSelection::Season {
                        episode: Some(ep_index),
                    });
                let active = self.related_focus.focused(window);
                let bvid = episode.bvid.clone();
                let cid = (episode.cid != 0).then_some(episode.cid);
                let title = episode.display_title().to_owned();
                let duration = episode.duration();
                let panel = cx.entity().downgrade();

                div()
                    .when(row + 1 < self.season_rows.len(), |this| this.pb_1())
                    .child(
                        ListItem::new(("season-ep", ep_index))
                            .relative()
                            .text_sm()
                            .px_2()
                            .py_1()
                            .rounded(radius)
                            .selected(current)
                            .disabled(self.busy)
                            .accessibility_label(title.clone())
                            .on_click(move |event, _, cx| {
                                let new_tab = rigili_core::opens_new_tab(event);
                                if current && !new_tab {
                                    return;
                                }
                                let _ = panel.update(cx, |_, cx| {
                                    cx.emit(InfoEvent::SelectSeasonEpisode {
                                        bvid: bvid.clone(),
                                        cid,
                                        title: title.clone(),
                                        new_tab,
                                    });
                                });
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .when(current, |this| this.text_color(primary))
                                            .child(episode.display_title().to_owned()),
                                    )
                                    .when(duration > 0, |this| {
                                        this.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(format_duration(duration)),
                                        )
                                    }),
                            )
                            .when(focused, |this| {
                                let color = if active {
                                    primary
                                } else {
                                    primary.opacity(0.4)
                                };
                                this.child(
                                    div()
                                        .absolute()
                                        .inset_0()
                                        .rounded(radius)
                                        .border_2()
                                        .border_color(color),
                                )
                            }),
                    )
                    .into_any_element()
            }
        }
    }

    fn schedule_related_more(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.related_more || self.related_more_loading || self.related_more_error.is_some() {
            return;
        }
        let rem = window.rem_size();
        let weak = cx.entity().downgrade();
        window.defer(cx, move |_, cx| {
            let _ = weak.update(cx, |this, cx| this.maybe_load_more_related(rem, cx));
        });
    }

    fn maybe_load_more_related(&mut self, rem: Pixels, cx: &mut Context<Self>) {
        if !self.related_more || self.related_more_loading || self.related_more_error.is_some() {
            return;
        }
        let max = self.info_list.max_offset_for_scrollbar().y;
        let offset = self.info_list.scroll_px_offset_for_scrollbar().y;
        if offset >= px(0.) || max <= px(0.) || offset + max > rem * 10. {
            return;
        }
        self.load_more_related(cx);
    }

    pub(super) fn open_coin_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.coin.given >= 2 {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        let panel = cx.entity();
        let given = self.coin.given;
        let liked = self.like.active;
        let content = cx.new(|_| {
            CoinDialog::new(
                window,
                details.aid,
                details.bvid.clone(),
                panel,
                given,
                liked,
            )
        });
        dialog::open(window, cx, "投币", content);
    }

    pub(super) fn open_favorite_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(details) = self.details.clone() else {
            return;
        };
        let panel = cx.entity();
        let content = cx.new(|cx| FavoriteDialog::new(window, cx, details.aid, panel));
        dialog::open(window, cx, "选择收藏夹", content);
    }

    pub(super) fn share(&mut self, cx: &mut Context<Self>) {
        let Some(details) = self.details.as_deref() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "https://www.bilibili.com/video/{}",
            details.bvid
        )));
    }

    fn sync_info_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_season() && self.season_rows.is_empty() {
            self.rebuild_season_rows();
        }
        let count = self.related_row_start() + self.related.len() + 1;
        let previous = self.info_list.item_count();
        if count == previous {
            return;
        }
        if previous == 0 {
            // `splice(0..0, count)` shifts a pre-existing scroll anchor at 0
            // past the inserted rows to the end of the list.
            self.info_list.reset(count);
        } else {
            let keep = previous.min(count).saturating_sub(1);
            self.info_list.splice(keep..previous, count - keep);
        }
        if self.related.is_empty() {
            return;
        }
        let list = self.info_list.clone();
        let estimate = RELATED_THUMB_HEIGHT + rems(0.75).to_pixels(window.rem_size());
        // GPUI discards size hints when it first learns the viewport width.
        if list.viewport_bounds().size.width == px(0.) {
            let weak = cx.entity().downgrade();
            window.defer(cx, move |_, cx| {
                list.with_uniform_item_height(estimate);
                let _ = weak.update(cx, |_, cx| cx.notify());
            });
        } else {
            list.with_uniform_item_height(estimate);
        }
    }

    pub(super) fn render_info_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_info_list(window, cx);
        self.schedule_related_more(window, cx);
        let related_active = self.related_focus.focused(window);
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .track_focus(self.related_focus.handle())
            .when(related_active, |this| {
                this.key_context(crate::shortcuts::RELATED)
            })
            .child(
                list(self.info_list.clone(), cx.processor(Self::render_info_row))
                    .px_4()
                    .size_full(),
            )
            .child(Scrollbar::vertical(&self.info_list))
            .into_any_element()
    }

    fn render_info_row(
        &mut self,
        row: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if row == 0 {
            return self.render_intro(window, cx);
        }
        if row == 1 && self.has_season() {
            return self.render_ugc_season(window, cx);
        }
        let index = row - self.related_row_start();
        let Some(video) = self.related.get(index) else {
            return self.render_related_footer(cx);
        };
        let bvid = video.bvid.clone();
        let cid = video.cid;
        let title = video.title.clone();
        let owner_mid = video.owner.mid;
        let owner_name = video.owner.name.clone();
        let queued = self.playlist_position(&PlaybackSource::Video {
            bvid: video.bvid.clone(),
            cid: Some(video.cid),
            episode: None,
        });
        let play_weak = cx.entity().downgrade();
        let space_weak = play_weak.clone();
        div()
            .image_cache(rigili_core::image_cache::related(cx))
            .when(index + 1 < self.related.len(), |row| row.pb_1())
            .child(related_row(
                index,
                video,
                RelatedRowView {
                    selected: self.info_selection == Some(InfoSelection::Related(index)),
                    active: self.related_focus.focused(window),
                    queued,
                },
                cx,
                move |event, _, cx| {
                    let _ = play_weak.update(cx, |_, cx| {
                        cx.emit(InfoEvent::PlayRelated {
                            bvid: bvid.clone(),
                            cid,
                            title: title.clone(),
                            new_tab: rigili_core::opens_new_tab(event),
                        });
                    });
                },
                move |_, _, cx| {
                    let _ = space_weak.update(cx, |_, cx| {
                        cx.emit(InfoEvent::OpenSpace {
                            mid: owner_mid,
                            name: owner_name.clone(),
                        });
                    });
                },
            ))
            .into_any_element()
    }

    fn render_related_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        v_flex()
            .pb_6()
            .when(
                self.related_more_loading || self.related_more_error.is_some(),
                |footer| footer.pt_1(),
            )
            .when(self.related_more_loading, |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .justify_center()
                        .gap_2()
                        .py_2()
                        .child(Spinner::new().small())
                        .child(div().text_xs().text_color(muted).child("正在加载推荐…")),
                )
            })
            .when_some(self.related_more_error.clone(), |this, error| {
                this.child(
                    v_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .py_2()
                        .child(div().text_xs().text_color(danger).child(error))
                        .child(
                            Button::new("related-more-retry")
                                .small()
                                .label("重试")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.load_more_related(cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_intro(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(details) = self.details.as_deref() else {
            return div().into_any_element();
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let border = theme.border;
        let danger = theme.danger;
        let primary = theme.primary;
        let radius = theme.radius;
        let intro_selected = self.info_selection == Some(InfoSelection::Intro);

        let weak = cx.entity().downgrade();
        let aid = details.aid;
        let owner_mid = details.owner_mid;
        let followed = self.follow.active;
        let liked = self.like.active;
        let coins_given = self.coin.given;
        let favorited = self.favorite.active;
        let triple = self.triple_plan();
        let triple_busy = self.triple_busy;
        let triple_hint: &'static str = if triple.is_empty() {
            "已点赞、投币并收藏"
        } else {
            "长按点赞 2 秒，一键三连"
        };

        let owner_meta: SharedString = match (self.followers, self.owner_likes) {
            (Some(followers), Some(likes)) => {
                let followers = format_count(followers);
                let likes = format_count(likes);
                format!("{followers}粉丝 · {likes}点赞").into()
            }
            (Some(followers), None) => format!("{}粉丝", format_count(followers)).into(),
            _ => format!("UID {owner_mid}").into(),
        };

        let follow_button = if followed {
            Button::new("follow").ghost()
        } else {
            Button::new("follow").primary()
        }
        .small()
        .icon(if followed {
            IconName::Check
        } else {
            IconName::Plus
        })
        .label(if followed { "已关注" } else { "关注" })
        .disabled(self.follow.busy)
        .on_click({
            let weak = weak.clone();
            move |_, _, cx| {
                let _ = weak.update(cx, |_, cx| {
                    cx.emit(InfoEvent::ToggleFollow {
                        mid: owner_mid,
                        follow: !followed,
                    });
                });
            }
        });

        let has_description = !details.description.is_empty();
        let expanded = self.description_expanded;
        let expanded_bvid =
            expanded.then(|| {
                h_flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(muted)
                    .child(
                        div()
                            .cursor(CursorStyle::IBeam)
                            .child(SelectableText::with_handle(
                                ("info-bvid", aid),
                                self.selections.bvid.clone(),
                                details.bvid.clone(),
                            )),
                    )
                    .when(details.no_reprint, |this| {
                        this.child(Icon::new(IconName::Ban).size(px(12.)).text_color(danger))
                            .child(div().cursor(CursorStyle::IBeam).child(
                                SelectableText::with_handle(
                                    ("info-no-reprint", aid),
                                    self.selections.no_reprint.clone(),
                                    "未经作者授权，禁止转载",
                                ),
                            ))
                    })
            });
        let expanded_description = (expanded && has_description).then(|| {
            div()
                .text_sm()
                .text_color(muted)
                .cursor(CursorStyle::IBeam)
                .child(SelectableText::with_handle(
                    ("info-description", aid),
                    self.selections.description.clone(),
                    details.description.clone(),
                ))
        });
        let expanded_tags = if expanded { self.render_tags(cx) } else { None };

        let pages = (details.pages.len() > 1).then(|| self.render_pages(details, cx));

        let related_active = self.related_focus.focused(window);
        div()
            .pt_4()
            .child(
                v_flex()
                    .relative()
                    .gap_4()
                    .when(intro_selected, |this| {
                        let color = if related_active {
                            primary
                        } else {
                            primary.opacity(0.4)
                        };
                        this.child(
                            div()
                                .absolute()
                                .inset_0()
                                .rounded(radius)
                                .border_2()
                                .border_color(color),
                        )
                    })
                    .child(
                        div().child(
                            rigili_core::user::UserRow::new(
                                avatar(&details.avatar, 96),
                                details.owner.clone(),
                            )
                            .key(aid)
                            .open(Some(std::rc::Rc::new({
                                let weak = weak.clone();
                                let name = details.owner.to_string();
                                move |_: &mut Window, cx: &mut App| {
                                    let _ = weak.update(cx, |_, cx| {
                                        cx.emit(InfoEvent::OpenSpace {
                                            mid: owner_mid,
                                            name: name.clone(),
                                        });
                                    });
                                }
                            })))
                            .meta(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .truncate()
                                    .child(owner_meta),
                            )
                            .trailing(follow_button)
                            .render(cx),
                        ),
                    )
                    .child(
                        h_flex().items_start().gap_2().child(
                            div()
                                .id(("info-title-wrap", aid))
                                .test_support()
                                .flex_1()
                                .min_w_0()
                                .text_base()
                                .font_weight(FontWeight::MEDIUM)
                                .cursor(CursorStyle::IBeam)
                                .child({
                                    let title = if expanded {
                                        details.title.clone()
                                    } else {
                                        folded_title(&details.title, window, cx)
                                    };
                                    SelectableText::with_handle(
                                        ("info-title", aid),
                                        self.selections.title.clone(),
                                        title,
                                    )
                                }),
                        ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_4()
                                    .text_xs()
                                    .text_color(muted)
                                    .child(plain_stat(IconName::Play, details.views.clone()))
                                    .child(plain_stat(
                                        IconName::MessageCircle,
                                        details.danmaku.clone(),
                                    ))
                                    .child(plain_stat(IconName::Calendar, details.pubdate.clone()))
                                    .child(rigili_core::expand::toggle(
                                        "toggle-description",
                                        self.description_expanded,
                                        {
                                            let weak = weak.clone();
                                            move |_, cx| {
                                                let _ = weak.update(cx, |this, cx| {
                                                    this.toggle_description(cx);
                                                });
                                            }
                                        },
                                    )),
                            )
                            .when_some(expanded_bvid, |this, bvid| this.child(bvid)),
                    )
                    .when_some(expanded_description, |this, description| {
                        this.child(description)
                    })
                    .when_some(expanded_tags, |this, tags| this.child(tags))
                    .when_some(self.refresh_error.clone(), |this, error| {
                        this.child(div().text_xs().text_color(danger).child(error))
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .items_stretch()
                            .child({
                                let button = action_button(
                                    ("like", aid),
                                    IconName::ThumbsUp,
                                    format_count(self.like.count).into(),
                                    ActionState {
                                        active: liked,
                                        busy: triple_busy,
                                        dimmed: self.like.busy,
                                        pop: self.triple_pop,
                                    },
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::new(triple_hint).build(window, cx)
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.begin_like_press(window, cx)
                                    }),
                                )
                                .on_mouse_up_out(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| this.cancel_like_press(cx)),
                                )
                                .on_click(cx.listener(
                                    move |this, event: &ClickEvent, window, cx| match event {
                                        ClickEvent::Mouse(_) => {
                                            this.finish_like_press(aid, !liked, window, cx)
                                        }
                                        _ => this.toggle_like(aid, !liked, cx),
                                    },
                                ));
                                if self.like_press.as_ref().is_some_and(LikePress::shows_ring) {
                                    button.child(hold_ring(
                                        self.like_press_generation,
                                        cx.theme().primary,
                                        cx.theme().foreground.opacity(0.15),
                                        cx.theme().radius,
                                    ))
                                } else {
                                    button
                                }
                            })
                            .child(
                                action_button(
                                    ("coin", aid),
                                    IconName::Coins,
                                    format_count(self.coin.count).into(),
                                    ActionState {
                                        active: coins_given > 0,
                                        dimmed: coins_given >= 2,
                                        pop: self.triple_pop,
                                        ..Default::default()
                                    },
                                    cx,
                                )
                                .on_click({
                                    let weak = weak.clone();
                                    move |_, window, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.open_coin_dialog(window, cx);
                                        });
                                    }
                                }),
                            )
                            .child(
                                action_button(
                                    ("favorite", aid),
                                    IconName::Star,
                                    format_count(self.favorite.count).into(),
                                    ActionState {
                                        active: favorited,
                                        pop: self.triple_pop,
                                        ..Default::default()
                                    },
                                    cx,
                                )
                                .on_click({
                                    let weak = weak.clone();
                                    move |_, window, cx| {
                                        let _ = weak.update(cx, |this, cx| {
                                            this.open_favorite_dialog(window, cx);
                                        });
                                    }
                                }),
                            )
                            .child(action_button(
                                ("cache", aid),
                                IconName::Download,
                                "缓存".into(),
                                ActionState {
                                    dimmed: true,
                                    ..Default::default()
                                },
                                cx,
                            ))
                            .child(
                                action_button(
                                    ("share", aid),
                                    IconName::Share2,
                                    format_count(self.share_count).into(),
                                    ActionState::default(),
                                    cx,
                                )
                                .on_click({
                                    let weak = weak.clone();
                                    move |_, _, cx| {
                                        let _ = weak.update(cx, |this, cx| this.share(cx));
                                    }
                                }),
                            ),
                    ),
            )
            .child(div().h(px(1.)).w_full().bg(border))
            .when_some(pages, |this, pages| this.child(pages))
            .into_any_element()
    }
}

fn plain_stat(icon: IconName, value: SharedString) -> impl IntoElement {
    h_flex()
        .items_center()
        .gap_1()
        .child(Icon::new(icon).size(px(14.)))
        .child(value)
}

enum RingSegment {
    Line {
        from: (f32, f32),
        dir: (f32, f32),
        len: f32,
    },
    Arc {
        center: (f32, f32),
        radius: f32,
        start: f32,
    },
}

impl RingSegment {
    fn len(&self) -> f32 {
        match self {
            Self::Line { len, .. } => *len,
            Self::Arc { radius, .. } => radius * FRAC_PI_2,
        }
    }

    fn sample(&self, u: f32) -> ((f32, f32), (f32, f32)) {
        match self {
            Self::Line { from, dir, len } => (
                (from.0 + dir.0 * len * u, from.1 + dir.1 * len * u),
                (dir.1, -dir.0),
            ),
            Self::Arc {
                center,
                radius,
                start,
            } => {
                let angle = start + FRAC_PI_2 * u;
                let normal = (angle.cos(), angle.sin());
                (
                    (center.0 + normal.0 * radius, center.1 + normal.1 * radius),
                    normal,
                )
            }
        }
    }
}

fn ring_outline(width: f32, height: f32, radius: f32) -> Vec<RingSegment> {
    let radius = radius.clamp(0., width.min(height) / 2.);
    let (w, h, r) = (width, height, radius);
    let line = |from: (f32, f32), to: (f32, f32)| {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let len = (dx * dx + dy * dy).sqrt();
        RingSegment::Line {
            from,
            dir: if len > 0. {
                (dx / len, dy / len)
            } else {
                (0., 0.)
            },
            len,
        }
    };
    vec![
        line((w / 2., 0.), (w - r, 0.)),
        RingSegment::Arc {
            center: (w - r, r),
            radius: r,
            start: -FRAC_PI_2,
        },
        line((w, r), (w, h - r)),
        RingSegment::Arc {
            center: (w - r, h - r),
            radius: r,
            start: 0.,
        },
        line((w - r, h), (r, h)),
        RingSegment::Arc {
            center: (r, h - r),
            radius: r,
            start: FRAC_PI_2,
        },
        line((0., h - r), (0., r)),
        RingSegment::Arc {
            center: (r, r),
            radius: r,
            start: PI,
        },
        line((r, 0.), (w / 2., 0.)),
    ]
}

/// A closed ring polygon tracing a rounded rect from the top middle clockwise.
///
/// `progress` is the fraction of the perimeter the ribbon covers; the outline
/// starts at the top middle so the fill reads as a counter filling up.
fn ring_polygon(
    width: f32,
    height: f32,
    radius: f32,
    thickness: f32,
    progress: f32,
) -> Vec<(f32, f32)> {
    let progress = progress.clamp(0., 1.);
    if progress <= 0. || width <= 0. || height <= 0. {
        return Vec::new();
    }
    let segments = ring_outline(width, height, radius);
    let total: f32 = segments.iter().map(RingSegment::len).sum();
    if total <= 0. {
        return Vec::new();
    }
    let mut remaining = total * progress;
    let mut samples = Vec::new();
    for segment in &segments {
        let len = segment.len();
        if len <= 0. {
            continue;
        }
        let used = remaining.min(len);
        let steps = ((used / RING_STEP).ceil() as usize).max(1);
        for step in 0..=steps {
            let u = step as f32 / steps as f32 * used / len;
            samples.push(segment.sample(u));
        }
        remaining -= used;
        if remaining <= 0. {
            break;
        }
    }
    let half = thickness / 2.;
    let mut polygon = Vec::with_capacity(samples.len() * 2);
    for &(point, normal) in &samples {
        polygon.push((point.0 + normal.0 * half, point.1 + normal.1 * half));
    }
    for &(point, normal) in samples.iter().rev() {
        polygon.push((point.0 - normal.0 * half, point.1 - normal.1 * half));
    }
    polygon
}

fn hold_ring(generation: u64, fill: Hsla, track: Hsla, radius: Pixels) -> AnyElement {
    let ring = move |progress: f32| {
        canvas(
            |bounds, _, _| bounds,
            move |_, bounds: Bounds<Pixels>, window, _| {
                paint_ring(bounds, progress, radius, fill, track, window);
            },
        )
        .absolute()
        .inset_0()
    };
    ring(0.)
        .with_animation(
            ("triple-ring", generation),
            Animation::new(TRIPLE_HOLD.saturating_sub(LIKE_TAP)).with_max_fps(30.),
            move |_, delta| ring(delta),
        )
        .into_any_element()
}

fn paint_ring(
    bounds: Bounds<Pixels>,
    progress: f32,
    radius: Pixels,
    fill: Hsla,
    track: Hsla,
    window: &mut Window,
) {
    let inset = RING_STROKE / 2. + px(0.5);
    let width = bounds.size.width - inset * 2.;
    let height = bounds.size.height - inset * 2.;
    if width <= px(0.) || height <= px(0.) {
        return;
    }
    let origin = bounds.origin + point(inset, inset);
    let radius = (radius - inset).max(px(0.));
    paint_outline(origin, width, height, radius, track, 1., window);
    paint_outline(origin, width, height, radius, fill, progress, window);
}

fn paint_outline(
    origin: Point<Pixels>,
    width: Pixels,
    height: Pixels,
    radius: Pixels,
    color: Hsla,
    progress: f32,
    window: &mut Window,
) {
    let points = ring_polygon(
        width.as_f32(),
        height.as_f32(),
        radius.as_f32(),
        RING_STROKE.as_f32(),
        progress,
    );
    if points.len() < 3 {
        return;
    }
    let points = points
        .into_iter()
        .map(|(x, y)| origin + point(px(x), px(y)))
        .collect::<Vec<_>>();
    let mut builder = PathBuilder::default();
    builder.add_polygon(&points, true);
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

#[derive(Default)]
struct ActionState {
    active: bool,
    busy: bool,
    dimmed: bool,
    pop: Option<u64>,
}

fn action_button(
    id: (&'static str, u64),
    icon: IconName,
    label: SharedString,
    state: ActionState,
    cx: &App,
) -> Stateful<Div> {
    let theme = cx.theme();
    let color = if state.active {
        theme.primary
    } else {
        theme.muted_foreground
    };
    let icon = Icon::new(icon).size(px(22.)).text_color(color);
    let icon: AnyElement = match state.pop {
        Some(generation) => icon
            .with_animation(
                ("triple-pop", generation),
                Animation::new(TRIPLE_POP),
                |icon, delta| {
                    let scale = triple_pop_scale(delta);
                    icon.transform(Transformation::scale(size(scale, scale)))
                },
            )
            .into_any_element(),
        None => icon.into_any_element(),
    };
    v_flex()
        .id(id)
        .relative()
        .flex_1()
        .items_center()
        .gap_1()
        .py_2()
        .rounded(theme.radius)
        .cursor_pointer()
        .opacity(if state.dimmed { 0.45 } else { 1. })
        .when(!state.dimmed && !state.busy, |this| {
            this.hover(move |this| this.bg(theme.accent))
        })
        .child(
            div()
                .h(px(22.))
                .flex()
                .items_center()
                .justify_center()
                .when(state.busy, |this| {
                    this.child(Spinner::new().small().color(color))
                })
                .when(!state.busy, |this| this.child(icon)),
        )
        .child(div().text_xs().text_color(color).child(label))
}

#[derive(Clone, Copy)]
struct RelatedRowView {
    selected: bool,
    active: bool,
    queued: Option<usize>,
}

fn related_row(
    index: usize,
    video: &RecommendVideo,
    view: RelatedRowView,
    cx: &App,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_author_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let RelatedRowView {
        selected,
        active,
        queued,
    } = view;
    let theme = cx.theme();
    let radius = theme.radius;
    let muted = theme.muted_foreground;
    let accent = theme.accent;
    let primary = theme.primary;
    let cover = thumbnail(&video.pic, 240);
    let title = video.title.clone();
    let author = video.owner.name.clone();
    let duration = format_duration(video.duration);
    let views = format_count(video.stat.view);
    let danmaku = format_count(video.stat.danmaku);

    let author_meta =
        video_meta(("related-author", index as u64), author, None, true).text_color(muted);
    let author_meta = if video.owner.mid != 0 {
        author_meta
            .cursor_pointer()
            .hover(move |this| this.text_color(primary))
            .on_click(move |event, window, cx| {
                cx.stop_propagation();
                on_author_click(event, window, cx);
            })
    } else {
        author_meta
    };

    h_flex()
        .id(("related", index))
        .test_support()
        .relative()
        .w_full()
        .items_start()
        .gap_2()
        .p_1()
        .rounded(radius)
        .cursor_pointer()
        .hover(move |this| this.bg(accent))
        .on_click(on_click)
        .child(
            div()
                .relative()
                .w(RELATED_THUMB_WIDTH)
                .h(RELATED_THUMB_HEIGHT)
                .flex_shrink_0()
                .rounded(radius)
                .overflow_hidden()
                .bg(muted.opacity(0.12))
                .child(
                    img(rigili_core::image_cache::related_cover(cover))
                        .size_full()
                        .object_fit(ObjectFit::Cover),
                )
                .child(
                    div()
                        .absolute()
                        .right_1()
                        .bottom_1()
                        .px_1()
                        .rounded(px(2.))
                        .bg(hsla(0., 0., 0., 0.65))
                        .text_size(px(10.))
                        .text_color(Hsla::white())
                        .child(duration),
                ),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(
                    video_title(("related-title", index as u64), title, 2, true)
                        .text_color(theme.foreground)
                        .hover(move |this| this.text_color(primary)),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(muted)
                        .child(
                            div()
                                .px(px(3.))
                                .rounded(px(2.))
                                .border_1()
                                .border_color(muted.opacity(0.4))
                                .text_size(px(9.))
                                .child("UP"),
                        )
                        .child(author_meta)
                        .when_some(queued, |this, position| {
                            this.child(
                                h_flex()
                                    .items_center()
                                    .gap(px(2.))
                                    .px(px(3.))
                                    .rounded(px(3.))
                                    .bg(muted.opacity(0.12))
                                    .child(
                                        Icon::new(IconName::ListVideo)
                                            .size(px(10.))
                                            .text_color(muted),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.))
                                            .text_color(muted)
                                            .child(position.to_string()),
                                    ),
                            )
                        }),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .text_color(muted)
                        .child(plain_stat(IconName::Play, views.into()))
                        .child(plain_stat(IconName::MessageCircle, danmaku.into())),
                ),
        )
        .when(selected, |this| {
            let color = if active {
                primary
            } else {
                primary.opacity(0.4)
            };
            this.child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(radius)
                    .border_2()
                    .border_color(color),
            )
        })
}

pub(crate) fn short_label(page: &VideoPage) -> String {
    if page.part.is_empty() {
        format!("P{}", page.page)
    } else {
        format!("P{} · {}", page.page, page.part)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        LIKE_TAP, LikeClick, LikePress, SelectableText, TRIPLE_HOLD, like_click, ring_polygon,
        short_label, triple_pop_scale,
    };
    use crate::info::InfoSelections;
    use gpui_kit::base::{TextSelection, TextSelectionHandle};
    use gpui_kit::component::*;
    use gpui_kit::prelude::*;
    use gpui_kit::test::TestWindowExt;
    use gpui_kit::{
        Bounds, Context, CursorStyle, IntoElement, MouseButton, Render, TestAppContext,
        TestSupportExt as _, Window, WindowBounds, WindowOptions, div, point, px, size,
    };
    use rigili_bilibili::VideoPage;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    const BVID: &str = "BV1TgWp6MEHJ";

    #[test]
    fn only_a_short_tap_or_a_full_hold_acts() {
        let now = Instant::now();
        let press = |fired| LikePress {
            at: now,
            holding: false,
            fired,
        };

        assert_eq!(like_click(None, now), LikeClick::Like);
        assert_eq!(like_click(Some(&press(false)), now), LikeClick::Like);
        assert_eq!(
            like_click(Some(&press(false)), now + LIKE_TAP),
            LikeClick::Ignore
        );
        assert_eq!(
            like_click(
                Some(&press(false)),
                now + TRIPLE_HOLD - Duration::from_millis(1)
            ),
            LikeClick::Ignore
        );
        assert_eq!(
            like_click(Some(&press(false)), now + TRIPLE_HOLD),
            LikeClick::Triple
        );
        assert_eq!(like_click(Some(&press(true)), now), LikeClick::Ignore);
    }

    #[test]
    fn the_ring_waits_for_the_tap_grace_period() {
        let mut press = LikePress {
            at: Instant::now(),
            holding: false,
            fired: false,
        };
        assert!(!press.shows_ring());
        assert!(LIKE_TAP < TRIPLE_HOLD);

        press.holding = true;
        assert!(press.shows_ring());

        press.fired = true;
        assert!(!press.shows_ring());
    }

    #[gpui_kit::test]
    fn a_short_keyboard_press_requests_the_opposite_like_state(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::info::{InfoEvent, InfoPanel, InfoSelections, VideoDetails};
        use rigili_bilibili::VideoInfo;

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let info = VideoInfo {
            bvid: "BV1".into(),
            aid: 7,
            ..Default::default()
        };
        let (window, panel) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(500.), px(500.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let selections = InfoSelections::new(window, cx);
                        cx.new(|cx| {
                            let mut panel = InfoPanel::new(selections, cx);
                            panel.details = Some(Arc::new(VideoDetails::new(info)));
                            panel
                        })
                    },
                )
            })
            .expect("open info panel window");

        let likes = Rc::new(RefCell::new(Vec::new()));
        let sink = likes.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &InfoEvent, _| {
                if let InfoEvent::ToggleLike { like, .. } = event {
                    sink.borrow_mut().push(*like);
                }
            })
        });

        cx.update_window(window, |_, window, cx| {
            panel.update(cx, |panel, cx| {
                panel.like.active = false;
                panel.like_press = Some(LikePress {
                    at: Instant::now(),
                    holding: false,
                    fired: false,
                });
                panel.finish_like_hold(window, cx);
            });
        })
        .expect("finish keyboard press");

        assert_eq!(likes.borrow().as_slice(), &[true]);
    }

    #[test]
    fn ring_traces_the_button_outline() {
        assert!(ring_polygon(100., 100., 0., 4., 0.).is_empty());

        let half = ring_polygon(100., 100., 8., 4., 0.5);
        assert!(!half.is_empty());
        for &(x, y) in &half {
            assert!((-2. ..=102.).contains(&x));
            assert!((-2. ..=102.).contains(&y));
        }

        let full = ring_polygon(100., 100., 8., 4., 1.);
        let (outer, inner) = (full[0], full[full.len() - 1]);
        assert!((outer.0 - 50.).abs() < 0.1 && (outer.1 + 2.).abs() < 0.1);
        assert!((inner.0 - 50.).abs() < 0.1 && (inner.1 - 2.).abs() < 0.1);
    }

    #[test]
    fn the_triple_pop_overshoots_and_settles() {
        assert_eq!(triple_pop_scale(0.), 1.);
        assert!((triple_pop_scale(0.35) - 1.25).abs() < 1e-5);
        assert!((triple_pop_scale(0.7) - 0.96).abs() < 1e-5);
        assert_eq!(triple_pop_scale(1.), 1.);
    }

    struct Fixture {
        selection: TextSelectionHandle,
    }

    impl Render for Fixture {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            v_flex().p_4().gap_2().child(
                h_flex().text_xs().child(
                    div()
                        .id("bvid-wrap")
                        .cursor(CursorStyle::IBeam)
                        .test_support()
                        .child(SelectableText::with_handle(
                            "bvid",
                            self.selection.clone(),
                            BVID,
                        )),
                ),
            )
        }
    }

    fn page(number: u32, part: &str) -> VideoPage {
        VideoPage {
            cid: 42,
            page: number,
            part: part.into(),
            duration: 0,
        }
    }

    struct GuardFixture {
        selections: InfoSelections,
    }

    impl Render for GuardFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex()
                .id("guard-root")
                .p_4()
                .gap_2()
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        this.selections.clear_spanning_in(window, cx);
                    }),
                )
                .child(
                    div()
                        .id("guard-first")
                        .test_support()
                        .child(SelectableText::with_handle(
                            "guard-title-text",
                            self.selections.title.clone(),
                            "alpha",
                        )),
                )
                .child(
                    div()
                        .id("guard-second")
                        .test_support()
                        .child(SelectableText::with_handle(
                            "guard-description-text",
                            self.selections.description.clone(),
                            "beta",
                        )),
                )
        }
    }

    #[gpui_kit::test]
    fn clears_selections_that_span_blocks(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(400.), px(200.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selections = InfoSelections::new(window, cx);
                    cx.new(|_| GuardFixture { selections })
                },
            )
            .expect("open guard window")
        });

        let (first, second) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find("guard-first").bounds(),
                    window.find("guard-second").bounds(),
                )
            })
            .expect("guard bounds");
        let start = point(
            first.origin.x + px(1.),
            first.origin.y + first.size.height / 2.,
        );
        let end = point(
            second.origin.x + second.size.width - px(1.),
            second.origin.y + second.size.height / 2.,
        );

        let selected = cx
            .update_window(window, |_, window, cx| {
                window.drag(start, end, cx);
                TextSelection::selected_text(window, cx)
            })
            .expect("guard drag");
        assert_eq!(selected, "");

        let selected = cx
            .update_window(window, |_, window, cx| {
                window.drag(start, point(start.x + px(20.), start.y), cx);
                TextSelection::selected_text(window, cx)
            })
            .expect("inside drag");
        assert!(!selected.is_empty());
    }

    #[test]
    fn labels_pages() {
        assert_eq!(short_label(&page(2, "第二局")), "P2 · 第二局");
        assert_eq!(short_label(&page(1, "")), "P1");
    }

    #[gpui_kit::test]
    fn a_collapsed_title_still_selects(cx: &mut TestAppContext) {
        use crate::info::{InfoPanel, InfoSelections, VideoDetails};
        use rigili_bilibili::VideoInfo;

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let info = VideoInfo {
            bvid: "BV1".into(),
            aid: 7,
            title: "又是Claude! Levent宣布用全新的数学理论证明ABC猜想等八类重大难题!".repeat(3),
            ..Default::default()
        };
        let (window, _) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(500.), px(500.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let selections = InfoSelections::new(window, cx);
                        cx.new(|cx| {
                            let mut panel = InfoPanel::new(selections, cx);
                            panel.details = Some(Arc::new(VideoDetails::new(info)));
                            panel
                        })
                    },
                )
            })
            .expect("open info panel window");

        let (bounds, line_height) = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                (
                    window.find(("info-title-wrap", 7u64)).bounds(),
                    window.line_height(),
                )
            })
            .expect("title bounds");
        assert!(
            bounds.size.height <= line_height * 2.5,
            "a folded title lays out only the visible lines: {bounds:?} line_height={line_height:?}"
        );
        let y = bounds.origin.y + px(8.);
        let selected = cx
            .update_window(window, |_, window, cx| {
                window.drag(
                    point(bounds.origin.x + px(1.), y),
                    point(bounds.origin.x + bounds.size.width - px(1.), y),
                    cx,
                );
                TextSelection::selected_text(window, cx)
            })
            .expect("select title");
        assert!(selected.starts_with("又是Claude!"));
    }

    #[gpui_kit::test]
    fn selects_a_short_text_run(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(400.), px(200.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let selection = TextSelectionHandle::new("", cx);
                    selection.refresh_window_on_change(window, cx).detach();
                    cx.new(|_| Fixture { selection })
                },
            )
            .expect("open selection window")
        });

        let bounds = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find("bvid-wrap").bounds()
            })
            .expect("bvid bounds");
        let y = bounds.origin.y + bounds.size.height / 2.;
        let start = point(bounds.origin.x + px(1.), y);
        let end = point(bounds.origin.x + bounds.size.width - px(1.), y);

        let selected = cx
            .update_window(window, |_, window, cx| {
                window.drag(start, end, cx);
                TextSelection::selected_text(window, cx)
            })
            .expect("select bvid");
        assert_eq!(selected, BVID);
    }

    #[gpui_kit::test]
    fn renders_ugc_season_and_emits_episode_selection(cx: &mut TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::info::{InfoEvent, InfoPanel, InfoSelections, VideoDetails};
        use crate::request::PlaybackSource;
        use rigili_bilibili::{
            UgcSeason, UgcSeasonArc, UgcSeasonEpisode, UgcSeasonSection, VideoInfo,
        };

        cx.update(gpui_kit::init);
        cx.update(rigili_core::image_cache::init);
        let info = VideoInfo {
            bvid: "BV1ep1".into(),
            aid: 10,
            cid: 101,
            title: "前传".into(),
            ugc_season: Some(UgcSeason {
                id: 88,
                title: "新宿决战".into(),
                ep_count: 2,
                sections: vec![UgcSeasonSection {
                    id: 1,
                    title: "正片".into(),
                    episodes: vec![
                        UgcSeasonEpisode {
                            id: 1,
                            aid: 10,
                            cid: 101,
                            title: "前传".into(),
                            bvid: "BV1ep1".into(),
                            arc: UgcSeasonArc {
                                duration: 120,
                                title: "前传".into(),
                            },
                            pages: Vec::new(),
                        },
                        UgcSeasonEpisode {
                            id: 2,
                            aid: 20,
                            cid: 202,
                            title: "E01".into(),
                            bvid: "BV1ep2".into(),
                            arc: UgcSeasonArc {
                                duration: 240,
                                title: "E01".into(),
                            },
                            pages: Vec::new(),
                        },
                    ],
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        let (window, panel) = cx
            .update(|cx| {
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            Default::default(),
                            size(px(500.), px(700.)),
                        ))),
                        ..Default::default()
                    },
                    cx,
                    |window, cx| {
                        let selections = InfoSelections::new(window, cx);
                        cx.new(|cx| {
                            let mut panel = InfoPanel::new(selections, cx);
                            panel.details = Some(Arc::new(VideoDetails::new(info)));
                            panel.selected_cid = Some(101);
                            panel
                        })
                    },
                )
            })
            .expect("open info panel window");

        let selected = Rc::new(RefCell::new(Vec::new()));
        let sink = selected.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&panel, move |_, event: &InfoEvent, _| {
                if let InfoEvent::SelectSeasonEpisode {
                    bvid,
                    cid,
                    title,
                    new_tab,
                } = event
                {
                    sink.borrow_mut()
                        .push((bvid.clone(), *cid, title.clone(), *new_tab));
                }
            })
        });

        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.render_frame(cx);
            assert!(window.find(("season-ep", 0usize)).visible());
            assert!(window.find(("season-ep", 1usize)).visible());
            window.click(("season-ep", 0usize), cx);
            window.click(("season-ep", 1usize), cx);
        })
        .expect("click season episodes");

        assert_eq!(
            selected.borrow().as_slice(),
            &[("BV1ep2".to_owned(), Some(202), "E01".to_owned(), false)]
        );

        panel.read_with(cx, |panel, _| {
            assert!(panel.adjacent_season_episode(-1).is_none());
            let next = panel
                .adjacent_season_episode(1)
                .expect("next season episode");
            assert_eq!(next.title, "E01");
            assert_eq!(
                next.source,
                PlaybackSource::Video {
                    bvid: "BV1ep2".into(),
                    cid: Some(202),
                    episode: None,
                }
            );
        });
    }
}
