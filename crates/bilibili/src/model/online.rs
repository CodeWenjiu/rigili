use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct OnlineViewers {
    #[serde(default, deserialize_with = "text")]
    pub total: String,
    #[serde(default, deserialize_with = "text")]
    pub count: String,
    #[serde(default)]
    pub show_switch: Option<OnlineSwitch>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct OnlineSwitch {
    #[serde(default = "default_true")]
    pub total: bool,
    #[serde(default = "default_true")]
    pub count: bool,
}

impl Default for OnlineSwitch {
    fn default() -> Self {
        Self {
            total: true,
            count: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn text<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Text {
        Number(u64),
        Text(String),
    }

    Ok(match Option::<Text>::deserialize(deserializer)? {
        Some(Text::Number(value)) => value.to_string(),
        Some(Text::Text(text)) => text,
        None => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::OnlineViewers;

    #[test]
    fn parses_online_viewers() {
        let viewers: OnlineViewers = serde_json::from_str(
            r#"{"total":"1.7万+","count":"239","show_switch":{"total":true,"count":false}}"#,
        )
        .expect("online viewers");
        assert_eq!(viewers.total, "1.7万+");
        assert_eq!(viewers.count, "239");
        let switch = viewers.show_switch.as_ref().expect("show switch");
        assert!(switch.total);
        assert!(!switch.count);
    }

    #[test]
    fn accepts_numbers_and_missing_values() {
        let viewers: OnlineViewers =
            serde_json::from_str(r#"{"total":239,"count":null}"#).expect("online viewers");
        assert_eq!(viewers.total, "239");
        assert_eq!(viewers.count, "");
        assert!(viewers.show_switch.is_none());
    }
}
