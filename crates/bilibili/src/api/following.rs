use serde::Deserialize;

use crate::model::{deserialize_id, null_or_default};
use crate::{ApiError, Client};

const FOLLOWINGS_URL: &str = "https://api.bilibili.com/x/relation/followings";
const PAGE_SIZE: u32 = 50;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct FollowingPage {
    #[serde(deserialize_with = "null_or_default")]
    pub list: Vec<FollowingUser>,
    pub total: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct FollowingUser {
    #[serde(default, deserialize_with = "deserialize_id")]
    pub mid: u64,
    #[serde(default, rename = "uname", deserialize_with = "null_or_default")]
    pub name: String,
    #[serde(default, deserialize_with = "null_or_default")]
    pub sign: String,
    #[serde(default, deserialize_with = "null_or_default")]
    pub face: String,
}

impl FollowingPage {
    pub fn has_more(&self, page: u32) -> bool {
        !self.list.is_empty()
            && match self.total {
                Some(total) => u64::from(page.max(1)) * u64::from(PAGE_SIZE) < total,
                None => self.list.len() >= PAGE_SIZE as usize,
            }
    }
}

impl Client {
    /// Lists accounts followed by the signed-in user, starting at page 1.
    pub async fn followings(&self, page: u32) -> Result<FollowingPage, ApiError> {
        self.get_json(
            FOLLOWINGS_URL,
            &[
                ("vmid", self.account_uid()?.to_string()),
                ("pn", page.max(1).to_string()),
                ("ps", PAGE_SIZE.to_string()),
            ],
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::{FollowingPage, PAGE_SIZE};

    #[test]
    fn accepts_numeric_and_string_ids_and_uses_the_total() -> serde_json::Result<()> {
        let result: FollowingPage = serde_json::from_str(
            r#"{"total":51,"list":[
                {"mid":"42","uname":"UP","face":"//i0.hdslb.com/a.jpg","sign":null},
                {"mid":7,"uname":"另一位UP","sign":"签名"}
            ]}"#,
        )?;
        assert_eq!(result.list[0].mid, 42);
        assert_eq!(result.list[0].name, "UP");
        assert_eq!(result.list[0].face, "//i0.hdslb.com/a.jpg");
        assert!(result.list[0].sign.is_empty());
        assert_eq!(result.list[1].mid, 7);
        assert!(result.has_more(1));
        assert!(!result.has_more(2));
        Ok(())
    }

    #[test]
    fn falls_back_to_page_size_and_stops_on_null_lists() -> serde_json::Result<()> {
        let mut result: FollowingPage =
            serde_json::from_str(r#"{"list":[{"mid":1,"uname":"UP"}]}"#)?;
        assert!(!result.has_more(1));
        result
            .list
            .resize(PAGE_SIZE as usize, result.list[0].clone());
        assert!(result.has_more(1));
        let empty: FollowingPage = serde_json::from_str(r#"{"list":null,"total":51}"#)?;
        assert!(empty.list.is_empty());
        assert!(!empty.has_more(1));
        assert!(serde_json::from_str::<FollowingPage>(r#"{"total":1}"#).is_err());
        Ok(())
    }
}
