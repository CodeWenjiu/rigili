use std::{
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use cpui::Ui;
use rigili_bilibili::Client;
use rigili_player::{PlaybackPhase, PlayerStatus};

use super::{Playback, cdn, reopen_tracks};
use crate::{
    request::Load,
    source::{CdnTrack, Source},
};

const REFRESH_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(3)];
const STABLE_PLAYBACK: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct Recovery {
    retry_after: Option<Instant>,
    refresh: Option<Refresh>,
    attempts: usize,
    playing_since: Option<Instant>,
}

struct Refresh {
    stream_id: u64,
    after: Instant,
    load: Load<Box<Source>>,
}

impl Recovery {
    pub(super) fn message(&self, now: Instant) -> &'static str {
        if self.refresh.is_some() {
            "正在更新播放地址…"
        } else if self.retry_after.is_some_and(|until| until > now) {
            "正在重新连接…"
        } else {
            "播放失败，请重试或切换清晰度"
        }
    }

    fn observe(&mut self, status: &PlayerStatus, now: Instant) {
        if status.error.is_none()
            || self
                .refresh
                .as_ref()
                .is_some_and(|request| request.stream_id != status.stream_id)
        {
            self.refresh = None;
        }
        if status.phase != PlaybackPhase::Playing || status.paused || status.error.is_some() {
            self.playing_since = None;
        } else if self.attempts > 0
            && now.duration_since(*self.playing_since.get_or_insert(now)) >= STABLE_PLAYBACK
        {
            *self = Self::default();
        }
    }

    fn refresh(
        &mut self,
        ui: &mut Ui<'_>,
        client: &Arc<Client>,
        source: &Source,
        stream_id: u64,
        now: Instant,
    ) -> Poll<Option<Box<Source>>> {
        if let Some(request) = &mut self.refresh {
            if let Some(left) = request.after.checked_duration_since(now)
                && !left.is_zero()
            {
                ui.request_repaint_after(left);
                return Poll::Pending;
            }
            if matches!(request.load, Load::Idle) {
                let Some(target) = source.playback_request() else {
                    self.refresh = None;
                    return Poll::Ready(None);
                };
                request.load.load(ui, client, |client| async move {
                    target.fetch(&client).await.map(Box::new)
                });
            } else {
                request.load.poll();
            }
            if request.load.is_pending() {
                return Poll::Pending;
            }
            let result = std::mem::take(&mut request.load);
            self.refresh = None;
            match result {
                Load::Ready(fresh) => return Poll::Ready(Some(fresh)),
                Load::Failed(error) if error.is_transient() => {}
                _ => {
                    self.attempts = REFRESH_DELAYS.len();
                    return Poll::Ready(None);
                }
            }
        }
        let Some(&delay) = REFRESH_DELAYS.get(self.attempts) else {
            return Poll::Ready(None);
        };
        self.attempts += 1;
        self.refresh = Some(Refresh {
            stream_id,
            after: now + delay,
            load: Load::Idle,
        });
        ui.request_repaint_after(delay);
        Poll::Pending
    }
}

impl Playback {
    pub(super) fn recover(&mut self, ui: &mut Ui<'_>, client: &Arc<Client>) {
        let (Some(player), Some(source)) = (&self.engine, &mut self.source) else {
            return;
        };
        let status = player.status();
        let now = Instant::now();
        self.recovery.observe(&status, now);
        let Some(failed) =
            cdn::failed_track(&status, source.live.is_some(), self.quality, self.audio)
        else {
            return;
        };
        if let Some(left) = self
            .recovery
            .retry_after
            .and_then(|at| at.checked_duration_since(now))
        {
            ui.request_repaint_after(left);
            return;
        }
        let mut refreshed = None;
        if status.network_error
            && source
                .cdn(failed)
                .is_some_and(|routes| !routes.has_backup())
        {
            match self
                .recovery
                .refresh(ui, client, source, status.stream_id, now)
            {
                Poll::Pending => return,
                Poll::Ready(Some(fresh)) => {
                    refreshed = source.replace_streams(*fresh, self.quality, self.audio);
                    if refreshed.is_none() {
                        self.recovery.attempts = REFRESH_DELAYS.len();
                    }
                }
                Poll::Ready(None) => {}
            }
        }
        if let Some((video, audio)) = refreshed {
            self.quality = video;
            self.audio = audio;
        } else {
            match failed {
                CdnTrack::Audio(index) => {
                    let Some(audio) = source.retry_audio(index) else {
                        return;
                    };
                    self.audio = audio;
                }
                CdnTrack::Video(index) => {
                    let Some(quality) = source.retry_video(index) else {
                        return;
                    };
                    self.quality = quality;
                }
            }
        }
        if source.live.is_some() {
            self.timed.restart_live_clock();
        }
        // Audio errors also release the video session, so replace_audio alone cannot recover.
        reopen_tracks(player, source, self.quality, self.audio, &status);
        self.recovery.retry_after = Some(now + Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{player::tests::offline_player, request::Job};
    use rigili_bilibili::ApiError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct Fixture {
        playback: Playback,
        client: Arc<Client>,
    }

    impl cpui::App for Fixture {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.playback.recover(ui, &self.client);
        }
    }

    #[tokio::test]
    async fn a_rejected_stream_gets_a_fresh_address_at_the_paused_position() -> anyhow::Result<()> {
        let desktop = offline_player()?;
        let mut app = Fixture {
            playback: desktop.playback,
            client: desktop.client,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let expired = format!("http://{}/old", listener.local_addr()?);
        let fresh = format!("http://{}/new", listener.local_addr()?);
        app.playback.source = Some(Source::single_route_fixture(&expired));
        let player = app.playback.engine.as_ref().expect("player");
        player.switch_video(&expired, None, 37.5, true);
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut peer, _) = listener.accept().await?;
            let mut request = [0; 9];
            peer.read_exact(&mut request).await?;
            assert_eq!(&request, b"GET /old ");
            peer.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await?;
            while player.status().error.is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, std::io::Error>(())
        })
        .await??;
        let failed = player.status();
        assert!(failed.network_error);
        let mut ctx = cpui::Context::new(crate::theme());
        let mut screen = cpui::Offscreen::new(320., 240., 1.)?;
        ctx.frame(&mut screen, &mut app);
        let request = app
            .playback
            .recovery
            .refresh
            .as_mut()
            .expect("scheduled retry");
        let (finish, job) = Job::controlled();
        request.after = Instant::now();
        request.load = Load::Pending(job);
        ctx.frame(&mut screen, &mut app);
        assert_eq!(app.playback.recovery.attempts, 1);
        assert!(
            finish
                .send(Ok(Box::new(Source::single_route_fixture(&fresh))))
                .is_ok()
        );
        ctx.frame(&mut screen, &mut app);
        let resumed = app.playback.engine.as_ref().expect("player").status();
        assert_eq!(resumed.stream_id, failed.stream_id + 1);
        assert!(resumed.paused && resumed.error.is_none() && !resumed.network_error);
        assert_eq!(resumed.time_pos, 37.5);
        assert_eq!(
            app.playback.source.as_ref().expect("source").videos[0].1,
            fresh
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            let (mut peer, _) = listener.accept().await?;
            let mut request = [0; 9];
            peer.read_exact(&mut request).await?;
            assert_eq!(&request, b"GET /new ");
            Ok::<_, std::io::Error>(())
        })
        .await??;
        Ok(())
    }

    #[test]
    fn playing_briefly_or_pausing_does_not_reset_the_retry_budget() {
        let mut recovery = Recovery {
            attempts: REFRESH_DELAYS.len(),
            refresh: Some(Refresh {
                stream_id: 1,
                after: Instant::now(),
                load: Load::Idle,
            }),
            ..Default::default()
        };
        let now = Instant::now();
        let mut status = PlayerStatus {
            stream_id: 2,
            error: Some("failed".into()),
            ..Default::default()
        };
        recovery.observe(&status, now);
        assert!(recovery.refresh.is_none());
        status.error = None;
        status.phase = PlaybackPhase::Playing;
        recovery.observe(&status, now);
        recovery.observe(&status, now + Duration::from_secs(1));
        assert_eq!(recovery.attempts, REFRESH_DELAYS.len());
        status.paused = true;
        recovery.observe(&status, now + STABLE_PLAYBACK);
        assert_eq!(recovery.attempts, REFRESH_DELAYS.len());
        status.paused = false;
        recovery.observe(&status, now + STABLE_PLAYBACK);
        recovery.observe(&status, now + STABLE_PLAYBACK * 2);
        assert_eq!(recovery.attempts, 0);
    }

    #[test]
    fn refresh_stops_after_two_attempts_or_one_permission_error() -> anyhow::Result<()> {
        struct Retry {
            recovery: Recovery,
            client: Arc<Client>,
            source: Source,
            done: bool,
        }
        impl cpui::App for Retry {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                self.done = self
                    .recovery
                    .refresh(ui, &self.client, &self.source, 1, Instant::now())
                    .is_ready();
            }
        }
        for (code, rounds) in [(503, 2), (403, 1)] {
            let mut app = Retry {
                recovery: Recovery::default(),
                client: Arc::new(Client::with_data_dir(None)?),
                source: Source::single_route_fixture("https://test.invalid/video"),
                done: false,
            };
            let mut ctx = cpui::Context::new(crate::theme());
            let mut screen = cpui::Offscreen::new(320., 240., 1.)?;
            ctx.frame(&mut screen, &mut app);
            for round in 1..=rounds {
                assert!(!app.done);
                let request = app.recovery.refresh.as_mut().expect("scheduled retry");
                request.after = Instant::now();
                request.load = Load::Failed(ApiError::Status(code.try_into()?));
                ctx.frame(&mut screen, &mut app);
                assert_eq!(app.done, round == rounds);
            }
            ctx.frame(&mut screen, &mut app);
            assert!(app.done);
        }
        Ok(())
    }
}
