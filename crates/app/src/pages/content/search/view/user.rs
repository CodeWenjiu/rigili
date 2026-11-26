use gpui_kit::assets::IconName;
use gpui_kit::component::button::*;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;
use rigili_core::OpenSpace;

use super::cards::{preview_card, user_block_height};
use super::items::UserItem;
use super::{HeaderFocus, SearchView};
use crate::shared::browse::grid::{
    CardGrid, CardStyle, VideoCards, selection_outline,
};

impl SearchView {
    pub(super) fn render_user_block(
        &self,
        user: &UserItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let style = CardStyle::new(cx);
        let width = self.user_content_width();
        let columns = VideoCards::columns(width);
        let card_width = VideoCards::card_width(width, columns, 1.);
        let mid = user.mid;
        let name = user.name.clone();
        let follow = self.follows.get(&mid).copied().unwrap_or_default();
        let active = self.cards.active(window);
        let owner_selected = self.header_focus == Some(HeaderFocus::Owner);

        v_flex()
            .relative()
            .w_full()
            .h(user_block_height(width))
            .overflow_hidden()
            .p_4()
            .gap_4()
            .rounded(style.radius())
            .border_1()
            .border_color(style.border())
            .child(
                rigili_core::user::UserRow::new(user.face.clone(), user.name.clone())
                    .key(mid)
                    .avatar_size(px(64.))
                    .name_size(px(18.))
                    .level(user.level)
                    .open(Some(std::rc::Rc::new({
                        let weak = cx.entity().downgrade();
                        let name = name.clone();
                        move |_: &mut Window, cx: &mut App| {
                            let _ = weak.update(cx, |_, cx| {
                                cx.emit(OpenSpace {
                                    mid,
                                    name: name.clone(),
                                });
                            });
                        }
                    })))
                    .meta(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .min_w_0()
                            .text_xs()
                            .text_color(style.muted())
                            .child(format!("粉丝: {}", user.fans))
                            .child("·")
                            .child(format!("视频: {}", user.videos))
                            .child(div().ml_2().truncate().child(user.description.clone())),
                    )
                    .trailing(
                        Button::new(("search-user-follow", mid))
                            .small()
                            .min_w(px(84.))
                            .when(follow.followed, |button| {
                                button.secondary().icon(IconName::Check)
                            })
                            .when(!follow.followed, |button| {
                                button.primary().icon(IconName::Plus)
                            })
                            .label(if follow.followed {
                                "已关注"
                            } else {
                                "关注"
                            })
                            .loading(follow.toggling)
                            .disabled(follow.toggling || follow.status_loading)
                            .tooltip(if follow.followed {
                                "取消关注"
                            } else {
                                "关注 TA"
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_follow(mid, window, cx)
                            })),
                    )
                    .render(cx),
            )
            .child(
                h_flex()
                    .gap(VideoCards::GAP)
                    .children(user.preview.iter().take(columns).enumerate().map(
                        |(index, video)| {
                            let open = video.open();
                            let on_open = cx.listener(move |_, event: &ClickEvent, _, cx| {
                                let mut open = open.clone();
                                open.new_tab = rigili_core::opens_new_tab(event);
                                cx.emit(open);
                            });
                            preview_card(
                                video,
                                style,
                                card_width,
                                self.preview_view(window, index),
                                window,
                                cx,
                                on_open,
                            )
                        },
                    )),
            )
            .child(
                h_flex().justify_center().child(
                    Button::new("search-user-videos")
                        .text()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(OpenSpace {
                                mid,
                                name: name.clone(),
                            });
                        }))
                        .child(
                            h_flex()
                                .items_center()
                                .gap_1()
                                .text_sm()
                                .text_color(style.primary())
                                .child("查看TA的所有稿件")
                                .child(Icon::new(IconName::ChevronRight).with_size(px(14.))),
                        ),
                ),
            )
            .when(owner_selected, |this| {
                this.child(selection_outline(style.primary(), style.radius(), active))
            })
            .into_any_element()
    }
}
