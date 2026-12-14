#[cfg(feature = "video-monitor")]
use std::time::Duration;

#[cfg(feature = "video-monitor")]
use gpui_kit::prelude::*;
#[cfg(feature = "video-monitor")]
use gpui_kit::*;

#[cfg(feature = "video-monitor")]
pub(super) fn spawn_image_tier_logger(
    window: &mut Window,
    cx: &mut Context<super::MainView>,
) {
    cx.spawn_in(window, async move |this, cx| {
        loop {
            cx.background_executor().timer(Duration::from_secs(30)).await;
            if this
                .update(cx, |_, cx| log_image_tiers(cx))
                .is_err()
            {
                break;
            }
        }
    })
    .detach();
}

#[cfg(feature = "video-monitor")]
fn log_image_tiers(cx: &App) {
    let mut line = String::new();
    for tier in rigili_core::image_cache::stats(cx) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!(
            "{}={}KB/{}+{}",
            tier.name,
            tier.bytes / 1024,
            tier.entries,
            tier.loads
        ));
    }
    let (l2_bytes, l2_entries) = rigili_core::image_cache::encoded_stats(cx);
    line.push_str(&format!(" l2={}KB/{l2_entries}", l2_bytes / 1024));
    rigili_monitor::monitor!("mem-img", "{line}");
}
