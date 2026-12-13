use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use gpui_kit::prelude::*;
use gpui_kit::test::{TestEventExt as _, TestWindowExt};
use gpui_kit::{
    Bounds, InputEvent as _, MouseButton, ScrollDelta, ScrollEvent, TestAppContext, WindowBounds,
    WindowOptions, point, px, size,
};
use rigili_bilibili::{Owner, RecommendVideo, Stat};

use super::{CardNav, HomeItem, HomeTab, HomeView, VideoCard};

fn recommendations() -> Vec<HomeItem> {
    (1..=360)
        .map(|cid| {
            HomeItem::Video(VideoCard::from(RecommendVideo {
                cid,
                bvid: format!("BV{cid:010}"),
                title: format!("第 {cid} 集：从城市出发，沿着山谷寻找秋天的第一片红叶"),
                pic: format!("fixture-{cid}.jpg"),
                duration: 615,
                owner: Owner {
                    mid: cid,
                    name: format!("旅行记录 {cid}"),
                    ..Default::default()
                },
                stat: Stat {
                    view: 123456,
                    danmaku: 789,
                    ..Default::default()
                },
                ..Default::default()
            }))
        })
        .collect()
}

#[gpui_kit::test]
fn home_multicolumn_scroll(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(rigili_core::image_cache::init);
    cx.update(|cx| rigili_core::login::set_user(None, cx));
    cx.update(crate::shared::media::watch_later::init);
    let (handle, home) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1440.), px(900.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        let mut home = HomeView::empty(cx.focus_handle(), window, cx);
                        home.state_mut(HomeTab::Recommend).items = recommendations();
                        home
                    })
                },
            )
        })
        .expect("open home");
    let opened = Rc::new(RefCell::new(Vec::new()));
    let events = opened.clone();
    let authors = Rc::new(RefCell::new(Vec::new()));
    let author_events = authors.clone();
    let _author_subscription = cx.update(|cx| {
        cx.subscribe(&home, move |_, event: &rigili_core::OpenSpace, _| {
            author_events.borrow_mut().push(event.mid);
        })
    });
    let _subscription = cx.update(|cx| {
        cx.subscribe(&home, move |_, event: &rigili_core::OpenVideo, _| {
            events.borrow_mut().push(event.bvid.clone());
        })
    });
    crate::shared::test_support::frames(cx, handle, 4);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let columns = home.read(cx).card_columns();
        assert!(columns >= 5, "columns={columns}");
        let scroll = home.read(cx).state(HomeTab::Recommend).scroll.clone();
        let position = point(px(300.), px(200.));
        window.pointer_move(position, None, cx);
        let rounds = if cfg!(debug_assertions) { 0 } else { 8 };
        for round in 0..=rounds {
            let start = Instant::now();
            let mut depth = px(0.);
            for delta in [-32., 32.] {
                for _ in 0..64 {
                    let before = scroll.offset().y;
                    window.dispatch_event(
                        ScrollEvent {
                            position,
                            delta: ScrollDelta::Pixels(point(px(0.), px(delta))),
                            ..Default::default()
                        }
                        .to_platform_input(),
                        cx,
                    );
                    window.render_frame(cx);
                    let after = scroll.offset().y;
                    assert!(
                        (after - before).as_f32() * delta > 0.,
                        "{before:?} -> {after:?}"
                    );
                }
                depth = depth.min(scroll.offset().y);
            }
            assert!(depth < px(-1800.));
            assert!(scroll.offset().y.abs() < px(1.));
            if round > 0 {
                eprintln!(
                    "columns={columns} depth={depth:?} us/frame={:.2}",
                    start.elapsed().as_secs_f64() * 1e6 / 128.
                );
            }
        }
        window.pointer_move(point(px(80.), px(80.)), None, cx);
        assert_eq!(home.read(cx).hovered.as_deref(), Some("BV0000000001"));
        let gap = point(px(250.), px(80.));
        window.pointer_move(gap, None, cx);
        assert!(home.read(cx).hovered.is_none());
        let title = point(px(300.), px(170.));
        window.pointer_move(title, None, cx);
        assert_eq!(home.read(cx).hovered.as_deref(), Some("BV0000000002"));
        let author = point(px(300.), px(215.));
        window.pointer_move(author, None, cx);
        window.pointer_down(author, MouseButton::Left, cx);
        window.pointer_up(author, MouseButton::Left, cx);
        let cover = point(px(300.), px(80.));
        window.pointer_move(cover, None, cx);
        window.render_frame(cx);
        assert_eq!(home.read(cx).hovered.as_deref(), Some("BV0000000002"));
        window.pointer_down(cover, MouseButton::Left, cx);
        window.pointer_up(cover, MouseButton::Left, cx);

        window.pointer_down(cover, MouseButton::Left, cx);
        home.update(cx, |home, _| {
            let state = home.state_mut(HomeTab::Recommend);
            state.reset(0);
            state.items = recommendations();
            state.items.swap(0, 1);
            state.loading = false;
        });
        // Dispatch before the next draw so the old row still owns the click.
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: MouseButton::Left,
                position: cover,
                modifiers: window.modifiers(),
                click_count: 1,
            }
            .to_platform_input(),
            cx,
        );
    })
    .expect("draw home");
    assert_eq!(*opened.borrow(), ["BV0000000002"]);
    assert_eq!(*authors.borrow(), [2]);
}
