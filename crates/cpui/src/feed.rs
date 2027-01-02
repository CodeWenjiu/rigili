use cpui::{Date, IconName};
use rigili_bilibili::api::{
    following::FollowingPage,
    search::{SearchOrder, SearchType},
    space::SpaceVideoOrder,
};
use rigili_bilibili::{
    ApiError, BangumiFollows, Client, DynamicItem, Dynamics, FavFolders, FavItems, HistoryCursor,
    HistoryPage, MediaSearch, Recommend, SearchUser, SpaceVideo, SpaceVideos, Stat, VideoSearch,
    normalize_url,
};

use crate::{Target, watch_later};

const HOME_SIZE: u32 = 30;
const FOLLOWED_SEASON_SIZE: u32 = 20;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Card {
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) cover: String,
    pub(crate) target: Target,
    pub(crate) author: Option<u64>,
    pub(crate) overlay: Option<CardOverlay>,
    pub(crate) row: Option<Box<CardRow>>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CardRow {
    Dynamic(crate::dynamics::Post),
    User {
        level: u32,
        description: String,
    },
    Article {
        summary: String,
        views: String,
        likes: String,
        replies: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CardOverlay {
    pub(crate) leading: Option<(IconName, String)>,
    pub(crate) secondary: Option<(IconName, String)>,
    pub(crate) trailing: String,
    pub(crate) badge: Option<String>,
}

impl CardOverlay {
    pub(crate) fn video(views: String, danmaku: String, duration: String) -> Self {
        Self {
            leading: (!views.is_empty()).then_some((IconName::Play, views)),
            secondary: (!danmaku.is_empty()).then_some((IconName::MessageCircle, danmaku)),
            trailing: duration,
            badge: None,
        }
    }

    fn live(online: u64) -> Self {
        Self {
            leading: Some((IconName::Eye, format_count(online))),
            trailing: "直播中".into(),
            ..Self::default()
        }
    }

    fn season(score: String, index: String, badge: Option<String>) -> Self {
        Self {
            leading: (!score.is_empty()).then_some((IconName::Star, score)),
            trailing: index,
            badge: badge.filter(|s| !s.is_empty()),
            ..Self::default()
        }
    }
}

impl Card {
    fn with_overlay(mut self, overlay: CardOverlay) -> Self {
        self.overlay = Some(overlay);
        self
    }

    fn dated(mut self, pubdate: i64, full: bool) -> Self {
        if pubdate > 0
            && let Some(epoch) = Date::new(1970, 1, 1)
        {
            let date = epoch.add_days(pubdate.saturating_add(8 * 3600) / 86_400);
            let label = if full {
                format!("{}-{:02}-{:02}", date.year(), date.month(), date.day())
            } else {
                format!("{}-{}", date.month(), date.day())
            };
            self.subtitle = subtitle(self.subtitle, label);
        }
        self
    }

    fn with_video_info(self, pubdate: i64, stat: &Stat, duration: u64) -> Self {
        self.dated(pubdate, false).with_overlay(CardOverlay::video(
            format_count(stat.view),
            format_count(stat.danmaku),
            format_duration(duration),
        ))
    }
}

pub(crate) fn format_count(value: u64) -> String {
    if value >= 100_000_000 {
        format!("{:.1}亿", value as f64 / 100_000_000.0)
    } else if value >= 10_000 {
        format!("{:.1}万", value as f64 / 10_000.0)
    } else {
        value.to_string()
    }
}

pub(crate) fn format_duration(seconds: u64) -> String {
    let hours = seconds / 3600;
    let minutes = seconds / 60 % 60;
    let seconds = seconds % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Folder {
    Default,
    UgcSeason {
        id: u64,
        title: String,
    },
    Named {
        id: u64,
        title: String,
        collected: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SearchTab {
    All,
    Video,
    Bangumi,
    Film,
    Live,
    Article,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Feed {
    Recommend,
    Popular,
    Live,
    Bangumi,
    Cinema,
    Search(String, SearchTab, SearchOrder),
    Space(u64),
    SpaceSearch(u64, SpaceVideoOrder, String),
    History,
    Offline,
    WatchLater,
    Folders,
    CollectedFolders,
    Folder(Folder, String),
    FollowedBangumi,
    FollowedCinema,
    Following,
    Dynamics(u64),
}

impl Feed {
    pub(crate) const FAVORITES: Self = Self::Folder(Folder::Default, String::new());

    pub(crate) fn keyword(&self) -> &str {
        match self {
            Self::SpaceSearch(_, _, keyword) | Self::Folder(_, keyword) => keyword,
            _ => "",
        }
    }

    pub(crate) fn space_mid(&self) -> Option<u64> {
        match self {
            Self::Space(mid) | Self::SpaceSearch(mid, ..) | Self::Dynamics(mid) => Some(*mid),
            _ => None,
        }
    }

    pub(crate) fn space_order(&self) -> SpaceVideoOrder {
        match self {
            Self::SpaceSearch(_, order, _) => *order,
            _ => SpaceVideoOrder::Latest,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Cursor {
    page: u32,
    folder_id: Option<u64>,
    history: HistoryCursor,
    offset: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Page {
    pub(crate) items: Vec<Card>,
    pub(crate) next: Option<Cursor>,
}

impl Page {
    fn numbered<T>(
        page: u32,
        more: bool,
        rows: Vec<T>,
        card: impl FnMut(T) -> Option<Card>,
    ) -> Self {
        let next = if more && !rows.is_empty() {
            page.checked_add(1).map(|page| Cursor {
                page,
                ..Cursor::default()
            })
        } else {
            None
        };
        Self {
            items: rows.into_iter().filter_map(card).collect(),
            next,
        }
    }
}

fn cover_url(src: &str) -> String {
    let src = src.trim();
    let src = src.strip_prefix("http:").unwrap_or(src);
    let mut url = if src.starts_with("bfs/") {
        format!("https://i0.hdslb.com/{src}")
    } else {
        normalize_url(src)
    };
    if let Some((host, path)) = url.strip_prefix("https://").and_then(|s| s.split_once('/'))
        && (host == "hdslb.com" || host.ends_with(".hdslb.com"))
    {
        let end = path.find(['?', '#']).unwrap_or(path.len());
        if let Some(start) = path[..end].find('@') {
            let base = url.len() - path.len();
            url.replace_range(base + start..base + end, "");
        }
    }
    url
}

fn subtitle(first: String, second: String) -> String {
    if first.is_empty() {
        second
    } else if second.is_empty() {
        first
    } else {
        format!("{first} · {second}")
    }
}

fn card(title: String, subtitle: String, cover: &str, target: Target, mid: u64) -> Option<Card> {
    match &target {
        Target::Video { bvid, .. } | Target::History { bvid, .. } if bvid.trim().is_empty() => {
            return None;
        }
        Target::Live(0)
        | Target::Season(0)
        | Target::UgcSeason(0)
        | Target::Space(0)
        | Target::Folder(0)
        | Target::Article(0) => return None,
        _ => {}
    }
    Some(Card {
        title,
        subtitle,
        cover: cover_url(cover),
        target,
        author: (mid != 0).then_some(mid),
        overlay: None,
        row: None,
    })
}

fn video(
    bvid: String,
    cid: u64,
    title: String,
    cover: &str,
    author: String,
    mid: u64,
) -> Option<Card> {
    let target = Target::Video {
        bvid,
        cid,
        start: None,
    };
    card(title, author, cover, target, mid)
}

pub(crate) struct Fetched {
    pub(crate) space_total: Option<u64>,
    pub(crate) page: Page,
    pub(crate) watch_later: Option<watch_later::Items>,
}

pub(crate) async fn fetch(client: &Client, feed: &Feed, cursor: Cursor) -> Result<Fetched, String> {
    load(client, feed, cursor).await.map_err(|error| {
        if error.is_login_required() {
            "请先登录".to_owned()
        } else if error.is_risk_control() || error.is_captcha_required() {
            "请求受限，请稍后重试或在网页端完成验证".to_owned()
        } else {
            error.to_string()
        }
    })
}

async fn load(client: &Client, feed: &Feed, cursor: Cursor) -> Result<Fetched, ApiError> {
    let mut space_total = None;
    let page = cursor.page.max(1);
    let page = match feed {
        Feed::Recommend => recommend_page(client.recommend(page, HOME_SIZE).await?, page),
        Feed::Popular => {
            let result = client.popular(page, HOME_SIZE).await?;
            Page::numbered(page, !result.no_more, result.list, |v| {
                let card = video(v.bvid, v.cid, v.title, &v.pic, v.owner.name, v.owner.mid)?;
                Some(card.with_video_info(v.pubdate, &v.stat, v.duration))
            })
        }
        Feed::Live => {
            let rooms = client.live_list(page, HOME_SIZE).await?;
            Page::numbered(page, rooms.len() >= HOME_SIZE as usize, rooms, |room| {
                let cover = if room.cover.is_empty() {
                    &room.system_cover
                } else {
                    &room.cover
                };
                card(
                    room.title,
                    subtitle(room.uname, room.area_name),
                    cover,
                    Target::Live(room.roomid),
                    0,
                )
                .map(|card| card.with_overlay(CardOverlay::live(room.online)))
            })
        }
        Feed::Bangumi | Feed::Cinema => {
            let kind = if matches!(feed, Feed::Bangumi) { 1 } else { 2 };
            let result = client.pgc_index(kind, page, 20).await?;
            Page::numbered(page, result.has_next != 0, result.list, |item| {
                card(
                    item.title,
                    item.subtitle,
                    &item.cover,
                    Target::Season(item.season_id),
                    0,
                )
                .map(|card| {
                    card.with_overlay(CardOverlay::season(
                        item.score,
                        item.index_show,
                        Some(item.badge),
                    ))
                })
            })
        }
        Feed::Search(query, SearchTab::All | SearchTab::Video, order) => {
            search_page(client.search_videos(query, page, *order).await?, page)
        }
        Feed::Search(query, tab @ (SearchTab::Bangumi | SearchTab::Film), order) => {
            let kind = if *tab == SearchTab::Bangumi {
                SearchType::Bangumi
            } else {
                SearchType::Film
            };
            let result = client.search_media(query, page, *order, kind).await?;
            media_page(result, page)
        }
        Feed::Search(query, SearchTab::User, order) => {
            let result = client.search_users(query, page, *order).await?;
            Page::numbered(page, page < result.num_pages, result.users, user_card)
        }
        Feed::Search(query, SearchTab::Article, order) => {
            let result = client.search_articles(query, page, *order).await?;
            Page::numbered(page, page < result.num_pages, result.articles, article_card)
        }
        Feed::Search(query, SearchTab::Live, order) => {
            let result = client.search_live(query, page, *order).await?;
            Page::numbered(page, page < result.num_pages, result.rooms, |room| {
                card(
                    room.title,
                    subtitle(room.name, room.area),
                    &room.cover,
                    Target::Live(room.room_id),
                    room.uid,
                )
                .map(|card| card.with_overlay(CardOverlay::live(room.online)))
            })
        }
        Feed::Space(mid) | Feed::SpaceSearch(mid, ..) => {
            let result = client
                .space_videos(*mid, page, feed.space_order(), feed.keyword())
                .await?;
            space_total = Some(result.page.count);
            space_page(result, page, *mid)
        }
        Feed::History => {
            let prev = cursor.history;
            let result = client.history(prev.max, prev.view_at).await?;
            history_page(result, &prev)
        }
        Feed::Offline => Page::default(),
        Feed::WatchLater => return Ok(watch_later_page(client.watch_later().await?)),
        Feed::Folders => {
            let mid = client.account_uid()?;
            folders_page(client.fav_folders(mid).await?, Some(mid), page)
        }
        Feed::CollectedFolders => {
            let result = client
                .collected_folders(client.account_uid()?, page)
                .await?;
            folders_page(result, None, page)
        }
        Feed::Folder(folder, keyword) => match folder {
            Folder::UgcSeason { id, .. } => {
                folder_page(client.fav_season_items(*id, page).await?, page, *id)
            }
            Folder::Named { id, .. } => {
                folder_page(client.fav_items(*id, page, keyword).await?, page, *id)
            }
            Folder::Default => {
                let id = match cursor.folder_id {
                    Some(id) => Some(id),
                    None => default_folder(client.fav_folders(client.account_uid()?).await?),
                };
                match id {
                    Some(id) => folder_page(client.fav_items(id, page, keyword).await?, page, id),
                    None => Page::default(),
                }
            }
        },
        Feed::FollowedBangumi | Feed::FollowedCinema => {
            let kind = if matches!(feed, Feed::FollowedBangumi) {
                1
            } else {
                2
            };
            let result = client
                .bangumi_follows(client.account_uid()?, kind, page)
                .await?;
            followed_seasons_page(result, page)
        }
        Feed::Following => following_page(client.followings(page).await?, page),
        Feed::Dynamics(mid) => {
            let result = client.dynamics(*mid, &cursor.offset).await?;
            dynamics_page(result, &cursor.offset, *mid)
        }
    };
    Ok(Fetched {
        space_total,
        page,
        watch_later: None,
    })
}

fn watch_later_page(result: rigili_bilibili::WatchLater) -> Fetched {
    let rows = result.into_items();
    let mut ids = watch_later::Items::with_capacity(rows.len());
    let page = Page::numbered(1, false, rows, |v| {
        if !v.bvid.trim().is_empty() {
            ids.insert(v.bvid.clone(), v.aid);
        }
        let card = video(v.bvid, v.cid, v.title, &v.pic, v.owner.name, v.owner.mid)?;
        Some(card.with_video_info(v.pubdate, &v.stat, v.duration))
    });
    Fetched {
        space_total: None,
        page,
        watch_later: Some(ids),
    }
}

fn recommend_page(result: Recommend, page: u32) -> Page {
    let more = result.item.len() >= HOME_SIZE as usize;
    Page::numbered(page, more, result.item, |v| {
        if v.cid == 0 {
            return None;
        }
        let card = video(v.bvid, v.cid, v.title, &v.pic, v.owner.name, v.owner.mid)?;
        Some(card.with_video_info(v.pubdate, &v.stat, v.duration))
    })
}

fn search_page(result: VideoSearch, page: u32) -> Page {
    Page::numbered(page, page < result.num_pages, result.videos, |v| {
        let card = video(v.bvid, 0, v.title, &v.pic, v.author, v.mid)?;
        Some(card.dated(v.pubdate, false).with_overlay(CardOverlay {
            leading: Some((IconName::Play, format_count(v.play))),
            secondary: Some((IconName::ThumbsUp, format_count(v.like))),
            trailing: format_duration(v.duration),
            badge: None,
        }))
    })
}

pub(crate) fn article_card(article: rigili_bilibili::SearchArticle) -> Option<Card> {
    let mut card = card(
        article.title,
        article.author,
        &article.cover,
        Target::Article(article.id),
        0,
    )?
    .dated(article.pubdate, false);
    card.row = Some(Box::new(CardRow::Article {
        summary: article.summary,
        views: format_count(article.views),
        likes: format_count(article.likes),
        replies: format_count(article.replies),
    }));
    Some(card)
}

pub(crate) fn user_card(user: SearchUser) -> Option<Card> {
    let mut card = card(
        user.name,
        format!(
            "粉丝: {}  ·  视频: {}",
            format_count(user.fans),
            user.video_count
        ),
        &user.face,
        Target::Space(user.mid),
        user.mid,
    )?;
    card.row = Some(Box::new(CardRow::User {
        level: user.level,
        description: user.official.unwrap_or(user.sign),
    }));
    Some(card)
}

pub(crate) fn embedded_uploads(user: &mut SearchUser) -> Vec<Card> {
    let mid = user.mid;
    let embedded = std::mem::take(&mut user.preview)
        .into_iter()
        .filter_map(|v| {
            let card = video(v.bvid, 0, v.title, &v.pic, v.author, mid)?;
            Some(card.with_overlay(CardOverlay::video(
                format_count(v.play),
                String::new(),
                format_duration(v.duration),
            )))
        });
    unique_uploads(embedded)
}

pub(crate) fn latest_uploads(mid: u64, videos: SpaceVideos, fallback: Vec<Card>) -> Vec<Card> {
    let latest = videos.list.vlist.into_iter().filter_map(|v| {
        let card = video(v.bvid, 0, v.title, &v.pic, v.author, mid)?;
        Some(card.with_overlay(CardOverlay::video(
            format_count(v.play),
            String::new(),
            v.length,
        )))
    });
    unique_uploads(latest.chain(fallback))
}

fn unique_uploads(cards: impl Iterator<Item = Card>) -> Vec<Card> {
    let mut seen = std::collections::HashSet::new();
    cards
        .filter(
            |card| matches!(&card.target, Target::Video { bvid, .. } if seen.insert(bvid.clone())),
        )
        .collect()
}

fn space_video(v: SpaceVideo, mid: u64) -> Option<Card> {
    let author = if v.mid == 0 { mid } else { v.mid };
    let card = video(v.bvid, 0, v.title, &v.pic, v.author, author)?;
    Some(card.dated(v.created, true).with_overlay(CardOverlay::video(
        format_count(v.play),
        format_count(v.video_review),
        v.length,
    )))
}

fn space_page(result: SpaceVideos, page: u32, mid: u64) -> Page {
    let size = result.page.ps;
    let rows = result.list.vlist;
    let more = if size == 0 {
        rows.len() >= HOME_SIZE as usize
    } else {
        u64::from(page) * u64::from(size) < result.page.count
    };
    Page::numbered(page, more, rows, |v| space_video(v, mid))
}

fn default_folder(folders: FavFolders) -> Option<u64> {
    folders
        .into_items()
        .into_iter()
        .filter(|folder| folder.is_valid() && folder.id != 0)
        .min_by_key(|folder| !folder.is_default())
        .map(|folder| folder.id)
}

fn folder_page(result: FavItems, page: u32, id: u64) -> Page {
    let mut result = Page::numbered(page, result.has_more, result.into_items(), |v| {
        let card = video(v.bvid, 0, v.title, &v.cover, v.upper.name, v.upper.mid)?;
        Some(
            card.dated(v.pubtime, false)
                .with_overlay(CardOverlay::video(
                    format_count(v.cnt_info.play),
                    format_count(v.cnt_info.danmaku),
                    format_duration(v.duration),
                )),
        )
    });
    if let Some(next) = &mut result.next {
        next.folder_id = Some(id);
    }
    result
}

fn media_page(result: MediaSearch, page: u32) -> Page {
    Page::numbered(page, page < result.num_pages, result.items, |item| {
        card(
            item.title,
            item.subtitle,
            &item.cover,
            Target::Season(item.season_id),
            0,
        )
        .map(|card| card.with_overlay(CardOverlay::season(item.score, item.index_show, item.badge)))
    })
}

fn folders_page(result: FavFolders, owner: Option<u64>, page: u32) -> Page {
    let more = owner.is_none() && result.has_more;
    Page::numbered(page, more, result.into_items(), |folder| {
        if !folder.is_valid() {
            return None;
        }
        let season = owner.is_none() && folder.is_ugc_season();
        let count = if season {
            format!("{} 个视频", folder.media_count)
        } else {
            format!("{} 个内容", folder.media_count)
        };
        let meta = if owner.is_some() {
            count
        } else {
            subtitle(folder.upper.name, count)
        };
        let target = if season {
            Target::UgcSeason(folder.id)
        } else {
            Target::Folder(folder.id)
        };
        let mut card = card(
            folder.title,
            meta,
            &folder.cover,
            target,
            owner.unwrap_or(folder.upper.mid),
        )?;
        if season {
            card.overlay = Some(CardOverlay {
                badge: Some("合集".into()),
                ..Default::default()
            });
        }
        Some(card)
    })
}

fn followed_seasons_page(result: BangumiFollows, page: u32) -> Page {
    let more = if result.total == 0 {
        result.list.len() >= FOLLOWED_SEASON_SIZE as usize
    } else {
        u64::from(page) * u64::from(FOLLOWED_SEASON_SIZE) < result.total
    };
    Page::numbered(page, more, result.list, |item| {
        let latest = item.latest_ep().to_owned();
        card(
            item.title,
            subtitle(item.progress, latest),
            &item.cover,
            Target::Season(item.season_id),
            0,
        )
    })
}

fn history_page(result: HistoryPage, prev: &HistoryCursor) -> Page {
    let more = !result.list.is_empty()
        && result.cursor != HistoryCursor::default()
        && &result.cursor != prev;
    let items = result
        .list
        .into_iter()
        .filter_map(|item| {
            card(
                item.title,
                item.author_name,
                &item.cover,
                Target::History {
                    bvid: item.history.bvid,
                    cid: item.history.cid,
                },
                item.author_mid,
            )
            .map(|card| {
                card.dated(item.view_at, false).with_overlay(CardOverlay {
                    trailing: format_duration(item.duration),
                    ..CardOverlay::default()
                })
            })
        })
        .collect();
    Page {
        items,
        next: more.then_some(Cursor {
            history: result.cursor,
            ..Cursor::default()
        }),
    }
}

fn following_page(result: FollowingPage, page: u32) -> Page {
    Page::numbered(page, result.has_more(page), result.list, |user| {
        if user.name.is_empty() {
            return None;
        }
        card(
            user.name,
            user.sign,
            &user.face,
            Target::Space(user.mid),
            user.mid,
        )
    })
}

fn dynamics_page(result: Dynamics, prev: &str, mid: u64) -> Page {
    let more = result.has_more && !result.offset.is_empty() && result.offset != prev;
    Page {
        items: result
            .items
            .iter()
            .filter_map(|item| dynamic_card(item, mid))
            .collect(),
        next: more.then_some(Cursor {
            offset: result.offset,
            ..Cursor::default()
        }),
    }
}

pub(crate) fn dynamic_card(item: &DynamicItem, mid: u64) -> Option<Card> {
    let mut card = dynamic_content(item, mid)?;
    card.row = Some(Box::new(CardRow::Dynamic(crate::dynamics::Post::new(item))));
    Some(card)
}

fn dynamic_content(item: &DynamicItem, mid: u64) -> Option<Card> {
    let source = item.forward().unwrap_or(item);
    let author = item.author();
    let mid = if author.mid == 0 { mid } else { author.mid };
    let meta = subtitle(author.name.clone(), author.pub_time.clone());
    if let Some(archive) = source.archive().filter(|v| !v.bvid.is_empty()) {
        return video(
            archive.bvid.clone(),
            0,
            archive.title.clone(),
            &archive.cover,
            meta,
            if item.forward().is_some() {
                source.author().mid
            } else {
                mid
            },
        )
        .map(|card| {
            card.with_overlay(CardOverlay::video(
                archive.stat.play.clone(),
                archive.stat.danmaku.clone(),
                archive.duration_text.clone(),
            ))
        });
    }
    let title = [
        item.text(),
        source.text(),
        item.forward_tip().unwrap_or_default(),
        &author.pub_action,
    ]
    .into_iter()
    .find(|s| !s.trim().is_empty())
    .unwrap_or(&author.name);
    let cover = source.images().into_iter().next().unwrap_or(&author.face);
    card(title.to_owned(), meta, cover, Target::Space(mid), mid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn watch_later_keeps_removal_ids_and_has_no_next_page() -> serde_json::Result<()> {
        let result = watch_later_page(serde_json::from_value(json!({"list": [
            {"bvid": "BV1", "aid": 42, "cid": 87},
            {"bvid": "BV2", "aid": 67},
            {"bvid": "", "aid": 123}
        ]}))?);
        assert_eq!(result.page.items.len(), 2);
        assert_eq!(result.page.next, None);
        assert_eq!(
            result.watch_later,
            Some(watch_later::Items::from([
                ("BV1".into(), 42),
                ("BV2".into(), 67)
            ]))
        );
        let empty = watch_later_page(rigili_bilibili::WatchLater::default());
        assert_eq!(empty.watch_later, Some(watch_later::Items::new()));
        Ok(())
    }

    #[test]
    fn recommendations_page_before_filtering_non_videos() -> serde_json::Result<()> {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/recommend.json"))?;
        let mut result: Recommend = serde_json::from_value(fixture["data"].take())?;
        result
            .item
            .resize_with(HOME_SIZE as usize, Default::default);
        let page = recommend_page(result, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].author, Some(1));
        assert_eq!(page.items[0].subtitle, "测试UP · 11-4");
        assert_eq!(
            page.items[0].overlay,
            Some(CardOverlay::video(
                "12.0万".into(),
                "456".into(),
                "02:55".into()
            ))
        );
        assert_eq!(
            page.items[0].target,
            Target::Video {
                bvid: "BV1TgWp6MEHJ".into(),
                cid: 43_448_467_681,
                start: None,
            }
        );
        assert_eq!(page.next.map(|cursor| cursor.page), Some(2));
        Ok(())
    }

    #[test]
    fn video_info_uses_beijing_dates_and_compact_labels() -> anyhow::Result<()> {
        let card = video("BV1".into(), 1, "视频".into(), "", "UP".into(), 1)
            .ok_or_else(|| anyhow::anyhow!("video rejected"))?;
        assert!(card.overlay.is_none());
        let stat = Stat::default();
        assert_eq!(card.clone().with_video_info(0, &stat, 60).subtitle, "UP");
        assert_eq!(
            card.with_video_info(16 * 3600, &stat, 60).subtitle,
            "UP · 1-2"
        );
        assert_eq!(format_count(9_999), "9999");
        assert_eq!(format_count(10_000), "1.0万");
        assert_eq!(format_count(123_000_000), "1.2亿");
        assert_eq!(format_duration(3_599), "59:59");
        assert_eq!(format_duration(3_661), "1:01:01");
        Ok(())
    }

    #[test]
    fn live_and_season_cards_keep_distinct_overlay_fields() {
        let live = CardOverlay::live(12_345);
        assert_eq!(live.leading, Some((IconName::Eye, "1.2万".into())));
        assert_eq!(live.trailing, "直播中");
        assert_eq!(live.secondary, None);
        let season = CardOverlay::season(String::new(), "更新至第3集".into(), Some(String::new()));
        assert_eq!(season.leading, None);
        assert_eq!(season.trailing, "更新至第3集");
        assert_eq!(season.badge, None);
    }

    #[test]
    fn search_keeps_full_covers_and_defers_cid_resolution() -> serde_json::Result<()> {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search.json"))?;
        let result: VideoSearch = serde_json::from_value(fixture["data"].take())?;
        let page = search_page(result, 62);
        let first = &page.items[0];
        assert_eq!(first.title, "【测试】哔哩哔哩");
        assert_eq!(
            first.cover,
            "https://i0.hdslb.com/bfs/archive/example-1.jpg"
        );
        assert_eq!(first.author, Some(12345));
        assert_eq!(
            first.overlay,
            Some(CardOverlay {
                leading: Some((IconName::Play, "1.2万".into())),
                secondary: Some((IconName::ThumbsUp, "100".into())),
                trailing: "12:34".into(),
                badge: None,
            })
        );
        assert!(matches!(
            first.target,
            Target::Video {
                cid: 0,
                start: None,
                ..
            }
        ));
        assert_eq!(page.next, None);
        Ok(())
    }

    #[test]
    fn featured_uploads_prefer_latest_and_keep_search_fallback_separate() -> serde_json::Result<()>
    {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search_all.json"))?;
        let mut all: rigili_bilibili::SearchAll = serde_json::from_value(fixture["data"].take())?;
        let user = &mut all.users[0];
        let fallback = embedded_uploads(user);
        assert_eq!(fallback[0].title, "2024 成都汤尤杯");
        let latest = serde_json::from_value(json!({"list":{"vlist":[
            {"bvid":"BV42", "title":"最新投稿"}, {"bvid":"BV42"}, {},
            {"bvid":"BV2"}, {"bvid":"BV3"}, {"bvid":"BV4"}, {"bvid":"BV5"}
        ]}}))?;
        let uploads = latest_uploads(user.mid, latest, fallback.clone());
        assert_eq!(uploads.len(), 5 + fallback.len());
        assert_eq!(uploads[0].title, "最新投稿");
        assert_eq!(&uploads[5..], fallback.as_slice());
        assert!(uploads.iter().all(|card| {
            card.author == Some(user.mid)
                && card
                    .overlay
                    .as_ref()
                    .is_some_and(|overlay| overlay.secondary.is_none())
        }));
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search.json"))?;
        let videos: VideoSearch = serde_json::from_value(fixture["data"].take())?;
        let first = videos.videos[0].title.clone();
        let page = search_page(videos, 1);
        assert_eq!(page.items[0].title, first);
        assert_eq!(page.next.map(|c| c.page), Some(2));
        Ok(())
    }

    #[test]
    fn default_folder_prefers_the_valid_default_and_falls_back_to_the_first()
    -> serde_json::Result<()> {
        let folders = |rows| serde_json::from_value(json!({ "list": rows })).map(default_folder);
        assert_eq!(
            folders(json!([
                {"id": 0}, {"id": 1, "state": 1}, {"id": 2, "attr": 23}, {"id": 3, "attr": 0}
            ]))?,
            Some(3)
        );
        assert_eq!(
            folders(json!([{"id": 5, "attr": 23}, {"id": 4, "attr": 22}]))?,
            Some(5)
        );
        assert_eq!(folders(json!([{"id": 0}, {"id": 1, "state": 1}]))?, None);
        assert_eq!(folders(json!(null))?, None);
        Ok(())
    }

    #[test]
    fn filtered_pages_follow_folder_and_upload_pagination() -> serde_json::Result<()> {
        let folder = serde_json::from_value(json!({
            "has_more": true, "medias": [{}, {"bvid":"BV7", "upper":{"mid":7}}]
        }))?;
        let page = folder_page(folder, 2, 42);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].author, Some(7));
        assert_eq!(
            page.next.map(|c| (c.page, c.folder_id)),
            Some((3, Some(42)))
        );
        let uploads: SpaceVideos = serde_json::from_value(json!({
            "page":{"count":3,"ps":2}, "list":{"vlist":[{"bvid":"BV8", "created":57600, "play":12345, "video_review":77, "length":"3:12"}]}
        }))?;
        let page = space_page(uploads.clone(), 1, 8);
        assert_eq!(page.items[0].author, Some(8));
        assert_eq!(page.items[0].subtitle, "1970-01-02");
        assert_eq!(
            page.items[0].overlay,
            Some(CardOverlay::video(
                "1.2万".into(),
                "77".into(),
                "3:12".into()
            ))
        );
        assert_eq!(page.next.map(|c| c.page), Some(2));
        assert_eq!(space_page(uploads, 2, 8).next, None);
        Ok(())
    }

    #[test]
    fn history_preserves_both_cursor_fields_and_stops_on_repeats() -> serde_json::Result<()> {
        let result: HistoryPage = serde_json::from_value(json!({
            "cursor": {"max": 12, "view_at": 1700000000},
            "list": [{"history": {"business": "live"}}, {"duration": 3670, "view_at": 57600, "history": {"bvid": "BV1", "cid": 7}}]
        }))?;
        let page = history_page(result.clone(), &Cursor::default().history);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].subtitle, "1-2");
        assert_eq!(
            page.items[0].overlay,
            Some(CardOverlay {
                trailing: "1:01:10".into(),
                ..CardOverlay::default()
            })
        );
        assert!(matches!(
            &page.items[0].target,
            Target::History { bvid, cid: 7 } if bvid == "BV1"
        ));
        assert_eq!(page.next.map(|c| c.history), Some(result.cursor.clone()));
        assert_eq!(history_page(result.clone(), &result.cursor).next, None);
        Ok(())
    }

    #[test]
    fn following_uses_user_ids_and_total() -> serde_json::Result<()> {
        let data = serde_json::from_value(json!({"total": 51, "list": [
            {"mid": "42", "uname": "UP", "face": "//i0.hdslb.com/bfs/face/a.jpg@64w.webp"},
            {"mid": 0, "uname": "无效"}
        ]}))?;
        let page = following_page(data, 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].target, Target::Space(42));
        assert_eq!(page.items[0].author, Some(42));
        assert_eq!(page.items[0].cover, "https://i0.hdslb.com/bfs/face/a.jpg");
        assert_eq!(page.next.map(|c| c.page), Some(2));
        Ok(())
    }

    #[test]
    fn media_search_opens_the_season_not_the_media_id() -> serde_json::Result<()> {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/search_media.json"))?;
        let result = serde_json::from_value(fixture["data"].take())?;
        let page = media_page(result, 1);
        assert_eq!(page.items[0].target, Target::Season(47836));
        assert_eq!(page.items[0].subtitle, "动画 · 奇幻");
        assert_eq!(
            page.items[0].overlay,
            Some(CardOverlay {
                leading: Some((IconName::Star, "9.7".into())),
                secondary: None,
                trailing: "全8话".into(),
                badge: Some("独家".into()),
            })
        );
        assert_eq!(page.next, None);
        Ok(())
    }

    #[test]
    fn collected_folders_keep_the_creator_and_skip_invalid_entries() -> serde_json::Result<()> {
        let result = serde_json::from_value(json!({"list": [
            {"id": 1, "state": 1},
            {"id": 2, "upper": {"mid": 7, "name": "UP"}},
            {"id": 3}
        ]}))?;
        let page = folders_page(result, None, 1);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].target, Target::Folder(2));
        assert_eq!(page.items[0].author, Some(7));
        assert_eq!(page.items[1].author, None);
        assert_eq!(page.next, None);
        Ok(())
    }

    #[test]
    fn subscriptions_page_distinguishes_ugc_seasons_and_paginates_before_filtering()
    -> serde_json::Result<()> {
        let result = serde_json::from_value(json!({"has_more": true, "list": [
            {"id": 8, "type": 11, "title":"收藏夹"},
            {"id": 8, "type": 21, "title":"合集", "media_count": 17, "upper":{"mid":42,"name":"UP"}},
            {"id": 0, "type": 21}, {"id": 7, "type": 21, "state": 1}
        ]}))?;
        let page = folders_page(result, None, 6);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].target, Target::Folder(8));
        assert_eq!(page.items[1].target, Target::UgcSeason(8));
        assert_eq!(page.items[1].subtitle, "UP · 17 个视频");
        assert_eq!(page.items[1].author, Some(42));
        assert_eq!(
            page.items[1]
                .overlay
                .as_ref()
                .and_then(|o| o.badge.as_deref()),
            Some("合集")
        );
        assert_eq!(page.next.map(|cursor| cursor.page), Some(7));

        let invalid = serde_json::from_value(json!({"has_more": true, "list": [
            {"id": 9, "type": 21, "state": 1}
        ]}))?;
        let page = folders_page(invalid, None, 7);
        assert!(page.items.is_empty());
        assert_eq!(page.next.map(|cursor| cursor.page), Some(8));
        Ok(())
    }

    #[test]
    fn followed_seasons_use_progress_and_page_before_filtering() -> serde_json::Result<()> {
        let mut result: BangumiFollows = serde_json::from_value(json!({"list": [
            {"season_id": 7, "progress": "看到第2话", "new_ep": {"index_show": "更新至第4话"}}
        ]}))?;
        result
            .list
            .resize_with(FOLLOWED_SEASON_SIZE as usize, Default::default);
        let page = followed_seasons_page(result.clone(), 1);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].target, Target::Season(7));
        assert_eq!(page.items[0].subtitle, "看到第2话 · 更新至第4话");
        assert_eq!(page.next.map(|c| c.page), Some(2));
        result.total = u64::from(FOLLOWED_SEASON_SIZE);
        assert_eq!(followed_seasons_page(result, 1).next, None);
        Ok(())
    }

    #[test]
    fn dynamics_keep_opaque_offsets_and_forwarded_archives() -> serde_json::Result<()> {
        let result: Dynamics = serde_json::from_value(json!({
            "offset": "00042", "has_more": true,
            "items": [
                {"orig": {"modules": {
                    "module_author": {"mid": 8},
                    "module_dynamic": {"major": {"archive": {"bvid": "BV2", "title": "视频"}}}
                }}},
                {"modules": {"module_dynamic": {"desc": {"text": "动态"}}}}
            ]
        }))?;
        let page = dynamics_page(result.clone(), "", 9);
        assert_eq!(page.next.map(|c| c.offset), Some("00042".to_owned()));
        assert_eq!(page.items[0].author, Some(8));
        assert!(matches!(&page.items[0].target, Target::Video { bvid, .. } if bvid == "BV2"));
        assert_eq!(page.items[1].target, Target::Space(9));
        assert_eq!(dynamics_page(result, "00042", 9).next, None);
        Ok(())
    }
}
