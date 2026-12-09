use std::time::{Duration, Instant};

use gpui_kit::assets::IconName;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_bilibili::OnlineViewers;
use rigili_core::runtime::spawn_api;

use super::{OVERLAY_FOREGROUND, OVERLAY_SCRIM, PlayerView};

const ONLINE_REFRESH: Duration = Duration::from_secs(30);
const ONLINE_MARGIN: Pixels = px(16.);
const ONLINE_ICON: Pixels = px(14.);

#[derive(Default)]
pub(super) struct OnlineState {
    viewers: Option<OnlineViewers>,
    fetched_at: Option<Instant>,
    busy: bool,
    generation: u64,
}

impl PlayerView {
    pub(crate) fn reset_online(&mut self) {
        self.online.viewers = None;
        self.online.fetched_at = None;
        self.online.busy = false;
        self.online.generation = self.online.generation.wrapping_add(1);
    }

    pub(super) fn refresh_online(&mut self, cx: &mut Context<Self>) {
        if !self.controls_visible || self.live || self.online.busy {
            return;
        }
        let Some(source) = self.danmaku_source.as_ref() else {
            return;
        };
        if self
            .online
            .fetched_at
            .is_some_and(|at| at.elapsed() < ONLINE_REFRESH)
        {
            return;
        }
        let (client, aid, bvid, cid) = source.online_target();
        let generation = self.online.generation;
        self.online.busy = true;
        spawn_api(
            cx,
            async move { client.video_online(aid, &bvid, cid).await },
            move |this, result, cx| {
                if this.online.generation != generation {
                    return;
                }
                this.online.busy = false;
                this.online.fetched_at = Some(Instant::now());
                if let Ok(viewers) = result {
                    this.online.viewers = Some(viewers);
                }
                cx.notify();
            },
        );
    }

    pub(super) fn online_badge(&self) -> Option<AnyElement> {
        if !self.controls_visible || self.live {
            return None;
        }
        let value = online_label(self.online.viewers.as_ref()?)?;
        Some(
            h_flex()
                .absolute()
                .top(ONLINE_MARGIN)
                .left(ONLINE_MARGIN)
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .rounded_full()
                .bg(OVERLAY_SCRIM)
                .text_color(OVERLAY_FOREGROUND)
                .text_xs()
                .child(
                    Icon::new(IconName::Eye)
                        .size(ONLINE_ICON)
                        .text_color(OVERLAY_FOREGROUND),
                )
                .child(value)
                .into_any_element(),
        )
    }
}

fn online_label(viewers: &OnlineViewers) -> Option<String> {
    let switch = viewers.show_switch.as_ref();
    let total = switch.is_none_or(|switch| switch.total);
    let count = switch.is_none_or(|switch| switch.count);
    let value = if total && !viewers.total.is_empty() {
        viewers.total.as_str()
    } else if count && !viewers.count.is_empty() {
        viewers.count.as_str()
    } else {
        return None;
    };
    Some(format!("{value}人正在看"))
}

#[cfg(test)]
mod tests {
    use rigili_bilibili::{OnlineSwitch, OnlineViewers};

    use super::online_label;

    #[test]
    fn prefers_the_total_and_falls_back_to_the_web_count() {
        let viewers = OnlineViewers {
            total: "1.7万+".into(),
            count: "239".into(),
            show_switch: None,
        };
        assert_eq!(online_label(&viewers).as_deref(), Some("1.7万+人正在看"));

        let viewers = OnlineViewers {
            total: "1.7万+".into(),
            count: "239".into(),
            show_switch: Some(OnlineSwitch {
                total: false,
                count: true,
            }),
        };
        assert_eq!(online_label(&viewers).as_deref(), Some("239人正在看"));

        let viewers = OnlineViewers {
            total: String::new(),
            count: String::new(),
            show_switch: None,
        };
        assert!(online_label(&viewers).is_none());
    }
}
