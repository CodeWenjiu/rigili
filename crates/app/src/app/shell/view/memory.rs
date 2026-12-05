#[cfg(feature = "video-monitor")]
use std::time::Duration;

#[cfg(feature = "video-monitor")]
use gpui_kit::component::ActiveTheme;
#[cfg(feature = "video-monitor")]
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::*;
use gpui_kit::*;

pub(super) struct MemoryStatus;

impl MemoryStatus {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        #[cfg(feature = "video-monitor")]
        cx.spawn_in(window, async move |this, cx| {
            let mut tick = 0u64;
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                tick += 1;
                if this
                    .update(cx, |_, cx| {
                        if tick.is_multiple_of(30) {
                            log_image_tiers(cx);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        #[cfg(not(feature = "video-monitor"))]
        let _ = (window, cx);
        Self
    }
}

#[cfg(feature = "video-monitor")]
fn log_image_tiers(cx: &App) {
    let mut line = String::new();
    for tier in rigili_core::image_cache::stats(cx) {
        if !line.is_empty() {
            line.push(' ');
        }
        line.push_str(&format!(
            "{}={}KB/{}",
            tier.name,
            tier.bytes / 1024,
            tier.entries
        ));
    }
    rigili_monitor::monitor!("mem-img", "{line}");
}

#[cfg(not(feature = "video-monitor"))]
impl Render for MemoryStatus {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().into_any_element()
    }
}

#[cfg(feature = "video-monitor")]
impl Render for MemoryStatus {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshot = rigili_monitor::snapshot();
        #[cfg(feature = "heap-profile")]
        let label = format!("RSS {} MB · dhat", snapshot.rss_mb);
        #[cfg(not(feature = "heap-profile"))]
        let label = if snapshot.rss_mb == 0 {
            "RSS —".to_owned()
        } else {
            format!("RSS {} MB", snapshot.rss_mb)
        };
        #[cfg(feature = "heap-profile")]
        let tooltip = format!(
            "RSS {} MB\npeak RSS {} MB\nswap {} MB\nthreads {}\nheap profile: dhat",
            snapshot.rss_mb, snapshot.rss_peak_mb, snapshot.swap_mb, snapshot.threads
        );
        #[cfg(not(feature = "heap-profile"))]
        let tooltip = format!(
            "RSS {} MB\npeak RSS {} MB\nswap {} MB\nthreads {}\nmimalloc commit {} MB (arena, not RSS)\nmimalloc peak {} MB",
            snapshot.rss_mb,
            snapshot.rss_peak_mb,
            snapshot.swap_mb,
            snapshot.threads,
            snapshot.mimalloc_mb,
            snapshot.peak_mb
        );

        div()
            .id("memory-status")
            .flex_shrink_0()
            .rounded_full()
            .px_2()
            .py_1()
            .bg(cx.theme().muted.opacity(0.5))
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(label)
            .into_any_element()
    }
}
