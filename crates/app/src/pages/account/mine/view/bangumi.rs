use gpui_kit::assets::IconName;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::BangumiFollow;

use super::{CardRow, MineView};
use crate::shared::browse::grid::{
    BangumiCards, CARD_GAP, CardFrame, CardGrid, CardOverlay, CardStyle, CardView, CoverChrome,
    MediaCard, card_grid_loading, card_text_height, media_card, with_opening_overlay,
};
use crate::shared::browse::list::{paged_footer, track_children_width};
use crate::shared::browse::season::SeasonOpener;
use crate::shared::ui::state_view::{Layout, empty_state, error_state};

impl MineView {
    pub(super) fn render_bangumi(
        &mut self,
        cinema: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.bangumi_state(cinema);
        let loading = state.loading && state.items.is_empty();
        let error = state.error.clone();
        let empty = state.items.is_empty() && !state.loading;
        let matched = self
            .bangumi_indices(cinema)
            .map_or(state.items.len(), |indices| indices.len());
        let danger = cx.theme().danger;
        let muted = cx.theme().muted_foreground;
        let radius = cx.theme().radius;

        if loading {
            return card_grid_loading::<BangumiCards>(
                "mine-bangumi-loading",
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
                "mine-bangumi-retry",
                danger,
                cx.listener(move |this, _, _, cx| this.load_bangumi(cinema, cx)),
            );
        }

        if empty {
            return empty_state(Layout::Top, muted, "暂无内容");
        }

        if matched == 0 && !state.loading {
            return empty_state(Layout::Top, muted, "未找到匹配内容");
        }

        self.render_bangumi_list(cinema, window, cx)
    }

    fn render_bangumi_row(
        &self,
        cinema: bool,
        line: CardRow<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let CardRow {
            filtered,
            row,
            columns,
            frame,
        } = line;
        let CardFrame { metrics, .. } = frame;
        let state = self.bangumi_state(cinema);
        let count = filtered.map_or(state.items.len(), |indices| indices.len());
        let start = row * columns;
        let end = (start + columns).min(count);
        let opening = self.opening;
        let selection = self.cards.index();
        let active = self.cards.active(window);

        h_flex()
            .h(metrics.height())
            .gap(CARD_GAP)
            .children((start..end).map(|index| {
                let item = match filtered {
                    Some(indices) => &state.items[indices[index]],
                    None => &state.items[index],
                };
                let season_id = item.season_id;
                let is_opening = opening == Some(season_id);
                let on_open = cx.listener(move |this, _, _, cx| {
                    this.open_season(season_id, cx);
                });
                bangumi_card(
                    item,
                    is_opening,
                    CardView {
                        chrome: CoverChrome::OnHover,
                        selected: selection == Some(index),
                        active,
                    },
                    frame,
                    window,
                    cx,
                    on_open,
                )
            }))
            .into_any_element()
    }

    fn render_bangumi_footer(&self, cinema: bool, cx: &mut Context<Self>) -> AnyElement {
        let retry_id = if cinema {
            ("mine-cinema-retry", 0usize)
        } else {
            ("mine-bangumi-retry", 0usize)
        };

        paged_footer(self.bangumi_state(cinema), retry_id, cx, move |this, cx| {
            this.retry_bangumi_more(cinema, cx)
        })
    }

    fn render_bangumi_list(
        &mut self,
        cinema: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let style = CardStyle::new(cx);
        let state = self.bangumi_state(cinema);
        let filtered = self.bangumi_indices(cinema);
        let count = filtered.as_ref().map_or(state.items.len(), Vec::len);
        let columns = BangumiCards::columns(self.list_width);
        let metrics = BangumiCards::metrics(
            self.list_width,
            card_text_height(window),
            window.scale_factor(),
        );
        let frame = CardFrame { style, metrics };
        let rows = count.div_ceil(columns);
        let footer = self.bangumi_state(cinema).footer_visible();
        let total = rows + if footer { 1 } else { 0 };
        let gap = rems(1.5).to_pixels(window.rem_size());
        let tracker = track_children_width(self.list_width, cx.entity().downgrade());
        self.bangumi_state(cinema).scroll.render(
            cx,
            window,
            total,
            gap,
            Some(tracker),
            move |this, index, window, cx| {
                if footer && index == rows {
                    return this.render_bangumi_footer(cinema, cx);
                }
                this.maybe_load_more_bangumi(cinema, index, rows, cx);
                this.render_bangumi_row(
                    cinema,
                    CardRow {
                        filtered: filtered.as_deref(),
                        row: index,
                        columns,
                        frame,
                    },
                    window,
                    cx,
                )
            },
        )
    }

    pub(super) fn on_bangumi_scroll(
        &mut self,
        cinema: bool,
        event: &ListScrollEvent,
        cx: &mut Context<Self>,
    ) {
        self.cards.set_first_row(event.visible_range.start);
        let filtered = self.bangumi_indices(cinema);
        let count = filtered
            .as_ref()
            .map_or(self.bangumi_state(cinema).items.len(), Vec::len);
        let columns = BangumiCards::columns(self.list_width).max(1);
        let rows = count.div_ceil(columns);
        self.maybe_load_more_bangumi(cinema, event.visible_range.end.saturating_sub(1), rows, cx);
    }
}

fn bangumi_card(
    item: &BangumiFollow,
    opening: bool,
    view: CardView,
    frame: CardFrame,
    window: &mut Window,
    cx: &mut App,
    on_open: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let CardFrame { style, metrics } = frame;
    let CardView {
        chrome,
        selected,
        active,
    } = view;
    let latest = item.latest_ep();
    let score = item.score().map(|score| format!("{score:.1}"));
    let footer = if item.progress.is_empty() {
        item.season_type_name.as_str()
    } else {
        item.progress.as_str()
    };
    let card = media_card(
        MediaCard {
            id: SharedString::from(format!("mine-bangumi-{}", item.season_id)),
            cover: &item.cover,
            title: item.title.clone().into(),
            footer: Some(SharedString::from(footer.to_owned())),
            footer_icon: None,
            title_lines: 2,
            thumb_width: metrics.thumb_width,
            author: None,
            video: None,
            chrome,
            selected,
            active,
            overlay: CardOverlay {
                leading: score.map(|score| (IconName::Star, score.into())),
                secondary: None,
                trailing: (!latest.is_empty()).then(|| SharedString::from(latest.to_owned())),
                badge: (!item.badge.is_empty()).then(|| item.badge.clone().into()),
            },
        },
        style,
        metrics.width,
        metrics.text_height,
        window,
        cx,
        on_open,
    );

    with_opening_overlay(
        card.into_any_element(),
        metrics.width,
        metrics.height(),
        opening,
    )
}
