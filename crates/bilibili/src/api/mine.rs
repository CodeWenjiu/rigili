use serde::Deserialize;

use crate::{
    ApiError, BangumiFollows, Client, CreatedFolder, FavFolders, FavItem, FavItems, FavUpper,
    HistoryPage, NavStat, WatchLater, WatchReport, model::null_or_default,
};

const NAV_STAT_URL: &str = "https://api.bilibili.com/x/web-interface/nav/stat";
const FAV_FOLDERS_URL: &str = "https://api.bilibili.com/x/v3/fav/folder/created/list";
const FAV_FOLDERS_WITH_STATE_URL: &str =
    "https://api.bilibili.com/x/v3/fav/folder/created/list-all";
const COLLECTED_FOLDERS_URL: &str = "https://api.bilibili.com/x/v3/fav/folder/collected/list";
const FAV_ITEMS_URL: &str = "https://api.bilibili.com/x/v3/fav/resource/list";
const FAV_SEASON_ITEMS_URL: &str = "https://api.bilibili.com/x/space/fav/season/list";
const FOLDER_ADD_URL: &str = "https://api.bilibili.com/x/v3/fav/folder/add";
const FOLDER_SORT_URL: &str = "https://api.bilibili.com/x/v3/fav/folder/sort";
const BANGUMI_FOLLOW_URL: &str = "https://api.bilibili.com/x/space/bangumi/follow/list";
const HISTORY_URL: &str = "https://api.bilibili.com/x/web-interface/history/cursor";
const HISTORY_REPORT_URL: &str = "https://api.bilibili.com/x/click-interface/web/heartbeat";
const WATCH_LATER_URL: &str = "https://api.bilibili.com/x/v2/history/toview";
const WATCH_LATER_ADD_URL: &str = "https://api.bilibili.com/x/v2/history/toview/add";
const WATCH_LATER_DEL_URL: &str = "https://api.bilibili.com/x/v2/history/toview/del";
const PAGE_SIZE: u32 = 20;
const FOLDER_LIMIT: u32 = 100;

impl Client {
    pub async fn nav_stat(&self) -> Result<NavStat, ApiError> {
        self.get_json(NAV_STAT_URL, &[]).await
    }

    pub async fn fav_folders(&self, mid: u64) -> Result<FavFolders, ApiError> {
        self.get_json(
            FAV_FOLDERS_URL,
            &[
                ("up_mid", mid.to_string()),
                ("pn", 1.to_string()),
                ("ps", FOLDER_LIMIT.to_string()),
            ],
        )
        .await
    }

    pub async fn fav_folders_with_state(&self, mid: u64, rid: u64) -> Result<FavFolders, ApiError> {
        self.get_json(
            FAV_FOLDERS_WITH_STATE_URL,
            &[("up_mid", mid.to_string()), ("rid", rid.to_string())],
        )
        .await
    }

    pub async fn collected_folders(&self, mid: u64, page: u32) -> Result<FavFolders, ApiError> {
        let page = page.max(1);
        let mut folders: FavFolders = self
            .get_json_or_default(
                COLLECTED_FOLDERS_URL,
                &[
                    ("up_mid", mid.to_string()),
                    ("pn", page.to_string()),
                    ("ps", PAGE_SIZE.to_string()),
                    ("platform", "web".into()),
                ],
            )
            .await?;
        let rows = folders.list.as_ref().map_or(0, Vec::len);
        folders.has_more = has_more(page, rows, folders.count, folders.has_more);
        Ok(folders)
    }

    pub async fn fav_season_items(&self, season_id: u64, page: u32) -> Result<FavItems, ApiError> {
        let page = page.max(1);
        let result: FavSeasonPage = self
            .get_json_or_default(
                FAV_SEASON_ITEMS_URL,
                &[
                    ("season_id", season_id.to_string()),
                    ("pn", page.to_string()),
                    ("ps", PAGE_SIZE.to_string()),
                ],
            )
            .await?;
        Ok(result.into_items(page))
    }

    pub async fn fav_items(
        &self,
        media_id: u64,
        page: u32,
        keyword: &str,
    ) -> Result<FavItems, ApiError> {
        let page = page.max(1);

        self.get_json(
            FAV_ITEMS_URL,
            &[
                ("media_id", media_id.to_string()),
                ("pn", page.to_string()),
                ("ps", PAGE_SIZE.to_string()),
                ("keyword", keyword.to_owned()),
                ("platform", "web".into()),
            ],
        )
        .await
    }

    pub async fn create_folder(
        &self,
        title: &str,
        private: bool,
    ) -> Result<CreatedFolder, ApiError> {
        self.post_form(
            FOLDER_ADD_URL,
            &[
                ("title", title.to_owned()),
                ("intro", String::new()),
                ("privacy", if private { "1" } else { "0" }.to_owned()),
                ("csrf", self.csrf()?),
            ],
        )
        .await
    }

    pub async fn sort_folders(&self, ids: &[u64]) -> Result<(), ApiError> {
        if ids.is_empty() {
            return Ok(());
        }

        let sort = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
        self.post_form_ack(
            FOLDER_SORT_URL,
            &[
                ("sort", sort),
                ("csrf", self.csrf()?),
                ("platform", "web".into()),
            ],
        )
        .await
    }

    pub async fn bangumi_follows(
        &self,
        mid: u64,
        season_type: u32,
        page: u32,
    ) -> Result<BangumiFollows, ApiError> {
        self.get_json(
            BANGUMI_FOLLOW_URL,
            &[
                ("type", season_type.to_string()),
                ("follow_status", 0.to_string()),
                ("pn", page.max(1).to_string()),
                ("ps", PAGE_SIZE.to_string()),
                ("vmid", mid.to_string()),
            ],
        )
        .await
    }

    pub async fn history(&self, max: u64, view_at: i64) -> Result<HistoryPage, ApiError> {
        self.get_json(
            HISTORY_URL,
            &[
                ("max", max.to_string()),
                ("view_at", view_at.to_string()),
                ("business", String::new()),
            ],
        )
        .await
    }

    pub async fn report_history(&self, report: &WatchReport) -> Result<(), ApiError> {
        let form = history_form(report, self.account_uid()?, self.csrf()?);
        self.post_form_ack(HISTORY_REPORT_URL, &form).await
    }

    pub async fn watch_later(&self) -> Result<WatchLater, ApiError> {
        self.get_json(WATCH_LATER_URL, &[]).await
    }

    pub async fn watch_later_add(&self, bvid: &str) -> Result<(), ApiError> {
        self.post_form_ack(
            WATCH_LATER_ADD_URL,
            &[("bvid", bvid.to_owned()), ("csrf", self.csrf()?)],
        )
        .await
    }

    pub async fn watch_later_remove(&self, aid: u64) -> Result<(), ApiError> {
        self.post_form_ack(
            WATCH_LATER_DEL_URL,
            &[("aid", aid.to_string()), ("csrf", self.csrf()?)],
        )
        .await
    }
}

fn has_more(page: u32, rows: usize, total: u64, reported: bool) -> bool {
    if rows == 0 {
        return false;
    }
    if total == 0 {
        return reported;
    }
    // The first page of a season can contain the entire collection.
    let offset = u64::from(page.saturating_sub(1)) * u64::from(PAGE_SIZE);
    offset + (rows as u64) < total
}

#[derive(Default, Deserialize)]
struct FavSeasonPage {
    #[serde(default, deserialize_with = "null_or_default")]
    info: FavSeasonInfo,
    medias: Option<Vec<FavSeasonVideo>>,
    #[serde(default, deserialize_with = "null_or_default")]
    has_more: bool,
}

#[derive(Default, Deserialize)]
struct FavSeasonInfo {
    #[serde(default, deserialize_with = "null_or_default")]
    media_count: u64,
    #[serde(default, deserialize_with = "null_or_default")]
    upper: FavUpper,
}

#[derive(Deserialize)]
struct FavSeasonVideo {
    #[serde(flatten)]
    item: FavItem,
    bv_id: Option<String>,
    ctime: Option<i64>,
}

impl FavSeasonVideo {
    fn into_item(self, owner: &FavUpper) -> FavItem {
        let mut item = self.item;
        if item.bvid.is_empty() {
            item.bvid = self.bv_id.unwrap_or_default();
        }
        if item.pubtime == 0 {
            item.pubtime = self.ctime.unwrap_or_default();
        }
        if item.upper.mid == 0 && (item.upper.name.is_empty() || item.upper.name == owner.name) {
            item.upper.mid = owner.mid;
        }
        if item.upper.mid == owner.mid && item.upper.name.is_empty() {
            item.upper.name.clone_from(&owner.name);
        }
        item
    }
}

impl FavSeasonPage {
    fn into_items(self, page: u32) -> FavItems {
        let rows = self.medias.as_ref().map_or(0, Vec::len);
        let medias = self.medias.map(|videos| {
            videos
                .into_iter()
                .map(|video| video.into_item(&self.info.upper))
                .collect()
        });
        FavItems {
            medias,
            has_more: has_more(page, rows, self.info.media_count, self.has_more),
        }
    }
}

fn history_form(report: &WatchReport, mid: u64, csrf: String) -> Vec<(&'static str, String)> {
    let mut form = vec![
        ("bvid", report.bvid.clone()),
        ("cid", report.cid.to_string()),
        ("mid", mid.to_string()),
        ("csrf", csrf),
        ("played_time", report.played.to_string()),
        ("realtime", report.realtime.to_string()),
        ("start_ts", report.started_at.to_string()),
        ("dt", "2".to_owned()),
        ("play_type", "0".to_owned()),
        ("video_duration", report.duration.to_string()),
        ("last_play_progress_time", report.last.to_string()),
        ("max_play_progress_time", report.max.to_string()),
    ];
    if report.episode.is_none() && report.aid != 0 {
        form.push(("aid", report.aid.to_string()));
    }
    match report.episode {
        Some(episode) => {
            form.push(("epid", episode.ep_id.to_string()));
            form.push(("sid", episode.season_id.to_string()));
            form.push(("type", "4".to_owned()));
            form.push(("sub_type", "1".to_owned()));
        }
        None => {
            form.push(("type", "3".to_owned()));
            form.push(("sub_type", "0".to_owned()));
        }
    }
    form
}

#[cfg(test)]
mod tests {
    use super::{FavSeasonPage, has_more, history_form};
    use crate::{EpisodeId, WatchReport};

    #[test]
    fn paginates_favorites_without_reloading_an_entire_season() {
        assert!(has_more(1, 20, 21, false));
        assert!(!has_more(2, 1, 21, true));
        assert!(!has_more(1, 41, 41, true));
        assert!(!has_more(1, 0, 41, true));
        assert!(has_more(1, 20, 0, true));
        assert!(!has_more(1, 20, 0, false));
    }

    #[test]
    fn reads_favorite_season_videos_and_falls_back_to_the_season_owner() -> serde_json::Result<()> {
        let result: FavSeasonPage = serde_json::from_str(
            r#"{
                "info":{"id":73,"type":21,"media_count":3,"upper":{"mid":5,"name":"合集作者"}},
                "medias":[
                    {"bvid":"BV1xx411c7mD","bv_id":"BV1xx411c7mD","title":"第一集",
                     "duration":90,"pubtime":123,"ctime":456,"cnt_info":{"play":40,"danmaku":3},
                     "upper":{"mid":9,"name":"合作作者"}},
                    {"bvid":null,"bv_id":"BV15i421v7FQ","title":"第二集","ctime":789,
                     "upper":null,"cnt_info":null},
                    {"bvid":"BV1TgWp6MEHJ","title":"第三集","upper":{"mid":8,"name":null}}
                ]
            }"#,
        )?;
        let page = result.into_items(1);
        assert!(!page.has_more);
        let videos = page.into_items();
        assert_eq!(videos.len(), 3);
        assert_eq!(videos[0].bvid, "BV1xx411c7mD");
        assert_eq!(videos[0].upper.mid, 9);
        assert_eq!(videos[0].pubtime, 123);
        assert_eq!(videos[0].cnt_info.play, 40);
        assert_eq!(videos[1].bvid, "BV15i421v7FQ");
        assert_eq!(videos[1].upper.mid, 5);
        assert_eq!(videos[1].upper.name, "合集作者");
        assert_eq!(videos[1].pubtime, 789);
        assert_eq!(videos[2].upper.mid, 8);
        assert!(videos[2].upper.name.is_empty());

        let result: FavSeasonPage =
            serde_json::from_str(r#"{"info":null,"medias":null,"has_more":true}"#)?;
        let page = result.into_items(1);
        assert!(!page.has_more);
        assert!(page.into_items().is_empty());
        Ok(())
    }

    fn report() -> WatchReport {
        WatchReport {
            aid: 170_001,
            bvid: "BV15i421v7FQ".into(),
            cid: 1_602_741_036,
            episode: None,
            played: 90,
            duration: 2938,
            started_at: 1_700_000_000,
            realtime: 10,
            last: 80,
            max: 90,
        }
    }

    fn value<'a>(form: &'a [(&'static str, String)], key: &str) -> &'a str {
        form.iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing {key}"))
    }

    #[test]
    fn reports_a_video_through_the_ugc_heartbeat() {
        let form = history_form(&report(), 42, "token".into());
        assert_eq!(value(&form, "aid"), "170001");
        assert_eq!(value(&form, "type"), "3");
        assert_eq!(value(&form, "sub_type"), "0");
        assert!(form.iter().all(|(key, _)| *key != "epid"));
    }

    #[test]
    fn reports_an_episode_through_the_pgc_heartbeat() {
        let mut report = report();
        report.episode = Some(EpisodeId {
            ep_id: 826_497,
            season_id: 47_836,
        });
        let form = history_form(&report, 42, "token".into());
        assert_eq!(value(&form, "epid"), "826497");
        assert_eq!(value(&form, "sid"), "47836");
        assert_eq!(value(&form, "type"), "4");
        assert_eq!(value(&form, "sub_type"), "1");
        assert_eq!(value(&form, "played_time"), "90");
        assert!(form.iter().all(|(key, _)| *key != "aid"));
    }

    #[test]
    fn omits_an_unknown_aid() {
        let mut report = report();
        report.aid = 0;
        let form = history_form(&report, 42, "token".into());
        assert!(form.iter().all(|(key, _)| *key != "aid"));
    }
}
