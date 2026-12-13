use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use gpui_kit::http_client::{AsyncBody, HttpClient, Url, http};
use gpui_kit::prelude::*;
use gpui_kit::test::{TestEventExt as _, TestWindowExt};
use gpui_kit::{
    Bounds, Entity, InputEvent as _, MouseButton, Render, ScrollDelta, ScrollEvent, TestAppContext,
    Window, WindowBounds, WindowOptions, div, point, px, size,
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

struct CountingHttpClient {
    png: Arc<[u8]>,
    executor: gpui_kit::BackgroundExecutor,
    delay: Duration,
    counts: Arc<Mutex<HashMap<String, usize>>>,
}

impl CountingHttpClient {
    fn new(
        width: u32,
        height: u32,
        executor: gpui_kit::BackgroundExecutor,
        delay: Duration,
    ) -> (Self, Arc<Mutex<HashMap<String, usize>>>) {
        let mut bytes = Vec::new();
        image::RgbaImage::from_pixel(width, height, image::Rgba([24, 32, 48, 255]))
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode fixture png");
        let counts = Arc::new(Mutex::new(HashMap::new()));
        (
            Self {
                png: Arc::from(bytes),
                executor,
                delay,
                counts: Arc::clone(&counts),
            },
            counts,
        )
    }
}

impl HttpClient for CountingHttpClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        None
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        request: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, anyhow::Result<http::Response<AsyncBody>>> {
        let uri = request.uri().to_string();
        let png = Arc::clone(&self.png);
        let counts = Arc::clone(&self.counts);
        let executor = self.executor.clone();
        let delay = self.delay;
        Box::pin(async move {
            *counts.lock().unwrap().entry(uri).or_insert(0) += 1;
            if !delay.is_zero() {
                executor.timer(delay).await;
            }
            let response = http::Response::builder()
                .status(200)
                .header(http::header::CONTENT_TYPE, "image/png")
                .body(AsyncBody::from(png.to_vec()))?;
            Ok(response)
        })
    }
}

struct CachedHome {
    home: Entity<HomeView>,
}

impl Render for CachedHome {
    fn render(&mut self, _: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .image_cache(rigili_core::image_cache::get(cx))
            .child(self.home.clone())
    }
}

#[gpui_kit::test]
fn scroll_up_does_not_thrash_visible_thumbnails(cx: &mut TestAppContext) {
    cx.update(gpui_kit::init);
    cx.update(rigili_core::image_cache::init);
    let executor = cx.update(|cx| cx.background_executor().clone());
    let (client, counts) = CountingHttpClient::new(480, 270, executor, Duration::from_millis(200));
    cx.update(|cx| cx.set_http_client(Arc::new(client)));
    cx.update(|cx| rigili_core::login::set_user(None, cx));
    cx.update(crate::shared::media::watch_later::init);

    let items: Vec<HomeItem> = (1..=600)
        .map(|cid| {
            HomeItem::Video(VideoCard::from(RecommendVideo {
                cid,
                bvid: format!("BV{cid:010}"),
                title: format!("第 {cid} 集：测试缩略图缓存"),
                pic: format!("https://i0.hdslb.com/bfs/archive/fixture-{cid}.jpg"),
                duration: 615,
                owner: Owner {
                    mid: cid,
                    name: format!("UP {cid}"),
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
        .collect();

    let (handle, root) = cx
        .update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Default::default(),
                        size(px(1200.), px(800.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let home = cx.new(|cx| {
                        let mut home = HomeView::empty(cx.focus_handle(), window, cx);
                        home.state_mut(HomeTab::Recommend).items = items;
                        home
                    });
                    cx.new(|_| CachedHome { home })
                },
            )
        })
        .expect("open home");

    let home = cx.update(|cx| root.read(cx).home.clone());
    // Draw without window.refresh() so gpui-fast scroll layers stay active.
    for _ in 0..20 {
        let _ = cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx));
        cx.background_executor
            .advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
    }

    let position = point(px(300.), px(200.));
    let _ = cx.update_window(handle, |_, window, cx| {
        window.pointer_move(position, None, cx);
    });

    for _ in 0..80 {
        let _ = cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(px(0.), px(-40.))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        cx.background_executor
            .advance_clock(Duration::from_millis(25));
        cx.run_until_parked();
    }
    for _ in 0..80 {
        let _ = cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx));
        cx.background_executor
            .advance_clock(Duration::from_millis(25));
        cx.run_until_parked();
    }

    for _ in 0..55 {
        let _ = cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(px(0.), px(40.))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        cx.background_executor
            .advance_clock(Duration::from_millis(16));
        cx.run_until_parked();
    }

    counts.lock().unwrap().clear();

    let mut dropped_visible = 0usize;
    let mut prev_ready: HashMap<usize, bool> = HashMap::new();
    for _ in 0..160 {
        let _ = cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx));
        cx.background_executor
            .advance_clock(Duration::from_millis(16));
        cx.run_until_parked();
        cx.update(|cx| {
            let cache = rigili_core::image_cache::get(cx);
            let cache = cache.read(cx);
            for cid in 31..=55 {
                let url = rigili_bilibili::thumbnail(
                    &format!("https://i0.hdslb.com/bfs/archive/fixture-{cid}.jpg"),
                    448,
                );
                let is_ready = cache.get(&url).is_some();
                if prev_ready.get(&cid).copied() == Some(true) && !is_ready {
                    dropped_visible += 1;
                }
                prev_ready.insert(cid, is_ready);
            }
        });
    }

    let first_max = counts.lock().unwrap().values().copied().max().unwrap_or(0);
    assert_eq!(dropped_visible, 0, "ready visible cards must not be evicted");
    assert!(first_max <= 1, "first scroll-up stop thrashed: max={first_max}");
    let ready_first = (31..=55)
        .filter(|cid| prev_ready.get(cid).copied() == Some(true))
        .count();
    assert_eq!(ready_first, 25, "all visible cards must finish loading");

    counts.lock().unwrap().clear();
    for _ in 0..18 {
        let _ = cx.update_window(handle, |_, window, cx| {
            window.dispatch_event(
                ScrollEvent {
                    position,
                    delta: ScrollDelta::Pixels(point(px(0.), px(40.))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
            window.draw(cx).clear(cx);
        });
        cx.background_executor
            .advance_clock(Duration::from_millis(16));
        cx.run_until_parked();
    }
    for _ in 0..160 {
        let _ = cx.update_window(handle, |_, window, cx| window.draw(cx).clear(cx));
        cx.background_executor
            .advance_clock(Duration::from_millis(16));
        cx.run_until_parked();
    }

    let second_y = cx.update(|cx| home.read(cx).state(HomeTab::Recommend).scroll.offset().y);
    let first_row = ((-second_y.as_f32()) / 224.).floor().max(0.) as usize;
    let ready_second: usize = cx.update(|cx| {
        let cache = rigili_core::image_cache::get(cx);
        let cache = cache.read(cx);
        let start = first_row * 5 + 1;
        (start..start + 20)
            .filter(|cid| {
                let url = rigili_bilibili::thumbnail(
                    &format!("https://i0.hdslb.com/bfs/archive/fixture-{cid}.jpg"),
                    448,
                );
                cache.get(&url).is_some()
            })
            .count()
    });
    let second_max = counts.lock().unwrap().values().copied().max().unwrap_or(0);
    assert_eq!(
        ready_second, 20,
        "previously overscanned rows must render and load when scrolled into view"
    );
    assert!(
        second_max <= 1,
        "second scroll-up stop thrashed: max={second_max}"
    );
}
