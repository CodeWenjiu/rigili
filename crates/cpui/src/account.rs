use std::{collections::BTreeMap, sync::Arc, time::Duration};

use cpui::{Bitmap, Ui};
use qrcodegen::{QrCode, QrCodeEcc};
use rigili_bilibili::{ApiError, Client, Nav, NavStat, QrPoll, api::login::cookies_from_login_url};

use crate::{
    Action, Covers, Feed, Target,
    request::{Job, Load},
};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const QUIET_ZONE: i32 = 4;
const QR_SCALE: i32 = 6;
const LOGIN_COOKIES: [&str; 4] = ["SESSDATA", "bili_jct", "DedeUserID", "DedeUserID__ckMd5"];

type Cookies = BTreeMap<String, String>;
type LoginResult<T> = Result<T, &'static str>;

#[derive(Default)]
pub(crate) struct Account {
    page: Page,
    pub(super) action: Option<Action>,
}

#[derive(Default)]
enum Page {
    #[default]
    Initial,
    Guest,
    Expired,
    Restoring(Job<Result<Profile, ApiError>>),
    Offline,
    Generating(Job<LoginResult<(Challenge, Bitmap)>>),
    Polling {
        image: Option<Bitmap>,
        job: Job<LoginResult<(Challenge, Poll)>>,
    },
    Verifying(Job<LoginResult<(Profile, Cookies)>>),
    Retry(&'static str),
    SignedIn {
        nav: Nav,
        stats: Load<NavStat>,
        unsaved: bool,
    },
    ClearFailed,
}

struct Profile {
    client: Client,
    nav: Nav,
}

struct Challenge {
    client: Client,
    key: String,
}

enum Poll {
    Waiting,
    Scanned,
    Approved(Cookies),
}

impl Account {
    pub(crate) fn logging_in(&self) -> bool {
        matches!(
            self.page,
            Page::Generating(_) | Page::Polling { .. } | Page::Verifying(_) | Page::Retry(_)
        )
    }

    pub(crate) fn panel_height(&self) -> f32 {
        match self.page {
            Page::SignedIn { .. } | Page::Polling { .. } | Page::Generating(_) => 480.,
            _ => 250.,
        }
    }

    pub(crate) fn ui(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        covers: &mut Covers,
    ) -> bool {
        self.action = None;
        if matches!(self.page, Page::Initial) {
            self.page = restore(ui, client);
        }
        let gap = ui.theme().spacing;
        ui.scroll()
            .fill()
            .items_center()
            .p(gap * 2.0)
            .gap(gap * 1.5)
            .children(|ui| self.content(ui, client, covers))
    }

    fn content(&mut self, ui: &mut Ui<'_>, client: &Client, covers: &mut Covers) -> bool {
        let mut changed = false;
        self.page = match &mut self.page {
            Page::Initial => return false,
            state @ (Page::Guest | Page::Expired) => {
                ui.heading(if matches!(state, Page::Expired) {
                    "登录已失效，请重新扫码"
                } else {
                    "登录哔哩哔哩"
                });
                ui.text("登录后查看消息、历史记录、收藏和稍后再看").muted();
                ui.separator();
                ui.text("登录信息仅保存在本机，可随时退出登录。")
                    .text_sm()
                    .muted();
                if !ui.button("扫码登录…").primary().clicked() {
                    return false;
                }
                Page::Generating(Job::new(ui, Challenge::generate()))
            }
            Page::Restoring(job) => {
                loading_status(ui, "正在读取账号信息…");
                let Some(result) = job.poll() else {
                    return false;
                };
                match result {
                    Ok(profile) if profile.nav.is_login => profile.show(ui, false),
                    Err(error) if !error.is_login_required() => Page::Offline,
                    _ => {
                        changed = true;
                        match clear_session(client) {
                            Page::Guest => Page::Expired,
                            other => other,
                        }
                    }
                }
            }
            Page::Offline => {
                ui.heading("暂时无法读取账号信息");
                ui.text("已保留本机登录信息，请检查网络后重试。").muted();
                if ui.button("重试").clicked() {
                    restore(ui, client)
                } else if logout_confirmed(ui) {
                    changed = true;
                    clear_session(client)
                } else {
                    return false;
                }
            }
            Page::Generating(job) => {
                loading_status(ui, "正在获取二维码…");
                if cancel_login(ui) {
                    Page::Guest
                } else {
                    match job.poll() {
                        Some(Ok((challenge, image))) => challenge.poll(ui, Some(image)),
                        Some(Err(message)) => Page::Retry(message),
                        None => return false,
                    }
                }
            }
            Page::Polling { image, job } => {
                if let Some(qr) = image.as_ref() {
                    ui.heading("扫码登录");
                    ui.image(qr).size(216, 216).alt("哔哩哔哩登录二维码");
                    ui.text("打开哔哩哔哩 App，使用扫一扫").muted();
                    ui.text("请勿分享二维码或截图").text_sm().muted();
                } else {
                    ui.heading("扫码成功");
                    ui.text("请在手机上确认登录");
                }
                let (cancel, refresh) = login_actions(ui);
                if cancel {
                    Page::Guest
                } else if refresh {
                    Page::Generating(Job::new(ui, Challenge::generate()))
                } else {
                    match job.poll() {
                        Some(Ok((challenge, Poll::Waiting))) => challenge.poll(ui, image.take()),
                        Some(Ok((challenge, Poll::Scanned))) => challenge.poll(ui, None),
                        Some(Ok((challenge, Poll::Approved(cookies)))) => {
                            Page::Verifying(Job::new(ui, verify(challenge.client, cookies)))
                        }
                        Some(Err(message)) => Page::Retry(message),
                        None => return false,
                    }
                }
            }
            Page::Verifying(job) => {
                loading_status(ui, "正在验证登录状态…");
                if cancel_login(ui) {
                    Page::Guest
                } else {
                    match job.poll() {
                        Some(Ok((profile, cookies))) => {
                            // Commit only a result accepted by the still-open page.
                            client.set_cookies(cookies);
                            changed = true;
                            profile.show(ui, client.save_session().is_err())
                        }
                        Some(Err(message)) => Page::Retry(message),
                        None => return false,
                    }
                }
            }
            Page::Retry(message) => {
                ui.heading(*message);
                let (cancel, refresh) = login_actions(ui);
                if cancel {
                    Page::Guest
                } else if refresh {
                    Page::Generating(Job::new(ui, Challenge::generate()))
                } else {
                    return false;
                }
            }
            Page::SignedIn {
                nav,
                stats,
                unsaved,
            } => {
                stats.poll();
                self.action = profile_ui(ui, nav, stats.value(), covers);
                if stats.is_pending() {
                    loading_status(ui, "正在更新统计…");
                } else if stats.value().is_none() {
                    ui.text("统计暂不可用，请刷新资料重试。").text_sm().muted();
                }
                if *unsaved {
                    ui.text("未能保存登录信息，重启后需重新登录。");
                    if ui.button("重试保存").outline().clicked() {
                        *unsaved = client.save_session().is_err();
                        if *unsaved {
                            ui.toast("保存失败，请检查本机存储权限").danger();
                        } else {
                            ui.toast("登录信息已保存").success();
                        }
                        ui.request_repaint();
                    }
                }
                ui.separator();
                let (refresh, logout) = ui.row().w_fill().items_center().gap(8).children(|ui| {
                    let refresh = ui
                        .button("刷新资料")
                        .ghost()
                        .disabled(*unsaved || stats.is_pending())
                        .clicked();
                    ui.spacer();
                    (refresh, logout_confirmed(ui))
                });
                if logout {
                    changed = true;
                    clear_session(client)
                } else if refresh {
                    restore(ui, client)
                } else {
                    return false;
                }
            }
            Page::ClearFailed => {
                ui.heading("未能删除本机登录信息");
                ui.text("重启后可能会自动登录，请重试。");
                if !ui.button("重试删除").clicked() {
                    return false;
                }
                clear_session(client)
            }
        };
        ui.request_repaint();
        changed
    }
}

fn restore(ui: &Ui<'_>, client: &Client) -> Page {
    let cookies = client.cookie_values();
    if !has_session(&cookies) {
        return Page::Guest;
    }
    Page::Restoring(Job::new(ui, async move {
        let client = Client::with_data_dir(None)?;
        client.set_cookies(cookies);
        let nav = client.nav().await?;
        Ok(Profile { client, nav })
    }))
}

fn has_session(cookies: &Cookies) -> bool {
    cookies
        .get("SESSDATA")
        .is_some_and(|s| !s.trim().is_empty())
}

fn clear_session(client: &Client) -> Page {
    match client.clear_session() {
        Ok(()) => Page::Guest,
        Err(_) => Page::ClearFailed,
    }
}

impl Challenge {
    async fn generate() -> LoginResult<(Self, Bitmap)> {
        // A cloned Client would share Set-Cookie effects even after cancellation.
        let client = Client::with_data_dir(None).map_err(|_| "无法启动登录")?;
        let qr = client.qr_generate().await.map_err(|_| "无法获取二维码")?;
        if qr.qrcode_key.is_empty() || qr.url.is_empty() {
            return Err("二维码无效");
        }
        let image = qr_bitmap(&qr.url).ok_or("无法生成二维码")?;
        Ok((
            Self {
                client,
                key: qr.qrcode_key,
            },
            image,
        ))
    }

    fn poll(self, ui: &Ui<'_>, image: Option<Bitmap>) -> Page {
        let job = Job::new(ui, async move {
            tokio::time::sleep(POLL_INTERVAL).await;
            let response = self
                .client
                .qr_poll(&self.key)
                .await
                .map_err(|_| "无法查询扫码状态")?;
            let poll = poll_result(response, || self.client.jar_cookies())?;
            Ok((self, poll))
        });
        Page::Polling { image, job }
    }
}

fn poll_result(response: QrPoll, jar: impl FnOnce() -> Cookies) -> LoginResult<Poll> {
    match response.code {
        86101 => Ok(Poll::Waiting),
        86090 => Ok(Poll::Scanned),
        86038 => Err("二维码已过期"),
        0 => login_cookies(&response.url, jar()).map(Poll::Approved),
        _ => Err("登录失败，请重新扫码"),
    }
}

fn login_cookies(url: &str, jar: Cookies) -> LoginResult<Cookies> {
    let mut cookies = cookies_from_login_url(url);
    cookies.extend(jar.into_iter().filter(|(name, value)| {
        LOGIN_COOKIES.contains(&name.as_str()) && !value.trim().is_empty()
    }));
    if !has_session(&cookies) {
        return Err("登录未完成，请重新扫码");
    }
    Ok(cookies)
}

async fn verify(client: Client, cookies: Cookies) -> LoginResult<(Profile, Cookies)> {
    client.set_cookies(cookies.clone());
    let nav = client.nav().await.map_err(|_| "无法验证登录状态")?;
    if !nav.is_login {
        return Err("登录未生效，请重新扫码");
    }
    Ok((Profile { client, nav }, cookies))
}

impl Profile {
    fn show(self, ui: &Ui<'_>, unsaved: bool) -> Page {
        Page::SignedIn {
            nav: self.nav,
            stats: Load::Pending(Job::new(ui, async move { self.client.nav_stat().await })),
            unsaved,
        }
    }
}

fn loading_status(ui: &mut Ui<'_>, message: &str) {
    ui.row().items_center().gap(8).children(|ui| {
        ui.spinner();
        ui.text(message).muted();
    });
}

fn login_actions(ui: &mut Ui<'_>) -> (bool, bool) {
    ui.row().flex_wrap().gap(8).children(|ui| {
        (
            cancel_login(ui),
            ui.button("重新获取二维码").outline().clicked(),
        )
    })
}

fn cancel_login(ui: &mut Ui<'_>) -> bool {
    ui.button("取消登录").clicked() || crate::back::pressed(ui)
}

pub(crate) const LOGOUT: &str = "account-logout";

fn logout_confirmed(ui: &mut Ui<'_>) -> bool {
    if ui.button("退出登录…").clicked() {
        ui.open_dialog(LOGOUT);
    }
    if crate::back::dialog(ui, LOGOUT) {
        return false;
    }
    ui.alert_dialog(LOGOUT, "在本机退出登录？")
        .description("将删除本机保存的登录信息，不影响其他设备。")
        .cancel("取消")
        .confirm("退出登录")
        .danger()
        .confirmed()
}

pub(super) fn balance(value: f64) -> String {
    let rounded = format!("{value:.1}");
    rounded.strip_suffix(".0").unwrap_or(&rounded).to_owned()
}

pub(super) fn profile_avatar(
    ui: &mut Ui<'_>,
    covers: &mut Covers,
    name: &str,
    url: &str,
    size: f32,
) {
    let face = covers.profile(ui, url.trim(), size);
    let avatar = ui.avatar(name).size(size);
    if let Some(face) = &face {
        avatar.image(face);
    }
}

fn profile_ui(
    ui: &mut Ui<'_>,
    nav: &Nav,
    stats: Option<&NavStat>,
    covers: &mut Covers,
) -> Option<Action> {
    let gap = ui.theme().spacing;
    let mut action = None;
    ui.row()
        .w_fill()
        .items_center()
        .gap(gap * 2.0)
        .children(|ui| {
            profile_avatar(ui, covers, &nav.uname, &nav.face, 64.);
            ui.column().w_fill().min_w(0).gap(gap).children(|ui| {
                ui.heading(if nav.uname.trim().is_empty() {
                    "已登录"
                } else {
                    &nav.uname
                })
                .w_fill()
                .truncate();
                ui.row()
                    .w_fill()
                    .items_center()
                    .flex_wrap()
                    .gap(gap)
                    .children(|ui| {
                        if nav.mid > 0 {
                            ui.text(format_args!("UID {}", nav.mid)).text_sm().muted();
                            if ui.button("复制 UID").small().ghost().clicked() {
                                crate::clipboard::Text::Uid.copy(ui, nav.mid);
                            }
                        }
                        if let Some(level) = nav.level() {
                            ui.badge(format_args!("Lv.{level}"));
                        }
                        if let Some(label) = nav.vip_label() {
                            ui.badge(label);
                        }
                    });
                let bcoins = nav
                    .wallet
                    .as_ref()
                    .map_or_else(|| "—".into(), |wallet| balance(wallet.bcoin_balance));
                ui.text(format_args!("B币 {bcoins}　硬币 {}", balance(nav.money)))
                    .text_sm()
                    .muted();
            });
        });
    let muted = ui.theme().muted;
    ui.row()
        .w_fill()
        .bg(muted)
        .rounded_md()
        .p(12)
        .gap(gap)
        .children(|ui| {
            for (label, value) in [
                ("动态", stats.map(|s| s.dynamic_count)),
                ("关注", stats.map(|s| s.following)),
                ("粉丝", stats.map(|s| s.follower)),
            ] {
                ui.column().w_fill().items_center().gap(4).children(|ui| {
                    ui.text(value.map_or_else(|| "—".into(), |n| n.to_string()))
                        .font_semibold();
                    ui.text(label).text_sm().muted();
                });
            }
        });
    ui.row().w_fill().flex_wrap().gap(gap).children(|ui| {
        if nav.mid > 0 && ui.button("个人空间").primary().clicked() {
            action = Some(Action::Open(Target::Space(nav.mid)));
        }
        for (label, feed) in [
            ("历史记录", Feed::History),
            ("我的收藏", Feed::FAVORITES),
            ("稍后再看", Feed::WatchLater),
            ("我的关注", Feed::Following),
        ] {
            if ui.button(label).outline().clicked() {
                action = Some(Action::Browse(feed));
            }
        }
    });
    action
}

fn qr_bitmap(url: &str) -> Option<Bitmap> {
    let code = QrCode::encode_text(url, QrCodeEcc::Medium).ok()?;
    let side = (code.size() + 2 * QUIET_ZONE) * QR_SCALE;
    let mut pixels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let dark = code.get_module(x / QR_SCALE - QUIET_ZONE, y / QR_SCALE - QUIET_ZONE);
            let color = if dark { [24, 25, 28, 255] } else { [255; 4] };
            pixels.extend_from_slice(&color);
        }
    }
    Bitmap::from_rgba(side as u32, side as u32, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn balances_keep_one_decimal_without_trailing_zero() {
        assert_eq!(balance(0.), "0");
        assert_eq!(balance(123.0), "123");
        assert_eq!(balance(1.26), "1.3");
    }

    #[test]
    fn copy_uid_requests_feedback_for_the_number_only() -> anyhow::Result<()> {
        struct View(Nav, Covers);
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                profile_ui(ui, &self.0, None, &mut self.1);
            }
        }
        let mut view = View(
            Nav {
                mid: 42,
                ..Default::default()
            },
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(480., 440., 1.)?;
        let output = crate::tests::click_label(&mut ctx, &mut screen, &mut view, "复制 UID")?;
        assert_eq!(output.clipboard.as_deref(), Some("42"));
        assert!(output.copy_id.is_some());
        Ok(())
    }

    #[test]
    fn back_cancels_retry_without_starting_a_login() -> anyhow::Result<()> {
        struct View(Account, Arc<Client>, Covers);
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                assert!(!self.0.ui(ui, &self.1, &mut self.2));
                assert!(self.0.action.is_none());
            }
        }
        let mut view = View(
            Account {
                page: Page::Retry("二维码已过期"),
                ..Default::default()
            },
            Arc::new(Client::with_data_dir(None)?),
            Covers::new()?,
        );
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(360., 480., 1.)?;
        ctx.frame(&mut target, &mut view);
        ctx.input
            .push_shortcut(cpui::Shortcut::new(cpui::Key::Escape));
        ctx.frame(&mut target, &mut view);
        assert!(view.0.logging_in());
        ctx.input.push_shortcut(cpui::Shortcut::new('b'));
        ctx.frame(&mut target, &mut view);
        assert!(matches!(view.0.page, Page::Guest));
        assert!(!view.0.logging_in());
        Ok(())
    }

    #[test]
    fn logout_confirmation_ignores_escape_and_cancels_on_back() -> anyhow::Result<()> {
        #[derive(Default)]
        struct View {
            open: bool,
            confirming: bool,
        }
        impl cpui::App for View {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if std::mem::take(&mut self.open) {
                    ui.open_dialog(LOGOUT);
                }
                assert!(!logout_confirmed(ui));
                self.confirming = ui.is_dialog_open(LOGOUT);
            }
        }
        let mut view = View::default();
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(480., 360., 1.)?;
        for hardware in [false, true] {
            view.open = true;
            ctx.frame(&mut target, &mut view);
            assert!(view.confirming);
            ctx.input
                .push_shortcut(cpui::Shortcut::new(cpui::Key::Escape));
            ctx.frame(&mut target, &mut view);
            assert!(view.confirming);
            if hardware {
                ctx.input.back = true;
            } else {
                ctx.input.push_shortcut(cpui::Shortcut::new('b'));
            }
            ctx.frame(&mut target, &mut view);
            assert!(!view.confirming);
        }
        Ok(())
    }

    #[test]
    fn only_approval_can_complete_a_scan() {
        let poll = |code| {
            let response = QrPoll {
                code,
                url: "?SESSDATA=fixture".into(),
                message: "not for display".into(),
            };
            poll_result(response, Cookies::new)
        };
        assert!(matches!(poll(86101), Ok(Poll::Waiting)));
        assert!(matches!(poll(86090), Ok(Poll::Scanned)));
        assert!(matches!(poll(86038), Err("二维码已过期")));
        assert!(matches!(poll(1), Err("登录失败，请重新扫码")));
        assert!(matches!(poll(0), Ok(Poll::Approved(_))));
    }

    #[test]
    fn device_cookies_and_empty_tokens_are_not_sessions() {
        let device = Cookies::from([("buvid3".into(), "device".into())]);
        assert!(!has_session(&device));
        assert!(login_cookies("?SESSDATA=%20", device).is_err());
        assert!(login_cookies("?DedeUserID=42", Cookies::new()).is_err());
    }

    #[test]
    fn merges_only_login_cookies_and_prefers_nonempty_jar_values() {
        let jar = Cookies::from([
            ("SESSDATA".into(), "fresh".into()),
            ("bili_jct".into(), String::new()),
            ("other".into(), "unrelated".into()),
        ]);
        let cookies = login_cookies("?SESSDATA=old&bili_jct=a%2Cb&DedeUserID=42", jar)
            .expect("login fixture");
        assert_eq!(cookies.len(), 3);
        assert_eq!(cookies["SESSDATA"], "fresh");
        assert_eq!(cookies["bili_jct"], "a,b");
        assert_eq!(cookies["DedeUserID"], "42");
    }

    #[test]
    fn qr_has_a_white_four_module_margin_and_dark_finder() {
        let image = qr_bitmap("https://example.org/scan?key=test").expect("qr fixture");
        let (width, height) = image.size();
        assert_eq!(width, height);
        let side = width as usize;
        let margin = (4 * QR_SCALE) as usize;
        for (i, &pixel) in image.rgba().as_chunks::<4>().0.iter().enumerate() {
            let (x, y) = (i % side, i / side);
            if x < margin || y < margin || x >= side - margin || y >= side - margin {
                assert_eq!(pixel, [255; 4]);
            } else if x == margin && y == margin {
                assert_eq!(pixel, [24, 25, 28, 255]);
            }
        }
    }
}
