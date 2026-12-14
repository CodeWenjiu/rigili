use std::{sync::Arc, time::Duration};

use gpui_kit::prelude::*;
use gpui_kit::*;
use image::RgbaImage;
use rigili_bilibili::ApiError;
use rigili_core::client;
use rigili_core::runtime::Tokio;
use rigili_playback::resolve_preview;
use rigili_player::{Player, VideoFrame, VideoSize};

const HOVER_DELAY: Duration = Duration::from_millis(400);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const PLAYER_IDLE_RETIRE: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub(crate) struct PreviewSource {
    bvid: SharedString,
    cid: Option<u64>,
}

impl PreviewSource {
    pub(crate) fn new(bvid: SharedString, cid: Option<u64>) -> Self {
        Self { bvid, cid }
    }
}

pub(crate) struct PreviewSurface {
    player: Option<Player>,
    frame: Option<Arc<RenderImage>>,
    generation: u64,
    poll: Option<Task<()>>,
    retire: Option<Task<()>>,
}

impl PreviewSurface {
    fn new() -> Self {
        Self {
            player: None,
            frame: None,
            generation: 0,
            poll: None,
            retire: None,
        }
    }

    fn show(&mut self, video: String, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        self.retire = None;
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, Some(window));
        }
        self.player
            .get_or_insert_with(|| {
                let player = Player::new_software(None);
                player.set_volume(0.0);
                player
            })
            .load(&video, None, None);

        let generation = self.generation;
        self.poll = Some(cx.spawn_in(window, async move |surface, cx| {
            loop {
                cx.background_executor().timer(FRAME_INTERVAL).await;
                let alive = surface
                    .update_in(cx, |surface, window, cx| {
                        if surface.generation != generation {
                            return false;
                        }
                        surface.pump(window, cx);
                        true
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        }));
        cx.notify();
    }

    fn clear(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.generation += 1;
        self.poll = None;
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, window);
        }
        if let Some(player) = &self.player {
            player.stop();
            let generation = self.generation;
            self.retire = Some(cx.spawn(async move |surface, cx| {
                cx.background_executor().timer(PLAYER_IDLE_RETIRE).await;
                let _ = surface.update(cx, |surface, cx| {
                    if surface.generation != generation {
                        return;
                    }
                    surface.drop_player(cx);
                });
            }));
        }
        cx.notify();
    }

    fn retire_now(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.generation += 1;
        self.poll = None;
        self.retire = None;
        if let Some(frame) = self.frame.take() {
            cx.drop_image(frame, window);
        }
        self.drop_player(cx);
        cx.notify();
    }

    fn drop_player(&mut self, cx: &mut Context<Self>) {
        if let Some(player) = self.player.take() {
            cx.background_spawn(async move {
                drop(player);
                rigili_core::memory::reclaim();
            })
            .detach();
        }
    }

    fn pump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(player) = &self.player else {
            return;
        };
        let Some(frame) = player.take_frame() else {
            return;
        };
        let Some(image) = render_image(frame) else {
            return;
        };

        if let Some(previous) = self.frame.replace(image) {
            let _ = window.drop_image(previous);
        }
        cx.notify();
    }
}

impl Render for PreviewSurface {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let player = self.player.clone();

        div()
            .absolute()
            .inset_0()
            .children(
                self.frame
                    .clone()
                    .map(|frame| img(frame).size_full().object_fit(ObjectFit::Cover)),
            )
            .child(
                canvas(
                    move |bounds, window, _| {
                        let Some(player) = &player else {
                            return;
                        };
                        let scale = window.scale_factor();
                        player.set_viewport(VideoSize::new(
                            (f32::from(bounds.size.width) * scale).round().max(0.) as u32,
                            (f32::from(bounds.size.height) * scale).round().max(0.) as u32,
                        ));
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
    }
}

#[derive(Default)]
struct PreviewController {
    pending: Option<SharedString>,
    active: Option<SharedString>,
    generation: u64,
    epoch: u64,
    task: Option<Task<()>>,
    surface: Option<Entity<PreviewSurface>>,
}

impl PreviewController {
    fn set_hovered(
        &mut self,
        card_id: SharedString,
        source: PreviewSource,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            if self.pending.as_ref() == Some(&card_id) || self.active.as_ref() == Some(&card_id) {
                return;
            }
            self.stop_current(Some(window), cx);
            self.pending = Some(card_id.clone());
            self.generation += 1;
            let generation = self.generation;
            self.task = Some(cx.spawn_in(window, async move |controller, cx| {
                cx.background_executor().timer(HOVER_DELAY).await;
                let _ = controller.update_in(cx, |this, window, cx| {
                    if this.generation == generation && this.pending.as_ref() == Some(&card_id) {
                        this.start(card_id, source, window, cx);
                    }
                });
            }));
        } else {
            self.stop_card(&card_id, Some(window), cx);
        }
    }

    fn stop_card(
        &mut self,
        card_id: &SharedString,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if self.pending.as_ref() == Some(card_id) || self.active.as_ref() == Some(card_id) {
            self.stop_current(window, cx);
        }
    }

    fn stop_all(&mut self, cx: &mut Context<Self>) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = None;
        let was_active = self.active.take().is_some();
        self.generation += 1;
        self.task = None;
        if let Some(surface) = &self.surface {
            surface.update(cx, |surface, cx| surface.retire_now(None, cx));
        }
        if was_active {
            cx.refresh_windows();
        }
    }

    fn stop_current(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.pending = None;
        let was_active = self.active.take().is_some();
        self.generation += 1;
        self.task = None;
        if let Some(surface) = &self.surface {
            surface.update(cx, |surface, cx| surface.clear(window, cx));
        }
        if was_active {
            cx.refresh_windows();
        }
    }

    fn start(
        &mut self,
        card_id: SharedString,
        source: PreviewSource,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.task = None;
        let Ok(client) = client::get(cx) else {
            return;
        };
        let generation = self.generation;
        let epoch = self.epoch;
        let bvid = source.bvid.to_string();
        let cid = source.cid;
        let request = Tokio::spawn(cx, async move { resolve_preview(client, bvid, cid).await });

        self.task = Some(cx.spawn_in(window, async move |controller, cx| {
            let result = request.await;
            let _ = controller.update_in(cx, |this, window, cx| {
                if this.generation == generation
                    && this.epoch == epoch
                    && this.pending.as_ref() == Some(&card_id)
                {
                    this.finish(card_id, result, window, cx);
                }
            });
        }));
    }

    fn finish(
        &mut self,
        card_id: SharedString,
        result: Result<Result<String, ApiError>, tokio::task::JoinError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.task = None;
        let Ok(Ok(video)) = result else {
            self.pending = None;
            return;
        };
        let surface = self
            .surface
            .get_or_insert_with(|| cx.new(|_| PreviewSurface::new()))
            .clone();
        surface.update(cx, |surface, cx| surface.show(video, window, cx));
        self.active = Some(card_id);
        cx.refresh_windows();
    }
}

struct PreviewState {
    controller: Entity<PreviewController>,
}

impl Global for PreviewState {}

pub(crate) fn init(cx: &mut App) {
    if cx.has_global::<PreviewState>() {
        return;
    }
    let controller = cx.new(|_| PreviewController::default());
    cx.set_global(PreviewState { controller });
}

pub(crate) fn set_hovered(
    card_id: SharedString,
    source: PreviewSource,
    hovered: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(controller) = cx
        .try_global::<PreviewState>()
        .map(|state| state.controller.clone())
    else {
        return;
    };
    controller.update(cx, |controller, cx| {
        controller.set_hovered(card_id, source, hovered, window, cx);
    });
}

pub(crate) fn stop_card(card_id: &SharedString, window: &mut Window, cx: &mut App) {
    let Some(controller) = cx
        .try_global::<PreviewState>()
        .map(|state| state.controller.clone())
    else {
        return;
    };
    controller.update(cx, |controller, cx| {
        controller.stop_card(card_id, Some(window), cx);
    });
}

pub(crate) fn surface_for(card_id: &SharedString, cx: &App) -> Option<Entity<PreviewSurface>> {
    let controller = cx.try_global::<PreviewState>()?.controller.read(cx);
    (controller.active.as_ref() == Some(card_id))
        .then(|| controller.surface.clone())
        .flatten()
}

pub(crate) fn stop_all(cx: &mut App) {
    let Some(controller) = cx
        .try_global::<PreviewState>()
        .map(|state| state.controller.clone())
    else {
        return;
    };
    controller.update(cx, |controller, cx| controller.stop_all(cx));
}

fn render_image(frame: VideoFrame) -> Option<Arc<RenderImage>> {
    let buffer = RgbaImage::from_raw(frame.width, frame.height, frame.data)?;
    Some(Arc::new(RenderImage::new([image::Frame::new(buffer)])))
}
