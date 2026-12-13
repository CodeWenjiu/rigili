use gpui_kit::*;
use rigili_bilibili::{LiveRoom, PgcItem, SearchLiveRoom, SearchMedia, normalize_url};
use rigili_core::format_count;

#[derive(Clone)]
pub(crate) struct LiveCard {
    pub(crate) id: SharedString,
    pub(crate) room_id: u64,
    pub(crate) cover: String,
    pub(crate) title: SharedString,
    pub(crate) meta: SharedString,
    pub(crate) online: SharedString,
}

impl LiveCard {
    pub(crate) fn key(&self) -> String {
        format!("live:{}", self.room_id)
    }
}

impl From<LiveRoom> for LiveCard {
    fn from(room: LiveRoom) -> Self {
        let cover = if room.cover.is_empty() {
            room.system_cover
        } else {
            room.cover
        };
        let meta = if room.area_name.is_empty() {
            room.uname
        } else {
            format!("{} · {}", room.uname, room.area_name)
        };

        Self {
            id: SharedString::from(format!("live:{}", room.roomid)),
            room_id: room.roomid,
            cover: normalize_url(&cover),
            title: room.title.into(),
            meta: meta.into(),
            online: format_count(room.online).into(),
        }
    }
}

impl From<SearchLiveRoom> for LiveCard {
    fn from(room: SearchLiveRoom) -> Self {
        let meta = if room.area.is_empty() {
            room.name
        } else {
            format!("{} · {}", room.name, room.area)
        };

        Self {
            id: SharedString::from(format!("live:{}", room.room_id)),
            room_id: room.room_id,
            cover: room.cover,
            title: room.title.into(),
            meta: meta.into(),
            online: format_count(room.online).into(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct PgcCard {
    pub(crate) id: SharedString,
    pub(crate) season_id: u64,
    pub(crate) cover: String,
    pub(crate) title: SharedString,
    pub(crate) subtitle: SharedString,
    pub(crate) score: SharedString,
    pub(crate) index_show: SharedString,
    pub(crate) badge: Option<SharedString>,
}

impl PgcCard {
    pub(crate) fn key(&self) -> String {
        format!("pgc:{}", self.season_id)
    }
}

impl From<PgcItem> for PgcCard {
    fn from(item: PgcItem) -> Self {
        Self {
            id: SharedString::from(format!("pgc:{}", item.season_id)),
            season_id: item.season_id,
            cover: item.cover,
            title: item.title.into(),
            subtitle: item.subtitle.into(),
            score: item.score.into(),
            index_show: item.index_show.into(),
            badge: (!item.badge.is_empty()).then(|| item.badge.into()),
        }
    }
}

impl From<SearchMedia> for PgcCard {
    fn from(item: SearchMedia) -> Self {
        Self {
            id: SharedString::from(format!("pgc:{}", item.season_id)),
            season_id: item.season_id,
            cover: item.cover,
            title: item.title.into(),
            subtitle: item.subtitle.into(),
            score: item.score.into(),
            index_show: item.index_show.into(),
            badge: item.badge.map(SharedString::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LiveCard;
    use rigili_bilibili::LiveRoom;

    #[test]
    fn normalizes_live_room_cards() {
        let card = LiveCard::from(LiveRoom {
            roomid: 7,
            title: "直播".into(),
            uname: "UP主".into(),
            online: 12_345,
            cover: "//i0.hdslb.com/cover.jpg".into(),
            system_cover: String::new(),
            area_name: "游戏".into(),
            face: String::new(),
        });

        assert_eq!(card.id.as_ref(), "live:7");
        assert_eq!(card.cover, "https://i0.hdslb.com/cover.jpg");
        assert_eq!(card.meta, "UP主 · 游戏");
        assert_eq!(card.online, "1.2万");
    }
}
