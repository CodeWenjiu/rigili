use std::collections::HashSet;

use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_core::client;
use rigili_core::runtime::spawn_api;
use rigili_core::{api_error_message, api_task_error_message};

use super::{InfoEvent, InfoPanel};

impl InfoPanel {
    pub(super) fn reset_tags(&mut self) {
        self.tags.clear();
        self.tags_loaded = false;
        self.tags_loading = false;
        self.tags_error = None;
        self.tags_generation = self.tags_generation.wrapping_add(1);
    }

    pub(super) fn load_tags(&mut self, cx: &mut Context<Self>) {
        if self.tags_loading || self.tags_loaded {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        if details.bvid.is_empty() {
            return;
        }
        let client = match client::get(cx) {
            Ok(client) => client,
            Err(error) => {
                self.tags_error = Some(api_error_message(error));
                cx.notify();
                return;
            }
        };
        let bvid = details.bvid.to_string();
        let request_bvid = bvid.clone();
        let generation = self.tags_generation;
        self.tags_loading = true;
        self.tags_error = None;
        cx.notify();

        spawn_api(
            cx,
            async move { client.video_tags(&request_bvid).await },
            move |this, result, cx| {
                if this.tags_generation != generation
                    || this.details.as_ref().map(|details| details.bvid.as_ref())
                        != Some(bvid.as_str())
                {
                    return;
                }
                this.tags_loading = false;
                match result {
                    Ok(tags) => {
                        let mut seen = HashSet::new();
                        this.tags = tags
                            .into_iter()
                            .map(|tag| tag.tag_name.trim().to_owned())
                            .filter(|name| !name.is_empty() && seen.insert(name.clone()))
                            .collect();
                        this.tags_loaded = true;
                    }
                    Err(error) => this.tags_error = Some(api_task_error_message(error, cx)),
                }
                cx.notify();
            },
        );
    }

    pub(super) fn render_tags(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let weak = cx.entity().downgrade();

        if !self.tags.is_empty() {
            let chips = self.tags.iter().enumerate().map(|(index, tag)| {
                let tag = tag.clone();
                let click_tag = tag.clone();
                let weak = weak.clone();
                let background = theme.muted.opacity(0.12);
                let hover = theme.muted.opacity(0.22);
                div()
                    .id(("info-tag", index as u64))
                    .px_2()
                    .py_1()
                    .rounded_full()
                    .bg(background)
                    .text_xs()
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(move |this| this.bg(hover).text_color(foreground))
                    .on_click(move |_, _, cx| {
                        let keyword = click_tag.clone();
                        let _ = weak.update(cx, |_, cx| {
                            cx.emit(InfoEvent::Search { keyword });
                        });
                    })
                    .child(tag)
            });
            return Some(
                v_flex()
                    .gap_2()
                    .child(div().text_xs().text_color(muted).child("相关词条"))
                    .child(h_flex().flex_wrap().gap_2().children(chips))
                    .into_any_element(),
            );
        }

        if self.tags_loading {
            return Some(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("正在加载相关词条…")
                    .into_any_element(),
            );
        }

        self.tags_error.as_ref()?;
        let weak = weak.clone();
        Some(
            div()
                .id("info-tags-retry")
                .text_xs()
                .text_color(muted)
                .cursor_pointer()
                .hover(move |this| this.text_color(foreground))
                .on_click(move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.load_tags(cx));
                })
                .child("相关词条加载失败，点击重试")
                .into_any_element(),
        )
    }
}
