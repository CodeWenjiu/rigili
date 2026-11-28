use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use gpui_kit::{AppContext, Task};
use rigili_bilibili::Client;
use rigili_core::runtime::Tokio;

// A CDN can burst the first packets, so probe several seconds of data and
// require headroom over the manifest bandwidth instead of ranking by RTT.
const MIN_VIDEO_SAMPLE: usize = 1024 * 1024;
const MAX_VIDEO_SAMPLE: usize = 4 * 1024 * 1024;
const MIN_AUDIO_SAMPLE: usize = 128 * 1024;
const MAX_AUDIO_SAMPLE: usize = 512 * 1024;
const SAMPLE_SECONDS: f64 = 2.0;
const REQUIRED_MARGIN: f64 = 1.35;
const SWITCH_MARGIN: f64 = 1.25;
const MIN_VALID_PROBE: usize = 32 * 1024;
const INITIAL_DELAY: Duration = Duration::from_millis(200);
const PROBE_GAP: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Video,
    Audio,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub(crate) url: String,
    pub(crate) sample_bytes: usize,
    pub(crate) required_rate: f64,
}

impl Candidate {
    pub(crate) fn video(url: impl Into<String>, bandwidth: u64) -> Self {
        Self {
            url: url.into(),
            sample_bytes: sample_bytes(bandwidth, MIN_VIDEO_SAMPLE, MAX_VIDEO_SAMPLE),
            required_rate: required_rate(bandwidth).max(48.0 * 1024.0),
        }
    }

    pub(crate) fn audio(url: impl Into<String>, bandwidth: u64) -> Self {
        Self {
            url: url.into(),
            sample_bytes: sample_bytes(bandwidth, MIN_AUDIO_SAMPLE, MAX_AUDIO_SAMPLE),
            required_rate: required_rate(bandwidth).max(24.0 * 1024.0),
        }
    }
}

pub(crate) fn candidates(
    urls: &[String],
    candidate: impl Fn(String) -> Candidate,
) -> Vec<Candidate> {
    urls.iter()
        .filter(|url| !url.is_empty())
        .map(|url| candidate(url.clone()))
        .collect()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Plan {
    pub(crate) video: Vec<Candidate>,
    pub(crate) audio: Vec<Candidate>,
}

impl Plan {
    fn trimmed(mut self) -> Self {
        if self.video.len() <= 1 {
            self.video.clear();
        }
        if self.audio.len() <= 1 {
            self.audio.clear();
        }
        self
    }

    fn is_empty(&self) -> bool {
        self.video.is_empty() && self.audio.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Measurement {
    pub(crate) url: String,
    pub(crate) bytes_per_second: f64,
    pub(crate) elapsed: Duration,
}

impl Measurement {
    fn failed(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bytes_per_second: 0.0,
            elapsed: Duration::ZERO,
        }
    }
}

#[derive(Default)]
pub(crate) struct Scores {
    video: Vec<Measurement>,
    audio: Vec<Measurement>,
}

impl Scores {
    pub(crate) fn clear(&mut self) {
        self.video.clear();
        self.audio.clear();
    }

    pub(crate) fn record(&mut self, kind: Kind, measurement: Measurement) {
        let list = self.list_mut(kind);
        if let Some(existing) = list
            .iter_mut()
            .find(|existing| existing.url == measurement.url)
        {
            *existing = measurement;
        } else {
            list.push(measurement);
        }
    }

    pub(crate) fn rate(&self, kind: Kind, url: &str) -> Option<f64> {
        self.list(kind)
            .iter()
            .find(|measurement| measurement.url == url)
            .map(|measurement| measurement.bytes_per_second)
    }

    pub(crate) fn best(&self, kind: Kind, exclude: Option<&str>) -> Option<&Measurement> {
        self.list(kind)
            .iter()
            .filter(|measurement| {
                measurement.bytes_per_second > 0.0 && Some(measurement.url.as_str()) != exclude
            })
            .max_by(|a, b| {
                a.bytes_per_second
                    .total_cmp(&b.bytes_per_second)
                    .then_with(|| b.elapsed.cmp(&a.elapsed))
            })
    }

    pub(crate) fn should_switch(
        &self,
        kind: Kind,
        current: &str,
        candidate: &Measurement,
        required_rate: f64,
    ) -> bool {
        let Some(current_rate) = self.rate(kind, current) else {
            return false;
        };
        candidate.bytes_per_second >= required_rate
            && (current_rate <= 0.0 || candidate.bytes_per_second >= current_rate * SWITCH_MARGIN)
    }

    fn list(&self, kind: Kind) -> &[Measurement] {
        match kind {
            Kind::Video => &self.video,
            Kind::Audio => &self.audio,
        }
    }

    fn list_mut(&mut self, kind: Kind) -> &mut Vec<Measurement> {
        match kind {
            Kind::Video => &mut self.video,
            Kind::Audio => &mut self.audio,
        }
    }
}

pub(crate) fn next_url<'a>(
    candidates: &'a [Candidate],
    current: &str,
    scores: &Scores,
    kind: Kind,
) -> Option<&'a str> {
    if let Some(best) = scores.best(kind, Some(current))
        && let Some(candidate) = candidates.iter().find(|candidate| candidate.url == best.url)
    {
        if scores.should_switch(kind, current, best, candidate.required_rate) {
            return Some(candidate.url.as_str());
        }
        let current_rate = scores.rate(kind, current);
        if current_rate.is_none_or(|rate| {
            rate <= 0.0 || best.bytes_per_second >= rate * SWITCH_MARGIN
        }) {
            return Some(candidate.url.as_str());
        }
    }

    if candidates.len() <= 1 {
        return None;
    }
    let Some(index) = candidates
        .iter()
        .position(|candidate| candidate.url == current)
    else {
        return candidates.first().map(|candidate| candidate.url.as_str());
    };
    let next = &candidates[(index + 1) % candidates.len()];
    (next.url != current).then_some(next.url.as_str())
}

pub(crate) struct Session {
    updates: mpsc::Receiver<Update>,
    _task: Task<Result<(), tokio::task::JoinError>>,
}

pub(crate) struct Update {
    pub(crate) kind: Kind,
    pub(crate) measurement: Measurement,
}

impl Session {
    pub(crate) fn start<C: AppContext>(cx: &C, client: Arc<Client>, plan: Plan) -> Option<Self> {
        let plan = plan.trimmed();
        if plan.is_empty() {
            return None;
        }
        let (updates, received) = mpsc::channel();
        let task = Tokio::spawn(cx, run(client, plan, updates));
        Some(Self {
            updates: received,
            _task: task,
        })
    }

    pub(crate) fn try_recv(&self) -> Option<Update> {
        self.updates.try_recv().ok()
    }
}

async fn run(client: Arc<Client>, plan: Plan, updates: mpsc::Sender<Update>) {
    tokio::time::sleep(INITIAL_DELAY).await;
    sweep(&client, &plan, &updates).await;
}

async fn sweep(client: &Client, plan: &Plan, updates: &mpsc::Sender<Update>) {
    for (kind, candidates) in [(Kind::Video, &plan.video), (Kind::Audio, &plan.audio)] {
        for candidate in candidates {
            let host = rigili_monitor::host(&candidate.url);
            let measurement = match client
                .probe_stream(&candidate.url, candidate.sample_bytes)
                .await
            {
                Some(probe) if probe.bytes >= MIN_VALID_PROBE => {
                    let measurement = Measurement {
                        url: candidate.url.clone(),
                        bytes_per_second: probe.bytes_per_second(),
                        elapsed: probe.elapsed,
                    };
                    rigili_monitor::monitor!(
                        "cdn",
                        "probe {kind:?} host={host} {:.0}KiB/s in {:?} ({} bytes, need {:.0}KiB/s)",
                        measurement.bytes_per_second / 1024.0,
                        measurement.elapsed,
                        probe.bytes,
                        candidate.required_rate / 1024.0
                    );
                    measurement
                }
                Some(probe) => {
                    rigili_monitor::monitor!(
                        "cdn",
                        "probe {kind:?} host={host} returned only {} bytes",
                        probe.bytes
                    );
                    Measurement::failed(candidate.url.clone())
                }
                None => {
                    rigili_monitor::monitor!("cdn", "probe {kind:?} host={host} failed");
                    Measurement::failed(candidate.url.clone())
                }
            };
            if updates.send(Update { kind, measurement }).is_err() {
                return;
            }
            tokio::time::sleep(PROBE_GAP).await;
        }
    }
}

fn sample_bytes(bandwidth: u64, min: usize, max: usize) -> usize {
    let bytes = (bandwidth as f64 / 8.0 * SAMPLE_SECONDS).ceil() as usize;
    bytes.clamp(min, max)
}

fn required_rate(bandwidth: u64) -> f64 {
    (bandwidth as f64 / 8.0) * REQUIRED_MARGIN
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measured(url: &str, bytes_per_second: f64) -> Measurement {
        Measurement {
            url: url.into(),
            bytes_per_second,
            elapsed: Duration::from_millis(100),
        }
    }

    #[test]
    fn maps_candidates_in_order() {
        let candidates = candidates(
            &[
                "https://a.invalid/v.m4s".to_owned(),
                "https://b.invalid/v.m4s".to_owned(),
            ],
            |url| Candidate::video(url, 4_000_000),
        );
        assert_eq!(
            candidates
                .iter()
                .map(|candidate| candidate.url.as_str())
                .collect::<Vec<_>>(),
            ["https://a.invalid/v.m4s", "https://b.invalid/v.m4s"]
        );
    }

    #[test]
    fn sizes_samples_from_the_stream_bandwidth() {
        assert_eq!(Candidate::video("v", 600_000).sample_bytes, MIN_VIDEO_SAMPLE);
        assert_eq!(
            Candidate::video("v", 20_000_000).sample_bytes,
            MAX_VIDEO_SAMPLE
        );
        assert_eq!(Candidate::audio("a", 320_000).sample_bytes, MIN_AUDIO_SAMPLE);
        assert!(Candidate::video("v", 0).required_rate >= 48.0 * 1024.0);
        assert!(Candidate::audio("a", 0).required_rate >= 24.0 * 1024.0);
    }

    #[test]
    fn keeps_the_fastest_measurement_for_each_url() {
        let mut scores = Scores::default();
        scores.record(Kind::Video, measured("a", 1000.0));
        scores.record(Kind::Video, measured("a", 2000.0));
        scores.record(Kind::Video, measured("b", 1500.0));

        assert_eq!(scores.rate(Kind::Video, "a"), Some(2000.0));
        assert_eq!(scores.best(Kind::Video, None).map(|best| best.url.as_str()), Some("a"));
    }

    #[test]
    fn switches_only_to_a_measured_url_above_the_threshold() {
        let mut scores = Scores::default();
        scores.record(Kind::Video, measured("a", 1000.0));

        assert!(!scores.should_switch(Kind::Video, "a", &measured("b", 1100.0), 900.0));
        assert!(scores.should_switch(Kind::Video, "a", &measured("b", 1400.0), 900.0));
        assert!(!scores.should_switch(Kind::Video, "a", &measured("b", 1400.0), 1500.0));
    }

    #[test]
    fn a_failed_probe_lets_a_backup_win() {
        let candidates = vec![
            Candidate::video("a", 4_000_000),
            Candidate::video("b", 4_000_000),
        ];
        let mut scores = Scores::default();
        scores.record(Kind::Video, Measurement::failed("a"));
        scores.record(Kind::Video, measured("b", 2000.0));

        assert_eq!(
            next_url(&candidates, "a", &scores, Kind::Video),
            Some("b")
        );
    }

    #[test]
    fn picks_the_fastest_candidate_when_none_meets_the_target() {
        let candidates = vec![
            Candidate::video("a", 20_000_000),
            Candidate::video("b", 20_000_000),
            Candidate::video("c", 20_000_000),
        ];
        let mut scores = Scores::default();
        scores.record(Kind::Video, measured("a", 100.0));
        scores.record(Kind::Video, measured("b", 300.0));
        scores.record(Kind::Video, measured("c", 200.0));

        assert_eq!(
            next_url(&candidates, "a", &scores, Kind::Video),
            Some("b")
        );
    }

    #[test]
    fn rotates_to_the_next_candidate() {
        let candidates = vec![
            Candidate::video("a", 4_000_000),
            Candidate::video("b", 4_000_000),
        ];
        let mut scores = Scores::default();
        scores.record(Kind::Video, measured("a", 2000.0));
        scores.record(Kind::Video, measured("b", 1900.0));

        assert_eq!(
            next_url(&candidates, "a", &scores, Kind::Video),
            Some("b")
        );
        assert_eq!(
            next_url(&candidates, "b", &scores, Kind::Video),
            Some("a")
        );
        assert_eq!(
            next_url(&candidates[..1], "a", &scores, Kind::Video),
            None
        );
    }

    #[tokio::test]
    async fn measures_a_stream_prefix() {
        use std::{
            io::{Read, Write},
            net::TcpListener,
            thread,
        };

        use rigili_bilibili::Client;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind probe server");
        let port = listener.local_addr().expect("probe server address").port();
        thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let body = vec![0u8; 64 * 1024];
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
        });

        let client = Arc::new(Client::with_data_dir(None).expect("probe client"));
        let probe = client
            .probe_stream(&format!("http://127.0.0.1:{port}/v.m4s"), 64 * 1024)
            .await
            .expect("probe");
        assert_eq!(probe.bytes, 64 * 1024);
        assert!(probe.bytes_per_second() > 0.0);
    }
}
