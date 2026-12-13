use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::{HomeItem, HomeTab, HomeView};
use crate::shared::browse::grid::{
    CARD_GAP, CardFrame, CardGrid, CardView, CoverChrome, VideoCardKind, VideoCards,
    card_grid_loading, card_text_height, live_card, pgc_card, thumb_bytes, video_card_root,
    with_opening_overlay,
};
use crate::shared::browse::list::{LIST_OVERDRAW, paged_footer, track_children_width};
use crate::shared::browse::open::OpenTargets;
use crate::shared::ui::state_view::{Layout, empty_state, error_state};
use rigili_bilibili::thumbnail;
use rigili_core::image_cache;

impl HomeView {
    fn render_row(
        &self,
        tab: HomeTab,
        row: usize,
        columns: usize,
        frame: CardFrame,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.state(tab);
        let start = row * columns;
        let end = (start + columns).min(state.items.len());
        let generation = state.generation;
        let opening = self.opening;
        let selection = self.cards.index();
        let active = self.cards.active(window);

        h_flex()
            .h(frame.metrics.height())
            .gap(CARD_GAP)
            .children((start..end).map(|index| {
                let item = &state.items[index];
                let selected = selection == Some(index);
                let is_opening = item
                    .season_id()
                    .is_some_and(|season_id| opening == Some(season_id));
                let on_open = cx.listener(move |this, event: &ClickEvent, _, cx| {
                    let state = this.state(tab);
                    if this.tab == tab
                        && state.is_current(generation)
                        && let Some(item) = state.items.get(index)
                    {
                        this.open_target(item.target(), rigili_core::opens_new_tab(event), cx);
                    }
                });
                if let HomeItem::Video(video) = item {
                    let id = video.id().clone();
                    let chrome = if self.hovered.as_ref() == Some(&id) {
                        CoverChrome::Shown
                    } else {
                        CoverChrome::Hidden
                    };
                    video_card_root(
                        video,
                        VideoCardKind::Default,
                        frame,
                        CardView {
                            chrome,
                            selected,
                            active,
                        },
                        window,
                        cx,
                        on_open,
                    )
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.set_hovered(hovered.then(|| id.clone()), cx);
                    }))
                    .into_any_element()
                } else {
                    let view = CardView {
                        chrome: CoverChrome::OnHover,
                        selected,
                        active,
                    };
                    home_card(item, is_opening, view, frame, window, cx, on_open)
                }
            }))
            .into_any_element()
    }

    fn render_footer(&self, tab: HomeTab, cx: &mut Context<Self>) -> AnyElement {
        paged_footer(
            self.state(tab),
            ("home-retry-more", tab.index()),
            cx,
            move |this, cx| this.retry_more(tab, cx),
        )
    }

    pub(super) fn on_list_scroll(
        &mut self,
        tab: HomeTab,
        event: &ListScrollEvent,
        cx: &mut Context<Self>,
    ) {
        self.cards.set_first_row(event.visible_range.start);
        let columns = VideoCards::columns(self.list_width).max(1);
        let rows = self.state(tab).page_rows(columns);
        self.maybe_load_more(tab, event.visible_range.end.saturating_sub(1), rows, cx);
    }

    fn render_list(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tab = self.tab;
        let state = self.state(tab);
        let columns = VideoCards::columns(self.list_width);
        let frame = CardFrame::video(cx, window, self.list_width);
        let rows = state.page_rows(columns);
        let footer = state.footer_visible();
        let count = rows + if footer { 1 } else { 0 };

        let row_height = f32::from(frame.metrics.height()).max(1.);
        let rendered_rows =
            ((f32::from(window.viewport_size().height) + 2. * f32::from(LIST_OVERDRAW))
                / row_height)
                .ceil() as usize
                + 2;
        image_cache::tune(
            cx,
            window,
            columns * rendered_rows,
            thumb_bytes(frame.metrics.thumb_width),
        );

        let gap = rems(1.5).to_pixels(window.rem_size());
        let tracker = track_children_width(self.list_width, cx.entity().downgrade());
        self.state(tab).scroll.render(
            cx,
            window,
            count,
            gap,
            Some(tracker),
            move |this, index, window, cx| {
                if footer && index == rows {
                    return this.render_footer(tab, cx);
                }
                this.maybe_load_more(tab, index, rows, cx);
                if index + 1 < rows {
                    Self::prefetch_covers(
                        &this.state(tab).items,
                        columns,
                        frame.metrics.thumb_width,
                        index + 1..(index + 2).min(rows),
                        image_cache::room(cx),
                        window,
                        cx,
                    );
                }
                this.render_row(tab, index, columns, frame, window, cx)
            },
        )
    }

    fn prefetch_covers(
        items: &[HomeItem],
        columns: usize,
        thumb_width: u32,
        rows: std::ops::Range<usize>,
        room: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut room = room;
        for row in rows {
            let start = row * columns;
            if start >= items.len() || room == 0 {
                return;
            }
            let stop = (start + columns).min(items.len());
            for item in &items[start..stop] {
                if room == 0 {
                    return;
                }
                if let Some(cover) = item.cover() {
                    image_cache::prefetch(cx, window, &thumbnail(cover, thumb_width));
                    room -= 1;
                }
            }
        }
    }

    pub(super) fn render_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.tab;
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let radius = cx.theme().radius;
        let state = self.state(tab);
        let loading = state.loading;
        let error = state.error.clone();
        let empty = state.items.is_empty();

        if loading {
            return card_grid_loading::<VideoCards>(
                "loading",
                self.list_width,
                card_text_height(window),
                window.scale_factor(),
                radius,
            );
        }

        if let Some(error) = error {
            return error_state(
                Layout::Top,
                error,
                "retry",
                danger,
                cx.listener(|this, _, _, cx| this.reload_current(cx)),
            );
        }

        if empty {
            return empty_state(Layout::Top, muted, "暂无内容");
        }

        self.render_list(window, cx)
    }
}

fn home_card(
    item: &HomeItem,
    opening: bool,
    view: CardView,
    frame: CardFrame,
    window: &mut Window,
    cx: &mut App,
    on_open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let CardFrame { metrics, .. } = frame;
    let card = match item {
        HomeItem::Live(card) => live_card(card, frame, None, view, window, cx, on_open),
        HomeItem::Pgc(card) => pgc_card(card, frame, None, view, window, cx, on_open),
        HomeItem::Video(_) => return div().into_any_element(),
    };

    with_opening_overlay(card, metrics.width, metrics.height(), opening)
}
