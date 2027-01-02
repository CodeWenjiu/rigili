use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::sync::lock;

use crate::{TransferKind, VideoSize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlaybackPhase {
    #[default]
    Idle,
    Loading,
    Buffering,
    Playing,
    Ended,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioState {
    #[default]
    Absent,
    Loading,
    Ready,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BufferedRange {
    pub start: f64,
    pub end: f64,
}

/// The decoded transfer function and the signal produced by the renderer, before compositing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoSignal {
    pub source: TransferKind,
    pub output: TransferKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlayerStatus {
    pub stream_id: u64,
    pub seek_id: u64,
    pub phase: PlaybackPhase,
    pub paused: bool,
    pub time_pos: f64,
    pub sampled_at: Option<Instant>,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub clock_speed: f64,
    pub buffered: Vec<BufferedRange>,
    /// HTTP body bytes received for the current video input, including any embedded audio.
    pub video_downloaded: Option<u64>,
    /// HTTP body bytes received for the current separate audio input.
    pub audio_downloaded: Option<u64>,
    pub hwdec: Option<String>,
    pub video_codec: Option<String>,
    pub video_signal: Option<VideoSignal>,
    pub audio_codec: Option<String>,
    pub audio_source_rate: Option<u32>,
    /// Rate of the stereo float stream sent to the audio backend, before any system resampling.
    pub audio_output_rate: Option<u32>,
    pub audio_channels: Option<u32>,
    pub audio_bit_depth: Option<u32>,
    pub audio_state: AudioState,
    pub video_size: Option<VideoSize>,
    /// The current playback failure came from a terminal HTTP read error.
    pub network_error: bool,
    pub error: Option<String>,
}

impl Default for PlayerStatus {
    fn default() -> Self {
        Self {
            stream_id: 0,
            seek_id: 0,
            phase: PlaybackPhase::Idle,
            paused: false,
            time_pos: 0.0,
            sampled_at: None,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            clock_speed: 1.0,
            buffered: Vec::new(),
            video_downloaded: None,
            audio_downloaded: None,
            hwdec: None,
            video_codec: None,
            video_signal: None,
            audio_codec: None,
            audio_source_rate: None,
            audio_output_rate: None,
            audio_channels: None,
            audio_bit_depth: None,
            audio_state: AudioState::Absent,
            video_size: None,
            network_error: false,
            error: None,
        }
    }
}

pub(crate) const STALL_THRESHOLD: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct StatusSlot(Mutex<Snapshot>);

#[derive(Default)]
struct Snapshot {
    status: Arc<PlayerStatus>,
    progress: Option<Instant>,
    downloads: DownloadCounters,
}

#[derive(Default)]
pub(crate) struct HttpDownload {
    pub(crate) bytes: AtomicU64,
    read_failed: AtomicBool,
}

impl HttpDownload {
    pub(crate) fn set_read_failed(&self, failed: bool) {
        self.read_failed.store(failed, Ordering::Relaxed);
    }

    pub(crate) fn read_failed(&self) -> bool {
        self.read_failed.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub(crate) struct DownloadCounters {
    pub(crate) video: Option<Arc<HttpDownload>>,
    pub(crate) audio: Option<Arc<HttpDownload>>,
}

impl DownloadCounters {
    fn read_failed(&self, audio: AudioState) -> bool {
        let input = if audio == AudioState::Failed {
            self.audio.as_deref().or(self.video.as_deref())
        } else {
            self.video.as_deref()
        };
        input.is_some_and(HttpDownload::read_failed)
    }
}

impl StatusSlot {
    pub(crate) fn track_downloads(
        &self,
        stream_id: u64,
        update: impl FnOnce(&mut DownloadCounters),
    ) {
        let mut snapshot = lock(&self.0);
        if snapshot.status.stream_id == stream_id {
            update(&mut snapshot.downloads);
        }
    }

    pub(crate) fn read(&self) -> Arc<PlayerStatus> {
        let mut snapshot = lock(&self.0);
        let bytes = |download: &HttpDownload| download.bytes.load(Ordering::Relaxed);
        let video = snapshot.downloads.video.as_deref().map(bytes);
        let audio = snapshot.downloads.audio.as_deref().map(bytes);
        if snapshot.status.video_downloaded != video || snapshot.status.audio_downloaded != audio {
            let status = Arc::make_mut(&mut snapshot.status);
            status.video_downloaded = video;
            status.audio_downloaded = audio;
        }
        // A blocked demuxer cannot run the worker's periodic status update.
        if snapshot.status.phase == PlaybackPhase::Playing
            && !snapshot.status.paused
            && snapshot
                .progress
                .is_some_and(|at| at.elapsed() >= STALL_THRESHOLD)
        {
            Arc::make_mut(&mut snapshot.status).phase = PlaybackPhase::Buffering;
        }
        Arc::clone(&snapshot.status)
    }

    pub(crate) fn mark_progress(&self, stream_id: u64) -> Instant {
        let mut snapshot = lock(&self.0);
        let now = Instant::now();
        // The UI can see a stall between two periodic status publications.
        if snapshot.status.stream_id == stream_id && snapshot.progress.is_some() {
            snapshot.progress = Some(now);
        }
        now
    }

    pub(crate) fn update<T>(
        &self,
        progress: Option<Instant>,
        mutate: impl FnOnce(&mut PlayerStatus) -> T,
    ) -> T {
        let mut snapshot = lock(&self.0);
        snapshot.progress = progress;
        let Snapshot {
            status, downloads, ..
        } = &mut *snapshot;
        let status = Arc::make_mut(status);
        let stream_id = status.stream_id;
        let had_error = status.error.is_some();
        let result = mutate(status);
        if status.error.is_none() || stream_id != status.stream_id {
            status.network_error = false;
        } else if !had_error && status.phase == PlaybackPhase::Idle {
            status.network_error = downloads.read_failed(status.audio_state);
        }
        if stream_id != status.stream_id || status.phase == PlaybackPhase::Idle {
            *downloads = DownloadCounters::default();
        }
        result
    }
}

#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// Tightly packed RGBA8 pixels shared with the paused-frame redraw.
    pub data: Arc<[u8]>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_failed_input_sets_a_network_error_until_unload() {
        for (audio, network_error) in [(AudioState::Failed, false), (AudioState::Absent, true)] {
            let slot = StatusSlot::default();
            slot.update(None, |status| status.phase = PlaybackPhase::Playing);
            slot.track_downloads(0, |downloads| {
                let video = Arc::new(HttpDownload::default());
                video.set_read_failed(true);
                downloads.video = Some(video);
                downloads.audio = Some(Arc::default());
            });
            assert!(!slot.read().network_error);
            slot.update(None, |status| {
                status.phase = PlaybackPhase::Idle;
                status.audio_state = audio;
                status.error = Some("failed".into());
            });
            assert_eq!(slot.read().network_error, network_error);
            slot.update(None, |status| status.paused = true);
            assert_eq!(slot.read().network_error, network_error);
            slot.update(None, |status| status.error = None);
            assert!(!slot.read().network_error);
        }
    }

    #[test]
    fn downloads_follow_current_inputs_while_loading() {
        let slot = StatusSlot::default();
        slot.update(None, |status| status.phase = PlaybackPhase::Loading);
        let video = Arc::new(HttpDownload::default());
        let audio = Arc::new(HttpDownload::default());
        audio.bytes.store(7, Ordering::Relaxed);
        slot.track_downloads(0, |downloads| {
            downloads.video = Some(video.clone());
            downloads.audio = Some(audio.clone());
        });
        let loading = slot.read();
        assert_eq!(loading.video_downloaded, Some(0));
        assert_eq!(loading.audio_downloaded, Some(7));
        assert!(Arc::ptr_eq(&loading, &slot.read()));

        video.bytes.fetch_add(12, Ordering::Relaxed);
        slot.track_downloads(0, |downloads| downloads.audio = Some(Arc::default()));
        audio.bytes.fetch_add(5, Ordering::Relaxed);
        let switched = slot.read();
        assert_eq!(switched.video_downloaded, Some(12));
        assert_eq!(switched.audio_downloaded, Some(0));
        assert_eq!(loading.video_downloaded, Some(0));

        slot.update(None, |status| status.stream_id = 1);
        slot.track_downloads(0, |downloads| downloads.video = Some(video));
        let next = slot.read();
        assert_eq!(next.video_downloaded, None);
        assert_eq!(next.audio_downloaded, None);
    }

    #[test]
    fn stalled_status_changes_once_until_progress_resumes() {
        let slot = StatusSlot::default();
        let stalled = Instant::now() - STALL_THRESHOLD;
        slot.update(Some(stalled), |status| {
            status.phase = PlaybackPhase::Playing;
            status.paused = true;
        });
        let paused = slot.read();
        assert_eq!(paused.phase, PlaybackPhase::Playing);
        assert!(Arc::ptr_eq(&paused, &slot.read()));
        slot.update(Some(stalled), |status| status.paused = false);
        let buffering = slot.read();
        assert_eq!(buffering.phase, PlaybackPhase::Buffering);
        assert!(Arc::ptr_eq(&buffering, &slot.read()));
        slot.update(Some(Instant::now()), |status| {
            status.phase = PlaybackPhase::Playing
        });
        assert_eq!(slot.read().phase, PlaybackPhase::Playing);
        assert_eq!(buffering.phase, PlaybackPhase::Buffering);
    }
}
