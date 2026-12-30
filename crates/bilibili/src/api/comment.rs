use crate::{ApiError, Client, Comment, CommentPage, EmotePanel};

const COMMENTS_URL: &str = "https://api.bilibili.com/x/v2/reply";
const REPLIES_URL: &str = "https://api.bilibili.com/x/v2/reply/reply";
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
