use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_core::client;
use rigili_core::format_count;
use rigili_core::runtime::spawn_api;

use super::{InfoEvent, InfoPanel, InfoTab, PanelFocus};

impl InfoPanel {
    fn select_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let tab = match index {
            1 => InfoTab::Comments,
            2 => InfoTab::Playlist,
            _ => InfoTab::Info,
        };
        if self.tab == tab {
            return;
        }
        let had_focus = self.take_focus_memory(window, cx);
        self.tab = tab;
        self.pending_reveal = None;
        if tab == InfoTab::Playlist {
            self.show_playlist();
        }
        if had_focus {
            self.restore_panel_focus(window, cx);
        }
        cx.notify();
        cx.emit(InfoEvent::TabChanged);
        if tab == InfoTab::Comments && !self.comments_loaded && !self.comments_loading {
            self.load_comments(cx);
        }
    }

    pub(crate) fn take_focus_memory(&mut self, window: &Window, cx: &App) -> bool {
        let target = self.focused_panel_target(window, cx);
        if target == PanelFocus::None {
            return false;
        }
        self.panel_focus[self.tab.index()] = target;
        true
    }

    pub(crate) fn focus_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_panel_focus(window, cx);
    }

    fn focused_panel_target(&self, window: &Window, cx: &App) -> PanelFocus {
        match self.tab {
            InfoTab::Info => {
                if self.related_focus.focused(window) {
                    PanelFocus::Content
                } else {
                    PanelFocus::None
                }
            }
            InfoTab::Comments => {
                if self.text_input_focused(window, cx) {
                    PanelFocus::Composer
                } else if self.comments_focus.focused(window) {
                    PanelFocus::Content
                } else {
                    PanelFocus::None
                }
            }
            InfoTab::Playlist => {
                if self.playlist_focused(window) {
                    PanelFocus::Content
                } else {
                    PanelFocus::None
                }
            }
        }
    }

    fn restore_panel_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.tab {
            InfoTab::Info => self.focus_related(cx),
            InfoTab::Comments => {
                if self.panel_focus[InfoTab::Comments.index()] == PanelFocus::Composer {
                    self.focus_composer(window, cx);
                } else if self.comments.is_empty() {
                    self.comments_focus.request_focus();
                } else {
                    self.focus_comments(cx);
                }
            }
            InfoTab::Playlist => self.focus_playlist(cx),
        }
    }

    pub(crate) fn show_tab(&mut self, tab: InfoTab, window: &mut Window, cx: &mut Context<Self>) {
        self.select_tab(tab.index(), window, cx);
    }

    pub(crate) fn tab(&self) -> InfoTab {
        self.tab
    }

    pub(crate) fn reload_current(&mut self, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        match self.tab {
            InfoTab::Info => {
                if self.refresh_busy {
                    return;
                }
                self.refresh_busy = true;
                self.refresh_error = None;
                cx.notify();
                cx.emit(InfoEvent::Reload);
            }
            InfoTab::Comments => self.load_comments(cx),
            InfoTab::Playlist => {}
        }
    }

    fn toggle_watch_later(&mut self, cx: &mut Context<Self>) {
        if self.watch_later.busy {
            return;
        }
        let Some(details) = self.details.clone() else {
            return;
        };
        let Ok(client) = client::get(cx) else {
            return;
        };
        let aid = details.aid;
        let bvid = details.bvid.to_string();
        let add = !self.watch_later.active;
        self.watch_later.set_busy(true);
        cx.notify();

        spawn_api(
            cx,
            async move {
                if add {
                    client.watch_later_add(&bvid).await
                } else {
                    client.watch_later_remove(aid).await
                }
            },
            move |this, result, cx| {
                if this.details.as_ref().map(|details| details.aid) != Some(aid) {
                    return;
                }
                if result.is_ok() {
                    this.watch_later.apply(add);
                } else {
                    this.watch_later.busy = false;
                }
                cx.notify();
            },
        );
    }

    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        let primary = cx.theme().primary;
        let count: SharedString = format_count(self.comment_count).into();
        let queued: SharedString = format_count(self.future_len() as u64).into();
        let watch_later = self.watch_later.active;
        let later_label: SharedString = if watch_later {
            "已加入稍后再看"
        } else {
            "稍后再看"
        }
        .into();
        let later_icon = if watch_later {
            Icon::new(IconName::Clock).text_color(primary)
        } else {
            Icon::new(IconName::Clock)
        };

        let reloading =
            self.refresh_busy || (self.tab == InfoTab::Comments && self.comments_loading);
        let watch_later_button = Button::new("player-watch-later")
            .ghost()
            .accessibility_label(later_label.clone())
            .tooltip(later_label)
            .icon(later_icon)
            .loading(self.watch_later.busy)
            .on_click(cx.listener(|this, _, _, cx| this.toggle_watch_later(cx)));
        let reload_button = Button::new("player-reload")
            .ghost()
            .accessibility_label("重新加载")
            .tooltip("重新加载")
            .icon(IconName::RefreshCw)
            .loading(reloading)
            .on_click(cx.listener(|this, _, _, cx| this.reload(cx)));

        v_flex()
            .flex_shrink_0()
            .child(
                TabBar::new("player-info-tabs")
                    .underline()
                    .small()
                    .px_4()
                    .selected_index(self.tab.index())
                    .child(Tab::new().label("简介"))
                    .child({
                        let comment_tab = Tab::new().label("评论");
                        if self.comment_count > 0 {
                            comment_tab.suffix(div().text_xs().text_color(muted).child(count))
                        } else {
                            comment_tab
                        }
                    })
                    .child({
                        let queue_tab = Tab::new().label("播放列表");
                        if self.future_len() > 0 {
                            queue_tab.suffix(div().text_xs().text_color(muted).child(queued))
                        } else {
                            queue_tab
                        }
                    })
                    .on_click(cx.listener(|this, index, window, cx| {
                        this.select_tab(*index, window, cx)
                    }))
                    .suffix(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(watch_later_button)
                            .when(self.tab != InfoTab::Playlist, |this| {
                                this.child(reload_button)
                            }),
                    ),
            )
            .into_any_element()
    }
}
