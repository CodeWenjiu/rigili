use serde::Deserialize;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CollectionArchives {
    pub archives: Vec<CollectionArchive>,
    pub page: CollectionArchivesPage,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CollectionArchivesPage {
    pub number: u32,
    pub size: u32,
    pub total: u64,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
pub struct CollectionArchive {
    #[serde(default)]
    pub bvid: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pic: String,
    #[serde(default)]
    pub duration: u64,
    #[serde(default)]
    pub pubdate: i64,
    #[serde(default)]
    pub stat: CollectionArchiveStat,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CollectionArchiveStat {
    #[serde(default)]
    pub view: u64,
    #[serde(default)]
    pub danmaku: u64,
}

#[derive(Deserialize, Default)]
pub(crate) struct RawArchives {
    #[serde(default)]
    archives: Vec<CollectionArchive>,
    #[serde(default)]
    page: RawArchivesPage,
}

#[derive(Deserialize, Default)]
struct RawArchivesPage {
    #[serde(default, alias = "num", alias = "page_num")]
    number: u32,
    #[serde(default, alias = "page_size")]
    size: u32,
    #[serde(default)]
    total: u64,
}

impl RawArchives {
    pub(crate) fn into_collection(self) -> CollectionArchives {
        CollectionArchives {
            archives: self.archives,
            page: CollectionArchivesPage {
                number: self.page.number,
                size: self.page.size,
                total: self.page.total,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RawArchives;

    #[test]
    fn parses_both_paging_shapes() {
        let season: RawArchives = serde_json::from_str(
            r#"{
                "aids": [1],
                "archives": [{
                    "bvid": "BV1",
                    "title": "第一集",
                    "pic": "cover.jpg",
                    "duration": 900,
                    "pubdate": 1700000000,
                    "stat": {"view": 1234, "danmaku": 56}
                }],
                "meta": {"season_id": 7},
                "page": {"page_num": 1, "page_size": 30, "total": 26}
            }"#,
        )
        .expect("season archives");
        let season = season.into_collection();

        assert_eq!(season.page.number, 1);
        assert_eq!(season.page.size, 30);
        assert_eq!(season.page.total, 26);
        assert_eq!(season.archives[0].bvid, "BV1");
        assert_eq!(season.archives[0].stat.danmaku, 56);

        let series: RawArchives = serde_json::from_str(
            r#"{
                "aids": [2],
                "archives": [{
                    "bvid": "BV2",
                    "title": "第二集",
                    "pic": "cover.jpg",
                    "duration": 600,
                    "pubdate": 1700000001,
                    "stat": {"view": 4321}
                }],
                "page": {"num": 2, "size": 30, "total": 40}
            }"#,
        )
        .expect("series archives");
        let series = series.into_collection();

        assert_eq!(series.page.number, 2);
        assert_eq!(series.page.size, 30);
        assert_eq!(series.page.total, 40);
        assert_eq!(series.archives[0].stat.view, 4321);
    }
}
