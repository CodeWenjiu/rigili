use std::time::{SystemTime, UNIX_EPOCH};

use crate::{ApiError, Client, OnlineViewers};

const ONLINE_URL: &str = "https://api.bilibili.com/x/player/online/total";

impl Client {
    pub async fn video_online(
        &self,
        aid: u64,
        bvid: &str,
        cid: u64,
    ) -> Result<OnlineViewers, ApiError> {
        // The endpoint aggregates viewers in 30-second windows; the timestamp
        // selects the window the web player would ask for.
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .div_ceil(30);
        let mut params = vec![
            ("bvid", bvid.to_owned()),
            ("cid", cid.to_string()),
            ("ts", ts.to_string()),
        ];
        if aid > 0 {
            params.push(("aid", aid.to_string()));
        }
        self.get_json(ONLINE_URL, &params).await
    }
}
