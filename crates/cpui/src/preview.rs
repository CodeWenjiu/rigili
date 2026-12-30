use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use cpui::{Bitmap, Ui};
use rigili_bilibili::{Client, Dash};
use rigili_player::{PlaybackPhase, Player, VideoFrame, VideoSize};
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::{Target, request::Job, source::default_cid};

const HOVER_DELAY: Duration = Duration::from_millis(400);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const MAX_WIDTH: u32 = 320;
const MAX_HEIGHT: u32 = MAX_WIDTH * 9 / 16;

// Keep the slot through the worker join, even when switching between history grids.
static SLOT: Semaphore = Semaphore::const_new(1);

struct Stream {
    url: String,
    permit: SemaphorePermit<'static>,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(crate) enum Slot {
    Item(usize),
    Upload { index: usize, video: u64 },
}

#[derive(Default)]
pub(crate) struct Preview {
    index: Option<Slot>,
    state: State,
}

#[derive(Default)]
enum State {
    #[default]
    Idle,
    Waiting(Instant),
    Loading(Job<Option<Stream>>),
    Playing {
        player: Player,
        permit: SemaphorePermit<'static>,
        next_frame: Instant,
        frame: Option<Bitmap>,
    },
}

impl Preview {
    pub(crate) fn hover(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        index: Slot,
        target: &Target,
        pixels: u32,
    ) {
        self.update(ui, index, pixels, Instant::now(), |ui| {
            let client = Arc::clone(client);
            let target = target.clone();
            Job::new(ui, async move { resolve(&client, &target).await })
        });
    }

    fn update(
        &mut self,
        ui: &mut Ui<'_>,
        index: Slot,
        pixels: u32,
        now: Instant,
        request: impl FnOnce(&Ui<'_>) -> Job<Option<Stream>>,
    ) {
        if self.index != Some(index) {
            if self.stop() {
                ui.request_repaint();
            }
            self.index = Some(index);
            self.state = State::Waiting(now + HOVER_DELAY);
        }
        match &mut self.state {
            State::Waiting(until) if now < *until => ui.request_repaint_after(*until - now),
            State::Waiting(_) => self.state = State::Loading(request(ui)),
            State::Loading(job) => {
                let Some(result) = job.poll() else {
                    return;
                };
                let Some(Stream { url, permit }) = result else {
                    self.state = State::Idle;
                    return;
                };
                let player = Player::new_software();
                player.set_muted(true);
                player.set_volume(0.0);
                player.set_viewport(viewport(pixels));
                player.load(&url, None, None);
                self.state = State::Playing {
                    player,
                    permit,
                    next_frame: now + FRAME_INTERVAL,
                    frame: None,
                };
                ui.request_repaint_after(FRAME_INTERVAL);
            }
            State::Playing { player, .. } => player.set_viewport(viewport(pixels)),
            State::Idle => {}
        }
    }

    pub(crate) fn frame(&mut self, ui: &mut Ui<'_>, index: Slot) -> Option<Bitmap> {
        if self.index != Some(index) {
            return None;
        }
        let State::Playing {
            player,
            next_frame,
            frame,
            ..
        } = &mut self.state
        else {
            return None;
        };
        let now = Instant::now();
        if now >= *next_frame {
            let status = player.status();
            if status.error.is_some()
                || matches!(status.phase, PlaybackPhase::Idle | PlaybackPhase::Ended)
            {
                self.retire();
                return None;
            }
            if let Some(bitmap) = player.take_frame().and_then(cover_bitmap) {
                *frame = Some(bitmap);
            }
            *next_frame = now + FRAME_INTERVAL;
        }
        ui.request_repaint_after(*next_frame - now);
        frame.clone()
    }

    pub(crate) fn stop(&mut self) -> bool {
        self.index = None;
        self.retire()
    }

    fn retire(&mut self) -> bool {
        let State::Playing {
            player,
            permit,
            frame,
            ..
        } = std::mem::take(&mut self.state)
        else {
            return false;
        };
        player.stop();
        tokio::task::spawn_blocking(move || {
            drop(player);
            drop(permit);
        });
        frame.is_some()
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn resolve(client: &Client, target: &Target) -> Option<Stream> {
    let (bvid, cid) = target.video_ids()?;
    let permit = SLOT.acquire().await.ok()?;
    let cid = if cid == 0 || matches!(target, Target::History { .. }) {
        default_cid(&client.view(bvid).await.ok()?, Some(cid), None)
    } else {
        cid
    };
    if cid == 0 {
        return None;
    }
    let play = client.playurl(bvid, cid).await.ok()?;
    let url = preview_url(play.dash.as_ref()?)?;
    Some(Stream { url, permit })
}

fn preview_url(dash: &Dash) -> Option<String> {
    let video = dash.preview_video()?;
    if video.width.max(video.height) > 960 || video.width.min(video.height) > 540 {
        return None;
    }
    crate::source::remote_url(&video.base_url)
}

fn viewport(pixels: u32) -> VideoSize {
    let width = pixels.clamp(16, MAX_WIDTH);
    VideoSize::new(width, width * 9 / 16)
}

fn cover_bitmap(frame: VideoFrame) -> Option<Bitmap> {
    let (w, h) = (frame.width, frame.height);
    if !(1..=MAX_WIDTH).contains(&w)
        || !(1..=MAX_HEIGHT).contains(&h)
        || frame.data.len() != (w * h * 4) as usize
    {
        return None;
    }
    crate::covers::widescreen_bitmap(Bitmap::from_rgba(w, h, frame.data)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn debounce_cancels_previous_work_and_does_not_retry_on_repaint() -> anyhow::Result<()> {
        struct Fixture {
            preview: Preview,
            index: usize,
            now: Instant,
            requests: usize,
            pending: Option<oneshot::Sender<()>>,
        }

        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.preview
                    .update(ui, Slot::Item(self.index), 224, self.now, |ui| {
                        self.requests += 1;
                        let (tx, rx) = oneshot::channel();
                        self.pending = Some(tx);
                        Job::new(ui, async move {
                            let _ = rx.await;
                            None
                        })
                    });
            }
        }

        let mut app = Fixture {
            preview: Preview::default(),
            index: 0,
            now: Instant::now(),
            requests: 0,
            pending: None,
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(128.0, 72.0, 1.0)?;
        ctx.frame(&mut target, &mut app);
        app.now += Duration::from_millis(399);
        app.index = 1;
        ctx.frame(&mut target, &mut app);
        app.now += Duration::from_millis(399);
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.requests, 0);
        app.now += Duration::from_millis(1);
        ctx.frame(&mut target, &mut app);
        app.now += HOVER_DELAY;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.requests, 1);

        let mut cancelled = app
            .pending
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing job"))?;
        app.index = 2;
        ctx.frame(&mut target, &mut app);
        tokio::time::timeout(Duration::from_secs(1), cancelled.closed()).await?;
        app.now += HOVER_DELAY;
        ctx.frame(&mut target, &mut app);
        assert_eq!(app.requests, 2);
        let failed = app
            .pending
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing job"))?;
        assert!(failed.send(()).is_ok());
        if let State::Loading(job) = &mut app.preview.state {
            job.wait().await;
        }
        ctx.frame(&mut target, &mut app);
        app.now += HOVER_DELAY;
        ctx.frame(&mut target, &mut app);
        assert!(matches!(app.preview.state, State::Idle));
        assert_eq!(app.requests, 2);
        app.preview.stop();
        ctx.frame(&mut target, &mut app);
        assert!(matches!(app.preview.state, State::Waiting(_)));

        Ok(())
    }

    #[tokio::test]
    #[ignore = "set RIGILI_TEST_VIDEO to a local video to exercise FFmpeg"]
    async fn local_preview_decodes_muted_and_returns_the_slot_on_exit() -> anyhow::Result<()> {
        struct Fixture {
            preview: Preview,
            file: String,
            decoded: bool,
        }
        impl cpui::App for Fixture {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.preview
                    .update(ui, Slot::Item(0), 224, Instant::now(), |ui| {
                        let url = self.file.clone();
                        Job::new(ui, async move {
                            Some(Stream {
                                url,
                                permit: SLOT.acquire().await.ok()?,
                            })
                        })
                    });
                self.decoded |= self.preview.frame(ui, Slot::Item(0)).is_some();
            }
        }
        let path = std::fs::canonicalize(std::env::var("RIGILI_TEST_VIDEO")?)?;
        anyhow::ensure!(path.is_file());
        let mut app = Fixture {
            preview: Preview::default(),
            file: path.to_string_lossy().into_owned(),
            decoded: false,
        };
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        let mut target = cpui::Offscreen::new(224., 126., 1.)?;
        tokio::time::timeout(Duration::from_secs(6), async {
            while !app.decoded {
                ctx.frame(&mut target, &mut app);
                tokio::time::sleep(Duration::from_millis(16)).await;
            }
        })
        .await?;
        let State::Playing { player, .. } = &app.preview.state else {
            anyhow::bail!("preview stopped")
        };
        assert!(player.status().muted);
        assert_eq!(SLOT.available_permits(), 0);
        assert!(app.preview.stop());
        let _permit = tokio::time::timeout(Duration::from_secs(3), SLOT.acquire()).await??;
        Ok(())
    }

    #[test]
    fn dash_prefers_low_resolution_avc_and_rejects_local_or_large_sources() -> anyhow::Result<()> {
        let mut dash: Dash = serde_json::from_value(json!({"video": [
            {"id":80, "width":1920, "height":1080, "bandwidth":1000, "codecid":7, "baseUrl":"https://cdn.invalid/hd"},
            {"id":16, "width":640, "height":360, "bandwidth":100, "codecid":12, "baseUrl":"https://cdn.invalid/hevc"},
            {"id":16, "width":640, "height":360, "bandwidth":200, "codecid":7, "baseUrl":"//cdn.invalid/avc"}
        ]}))?;
        assert_eq!(
            preview_url(&dash).as_deref(),
            Some("https://cdn.invalid/avc")
        );
        dash.video[2].base_url = "file:///tmp/local".into();
        assert!(preview_url(&dash).is_none());
        dash.video.truncate(1);
        assert!(preview_url(&dash).is_none());
        dash.video.clear();
        assert!(preview_url(&dash).is_none());
        Ok(())
    }

    #[test]
    fn widescreen_preview_shares_pixels_with_the_player() -> anyhow::Result<()> {
        let frame = VideoFrame {
            width: 320,
            height: 180,
            data: vec![0; 320 * 180 * 4].into(),
        };
        let bitmap = cover_bitmap(frame.clone()).ok_or_else(|| anyhow::anyhow!("invalid frame"))?;
        assert!(std::ptr::eq(bitmap.rgba(), frame.data.as_ref()));
        Ok(())
    }

    #[test]
    fn bounds_readback_and_center_crops_rgba_without_stretching() -> anyhow::Result<()> {
        assert_eq!(viewport(224), VideoSize::new(224, 126));
        assert_eq!(viewport(u32::MAX), VideoSize::new(320, 180));
        let frame = VideoFrame {
            width: 6,
            height: 2,
            data: (0..12).flat_map(|i| [i, 1, 2, 255]).collect(),
        };
        let bitmap = cover_bitmap(frame).ok_or_else(|| anyhow::anyhow!("invalid fixture"))?;
        assert_eq!(bitmap.size(), (4, 2));
        assert_eq!(&bitmap.rgba()[..4], &[1, 1, 2, 255]);
        assert_eq!(&bitmap.rgba()[16..20], &[7, 1, 2, 255]);
        for (width, height) in [(0, 0), (321, 1), (1, 181), (u32::MAX, u32::MAX)] {
            assert!(
                cover_bitmap(VideoFrame {
                    width,
                    height,
                    data: Arc::from([])
                })
                .is_none()
            );
        }
        Ok(())
    }
}
