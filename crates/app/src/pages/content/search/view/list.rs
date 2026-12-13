use gpui_kit::assets::IconName;
use gpui_kit::component::skeleton::Skeleton;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::cards::{ROW_HEIGHT, article_row, user_row};
use super::items::SearchItem;
use super::{SearchLayout, SearchTab, SearchView};
use crate::shared::browse::grid::{
    CARD_GAP, CardFrame, CardGrid, CardStyle, VideoCardKind, VideoCards, card_grid_loading,
    card_text_height, live_card, pgc_card, video_card,
};
use crate::shared::browse::list::{paged_footer, track_children_width};
use crate::shared::browse::season::SeasonOpener;
use crate::shared::ui::state_view::{Layout, error_state};
use rigili_core::{OpenLive, OpenSpace};

impl SearchView {
    pub(super) fn columns(&self) -> usize {
        VideoCards::columns(self.list_width)
    }

    fn render_grid_row(
        &self,
        tab: SearchTab,
        row: usize,
        frame: CardFrame,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let CardFrame { style, metrics } = frame;
        let state = self.state(tab);
        let columns = self.columns().max(1);
        let start = row * columns;
        let end = (start + columns).min(state.items.len());

        h_flex()
            .h(metrics.height())
            .gap(CARD_GAP)
            .children((start..end).map(|index| match &state.items[index] {
                SearchItem::Video(video) => {
                    let open = video.open();
                    let on_open = cx.listener(move |_, event: &ClickEvent, _, cx| {
                        let mut open = open.clone();
                        open.new_tab = rigili_core::opens_new_tab(event);
                        cx.emit(open);
                    });
                    video_card(
                        video,
                        VideoCardKind::Search,
                        CardFrame { style, metrics },
                        self.card_view(window, index),
                        window,
                        cx,
                        on_open,
                    )
                }
                SearchItem::Media(media) => {
                    let season_id = media.season_id;
                    let on_open = cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.open_season(season_id, cx)
                    });
                    pgc_card(
                        media,
                        CardFrame { style, metrics },
                        Some(IconName::Tv),
                        self.card_view(window, index),
                        window,
                        cx,
                        on_open,
                    )
                }
                SearchItem::Live(live) => {
                    let room_id = live.room_id;
                    let title = live.title.clone();
                    let on_open = cx.listener(move |_, event: &ClickEvent, _, cx| {
                        cx.emit(OpenLive {
                            room_id,
                            title: title.to_string(),
                            new_tab: rigili_core::opens_new_tab(event),
                        });
                    });
                    live_card(
                        live,
                        CardFrame { style, metrics },
                        Some(IconName::Radio),
                        self.card_view(window, index),
                        window,
                        cx,
                        on_open,
                    )
                }
                SearchItem::Article(_) | SearchItem::User(_) => div().into_any_element(),
            }))
            .into_any_element()
    }

    fn render_row_item(
        &self,
        item: &SearchItem,
        style: CardStyle,
        selected: bool,
        active: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match item {
            SearchItem::Article(article) => {
                let id = article.id;
                let on_open = cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.open_url(&format!("https://www.bilibili.com/read/cv{id}"));
                });
                article_row(article, style, selected, active, on_open)
            }
            SearchItem::User(user) => {
                let mid = user.mid;
                let name = user.name.clone();
                let on_open = cx.listener(move |_, _: &ClickEvent, _, cx| {
                    cx.emit(OpenSpace {
                        mid,
                        name: name.clone(),
                    });
                });
                user_row(user, style, selected, active, on_open, cx)
            }
            _ => div().into_any_element(),
        }
    }

    fn render_user_block_at(
        &self,
        tab: SearchTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.state(tab).users.first() {
            Some(user) => self.render_user_block(user, window, cx),
            None => div().into_any_element(),
        }
    }

    fn render_item_at(
        &self,
        tab: SearchTab,
        row: usize,
        layout: SearchLayout,
        frame: CardFrame,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if layout == SearchLayout::Grid {
            return self.render_grid_row(tab, row, frame, window, cx);
        }

        match self.state(tab).items.get(row) {
            Some(item) => {
                let selected = self.header_focus.is_none() && self.cards.index() == Some(row);
                let active = self.cards.active(window);
                self.render_row_item(item, frame.style, selected, active, cx)
            }
            None => div().into_any_element(),
        }
    }

    fn render_footer(&self, tab: SearchTab, cx: &mut Context<Self>) -> AnyElement {
        paged_footer(
            self.state(tab),
            ("search-retry-more", tab.index()),
            cx,
            move |this, cx| this.retry_more(tab, cx),
        )
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tab = self.tab;
        let frame = CardFrame::video(cx, window, self.list_width);
        let columns = self.columns().max(1);
        let layout = tab.layout();
        let has_header = tab == SearchTab::All && !self.state(tab).users.is_empty();
        let item_count = self.state(tab).items.len();
        let rows = match layout {
            SearchLayout::Grid => item_count.div_ceil(columns),
            SearchLayout::Rows => item_count,
        };
        let header_offset = usize::from(has_header);
        let footer = self.state(tab).footer_visible();
        let footer_index = header_offset + rows;
        let count = header_offset + rows + if footer { 1 } else { 0 };
        let gap = rems(1.5).to_pixels(window.rem_size());
        let tracker = track_children_width(self.list_width, cx.entity().downgrade());
        self.state(tab).scroll.render(
            cx,
            window,
            count,
            gap,
            Some(tracker),
            move |this, index, window, cx| {
                if footer && index == footer_index {
                    return this.render_footer(tab, cx);
                }
                if has_header && index == 0 {
                    return this.render_user_block_at(tab, window, cx);
                }
                this.maybe_load_more(tab, index, rows, header_offset, cx);
                this.render_item_at(tab, index - header_offset, layout, frame, window, cx)
            },
        )
    }

    pub(super) fn on_search_scroll(
        &mut self,
        tab: SearchTab,
        event: &ListScrollEvent,
        cx: &mut Context<Self>,
    ) {
        self.cards.set_first_row(event.visible_range.start);
        let layout = tab.layout();
        let columns = self.columns().max(1);
        let item_count = self.state(tab).items.len();
        let rows = match layout {
            SearchLayout::Grid => item_count.div_ceil(columns),
            SearchLayout::Rows => item_count,
        };
        let has_header = tab == SearchTab::All && !self.state(tab).users.is_empty();
        let header_offset = usize::from(has_header);
        self.maybe_load_more(tab, event.visible_range.end.saturating_sub(1), rows, header_offset, cx);
    }

    pub(super) fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.tab;
        let foreground = cx.theme().foreground;
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let radius = cx.theme().radius;
        let loading = self.state(tab).loading;
        let error = self.state(tab).error.clone();
        let empty = self.state(tab).items.is_empty()
            && (tab != SearchTab::All || self.state(tab).users.is_empty());

        if self.keyword.is_empty() {
            return v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_3()
                .child(Icon::new(IconName::Search).large().text_color(muted))
                .child(
                    div()
                        .text_sm()
                        .text_color(foreground)
                        .child("输入关键词开始搜索"),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(muted)
                        .child("按回车或点击搜索，查找哔哩哔哩的视频、番剧和用户"),
                )
                .into_any_element();
        }

        if loading {
            if tab.layout() == SearchLayout::Rows {
                return v_flex()
                    .id("search-loading")
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .children(
                        (0..5).map(|_| Skeleton::new().h(ROW_HEIGHT).w_full().rounded(radius)),
                    )
                    .into_any_element();
            }

            return card_grid_loading::<VideoCards>(
                "search-loading",
                self.list_width,
                card_text_height(window),
                window.scale_factor(),
                radius,
            );
        }

        if let Some(error) = error {
            return error_state(
                Layout::Centered,
                error,
                "search-retry",
                danger,
                cx.listener(move |this, _, _, cx| this.load_tab(tab, cx)),
            );
        }

        if empty {
            return v_flex()
                .flex_1()
                .min_h_0()
                .items_center()
                .justify_center()
                .gap_2()
                .child(div().text_sm().text_color(foreground).child(format!(
                    "没有找到与“{}”相关的{}",
                    self.keyword,
                    tab.empty_label()
                )))
                .child(div().text_xs().text_color(muted).child("换个关键词试试"))
                .into_any_element();
        }

        self.render_list(window, cx)
    }
}
