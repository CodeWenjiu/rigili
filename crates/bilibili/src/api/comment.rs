use crate::{ApiError, Client, Comment, CommentPage, EmotePanel};

const COMMENTS_URL: &str = "https://api.bilibili.com/x/v2/reply";
const REPLIES_URL: &str = "https://api.bilibili.com/x/v2/reply/reply";
const DIALOG_URL: &str = "https://api.bilibili.com/x/v2/reply/dialog/cursor";
const ADD_URL: &str = "https://api.bilibili.com/x/v2/reply/add";
const LIKE_URL: &str = "https://api.bilibili.com/x/v2/reply/action";
const EMOTE_PANEL_URL: &str = "https://api.bilibili.com/x/emote/user/panel/web";
const PAGE_SIZE: u32 = 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CommentSort {
    #[default]
    Hot,
    Latest,
}

impl CommentSort {
    fn query(self) -> &'static str {
        match self {
            Self::Hot => "1",
            Self::Latest => "0",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommentReply {
    pub root: u64,
    pub parent: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommentDialogPage {
    pub replies: Vec<Comment>,
    pub next_floor: Option<u64>,
}

fn dialog_page(
    result: Result<serde_json::Value, ApiError>,
    min_floor: u64,
) -> Result<Option<CommentDialogPage>, ApiError> {
    use reqwest::StatusCode;

    let data = match result {
        Ok(data) => data,
        Err(
            ApiError::Bilibili {
                code: -400 | -404 | 12009,
                ..
            }
            | ApiError::Status(StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND)
            | ApiError::InvalidResponse(_),
        ) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(CommentDialogPage::parse(data, min_floor))
}

impl CommentDialogPage {
    fn parse(mut data: serde_json::Value, min_floor: u64) -> Option<Self> {
        let replies: Vec<Comment> = serde_json::from_value(data.get_mut("replies")?.take()).ok()?;
        if (min_floor == 0 && replies.is_empty()) || replies.iter().any(|c| c.rpid == 0) {
            return None;
        }
        let cursor = &data["cursor"];
        let last = cursor["max_floor"].as_u64().unwrap_or_default();
        let end = data["dialog"]["max_floor"].as_u64().unwrap_or_default();
        let finished = cursor["is_end"].as_bool() == Some(true) || (end > 0 && last >= end);
        let next_floor = if replies.is_empty() || finished {
            None
        } else {
            let next = match cursor["next"].as_u64() {
                Some(next) if next > 0 => next,
                _ if last > 0 => last.checked_add(1)?,
                _ => return None,
            };
            if next <= min_floor {
                return None;
            }
            Some(next)
        };
        Some(Self {
            replies,
            next_floor,
        })
    }
}

fn submitted_reply(mut data: serde_json::Value, target: CommentReply) -> Option<Comment> {
    let mut reply: Comment = serde_json::from_value(data.get_mut("reply")?.take()).ok()?;
    if reply.rpid == 0
        || reply.rpid == target.root
        || reply.rpid == target.parent
        || (reply.parent != 0 && reply.parent != target.parent)
        || reply.content.message.is_empty()
    {
        return None;
    }
    reply.parent = target.parent;
    Some(reply)
}

impl Client {
    pub async fn comments(
        &self,
        kind: u32,
        oid: &str,
        page: u32,
        sort: CommentSort,
    ) -> Result<CommentPage, ApiError> {
        self.get_json(
            COMMENTS_URL,
            &[
                ("type", kind.to_string()),
                ("oid", oid.to_owned()),
                ("sort", sort.query().into()),
                ("ps", PAGE_SIZE.to_string()),
                ("pn", page.max(1).to_string()),
            ],
        )
        .await
    }

    pub async fn comment_replies(
        &self,
        aid: u64,
        root: u64,
        page: u32,
    ) -> Result<CommentPage, ApiError> {
        self.get_json(
            REPLIES_URL,
            &[
                ("type", "1".to_owned()),
                ("oid", aid.to_string()),
                ("root", root.to_string()),
                ("ps", PAGE_SIZE.to_string()),
                ("pn", page.max(1).to_string()),
            ],
        )
        .await
    }

    pub async fn comment_dialog(
        &self,
        aid: u64,
        root: u64,
        dialog: u64,
        min_floor: u64,
    ) -> Result<Option<CommentDialogPage>, ApiError> {
        let mut params = vec![
            ("type", "1".to_owned()),
            ("oid", aid.to_string()),
            ("root", root.to_string()),
            ("dialog", dialog.to_string()),
            ("size", PAGE_SIZE.to_string()),
        ];
        if min_floor > 0 {
            params.push(("min_floor", min_floor.to_string()));
        }
        dialog_page(self.get_json(DIALOG_URL, &params).await, min_floor)
    }

    pub async fn comment_emotes(&self) -> Result<EmotePanel, ApiError> {
        self.get_json(EMOTE_PANEL_URL, &[("business", "reply".to_owned())])
            .await
    }

    pub async fn add_comment(
        &self,
        aid: u64,
        message: &str,
        reply: Option<CommentReply>,
    ) -> Result<Option<Comment>, ApiError> {
        let mut form = vec![
            ("type", "1".to_owned()),
            ("oid", aid.to_string()),
            ("message", message.to_owned()),
            ("plat", "1".to_owned()),
        ];
        if let Some(reply) = reply {
            form.push(("root", reply.root.to_string()));
            form.push(("parent", reply.parent.to_string()));
        }
        form.push(("csrf", self.csrf()?));
        let data = self.post_form_ack_data(ADD_URL, None, &form).await?;
        Ok(data
            .zip(reply)
            .and_then(|(data, target)| submitted_reply(data, target)))
    }

    pub async fn like_comment(&self, aid: u64, rpid: u64, like: bool) -> Result<(), ApiError> {
        self.post_form_ack(
            LIKE_URL,
            &[
                ("type", "1".to_owned()),
                ("oid", aid.to_string()),
                ("rpid", rpid.to_string()),
                ("action", if like { "1" } else { "0" }.to_owned()),
                ("csrf", self.csrf()?),
            ],
        )
        .await
    }
}

#[test]
fn submitted_reply_keeps_the_target_when_the_ack_omits_parent() {
    let target = CommentReply {
        root: 10,
        parent: 12,
    };
    let mut data = serde_json::json!({
        "reply": {"rpid": "13", "content": {"message": "第一条回复"}}
    });
    let reply = submitted_reply(data.clone(), target);
    assert_eq!(reply.map(|r| (r.rpid, r.parent)), Some((13, 12)));
    data["reply"]["parent"] = 11.into();
    assert!(submitted_reply(data, target).is_none());
    assert!(submitted_reply(serde_json::json!({"reply": null}), target).is_none());
}

#[test]
fn dialog_uses_the_server_cursor_or_advances_past_the_last_floor() {
    let mut data = serde_json::json!({
        "cursor": {"max_floor": 99},
        "dialog": {"max_floor": 243},
        "replies": [{"rpid": "13", "parent": 12, "dialog": 11}]
    });
    let page = CommentDialogPage::parse(data.clone(), 0).expect("first page");
    assert_eq!(page.replies[0].dialog, 11);
    assert_eq!(page.next_floor, Some(100));
    data["cursor"]["next"] = 120.into();
    assert_eq!(
        CommentDialogPage::parse(data.clone(), 8).and_then(|p| p.next_floor),
        Some(120)
    );
    data["cursor"]["max_floor"] = 243.into();
    assert_eq!(
        CommentDialogPage::parse(data.clone(), 120).map(|p| p.next_floor),
        Some(None)
    );
    data["cursor"] = serde_json::json!({"is_end": true});
    assert_eq!(
        CommentDialogPage::parse(data, 120).map(|p| p.next_floor),
        Some(None)
    );
}

#[test]
fn dialog_falls_back_for_unusable_pages_and_unsupported_endpoints_only() {
    for data in [
        serde_json::json!({"replies":[],"cursor":{"is_end":true}}),
        serde_json::json!({"replies":null}),
        serde_json::json!({"replies":[{"rpid":13}]}),
    ] {
        assert!(CommentDialogPage::parse(data, 0).is_none());
    }
    let repeated = serde_json::json!({"replies":[{"rpid":13}],"cursor":{"next":12}});
    assert!(CommentDialogPage::parse(repeated, 12).is_none());
    let overflow = serde_json::json!({"replies":[{"rpid":13}],"cursor":{"max_floor":u64::MAX}});
    assert!(CommentDialogPage::parse(overflow, 12).is_none());
    let failure = |code| {
        dialog_page(
            Err(ApiError::Bilibili {
                code,
                message: String::new(),
            }),
            0,
        )
    };
    for code in [-400, -404, 12009] {
        assert!(matches!(failure(code), Ok(None)));
    }
    for code in [-101, -352, -401, -412, 12002] {
        assert!(matches!(failure(code), Err(ApiError::Bilibili { code: c, .. }) if c == code));
    }
}
