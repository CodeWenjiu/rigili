use gpui_kit::component::button::*;
use gpui_kit::component::scroll::Scrollbar;
#[cfg(test)]
use gpui_kit::component::scroll::ScrollbarHandle;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::*;
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::shared::ui::scroll;

use super::paging::Paged;

pub(crate) const LIST_FOOTER_HEIGHT: Pixels = px(56.);
pub(crate) const LIST_OVERDRAW: Pixels = px(360.);
const PAGE_GUTTER_REMS: f32 = 1.5;

#[derive(Clone)]
pub(crate) struct PagedList {
    state: ListState,
    motion: scroll::Motion,
}

impl PagedList {
    pub(crate) fn new(overdraw: Pixels) -> Self {
        Self {
            state: ListState::new(0, ListAlignment::Top, overdraw),
            motion: scroll::Motion::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn offset(&self) -> Point<Pixels> {
        self.state.offset()
    }

    pub(crate) fn set_scroll_handler(
        &self,
        handler: impl FnMut(&ListScrollEvent, &mut Window, &mut App) + 'static,
    ) {
        self.state.set_scroll_handler(handler);
    }

    pub(crate) fn scroll_to(&self, offset: ListOffset) {
        self.motion.stop();
        self.state.scroll_to(offset);
    }

    pub(crate) fn scroll_to_item(&self, index: usize, strategy: ScrollStrategy) {
        if matches!(strategy, ScrollStrategy::Top) {
            self.scroll_to(ListOffset {
                item_ix: index,
                offset_in_item: px(0.),
            });
        } else {
            self.reveal_item(index);
        }
    }

    pub(crate) fn reveal_item(&self, index: usize) {
        self.motion.stop();
        rigili_core::scroll::reveal_list_item(&self.state, index, gpui_kit::Edges::default());
    }

    pub(crate) fn render<V, R, T>(
        &self,
        cx: &mut Context<V>,
        window: &Window,
        item_count: usize,
        gap: Pixels,
        tracker: Option<T>,
        render_item: R,
    ) -> AnyElement
    where
        V: Render + 'static,
        R: Fn(&mut V, usize, &mut Window, &mut Context<V>) -> AnyElement + 'static,
        T: Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + 'static,
    {
        let state = self.state.clone();
        let current = state.item_count();
        if current < item_count {
            state.splice(current..current, item_count - current);
        } else if current > item_count {
            state.splice(0..current, item_count);
        }

        let gutter = page_gutter(window);
        let weak = cx.entity().downgrade();
        let render = {
            let weak = weak.clone();
            move |index: usize, window: &mut Window, cx: &mut App| {
                weak.update(cx, |this, cx| {
                    div()
                        .w_full()
                        .pb(gap)
                        .child(render_item(this, index, window, cx))
                        .into_any_element()
                })
                .unwrap_or_else(|_| div().into_any_element())
            }
        };
        let motion = self.motion.clone();
        let listener = scroll::wheel_listener(motion.clone(), state.clone(), weak);
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .mr(px(-gutter.as_f32()))
            .pr(gutter)
            .overflow_hidden()
            .on_scroll(listener)
            .on_mouse_down(MouseButton::Left, scroll::cancel_listener(motion))
            .when_some(tracker, |this, tracker| {
                this.on_children_prepainted(tracker)
            })
            .child(list(state.clone(), render).size_full())
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(Scrollbar::vertical(&state).viewport_from_layout())
                    .into_any_element(),
            )
            .into_any_element()
    }
}

fn page_gutter(window: &Window) -> Pixels {
    rems(PAGE_GUTTER_REMS).to_pixels(window.rem_size())
}

pub(crate) fn list_footer(
    retry_id: impl Into<ElementId>,
    more_error: Option<String>,
    muted: Hsla,
    danger: Hsla,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let content = if let Some(error) = more_error {
        h_flex()
            .items_center()
            .gap_3()
            .child(div().text_sm().text_color(danger).child(error))
            .child(
                Button::new(retry_id)
                    .small()
                    .label("重试")
                    .on_click(on_retry),
            )
            .into_any_element()
    } else {
        h_flex()
            .items_center()
            .gap_2()
            .child(Spinner::new().small())
            .child(div().text_sm().text_color(muted).child("正在加载…"))
            .into_any_element()
    };

    h_flex()
        .h(LIST_FOOTER_HEIGHT)
        .items_center()
        .justify_center()
        .child(content)
        .into_any_element()
}

pub(crate) fn paged_footer<V, T, M>(
    state: &Paged<T, M>,
    retry_id: impl Into<ElementId>,
    cx: &mut Context<V>,
    retry: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> AnyElement
where
    V: 'static,
{
    let theme = cx.theme();
    list_footer(
        retry_id,
        state.more_error.clone(),
        theme.muted_foreground,
        theme.danger,
        cx.listener(move |this, _, _, cx| retry(this, cx)),
    )
}

pub(crate) trait ListWidth: 'static {
    fn list_width(&self) -> Pixels;
    fn set_list_width(&mut self, width: Pixels);
}

pub(crate) fn track_children_width<T: ListWidth>(
    known_width: Pixels,
    weak: WeakEntity<T>,
) -> impl Fn(Vec<Bounds<Pixels>>, &mut Window, &mut App) + 'static {
    move |bounds, window, cx| {
        let Some(width) = bounds.first().map(|bounds| bounds.size.width) else {
            return;
        };
        update_list_width(&weak, known_width, width, window, cx);
    }
}

pub(crate) fn track_element_width<T: ListWidth>(
    known_width: Pixels,
    weak: WeakEntity<T>,
) -> impl Fn(Bounds<Pixels>, &mut Window, &mut App) + 'static {
    move |bounds, window, cx| {
        update_list_width(&weak, known_width, bounds.size.width, window, cx);
    }
}

fn update_list_width<T: ListWidth>(
    weak: &WeakEntity<T>,
    known_width: Pixels,
    width: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    if width == known_width {
        return;
    }
    let weak = weak.clone();
    // Notifying during prepaint does not schedule another frame.
    window.defer(cx, move |_, cx| {
        let _ = weak.update(cx, |this, cx| {
            if this.list_width() != width {
                this.set_list_width(width);
                cx.notify();
            }
        });
    });
}


#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui_kit::component::v_flex;
    use gpui_kit::prelude::*;
    use gpui_kit::test::{TestEventExt as _, TestWindowExt};
    use gpui_kit::{
        App, Bounds, Context, InputEvent as _, IntoElement, ListOffset, Pixels, Render, ScrollDelta,
        ScrollEvent, TestAppContext, Window, div, point, px,
    };

    use super::PagedList;
    use crate::shared::test_support::{frames, open};

    struct Fixture {
        list: PagedList,
    }

    impl Render for Fixture {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            v_flex().size_full().child(self.list.render(
                cx,
                window,
                100,
                px(0.),
                None::<fn(Vec<Bounds<Pixels>>, &mut Window, &mut App)>,
                |_, _, _, _| div().h(px(40.)).into_any_element(),
            ))
        }
    }

    fn wheel(window: &mut Window, cx: &mut App) {
        window.pointer_move(point(px(300.), px(200.)), None, cx);
        for _ in 0..2 {
            window.dispatch_event(
                ScrollEvent {
                    position: point(px(300.), px(200.)),
                    delta: ScrollDelta::Lines(point(0., -3.)),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
        }
    }

    fn precise(window: &mut Window, cx: &mut App) {
        window.dispatch_event(
            ScrollEvent {
                position: point(px(300.), px(200.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-6.))),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    }

    #[gpui_kit::test]
    fn virtual_list_wheel_scrolls_smoothly_and_stops(cx: &mut TestAppContext) {
        let (window, view) = open(cx, |_| Fixture {
            list: PagedList::new(px(1200.)),
        });
        let mut line = px(0.);

        let _ = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            line = window.line_height();
            wheel(window, cx);
        });

        let target = px(-6. * line.as_f32());
        let immediate = cx.update(|cx| view.read(cx).list.offset().y);
        assert!(
            immediate > target * 0.5,
            "the notch should not jump to the target: {immediate:?}"
        );

        frames(cx, window, 30);

        let settled = cx.update(|cx| view.read(cx).list.offset().y);
        assert!(
            (settled - target).abs() <= line,
            "the wheel should settle within a row of the target: {settled:?} vs {target:?}"
        );

        frames(cx, window, 30);
        assert_eq!(
            cx.update(|cx| view.read(cx).list.offset().y),
            settled,
            "mouse-wheel notches must not coast"
        );
    }

    #[gpui_kit::test]
    fn virtual_list_precise_scroll_coasts(cx: &mut TestAppContext) {
        let (window, view) = open(cx, |_| Fixture {
            list: PagedList::new(px(1200.)),
        });

        let _ = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.pointer_move(point(px(300.), px(200.)), None, cx);
        });
        for _ in 0..4 {
            let _ = cx.update_window(window, |_, window, cx| {
                precise(window, cx);
            });
            cx.background_executor
                .advance_clock(Duration::from_millis(8));
        }
        let after_gesture = cx.update(|cx| view.read(cx).list.offset().y);
        assert!(
            after_gesture < px(0.),
            "the gesture should scroll: {after_gesture:?}"
        );

        frames(cx, window, 30);

        let after_coast = cx.update(|cx| view.read(cx).list.offset().y);
        assert!(
            after_coast < after_gesture,
            "momentum should keep scrolling: {after_gesture:?} -> {after_coast:?}"
        );
    }

    #[gpui_kit::test]
    fn reveal_item_does_not_scroll_up_when_row_is_already_visible(cx: &mut TestAppContext) {
        let (window, view) = open(cx, |_| Fixture {
            list: PagedList::new(px(400.)),
        });
        frames(cx, window, 2);

        // Scroll so row 5 is partially clipped at the top (40px rows inside the viewport).
        // Moving focus up to a lower row that is already fully visible must not scroll the list;
        // GPUI's `scroll_to_reveal_item` previously scrolled up when `start_ix == scroll_top.item_ix`
        // with a smaller `offset_in_item`.
        cx.update(|cx| {
            view.read(cx).list.scroll_to(ListOffset {
                item_ix: 5,
                offset_in_item: px(30.),
            });
        });
        frames(cx, window, 2);

        let before = cx.update(|cx| view.read(cx).list.offset().y);
        let visible_row = cx.update(|cx| {
            let state = &view.read(cx).list.state;
            let viewport = state.viewport_bounds();
            // Pick the lowest row whose bottom sits strictly above the viewport bottom
            // (the exact target of pressing `k` from the bottom visible row).
            (6..30)
                .rev()
                .find(|&ix| {
                    state.bounds_for_item(ix).is_some_and(|row| {
                        row.top() >= viewport.top() && row.bottom() <= viewport.bottom() - px(10.)
                    })
                })
                .expect("a fully visible row above the bottom edge")
        });

        cx.update(|cx| view.read(cx).list.reveal_item(visible_row));
        frames(cx, window, 2);
        let after = cx.update(|cx| view.read(cx).list.offset().y);
        assert_eq!(
            after, before,
            "revealing already-visible row {visible_row} must not scroll (before {before:?}, after {after:?})"
        );

        // Revealing the partially clipped top row 5 must scroll up to uncover its top edge.
        cx.update(|cx| view.read(cx).list.reveal_item(5));
        frames(cx, window, 2);
        let uncovered = cx.update(|cx| view.read(cx).list.offset().y);
        assert!(
            uncovered > before,
            "revealing clipped top row 5 must scroll up (before {before:?}, after {uncovered:?})"
        );
    }
}
