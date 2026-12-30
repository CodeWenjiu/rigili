use std::collections::BTreeMap;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::{WebSocketStream, connect_async};

use crate::http::{USER_AGENT, login_required, unix_timestamp};
use crate::{ApiError, Client, DanmakuMode, LiveDanmaku, LivePlayUrl, LivePlayback, LiveRoom};

const LIST_URL: &str = "https://api.live.bilibili.com/room/v1/Area/getRoomList";
const PLAY_URL: &str = "https://api.live.bilibili.com/room/v1/Room/playUrl";
const ROOM_INFO_URL: &str = "https://api.live.bilibili.com/room/v1/Room/get_info";
const DANMAKU_INFO_URL: &str = "https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo";
const SEND_URL: &str = "https://api.live.bilibili.com/msg/send";
const LIVE_ORIGIN: &str = "https://live.bilibili.com";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);

const AUTH: u32 = 7;
const AUTH_REPLY: u32 = 8;
const HEARTBEAT: u32 = 2;
const MESSAGE: u32 = 5;

impl Client {
    pub async fn live_list(&self, page: u32, page_size: u32) -> Result<Vec<LiveRoom>, ApiError> {
        self.get_json(
            LIST_URL,
            &[
                ("parent_area_id", "0".into()),
                ("area_id", "0".into()),
                ("sort_type", "online".into()),
                ("page", page.max(1).to_string()),
                ("page_size", page_size.clamp(1, 30).to_string()),
            ],
        )
        .await
    }

    pub async fn live_playback(&self, room_id: u64, qn: u32) -> Result<LivePlayback, ApiError> {
        self.get_json::<LivePlayUrl>(PLAY_URL, &play_params(room_id, qn))
            .await?
            .playback()
    }

    pub async fn post_live_danmaku(&self, room_id: u64, text: &str) -> Result<(), ApiError> {
        if room_id == 0 || text.trim().is_empty() {
            return Err(ApiError::InvalidResponse("直播间或弹幕内容无效".into()));
        }
        let cookies = self.cookie_values();
        if cookies.get("SESSDATA").is_none_or(|value| value.is_empty()) {
            return Err(login_required());
        }
        let csrf = cookies
            .get("bili_jct")
            .filter(|v| !v.is_empty())
            .ok_or_else(login_required)?;
        let form = danmaku_form(room_id, text.trim(), csrf, unix_timestamp());
        let body = self
            .post_form_once(
                SEND_URL,
                LIVE_ORIGIN,
                &format!("{LIVE_ORIGIN}/{room_id}"),
                &form,
            )
            .await?;
        self.check_live_ack(&body)
    }

    fn check_live_ack(&self, body: &str) -> Result<(), ApiError> {
        #[derive(Deserialize)]
        struct Ack {
            code: i64,
            message: Option<String>,
            msg: Option<String>,
        }
        let ack: Ack = serde_json::from_str(body)
            .map_err(|_| ApiError::InvalidResponse("无法确认直播弹幕发送结果".into()))?;
        if ack.code == 0 {
            if [ack.message, ack.msg]
                .into_iter()
                .flatten()
                .any(|s| !matches!(s.trim(), "" | "0" | "ok" | "success"))
            {
                return Err(ApiError::Live("直播弹幕未获确认".into()));
            }
            return Ok(());
        }
        let message = match ack.code {
            -101 => "账号未登录",
            -111 => "登录凭据已失效",
            10031 => "发送过于频繁",
            1003212 => "直播弹幕超过长度限制",
            _ => "直播弹幕发送失败",
        };
        self.check_code(ack.code, message.into())
    }

    /// Delivers nonempty batches until the callback returns false or the future is dropped.
    pub async fn watch_live_danmaku(
        self: Arc<Self>,
        room_id: u64,
        on_message: impl Fn(Vec<LiveDanmaku>) -> bool + Send + Sync,
    ) -> Result<(), ApiError> {
        loop {
            match stream_live_danmaku(&self, room_id, &on_message).await {
                Ok(()) => return Ok(()),
                Err(error) => {
                    rigili_monitor::monitor!("live", "danmaku {room_id}: {error}, reconnecting")
                }
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }
}

fn play_params(room_id: u64, qn: u32) -> [(&'static str, String); 3] {
    let key = if matches!(qn, 2..=4) { "quality" } else { "qn" };
    [
        ("cid", room_id.to_string()),
        ("platform", "web".into()),
        (key, qn.to_string()),
    ]
}

fn danmaku_form(room_id: u64, text: &str, csrf: &str, now: u64) -> [(&'static str, String); 9] {
    [
        ("roomid", room_id.to_string()),
        ("msg", text.to_owned()),
        ("rnd", now.to_string()),
        ("color", "16777215".into()),
        ("fontsize", "25".into()),
        ("mode", "1".into()),
        ("bubble", "0".into()),
        ("csrf", csrf.to_owned()),
        ("csrf_token", csrf.to_owned()),
    ]
}

#[derive(Deserialize)]
struct LiveRoomData {
    #[serde(default)]
    room_id: u64,
}

#[derive(Deserialize)]
struct LiveDanmakuData {
    #[serde(default)]
    token: String,
    #[serde(default)]
    host_list: Vec<LiveDanmakuHost>,
}

#[derive(Deserialize)]
struct LiveDanmakuHost {
    #[serde(default)]
    host: String,
    #[serde(default)]
    wss_port: u16,
    #[serde(default)]
    ws_port: u16,
}

async fn stream_live_danmaku(
    client: &Arc<Client>,
    room_id: u64,
    on_message: &(impl Fn(Vec<LiveDanmaku>) -> bool + Sync),
) -> Result<(), ApiError> {
    let real_id = match client
        .get_json::<LiveRoomData>(ROOM_INFO_URL, &[("room_id", room_id.to_string())])
        .await
    {
        Ok(room) if room.room_id != 0 => room.room_id,
        Ok(_) => room_id,
        Err(error) => {
            rigili_monitor::monitor!("live", "room {room_id} info failed: {error}");
            room_id
        }
    };
    let info: LiveDanmakuData = client
        .get_wbi_json(
            DANMAKU_INFO_URL,
            &[("type", "0".into()), ("id", real_id.to_string())],
        )
        .await?;
    let cookies = client.cookie_values();
    let uid = cookies
        .get("DedeUserID")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let buvid = cookies
        .get("buvid3")
        .or_else(|| cookies.get("buvid4"))
        .cloned()
        .unwrap_or_default();

    let mut last_error = None;
    for host in &info.host_list {
        for url in host_urls(host) {
            match connect(&url, &cookies, real_id).await {
                Ok(mut socket) => {
                    return run_socket(&mut socket, &info.token, uid, &buvid, real_id, on_message)
                        .await;
                }
                Err(error) => {
                    rigili_monitor::monitor!("live", "danmaku host {url} failed: {error}");
                    last_error = Some(error);
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| ApiError::Live("没有可用的弹幕服务器".into())))
}

fn host_urls(host: &LiveDanmakuHost) -> Vec<String> {
    let mut urls = Vec::new();
    if !host.host.is_empty() {
        if host.wss_port > 0 {
            urls.push(format!("wss://{}:{}/sub", host.host, host.wss_port));
        }
        if host.ws_port > 0 {
            urls.push(format!("ws://{}:{}/sub", host.host, host.ws_port));
        }
    }
    urls
}

type Socket = WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(
    url: &str,
    cookies: &BTreeMap<String, String>,
    room_id: u64,
) -> Result<Socket, ApiError> {
    let mut request = url
        .into_client_request()
        .map_err(|error| ApiError::Live(error.to_string()))?;
    let headers = request.headers_mut();
    headers.insert("User-Agent", HeaderValue::from_static(USER_AGENT));
    headers.insert("Origin", HeaderValue::from_static(LIVE_ORIGIN));
    if let Ok(referer) = HeaderValue::from_str(&format!("https://live.bilibili.com/{room_id}")) {
        headers.insert("Referer", referer);
    }
    let cookie = cookies
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("; ");
    if !cookie.is_empty()
        && let Ok(value) = HeaderValue::from_str(&cookie)
    {
        headers.insert("Cookie", value);
    }

    let (socket, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request))
        .await
        .map_err(|_| ApiError::Live("连接超时".into()))?
        .map_err(|error| ApiError::Live(error.to_string()))?;
    Ok(socket)
}

async fn run_socket(
    socket: &mut WebSocketStream<impl AsyncRead + AsyncWrite + Unpin>,
    token: &str,
    uid: u64,
    buvid: &str,
    room_id: u64,
    on_message: &(impl Fn(Vec<LiveDanmaku>) -> bool + Sync),
) -> Result<(), ApiError> {
    let auth = serde_json::json!({
        "uid": uid,
        "roomid": room_id,
        "protover": 2,
        "buvid": buvid,
        "platform": "web",
        "type": 2,
        "key": token,
    });
    let packet = encode_packet(AUTH, auth.to_string().as_bytes());
    socket
        .send(Message::Binary(packet.into()))
        .await
        .map_err(|error| ApiError::Live(error.to_string()))?;

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                let packet = encode_packet(HEARTBEAT, b"");
                socket
                    .send(Message::Binary(packet.into()))
                    .await
                    .map_err(|error| ApiError::Live(error.to_string()))?;
            }
            message = socket.next() => {
                let message = message
                    .ok_or_else(|| ApiError::Live("弹幕连接已关闭".into()))?
                    .map_err(|error| ApiError::Live(error.to_string()))?;
                let mut items = Vec::new();
                match message {
                    Message::Binary(bytes) => decode_packets(&bytes, &mut items),
                    Message::Text(text) => parse_danmaku_json(text.as_str().as_bytes(), &mut items),
                    Message::Ping(payload) => {
                        let _ = socket.send(Message::Pong(payload)).await;
                    }
                    Message::Close(_) => return Err(ApiError::Live("弹幕连接已关闭".into())),
                    _ => {}
                }
                if !items.is_empty() && !on_message(items) {
                    return Ok(());
                }
            }
        }
    }
}

fn encode_packet(operation: u32, body: &[u8]) -> Vec<u8> {
    let length = 16 + body.len();
    let mut packet = Vec::with_capacity(length);
    packet.extend_from_slice(&(length as u32).to_be_bytes());
    packet.extend_from_slice(&16u16.to_be_bytes());
    packet.extend_from_slice(&0u16.to_be_bytes());
    packet.extend_from_slice(&operation.to_be_bytes());
    packet.extend_from_slice(&1u32.to_be_bytes());
    packet.extend_from_slice(body);
    packet
}

fn decode_packets(bytes: &[u8], out: &mut Vec<LiveDanmaku>) {
    let mut offset = 0;
    while offset + 16 <= bytes.len() {
        let Some(total) = bytes
            .get(offset..offset + 4)
            .and_then(|slice| slice.try_into().ok())
            .map(u32::from_be_bytes)
        else {
            break;
        };
        let total = total as usize;
        let Some(header) = bytes
            .get(offset + 4..offset + 6)
            .and_then(|slice| slice.try_into().ok())
            .map(u16::from_be_bytes)
        else {
            break;
        };
        let header = header as usize;
        let Some(version) = bytes
            .get(offset + 6..offset + 8)
            .and_then(|slice| slice.try_into().ok())
            .map(u16::from_be_bytes)
        else {
            break;
        };
        let Some(operation) = bytes
            .get(offset + 8..offset + 12)
            .and_then(|slice| slice.try_into().ok())
            .map(u32::from_be_bytes)
        else {
            break;
        };
        if header < 16 || total < header || offset + total > bytes.len() {
            break;
        }
        let body = &bytes[offset + header..offset + total];
        match operation {
            MESSAGE => match version {
                2 => {
                    if let Ok(data) = inflate(body) {
                        decode_packets(&data, out);
                    }
                }
                3 => {
                    if let Ok(data) = brotli_decode(body) {
                        decode_packets(&data, out);
                    }
                }
                _ => parse_danmaku_json(body, out),
            },
            AUTH_REPLY => {
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
                    let code = value.get("code").and_then(|code| code.as_i64());
                    if code.unwrap_or(0) != 0 {
                        rigili_monitor::monitor!("live", "danmaku auth rejected: {code:?}");
                    }
                }
            }
            _ => {}
        }
        offset += total;
    }
}

fn inflate(bytes: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(bytes).read_to_end(&mut out)?;
    Ok(out)
}

fn brotli_decode(bytes: &[u8]) -> Result<Vec<u8>, std::io::Error> {
    let mut out = Vec::new();
    brotli::Decompressor::new(bytes, 4096).read_to_end(&mut out)?;
    Ok(out)
}

fn parse_danmaku_json(body: &[u8], out: &mut Vec<LiveDanmaku>) {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return;
    };
    let Some(cmd) = value.get("cmd").and_then(|cmd| cmd.as_str()) else {
        return;
    };
    if !cmd.starts_with("DANMU_MSG") {
        return;
    }
    let Some(info) = value.get("info").and_then(|info| info.as_array()) else {
        return;
    };
    let Some(attribute) = info.first().and_then(|item| item.as_array()) else {
        return;
    };
    let Some(text) = info.get(1).and_then(|text| text.as_str()) else {
        return;
    };
    let text = text.replace(['\n', '\r'], " ");
    if text.trim().is_empty() {
        return;
    }
    let mode = attribute.get(1).and_then(|mode| mode.as_u64()).unwrap_or(1) as u8;
    let font_size = attribute
        .get(2)
        .and_then(|size| size.as_u64())
        .unwrap_or(25)
        .clamp(12, 64) as u8;
    let color = attribute
        .get(3)
        .and_then(|color| color.as_u64())
        .unwrap_or(0x00ff_ffff) as u32
        & 0x00ff_ffff;
    out.push(LiveDanmaku {
        text,
        mode: DanmakuMode::from(mode),
        font_size,
        color,
    });
}

#[cfg(test)]
mod tests {
    use super::{
        LiveDanmakuHost, danmaku_form, decode_packets, encode_packet, host_urls,
        parse_danmaku_json, play_params,
    };
    use crate::{ApiError, Client, DanmakuMode, LivePlayUrl};

    #[test]
    fn switches_live_quality_using_the_protocol_reported_by_the_room() {
        assert_eq!(
            play_params(123, 10000),
            [
                ("cid", "123".into()),
                ("platform", "web".into()),
                ("qn", "10000".into()),
            ]
        );
        assert_eq!(play_params(123, 250)[2], ("qn", "250".into()));
        assert_eq!(play_params(123, 3)[2], ("quality", "3".into()));
    }

    #[test]
    fn keeps_server_quality_and_alternates_separate_from_renditions() -> Result<(), ApiError> {
        let play: LivePlayUrl = serde_json::from_str(
            r#"{
            "current_qn": "250", "current_quality": 3,
            "accept_quality": ["10000", "400", 250, "400", "invalid"],
            "quality_description": [{"qn":10000,"desc":" 原画 "},{"qn":"400","desc":"蓝光 60帧"},{"qn":30000,"desc":"不可用"}],
            "durl": [{"url":"file:///secret"},{"url":""},{"url":"//a.invalid/live?sig=1%2F2"},
                     {"url":"https://a.invalid/live?sig=1%2F2"},{"url":"https://b.invalid/live"}]
        }"#,
        )?;
        let playback = play.playback()?;
        assert_eq!(playback.current_qn, 250);
        assert_eq!(
            playback
                .qualities
                .iter()
                .map(|q| (q.qn, q.label.as_str()))
                .collect::<Vec<_>>(),
            [(10000, "原画"), (400, "蓝光 60帧"), (250, "超清")]
        );
        assert_eq!(
            playback.urls,
            ["https://a.invalid/live?sig=1%2F2", "https://b.invalid/live"]
        );
        Ok(())
    }

    #[test]
    fn modern_live_tiers_take_precedence_over_legacy_aliases() -> Result<(), ApiError> {
        let response: LivePlayUrl = serde_json::from_str(
            r#"{
            "current_qn":400, "current_quality":3, "accept_quality":["4","3","2"],
            "quality_description":[{"qn":10000,"desc":"原画"},{"qn":400,"desc":"蓝光 60帧"},{"qn":250,"desc":"超清"},{"qn":150,"desc":"高清"}],
            "durl":[{"url":"https://live.invalid/main"}]
        }"#,
        )?;
        let playback = response.playback()?;
        assert_eq!(playback.current_qn, 400);
        assert_eq!(
            playback.qualities.iter().map(|q| q.qn).collect::<Vec<_>>(),
            [10000, 400, 250, 150]
        );
        assert_eq!(playback.qualities[1].label, "蓝光 60帧");
        Ok(())
    }

    #[test]
    fn live_playback_does_not_invent_a_requested_quality() -> Result<(), ApiError> {
        let parse = |body| serde_json::from_str::<LivePlayUrl>(body)?.playback();
        let mut playback = parse(
            r#"{
            "current_quality":3, "accept_quality":null,
            "quality_description":[{"qn":4,"desc":"原画"},{"qn":2,"desc":"流畅"}],
            "durl":[{"url":"https://live.invalid/main"}]
        }"#,
        )?;
        assert_eq!(playback.current_qn, 3);
        assert_eq!(playback.qualities.pop().expect("current").label, "高清");
        let legacy = parse(
            r#"{
            "current_quality":4, "current_qn":10000, "accept_quality":["4","3","2"],
            "durl":[{"url":"https://live.invalid/main"}]
        }"#,
        )?;
        assert_eq!(legacy.current_qn, 4);
        assert_eq!(legacy.qualities.len(), 3);
        let playback = parse(r#"{"durl":[{"url":"https://live.invalid/main"}]}"#)?;
        assert_eq!(playback.current_qn, 0);
        assert!(playback.qualities.is_empty());
        assert!(parse(r#"{"durl":null}"#).is_err());
        assert!(parse(r#"{"durl":[{"url":null},{"url":"javascript:1"}]}"#).is_err());
        Ok(())
    }

    #[test]
    fn live_message_is_a_room_form_without_video_progress() {
        let form = danmaku_form(123, "弹幕 & +", "fixture", 456);
        let field = |key| {
            form.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(field("roomid"), Some("123"));
        assert_eq!(field("rnd"), Some("456"));
        assert_eq!(field("msg"), Some("弹幕 & +"));
        assert_eq!(field("csrf"), Some("fixture"));
        assert_eq!(field("csrf_token"), Some("fixture"));
        assert_eq!(field("mode"), Some("1"));
        assert_eq!(field("progress"), None);
        assert_eq!(field("oid"), None);
    }

    #[tokio::test]
    async fn live_message_requires_session_csrf_and_nonempty_text_before_dispatch()
    -> Result<(), ApiError> {
        for key in ["bili_jct", "SESSDATA"] {
            let client = Client::with_data_dir(None)?;
            client.set_cookies([(key.into(), "fixture".into())]);
            let err = client
                .post_live_danmaku(123, "test")
                .await
                .expect_err("missing credential");
            assert!(err.is_login_required());
        }
        let client = Client::with_data_dir(None)?;
        assert!(matches!(
            client.post_live_danmaku(123, "  ").await,
            Err(ApiError::InvalidResponse(_))
        ));
        assert!(matches!(
            client.post_live_danmaku(0, "test").await,
            Err(ApiError::InvalidResponse(_))
        ));
        Ok(())
    }

    #[test]
    fn live_ack_rejects_silent_denials_and_redacts_server_echoes() -> Result<(), ApiError> {
        let client = Client::with_data_dir(None)?;
        client.check_live_ack(r#"{"code":0,"message":"","msg":"","data":{"mode_info":{}}}"#)?;
        for response in [
            r#"{"code":0,"msg":"private"}"#,
            r#"{"code":1003212,"message":"private"}"#,
            r#"{"code":-400,"message":"private"}"#,
            r#"{"code":"private"}"#,
        ] {
            let err = client.check_live_ack(response).expect_err("denied");
            assert!(!err.to_string().contains("private"));
        }
        client.set_cookies([("SESSDATA".into(), "fixture".into())]);
        assert!(
            client
                .check_live_ack(r#"{"code":-101}"#)
                .expect_err("login")
                .is_login_required()
        );
        assert!(!client.has_session());
        Ok(())
    }

    fn danmaku_json(mode: u64, size: u64, color: u64, text: &str) -> String {
        format!(
            r#"{{"cmd":"DANMU_MSG","info":[[0,{mode},{size},{color},0],"{}",[1,"name"],[]]}}"#,
            text
        )
    }

    #[tokio::test]
    async fn live_callback_stops_the_socket_without_a_reconnect_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use futures_util::SinkExt;
        use tokio_tungstenite::WebSocketStream;
        use tokio_tungstenite::tungstenite::{Message, protocol::Role};

        let (client, server) = tokio::io::duplex(4096);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        server
            .send(Message::Text(r#"{"cmd":"SEND_GIFT"}"#.into()))
            .await?;
        let text = danmaku_json(1, 25, 0xffffff, "first");
        server.send(Message::Text(text.into())).await?;
        let binary = danmaku_json(5, 25, 0xffffff, "second");
        server
            .send(Message::Binary(encode_packet(5, binary.as_bytes()).into()))
            .await?;
        server.send(Message::Close(None)).await?;

        let batches = AtomicUsize::new(0);
        super::run_socket(&mut client, "", 0, "", 1, &|items| {
            let index = batches.fetch_add(1, Ordering::Relaxed);
            assert_eq!(items.len(), 1);
            assert_eq!(items[0].text, ["first", "second"][index]);
            index == 0
        })
        .await?;
        assert_eq!(batches.into_inner(), 2);
        Ok(())
    }

    #[test]
    fn parses_live_danmaku_and_ignores_other_messages() {
        let mut items = Vec::new();
        parse_danmaku_json(
            danmaku_json(1, 25, 0x123456, "hello").as_bytes(),
            &mut items,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "hello");
        assert_eq!(items[0].mode, DanmakuMode::Scroll);
        assert_eq!(items[0].font_size, 25);
        assert_eq!(items[0].color, 0x123456);

        let mut items = Vec::new();
        parse_danmaku_json(r#"{"cmd":"SEND_GIFT","info":[]}"#.as_bytes(), &mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn decodes_plain_and_compressed_packets() {
        let json = danmaku_json(5, 25, 0xffffff, "top");
        let mut plain = encode_packet(5, json.as_bytes());
        let mut items = Vec::new();
        decode_packets(&plain, &mut items);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].mode, DanmakuMode::Top);

        let compressed = {
            use std::io::Write;
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&plain).expect("compress");
            encoder.finish().expect("finish")
        };
        plain = encode_packet(5, &compressed);
        plain[6..8].copy_from_slice(&2u16.to_be_bytes());
        let mut items = Vec::new();
        decode_packets(&plain, &mut items);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text, "top");
    }

    #[test]
    fn chooses_wss_before_plain_ws() {
        let host = LiveDanmakuHost {
            host: "example.invalid".into(),
            wss_port: 443,
            ws_port: 2244,
        };
        assert_eq!(
            host_urls(&host),
            [
                "wss://example.invalid:443/sub",
                "ws://example.invalid:2244/sub"
            ]
        );
    }
}
