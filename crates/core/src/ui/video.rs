use gpui_kit::assets::IconName;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::{
    CollectionArchive, FavItem, HistoryItem, PopularVideo, RecommendVideo, SearchVideo, SpaceVideo,
    WatchLaterItem,
};

use crate::{OpenVideo, format_count, format_date, format_duration, format_ymd};

#[derive(Clone)]
pub struct VideoCard {
    id: SharedString,
    bvid: String,
    cid: Option<u64>,
    cover: String,
    title: SharedString,
    author: String,
    author_mid: Option<u64>,
    meta: SharedString,
    duration: SharedString,
    views: SharedString,
    danmaku: SharedString,
    like: SharedString,
}

impl VideoCard {
    pub fn key(&self) -> String {
        format!("video:{}", self.bvid)
    }

    pub fn id(&self) -> &SharedString {
        &self.id
    }

    pub fn bvid(&self) -> &str {
        &self.bvid
    }

    pub fn cover(&self) -> &str {
        &self.cover
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn title_shared(&self) -> SharedString {
        self.title.clone()
    }

    pub fn author(&self) -> &str {
        &self.author
    }

    pub fn author_mid(&self) -> Option<u64> {
        self.author_mid
    }

    pub fn meta(&self) -> &str {
        &self.meta
    }

    pub fn meta_shared(&self) -> SharedString {
        self.meta.clone()
    }

    pub fn duration(&self) -> &str {
        &self.duration
    }

    pub fn duration_shared(&self) -> SharedString {
        self.duration.clone()
    }

    pub fn cid(&self) -> Option<u64> {
        self.cid
    }

    pub fn views(&self) -> &str {
        &self.views
    }

    pub fn views_shared(&self) -> SharedString {
        self.views.clone()
    }

    pub fn danmaku(&self) -> &str {
        &self.danmaku
    }

    pub fn danmaku_shared(&self) -> SharedString {
        self.danmaku.clone()
    }

    pub fn like(&self) -> &str {
        &self.like
    }

    pub fn like_shared(&self) -> SharedString {
        self.like.clone()
    }

    pub fn open(&self) -> OpenVideo {
        OpenVideo {
            bvid: self.bvid.clone(),
            cid: self.cid,
            title: self.title.to_string(),
            new_tab: false,
            episode: None,
        }
    }

    pub fn from_collection_archive(
        archive: CollectionArchive,
        author: &str,
        author_mid: u64,
    ) -> Self {
        let id = SharedString::from(archive.bvid.as_str());

        Self {
            id,
            bvid: archive.bvid,
            cid: None,
            cover: archive.pic,
            title: archive.title.into(),
            author: author.to_owned(),
            author_mid: (author_mid != 0).then_some(author_mid),
            meta: format!("{author} · {}", format_date(archive.pubdate)).into(),
            duration: format_duration(archive.duration).into(),
            views: format_count(archive.stat.view).into(),
            danmaku: if archive.stat.danmaku != 0 {
                format_count(archive.stat.danmaku).into()
            } else {
                SharedString::default()
            },
            like: SharedString::default(),
        }
    }
}

impl From<RecommendVideo> for VideoCard {
    fn from(video: RecommendVideo) -> Self {
        let RecommendVideo {
            bvid,
            cid,
            pic,
            title,
            duration,
            pubdate,
            owner,
            stat,
        } = video;
        let id = SharedString::from(bvid.as_str());

        Self {
            id,
            bvid,
            cid: (cid != 0).then_some(cid),
            cover: pic,
            title: title.into(),
            author: owner.name.clone(),
            author_mid: (owner.mid != 0).then_some(owner.mid),
            meta: format!("{} · {}", owner.name, format_date(pubdate)).into(),
            duration: format_duration(duration).into(),
            views: format_count(stat.view).into(),
            danmaku: format_count(stat.danmaku).into(),
            like: format_count(stat.like).into(),
        }
    }
}

impl From<PopularVideo> for VideoCard {
    fn from(video: PopularVideo) -> Self {
        let PopularVideo {
            bvid,
            cid,
            pic,
            title,
            duration,
            pubdate,
            owner,
            stat,
            ..
        } = video;
        let id = SharedString::from(bvid.as_str());

        Self {
            id,
            bvid,
            cid: (cid != 0).then_some(cid),
            cover: pic,
            title: title.into(),
            author: owner.name.clone(),
            author_mid: (owner.mid != 0).then_some(owner.mid),
            meta: format!("{} · {}", owner.name, format_date(pubdate)).into(),
            duration: format_duration(duration).into(),
            views: format_count(stat.view).into(),
            danmaku: format_count(stat.danmaku).into(),
            like: format_count(stat.like).into(),
        }
    }
}

impl From<SearchVideo> for VideoCard {
    fn from(video: SearchVideo) -> Self {
        let SearchVideo {
            bvid,
            title,
            pic,
            author,
            mid,
            duration,
            pubdate,
            play,
            danmaku,
            like,
        } = video;
        let id = SharedString::from(bvid.as_str());

        Self {
            id,
            bvid,
            cid: None,
            cover: pic,
            title: title.into(),
            author: author.clone(),
            author_mid: (mid != 0).then_some(mid),
            meta: format!("{} · {}", author, format_date(pubdate)).into(),
            duration: format_duration(duration).into(),
            views: format_count(play).into(),
            danmaku: format_count(danmaku).into(),
            like: format_count(like).into(),
        }
    }
}

impl From<SpaceVideo> for VideoCard {
    fn from(video: SpaceVideo) -> Self {
        let id = SharedString::from(video.bvid.as_str());

        Self {
            id,
            bvid: video.bvid,
            cid: None,
            cover: video.pic,
            title: video.title.into(),
            author: video.author.clone(),
            author_mid: (video.mid != 0).then_some(video.mid),
            meta: format!("{} · {}", video.author, format_ymd(video.created)).into(),
            duration: video.length.into(),
            views: format_count(video.play).into(),
            danmaku: format_count(video.video_review).into(),
            like: SharedString::default(),
        }
    }
}

impl From<FavItem> for VideoCard {
    fn from(item: FavItem) -> Self {
        let id = SharedString::from(item.bvid.as_str());

        Self {
            id,
            bvid: item.bvid,
            cid: None,
            cover: item.cover,
            title: item.title.into(),
            author: item.upper.name.clone(),
            author_mid: (item.upper.mid != 0).then_some(item.upper.mid),
            meta: format!("{} · {}", item.upper.name, format_date(item.pubtime)).into(),
            duration: format_duration(item.duration).into(),
            views: format_count(item.cnt_info.play).into(),
            danmaku: format_count(item.cnt_info.danmaku).into(),
            like: SharedString::default(),
        }
    }
}

impl From<HistoryItem> for VideoCard {
    fn from(item: HistoryItem) -> Self {
        let id = SharedString::from(item.history.bvid.as_str());
        let cid = (item.history.cid != 0).then_some(item.history.cid);

        Self {
            id,
            bvid: item.history.bvid,
            cid,
            cover: item.cover,
            title: item.title.into(),
            author: item.author_name.clone(),
            author_mid: (item.author_mid != 0).then_some(item.author_mid),
            meta: format!("{} · {}", item.author_name, format_date(item.view_at)).into(),
            duration: format_duration(item.duration).into(),
            views: SharedString::default(),
            danmaku: SharedString::default(),
            like: SharedString::default(),
        }
    }
}

impl From<WatchLaterItem> for VideoCard {
    fn from(item: WatchLaterItem) -> Self {
        let id = SharedString::from(item.bvid.as_str());

        Self {
            id,
            bvid: item.bvid,
            cid: (item.cid != 0).then_some(item.cid),
            cover: item.pic,
            title: item.title.into(),
            author: item.owner.name.clone(),
            author_mid: (item.owner.mid != 0).then_some(item.owner.mid),
            meta: format!("{} · {}", item.owner.name, format_date(item.pubdate)).into(),
            duration: format_duration(item.duration).into(),
            views: format_count(item.stat.view).into(),
            danmaku: format_count(item.stat.danmaku).into(),
            like: format_count(item.stat.like).into(),
        }
    }
}

pub fn video_title(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    lines: usize,
    tooltip: bool,
) -> Stateful<Div> {
    let text = text.into();
    let tooltip_text = text.clone();

    div()
        .id(id)
        .w_full()
        .min_w_0()
        .text_sm()
        .line_clamp(lines)
        .text_ellipsis()
        .when(tooltip, move |this| {
            this.tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        })
        .child(text)
}

pub fn video_meta(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    icon: Option<IconName>,
    tooltip: bool,
) -> Stateful<Div> {
    let text = text.into();
    let tooltip_text = text.clone();

    h_flex()
        .id(id)
        .items_center()
        .gap_1()
        .min_w_0()
        .overflow_hidden()
        .text_xs()
        .when(tooltip && !tooltip_text.is_empty(), move |this| {
            this.tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
        })
        .when_some(icon, |this, icon| {
            this.child(Icon::new(icon).with_size(px(12.)))
        })
        .child(div().min_w_0().truncate().child(text))
}

#[cfg(test)]
mod tests {
    use super::VideoCard;
    use rigili_bilibili::{
        CollectionArchive, CollectionArchiveStat, FavCounts, FavItem, FavUpper, HistoryItem,
        HistoryRef, Owner, RecommendVideo, SearchVideo, SpaceVideo, Stat,
    };

    #[test]
    fn keeps_author_mids_for_profile_links() {
        let card = VideoCard::from(FavItem {
            bvid: "BV1".into(),
            title: String::new(),
            cover: String::new(),
            duration: 0,
            pubtime: 0,
            upper: FavUpper {
                mid: 42,
                name: "UP".into(),
            },
            cnt_info: FavCounts::default(),
        });
        assert_eq!(card.author_mid(), Some(42));

        let card = VideoCard::from(HistoryItem {
            title: String::new(),
            cover: String::new(),
            author_name: "UP".into(),
            author_mid: 43,
            duration: 0,
            view_at: 0,
            history: HistoryRef::default(),
        });
        assert_eq!(card.author_mid(), Some(43));

        let card = VideoCard::from(SpaceVideo {
            bvid: "BV3".into(),
            author: "UP".into(),
            mid: 44,
            ..Default::default()
        });
        assert_eq!(card.author_mid(), Some(44));
    }

    #[test]
    fn history_cards_open_the_watched_page() {
        let card = VideoCard::from(HistoryItem {
            title: "看过的视频".into(),
            cover: String::new(),
            author_name: String::new(),
            author_mid: 0,
            duration: 0,
            view_at: 0,
            history: HistoryRef {
                bvid: "BV1".into(),
                cid: 9,
                business: "archive".into(),
            },
        });
        assert_eq!(card.cid(), Some(9));
        assert_eq!(card.open().cid, Some(9));
    }

    #[test]
    fn formats_recommend_cards() {
        let card = VideoCard::from(RecommendVideo {
            bvid: "BV1".into(),
            cid: 42,
            pic: "https://example.invalid/cover.jpg".into(),
            title: "标题".into(),
            duration: 166,
            pubdate: 1_762_646_400,
            owner: Owner {
                mid: 7,
                name: "UP".into(),
                face: String::new(),
            },
            stat: Stat {
                view: 12_345,
                danmaku: 678,
                like: 90,
                ..Default::default()
            },
        });

        assert_eq!(card.title(), "标题");
        assert_eq!(card.cid(), Some(42));
        assert_eq!(card.author_mid(), Some(7));
        assert_eq!(card.duration(), "02:46");
        assert_eq!(card.views(), "1.2万");
        assert_eq!(card.danmaku(), "678");
    }

    #[test]
    fn formats_collection_archive_cards() {
        let card = VideoCard::from_collection_archive(
            CollectionArchive {
                bvid: "BV1".into(),
                title: "第一集".into(),
                pic: "https://example.invalid/cover.jpg".into(),
                duration: 3_661,
                pubdate: 1_762_646_400,
                stat: CollectionArchiveStat {
                    view: 12_345,
                    danmaku: 0,
                },
            },
            "UP主",
            7,
        );

        assert_eq!(card.bvid(), "BV1");
        assert_eq!(card.title(), "第一集");
        assert_eq!(card.author(), "UP主");
        assert_eq!(card.author_mid(), Some(7));
        assert_eq!(card.meta(), "UP主 · 11-9");
        assert_eq!(card.duration(), "1:01:01");
        assert_eq!(card.views(), "1.2万");
        assert!(card.danmaku().is_empty());
    }

    #[test]
    fn formats_search_cards() {
        let card = VideoCard::from(SearchVideo {
            bvid: "BV1".into(),
            title: "标题".into(),
            pic: "https://example.invalid/cover.jpg".into(),
            author: "UP主".into(),
            mid: 0,
            duration: 156,
            pubdate: 1_762_646_400,
            play: 12_345,
            danmaku: 678,
            like: 90,
        });

        assert_eq!(card.meta, "UP主 · 11-9");
        assert_eq!(card.duration, "02:36");
        assert_eq!(card.views, "1.2万");
        assert_eq!(card.danmaku, "678");
        assert_eq!(card.like, "90");
    }
}
