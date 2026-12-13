use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{
    ApiError, Client, CollectionArchives, SeasonMeta, SeriesMeta, thumbnail,
};
use rigili_core::api_task_error_message;
use rigili_core::format_count;

use super::{SpaceView, VideoMeta};
use crate::shared::browse::filter;
use crate::shared::browse::grid::{
    CARD_GAP, CardFrame, CardGrid, CardRowView, FolderCards, VideoCard, VideoCards, card_height,
    card_text_height, selection_outline, video_card_row,
};
use crate::shared::browse::list::{paged_footer, track_children_width, track_element_width};
use crate::shared::browse::paging::{Page, Paged, spawn_first, spawn_more};
use crate::shared::ui::scroll;
use crate::shared::ui::state_view::{Layout, centered_spinner, empty_state, error_state};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CollectionKind {
    Season,
    Series,
}

impl CollectionKind {
    fn label(self) -> &'static str {
        match self {
            Self::Season => "合集",
            Self::Series => "系列",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CollectionRoute {
    kind: CollectionKind,
    id: u64,
    name: String,
    total: u64,
}

pub(super) struct CollectionState {
    pub(super) route: Option<CollectionRoute>,
    pub(super) videos: Paged<VideoCard, VideoMeta>,
}

impl CollectionState {
    pub(super) fn new() -> Self {
        Self {
            route: None,
            videos: Paged::new(),
        }
    }
}

#[derive(Clone)]
pub(super) struct CollectionCard {
    kind: CollectionKind,
    id: u64,
    name: String,
    cover: String,
    total: u64,
}

impl CollectionCard {
    fn matches(&self, needle: &str) -> bool {
        crate::shared::browse::filter::text_matches(&self.name, needle)
    }

    fn route(&self) -> CollectionRoute {
        CollectionRoute {
            kind: self.kind,
            id: self.id,
            name: self.name.clone(),
            total: self.total,
        }
    }
}

impl SpaceView {
    pub(super) fn load_collections(&mut self, reset: bool, cx: &mut Context<Self>) {
        let Some(mid) = self.mid else {
            return;
        };
        if !reset && (self.collections.loading || self.collections.loaded) {
            return;
        }
        let client = match self.cached_client(cx) {
            Ok(client) => client,
            Err(error) => {
                self.collections.error = Some(error);
                cx.notify();
                return;
            }
        };
        let generation = if reset {
            self.collections.reset()
        } else {
            self.collections.loading = true;
            self.collections.error = None;
            self.collections.generation
        };
        cx.notify();

        rigili_core::runtime::spawn_api(
            cx,
            async move { client.collections(mid, 1).await },
            move |this, result, cx| {
                if this.collections.generation != generation {
                    return;
                }
                this.collections.loading = false;
                match result {
                    Ok(page) => {
                        this.collections.seasons = page
                            .items_lists
                            .seasons_list
                            .into_iter()
                            .map(|entry| entry.meta)
                            .collect();
                        this.collections.series = page
                            .items_lists
                            .series_list
                            .into_iter()
                            .map(|entry| entry.meta)
                            .collect();
                        this.collections.loaded = true;
                        this.collections.error = None;
                    }
                    Err(error) => {
                        this.collections.error = Some(api_task_error_message(error, cx));
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn filtered_collections(&self) -> (Vec<CollectionCard>, Vec<CollectionCard>) {
        let needle = self.search.needle();
        let seasons = filter::matching(
            season_cards(&self.collections.seasons),
            needle.as_deref(),
            CollectionCard::matches,
        );
        let series = filter::matching(
            series_cards(&self.collections.series),
            needle.as_deref(),
            CollectionCard::matches,
        );
        (seasons, series)
    }

    pub(super) fn open_collection(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.collection.route.is_some() {
            return;
        }
        let (seasons, series) = self.filtered_collections();
        let Some(card) = seasons.iter().chain(series.iter()).nth(index) else {
            return;
        };
        self.collection.route = Some(card.route());
        self.cards.clear();
        self.load_collection(cx);
        cx.notify();
    }

    pub(crate) fn close_collection(&mut self, cx: &mut Context<Self>) -> bool {
        if self.collection.route.take().is_none() {
            return false;
        }
        self.cards.clear();
        cx.notify();
        true
    }

    pub(super) fn reset_collection(&mut self) {
        self.collection.route = None;
    }

    pub(super) fn reveal_collection(&self, index: usize) {
        let (seasons, series) = self.filtered_collections();
        let columns = FolderCards::columns(self.list_width);
        if let Some(child) = collection_scroll_row(index, seasons.len(), series.len(), columns) {
            self.collections_scroll.scroll_to_item(child);
        }
    }

    pub(super) fn load_collection(&mut self, cx: &mut Context<Self>) {
        let Some(mid) = self.mid else {
            return;
        };
        let Some(route) = self.collection.route.clone() else {
            return;
        };
        let client = match self.cached_client(cx) {
            Ok(client) => client,
            Err(error) => {
                self.collection.videos.fail_first_reset(error);
                cx.notify();
                return;
            }
        };
        let author = self.name.clone();
        spawn_first(
            self,
            cx,
            |this| &mut this.collection.videos,
            |card: &VideoCard| card.bvid().to_owned(),
            async move { fetch_collection(client, mid, route, 1, author).await },
            |this| {
                this.collection
                    .videos
                    .scroll
                    .scroll_to_item(0, ScrollStrategy::Top);
            },
        );
    }

    fn load_more_collection(&mut self, cx: &mut Context<Self>) {
        let Some(mid) = self.mid else {
            return;
        };
        let Some(route) = self.collection.route.clone() else {
            return;
        };
        let client = match self.cached_client(cx) {
            Ok(client) => client,
            Err(error) => {
                self.collection.videos.fail_more(error);
                cx.notify();
                return;
            }
        };
        let author = self.name.clone();
        spawn_more(
            self,
            cx,
            |this| &mut this.collection.videos,
            |card: &VideoCard| card.bvid().to_owned(),
            move |meta| {
                let page = meta.page + 1;
                async move { fetch_collection(client, mid, route, page, author).await }
            },
            |_| {},
        );
    }

    fn retry_more_collection(&mut self, cx: &mut Context<Self>) {
        self.collection.videos.retry_more();
        self.load_more_collection(cx);
    }

    pub(super) fn on_collection_scroll(
        &mut self,
        event: &ListScrollEvent,
        cx: &mut Context<Self>,
    ) {
        self.cards.set_first_row(event.visible_range.start);
        let columns = VideoCards::columns(self.list_width).max(1);
        let rows = self.collection.videos.page_rows(columns);
        self.maybe_load_more_collection(event.visible_range.end.saturating_sub(1), rows, cx);
    }

    fn maybe_load_more_collection(&mut self, last_visible: usize, rows: usize, cx: &mut Context<Self>) {
        if rows > 0 && last_visible + 1 >= rows {
            self.load_more_collection(cx);
        }
    }

    pub(super) fn render_collections(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;

        if self.collections.loading {
            return centered_spinner();
        }
        if let Some(error) = self.collections.error.clone() {
            return error_state(
                Layout::Centered,
                error,
                "space-collections-retry",
                danger,
                cx.listener(|this, _, _, cx| this.reload_tab(cx)),
            );
        }
        let (seasons, series) = self.filtered_collections();
        if seasons.is_empty() && series.is_empty() {
            return collection_empty_state(
                muted,
                if self.search.needle().is_some() {
                    "未找到匹配合集或系列"
                } else {
                    "今天真是寂寞如雪啊~"
                },
            );
        }

        let columns = FolderCards::columns(self.list_width);
        let width = FolderCards::card_width(self.list_width, columns, window.scale_factor());
        let row_height = card_height(width, card_text_height(window));
        let known_width = self.list_width;
        let weak = cx.entity().downgrade();
        let selected = self.cards.index();
        let active = self.cards.active(window);

        let mut rows = Vec::new();
        let mut base = 0;
        for (kind, cards) in [
            (CollectionKind::Season, seasons),
            (CollectionKind::Series, series),
        ] {
            if cards.is_empty() {
                continue;
            }
            rows.push(collection_section_header(kind.label(), cards.len(), muted));
            for row in indexed_rows(&cards, base, columns) {
                rows.push(
                    h_flex()
                        .h(row_height)
                        .gap(CARD_GAP)
                        .children(row.into_iter().map(|(index, card)| {
                            collection_card(card, index, width, selected == Some(index), active, cx)
                        }))
                        .into_any_element(),
                );
            }
            base += cards.len();
        }

        scroll::attach(
            v_flex()
                .id("space-collections-scroll")
                .flex_1()
                .min_h_0()
                .gap_y_4()
                .pb_4()
                .overflow_y_scroll()
                .on_prepaint(track_element_width(known_width, weak))
                .children(rows),
            &self.collections_scroll,
            cx,
        )
        .into_any_element()
    }

    pub(super) fn render_collection_detail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let Some(route) = self.collection.route.clone() else {
            return div().into_any_element();
        };

        let header = h_flex()
            .items_center()
            .gap_3()
            .child(
                Button::new("space-collection-back")
                    .ghost()
                    .small()
                    .icon(IconName::ChevronLeft)
                    .accessibility_label("返回合集列表")
                    .tooltip("返回合集列表")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_collection(cx);
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_lg()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(route.name.clone()),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(muted)
                    .child(format!(
                        "{} · {} 个视频",
                        route.kind.label(),
                        format_count(route.total)
                    )),
            );

        let body = if self.collection.videos.loading && self.collection.videos.items.is_empty() {
            centered_spinner()
        } else if let Some(error) = self.collection.videos.error.clone() {
            error_state(
                Layout::Centered,
                error,
                "space-collection-retry",
                danger,
                cx.listener(|this, _, _, cx| this.load_collection(cx)),
            )
        } else if self.collection.videos.items.is_empty() {
            empty_state(Layout::Centered, muted, "暂无视频")
        } else {
            let columns = VideoCards::columns(self.list_width);
            let frame = CardFrame::video(cx, window, self.list_width);
            let rows = self.collection.videos.page_rows(columns);
            let footer = self.collection.videos.footer_visible();
            let count = rows + if footer { 1 } else { 0 };
            let gap = rems(1.5).to_pixels(window.rem_size());
            let tracker = track_children_width(self.list_width, cx.entity().downgrade());
            self.collection.videos.scroll.render(
                cx,
                window,
                count,
                gap,
                Some(tracker),
                move |this, index, window, cx| {
                    if footer && index == rows {
                        return this.render_collection_footer(cx);
                    }
                    this.maybe_load_more_collection(index, rows, cx);
                    video_card_row(
                        &this.collection.videos.items,
                        index,
                        columns,
                        CardRowView {
                            frame,
                            selection: this.cards.index(),
                            active: this.cards.active(window),
                        },
                        window,
                        cx,
                    )
                },
            )
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .gap_4()
            .child(header)
            .child(body)
            .into_any_element()
    }

    fn render_collection_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        paged_footer(
            &self.collection.videos,
            "space-collection-more",
            cx,
            |this, cx| this.retry_more_collection(cx),
        )
    }
}

fn indexed_rows(
    cards: &[CollectionCard],
    base: usize,
    columns: usize,
) -> Vec<Vec<(usize, &CollectionCard)>> {
    let columns = columns.max(1);
    cards
        .chunks(columns)
        .enumerate()
        .map(|(row, chunk)| {
            let start = base + row * columns;
            chunk
                .iter()
                .enumerate()
                .map(|(offset, card)| (start + offset, card))
                .collect()
        })
        .collect()
}

fn collection_section_header(title: &'static str, count: usize, muted: Hsla) -> AnyElement {
    h_flex()
        .items_center()
        .gap_2()
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(title))
        .child(div().text_xs().text_color(muted).child(count.to_string()))
        .into_any_element()
}

fn collection_card(
    card: &CollectionCard,
    index: usize,
    width: Pixels,
    selected: bool,
    active: bool,
    cx: &mut Context<SpaceView>,
) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.muted_foreground;
    let primary = theme.primary;
    let placeholder = theme.muted;
    let radius = theme.radius;

    v_flex()
        .relative()
        .id(("space-collection", index))
        .w(width)
        .gap_2()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _, _, cx| this.open_collection(index, cx)))
        .child(
            div()
                .w_full()
                .aspect_ratio(16. / 9.)
                .rounded(radius)
                .overflow_hidden()
                .bg(placeholder)
                .when(!card.cover.is_empty(), |this| {
                    this.child(
                        img(rigili_core::image_cache::cover(thumbnail(&card.cover, 480)))
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    )
                }),
        )
        .child(div().text_sm().line_clamp(2).child(card.name.clone()))
        .child(div().text_xs().text_color(muted).child(format!(
            "{} · {} 个视频",
            card.kind.label(),
            format_count(card.total)
        )))
        .when(selected, |this| {
            this.child(selection_outline(primary, radius, active))
        })
        .into_any_element()
}

fn season_cards(seasons: &[SeasonMeta]) -> Vec<CollectionCard> {
    seasons
        .iter()
        .map(|season| CollectionCard {
            kind: CollectionKind::Season,
            id: season.season_id,
            name: season.name.clone(),
            cover: season.cover.clone(),
            total: season.total,
        })
        .collect()
}

fn series_cards(series: &[SeriesMeta]) -> Vec<CollectionCard> {
    series
        .iter()
        .map(|series| CollectionCard {
            kind: CollectionKind::Series,
            id: series.series_id,
            name: series.name.clone(),
            cover: series.cover.clone(),
            total: series.total,
        })
        .collect()
}

fn collection_scroll_row(
    index: usize,
    seasons: usize,
    series: usize,
    columns: usize,
) -> Option<usize> {
    let columns = columns.max(1);
    let mut child = 0;
    let mut offset = 0;
    for len in [seasons, series] {
        if len == 0 {
            continue;
        }
        child += 1;
        if index < offset + len {
            return Some(child + (index - offset) / columns);
        }
        offset += len;
        child += len.div_ceil(columns);
    }
    None
}

async fn fetch_collection(
    client: Arc<Client>,
    mid: u64,
    route: CollectionRoute,
    page: u32,
    author: String,
) -> Result<Page<VideoCard, VideoMeta>, ApiError> {
    let archives = match route.kind {
        CollectionKind::Season => client.season_archives(mid, route.id, page).await?,
        CollectionKind::Series => client.series_archives(mid, route.id, page).await?,
    };
    Ok(collection_page(archives, &author, mid))
}

fn collection_page(
    archives: CollectionArchives,
    author: &str,
    mid: u64,
) -> Page<VideoCard, VideoMeta> {
    let number = archives.page.number;
    let total = archives.page.total;
    let size = archives.page.size.max(1);
    let items = archives
        .archives
        .into_iter()
        .filter(|archive| !archive.bvid.is_empty())
        .map(|archive| VideoCard::from_collection_archive(archive, author, mid))
        .collect::<Vec<_>>();
    let has_more = !items.is_empty() && u64::from(number) * u64::from(size) < total;
    Page::new(items, has_more, VideoMeta { page: number, total })
}

fn collection_empty_state(muted: Hsla, text: &'static str) -> AnyElement {
    v_flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap_3()
        .child(
            Icon::new(IconName::ListVideo)
                .with_size(px(56.))
                .text_color(muted),
        )
        .child(div().text_sm().text_color(muted).child(text))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use rigili_bilibili::{
        CollectionArchive, CollectionArchiveStat, CollectionArchives, CollectionArchivesPage,
        SeasonMeta,
    };

    use super::{
        CollectionKind, collection_page, collection_scroll_row, indexed_rows, season_cards,
    };
    use crate::shared::browse::filter;

    #[test]
    fn filters_collections_by_name() {
        let seasons = vec![
            SeasonMeta {
                name: "Rust 教程".into(),
                ..Default::default()
            },
            SeasonMeta {
                name: "旅行记录".into(),
                ..Default::default()
            },
        ];
        let cards = season_cards(&seasons);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].kind, CollectionKind::Season);

        let cards = filter::matching(cards, Some("rust"), super::CollectionCard::matches);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].name, "Rust 教程");
    }

    #[test]
    fn maps_archive_pages_with_author_and_paging() {
        let archives = CollectionArchives {
            archives: vec![
                CollectionArchive {
                    bvid: "BV1".into(),
                    title: "第一集".into(),
                    duration: 60,
                    stat: CollectionArchiveStat {
                        view: 10,
                        danmaku: 2,
                    },
                    ..Default::default()
                },
                CollectionArchive {
                    bvid: String::new(),
                    ..Default::default()
                },
            ],
            page: CollectionArchivesPage {
                number: 1,
                size: 30,
                total: 45,
            },
        };

        let page = collection_page(archives, "UP主", 42);

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].bvid(), "BV1");
        assert_eq!(page.items[0].author(), "UP主");
        assert_eq!(page.items[0].author_mid(), Some(42));
        assert!(page.has_more);
        assert_eq!(page.meta.page, 1);
        assert_eq!(page.meta.total, 45);
    }

    #[test]
    fn scroll_rows_skip_empty_sections_and_headers() {
        assert_eq!(collection_scroll_row(0, 4, 0, 2), Some(1));
        assert_eq!(collection_scroll_row(2, 4, 0, 2), Some(2));
        assert_eq!(collection_scroll_row(3, 4, 0, 2), Some(2));
        assert_eq!(collection_scroll_row(0, 0, 3, 2), Some(1));
        assert_eq!(collection_scroll_row(2, 0, 3, 2), Some(2));
        assert_eq!(collection_scroll_row(0, 4, 3, 2), Some(1));
        assert_eq!(collection_scroll_row(4, 4, 3, 2), Some(4));
        assert_eq!(collection_scroll_row(6, 4, 3, 2), Some(5));
        assert_eq!(collection_scroll_row(7, 4, 3, 2), None);
    }

    #[test]
    fn row_indices_stay_global_across_chunks() {
        let seasons = (0..5)
            .map(|index| SeasonMeta {
                season_id: index,
                name: format!("合集{index}"),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let cards = season_cards(&seasons);

        let rows = indexed_rows(&cards, 0, 2);
        let indices = |row: &[(usize, &super::CollectionCard)]| {
            row.iter().map(|(index, _)| *index).collect::<Vec<_>>()
        };

        assert_eq!(rows.len(), 3);
        assert_eq!(indices(&rows[0]), vec![0, 1]);
        assert_eq!(indices(&rows[1]), vec![2, 3]);
        assert_eq!(indices(&rows[2]), vec![4]);

        let rows = indexed_rows(&cards, 10, 3);
        assert_eq!(indices(&rows[0]), vec![10, 11, 12]);
        assert_eq!(indices(&rows[1]), vec![13, 14]);
    }

    #[test]
    fn collection_routes_keep_their_identity() {
        let card = season_cards(&[SeasonMeta {
            season_id: 99,
            name: "合集".into(),
            cover: "cover.jpg".into(),
            total: 12,
            ..Default::default()
        }])
        .remove(0);

        let route = card.route();
        assert_eq!(route.kind, CollectionKind::Season);
        assert_eq!(route.id, 99);
        assert_eq!(route.name, "合集");
        assert_eq!(route.total, 12);
    }
}
