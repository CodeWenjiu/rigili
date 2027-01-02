use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rigili_bilibili::{
    ApiError, CdnProbe, Chapter, Client, Dash, DashAudio, EpisodeId, LivePlayback, LiveQuality,
    PgcEpisode, PgcPlayUrl, PgcSeason, PlayUrl, PlayerInfo, RecommendVideo, SubtitleInfo,
    VideoDetail, VideoInfo, normalize_url,
};

use crate::Target;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CdnTrack {
    Video(usize),
    Audio(usize),
}

#[derive(Clone)]
pub(crate) struct CdnRoutes {
    urls: Arc<[String]>,
    current: usize,
    manual: bool,
    failed: Vec<bool>,
}

impl CdnRoutes {
    fn new<'a>(candidates: impl Iterator<Item = &'a str>) -> Option<(String, Self)> {
        let mut urls = Vec::new();
        for url in candidates.filter_map(remote_url) {
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        let first = urls.first()?.clone();
        let routes = Self {
            failed: vec![false; urls.len()],
            urls: urls.into(),
            current: 0,
            manual: false,
        };
        Some((first, routes))
    }

    pub(crate) fn urls(&self) -> &Arc<[String]> {
        &self.urls
    }

    pub(crate) fn current(&self) -> usize {
        self.current
    }

    pub(crate) fn manual(&self) -> bool {
        self.manual
    }

    pub(crate) fn has_backup(&self) -> bool {
        !self.manual
            && self
                .failed
                .iter()
                .enumerate()
                .any(|(i, failed)| i != self.current && !failed)
    }

    fn switch(&mut self, url: &mut String, index: usize) {
        self.current = index;
        url.clone_from(&self.urls[index]);
    }

    fn advance(&mut self, url: &mut String) -> bool {
        self.failed[self.current] = true;
        let Some(next) = self.failed.iter().position(|&failed| !failed) else {
            return false;
        };
        self.switch(url, next);
        true
    }
}

#[derive(Clone)]
pub(crate) struct Track<T> {
    id: T,
    cdn: CdnRoutes,
}

#[derive(Clone)]
pub(crate) struct LiveStream {
    pub(crate) room: u64,
    pub(crate) current_qn: u32,
    pub(crate) qualities: Vec<LiveQuality>,
    cdn: CdnRoutes,
}

impl LiveStream {
    pub(crate) fn label(&self) -> &str {
        self.qualities
            .iter()
            .find(|q| q.qn == self.current_qn)
            .map_or("清晰度", |q| &q.label)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Source {
    pub(crate) title: String,
    pub(crate) aid: u64,
    pub(crate) cid: u64,
    pub(crate) bvid: String,
    pub(crate) episode: Option<EpisodeId>,
    pub(crate) preview: bool,
    pub(crate) live: Option<LiveStream>,
    pub(crate) skip_history: bool,
    pub(crate) start: Option<f64>,
    pub(crate) duration: f64,
    pub(crate) chapters: Vec<Chapter>,
    pub(crate) subtitles: Option<SubtitleInfo>,
    pub(crate) videos: Vec<(String, String)>,
    pub(crate) audios: Vec<(String, String)>,
    pub(crate) video_tracks: Vec<Track<u32>>,
    pub(crate) audio_tracks: Vec<Track<&'static str>>,
    pub(crate) parts: Vec<(String, Target)>,
    pub(crate) next_related: Option<u32>,
    pub(crate) detail: Option<Arc<VideoDetail>>,
}

pub(crate) enum PlaybackRequest {
    Video {
        bvid: String,
        cid: u64,
    },
    Episode {
        id: EpisodeId,
        cid: u64,
        preview: bool,
    },
    Live {
        room: u64,
        qn: u32,
    },
}

impl PlaybackRequest {
    pub(crate) async fn fetch(self, client: &Client) -> Result<Source, ApiError> {
        let source = match self {
            Self::Video { bvid, cid } => {
                let play = playback_url(|| client.playurl(&bvid, cid)).await?;
                Source::default().with_dash(
                    play.dash,
                    &play.accept_quality,
                    &play.accept_description,
                )
            }
            Self::Episode { id, cid, preview } => {
                let play = client.pgc_playurl(id, cid).await?;
                if play.is_drm || (play.is_preview != 0) != preview {
                    return Err(ApiError::InvalidResponse("剧集播放权限已变化".into()));
                }
                Source::default().with_dash(
                    play.dash,
                    &play.accept_quality,
                    &play.accept_description,
                )
            }
            Self::Live { room, qn } => live_source(room, client.live_playback(room, qn).await?),
        };
        source.map_err(ApiError::InvalidResponse)
    }
}

/// Pass the remembered CID only on initial open, not when navigating to a specific part.
pub(crate) async fn resolve(
    client: &Client,
    target: &Target,
    last_cid: Option<u64>,
    live_quality: Option<u32>,
    on_metadata: impl FnOnce(&Source),
) -> Result<Source, String> {
    match target {
        Target::Video { bvid, .. } | Target::History { bvid, .. } if !bvid.trim().is_empty() => {
            let start = match target {
                Target::Video { start, .. } => *start,
                _ => None,
            };
            let detail = client
                .video_detail(bvid)
                .await
                .map_err(|_| "无法获取视频信息")?;
            if let Some(ep_id) = redirect_episode(&detail.view.redirect_url)? {
                return resolve_pgc(client, &Target::Episode(ep_id), start, Some(detail)).await;
            }
            let last_cid = last_cid.filter(|_| start.is_none());
            let source = video_source(detail, target, last_cid)?;
            on_metadata(&source);
            source.resolve_part(client, start).await
        }
        Target::Season(id) | Target::Episode(id) if *id != 0 => {
            resolve_pgc(client, target, None, None).await
        }
        Target::Live(room) if *room != 0 => {
            resolve_live(client, *room, live_quality.unwrap_or(10000)).await
        }
        Target::Local(path) => {
            let path = path.clone();
            tokio::task::spawn_blocking(move || local_source(&path))
                .await
                .map_err(|_| "无法读取本地文件")?
        }
        Target::Space(_) | Target::Folder(_) | Target::UgcSeason(_) | Target::Article(_) => {
            Err("该页面不能直接播放".into())
        }
        _ => Err("无效的播放目标".into()),
    }
}

pub(crate) async fn resolve_live(client: &Client, room: u64, qn: u32) -> Result<Source, String> {
    let playback = client
        .live_playback(room, qn)
        .await
        .map_err(|_| "无法获取直播地址")?;
    live_source(room, playback)
}

pub(crate) fn live_source(room: u64, playback: LivePlayback) -> Result<Source, String> {
    let (url, cdn) =
        CdnRoutes::new(playback.urls.iter().map(String::as_str)).ok_or("直播地址不可用")?;
    let live = LiveStream {
        room,
        current_qn: playback.current_qn,
        qualities: playback.qualities,
        cdn,
    };
    Ok(Source {
        title: format!("直播间 {room}"),
        videos: vec![(live.label().to_owned(), url)],
        live: Some(live),
        ..Source::default()
    })
}

fn local_source(path: &str) -> Result<Source, String> {
    const INVALID: &str = "请选择有效的本地文件";
    if path.starts_with("//")
        || path
            .split('/')
            .next()
            .is_some_and(|name| name.contains(':'))
    {
        return Err(INVALID.into());
    }
    let file = Path::new(path).canonicalize().map_err(|_| INVALID)?;
    if !file.is_file() {
        return Err(INVALID.into());
    }
    Ok(Source {
        title: file
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(INVALID)?
            .to_owned(),
        videos: vec![("本地".into(), file.to_str().ok_or(INVALID)?.to_owned())],
        ..Source::default()
    })
}

pub(crate) fn video_target(bvid: String, cid: u64) -> Target {
    Target::Video {
        bvid,
        cid,
        start: None,
    }
}

pub(crate) fn part_label(page: &rigili_bilibili::VideoPage) -> Cow<'_, str> {
    match page.part.trim() {
        "" => Cow::Owned(format!("P{}", page.page)),
        name => Cow::Borrowed(name),
    }
}

fn valid_related(video: &RecommendVideo, current: &str) -> bool {
    video.cid != 0 && !video.bvid.trim().is_empty() && video.bvid != current
}

async fn playback_url<F: Future<Output = Result<PlayUrl, ApiError>>>(
    mut request: impl FnMut() -> F,
) -> Result<PlayUrl, ApiError> {
    let play = request().await?;
    if play.dash.is_some() {
        return Ok(play);
    }
    rigili_monitor::monitor!("playback", "playurl returned no DASH data, retrying once");
    request().await
}

impl Source {
    pub(crate) fn metadata(&self) -> Self {
        Self {
            title: self.title.clone(),
            aid: self.aid,
            bvid: self.bvid.clone(),
            cid: self.cid,
            episode: self.episode,
            preview: self.preview,
            duration: self.duration,
            parts: self.parts.clone(),
            next_related: self.next_related,
            detail: self.detail.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn part_metadata(&self, target: &Target) -> Option<Self> {
        let Target::Video { bvid, cid, .. } = target else {
            return None;
        };
        if self.episode.is_some()
            || self.aid == 0
            || *cid == 0
            || bvid.trim().is_empty()
            || self.bvid != *bvid
        {
            return None;
        }
        let page = self
            .detail
            .as_ref()?
            .view
            .pages
            .iter()
            .find(|p| p.cid == *cid)?;
        Some(Self {
            cid: *cid,
            duration: page.duration as f64,
            ..self.metadata()
        })
    }

    pub(crate) async fn resolve_part(
        mut self,
        client: &Client,
        start: Option<f64>,
    ) -> Result<Self, String> {
        let (play, info) = tokio::join!(
            playback_url(|| client.playurl(&self.bvid, self.cid)),
            client.player_info(&self.bvid, self.cid, None)
        );
        let play = play.map_err(|_| "无法获取视频播放地址")?;
        self.start = resume(start, info.as_ref().ok(), None, self.duration);
        if let Ok(info) = info {
            self.set_player_info(info);
        }
        self.with_dash(play.dash, &play.accept_quality, &play.accept_description)
    }

    pub(crate) fn set_player_info(&mut self, info: PlayerInfo) {
        self.chapters = info.chapters();
        self.subtitles = Some(info.subtitle);
    }

    pub(crate) fn update_detail(&mut self, mut detail: VideoDetail) -> bool {
        if detail.view.bvid != self.bvid
            || self.bvid.is_empty()
            || (self.aid != 0 && detail.view.aid != self.aid)
        {
            return false;
        }
        if self.episode.is_none() {
            if !detail.view.title.is_empty() {
                self.title.clone_from(&detail.view.title);
            }
            self.parts = detail
                .view
                .pages
                .iter()
                .filter(|page| page.cid != 0)
                .map(|page| {
                    (
                        part_label(page).into_owned(),
                        video_target(self.bvid.clone(), page.cid),
                    )
                })
                .collect();
        }
        let mut seen = HashSet::new();
        detail
            .related
            .retain(|video| valid_related(video, &self.bvid) && seen.insert(video.bvid.clone()));
        self.next_related = (self.aid != 0 && !detail.related.is_empty()).then_some(1);
        self.detail = Some(Arc::new(detail));
        true
    }

    pub(crate) fn related(&self) -> &[RecommendVideo] {
        self.detail
            .as_ref()
            .map_or(&[], |detail| detail.related.as_slice())
    }

    pub(crate) fn append_related(&mut self, items: Vec<RecommendVideo>, page_size: u32) {
        let (Some(detail), Some(page)) = (&mut self.detail, self.next_related) else {
            return;
        };
        let related = &mut Arc::make_mut(detail).related;
        let before = related.len();
        let full = items.len() >= page_size as usize;
        let mut seen: HashSet<_> = related.iter().map(|item| item.bvid.clone()).collect();
        related.extend(
            items.into_iter().filter(|video| {
                valid_related(video, &self.bvid) && seen.insert(video.bvid.clone())
            }),
        );
        self.next_related = if full && related.len() > before {
            page.checked_add(1)
        } else {
            None
        };
    }

    pub(crate) fn author(&self) -> Option<u64> {
        self.detail
            .as_ref()
            .map(|info| info.view.owner.mid)
            .filter(|&mid| mid != 0)
    }

    pub(crate) fn comment_count(&self) -> u64 {
        self.detail.as_ref().map_or(0, |info| info.view.stat.reply)
    }
}

pub(crate) fn default_cid(view: &VideoInfo, history: Option<u64>, last: Option<u64>) -> u64 {
    [history, last, Some(view.cid)]
        .into_iter()
        .flatten()
        .find(|&cid| cid != 0 && (cid == view.cid || view.pages.iter().any(|p| p.cid == cid)))
        .or_else(|| view.pages.iter().find(|p| p.cid != 0).map(|p| p.cid))
        .unwrap_or_default()
}

fn video_source(
    mut detail: VideoDetail,
    target: &Target,
    last_cid: Option<u64>,
) -> Result<Source, String> {
    let (bvid, requested) = target.video_ids().ok_or("无效的播放目标")?;
    if detail.view.bvid.is_empty() {
        bvid.clone_into(&mut detail.view.bvid);
    }
    let view = &detail.view;
    let bvid = &view.bvid;
    let cid = match target {
        Target::History { .. } => default_cid(view, Some(requested), last_cid),
        _ if requested != 0 && requested != view.cid => requested,
        _ => default_cid(view, None, last_cid),
    };
    let page = view.pages.iter().find(|page| page.cid == cid);
    if cid == 0 || (page.is_none() && cid != view.cid && !view.pages.is_empty()) {
        return Err("找不到指定的分 P".into());
    }
    let duration = page.map_or(view.duration, |page| page.duration);
    let mut source = Source {
        aid: view.aid,
        cid,
        bvid: bvid.to_owned(),
        duration: duration as f64,
        ..Source::default()
    };
    source.update_detail(detail);
    Ok(source)
}

fn redirect_episode(url: &str) -> Result<Option<u64>, String> {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .trim_end_matches('/');
    if !path.contains("/bangumi/play/") {
        return Ok(None);
    }
    path.rsplit('/')
        .next()
        .and_then(|segment| segment.strip_prefix("ep"))
        .and_then(|id| id.parse().ok())
        .filter(|id| *id != 0)
        .map(Some)
        .ok_or_else(|| "无法识别剧集跳转".into())
}

fn playable(episode: &PgcEpisode) -> bool {
    episode.ep_id != 0 && episode.cid != 0 && !episode.bvid.trim().is_empty()
}

fn select_episode(season: &PgcSeason, requested: Option<u64>) -> Option<&PgcEpisode> {
    let episodes = || season.episodes.iter().filter(|ep| playable(ep));
    let find = |id| episodes().find(|ep| ep.ep_id == id);
    if let Some(id) = requested {
        return find(id);
    }
    season
        .user_status
        .progress
        .as_ref()
        .and_then(|progress| find(progress.last_ep_id))
        .or_else(|| episodes().next())
}

async fn resolve_pgc(
    client: &Client,
    target: &Target,
    start: Option<f64>,
    detail: Option<VideoDetail>,
) -> Result<Source, String> {
    let (season, requested) = match target {
        Target::Season(id) => {
            let mut season = client
                .pgc_season(*id)
                .await
                .map_err(|_| "无法获取番剧信息")?;
            if season.season_id == 0 {
                season.season_id = *id;
            } else if season.season_id != *id {
                return Err("番剧信息与请求不符".into());
            }
            (season, None)
        }
        Target::Episode(id) => {
            let season = client
                .pgc_season_by_ep(*id)
                .await
                .map_err(|_| "无法获取剧集信息")?;
            (season, Some(*id))
        }
        _ => return Err("无效的剧集".into()),
    };
    if season.season_id == 0 {
        return Err("缺少番剧信息".into());
    }
    let ep = select_episode(&season, requested).ok_or("找不到可播放的剧集")?;
    let id = EpisodeId {
        ep_id: ep.ep_id,
        season_id: season.season_id,
    };
    let (play, info, detail) = tokio::join!(
        client.pgc_playurl(id, ep.cid),
        client.player_info(&ep.bvid, ep.cid, Some(id)),
        async {
            match detail {
                Some(detail) if detail.view.bvid == ep.bvid => detail,
                _ => client.video_detail(&ep.bvid).await.unwrap_or_default(),
            }
        }
    );
    let play = play.map_err(|_| "无法获取剧集播放地址，请检查播放权限")?;
    episode_source(&season, ep, detail, play, info.ok(), start)
}

fn episode_source(
    season: &PgcSeason,
    ep: &PgcEpisode,
    detail: VideoDetail,
    play: PgcPlayUrl,
    info: Option<PlayerInfo>,
    start: Option<f64>,
) -> Result<Source, String> {
    if play.is_drm {
        return Err("该内容受 DRM 保护，暂不支持播放".into());
    }
    let parts = season
        .episodes
        .iter()
        .enumerate()
        .filter(|(_, ep)| playable(ep))
        .map(|(index, ep)| {
            let label = format!("第 {} 集 {}", index + 1, ep.long_title.trim());
            (label.trim_end().to_owned(), Target::Episode(ep.ep_id))
        })
        .collect();
    let mut title = format!("{} {}", season.title.trim(), ep.long_title.trim())
        .trim()
        .to_owned();
    if title.is_empty() {
        title = format!("剧集 {}", ep.ep_id);
    }
    let duration = if play.is_preview != 0 {
        0.
    } else if ep.duration != 0 {
        ep.duration as f64 / 1000.
    } else {
        play.timelength as f64 / 1000.
    };
    let start = if play.is_preview != 0 {
        title.push_str("（试看）");
        None
    } else {
        let progress = season
            .user_status
            .progress
            .as_ref()
            .filter(|progress| progress.last_ep_id == ep.ep_id)
            .map(|progress| progress.last_time_seconds);
        resume(start, info.as_ref(), progress, duration)
    };
    let ambiguous = season
        .episodes
        .iter()
        .filter(|item| item.bvid == ep.bvid && item.cid == ep.cid && item.ep_id != 0)
        .nth(1)
        .is_some();
    let mut source = Source {
        title,
        episode: Some(EpisodeId {
            ep_id: ep.ep_id,
            season_id: season.season_id,
        }),
        skip_history: play.is_preview != 0 || ambiguous,
        preview: play.is_preview != 0,
        aid: if ep.aid != 0 { ep.aid } else { detail.view.aid },
        cid: ep.cid,
        bvid: ep.bvid.clone(),
        duration,
        start,
        parts,
        ..Source::default()
    };
    if let Some(info) = info {
        source.set_player_info(info);
    }
    source.update_detail(detail);
    source.with_dash(play.dash, &play.accept_quality, &play.accept_description)
}

fn resume(
    start: Option<f64>,
    info: Option<&PlayerInfo>,
    progress: Option<f64>,
    duration: f64,
) -> Option<f64> {
    if let Some(seconds) = start.filter(|s| s.is_finite() && *s >= 0.) {
        return (duration == 0. || seconds < duration).then_some(seconds);
    }
    info.map(|info| info.last_play_time / 1000.)
        .filter(|s| s.is_finite() && *s > 0.)
        .or(progress)
        .filter(|s| *s >= 3. && *s < duration - 10.)
}

pub(crate) fn remote_url(url: &str) -> Option<String> {
    let url = normalize_url(url.trim());
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let host = rest.split(['/', '?', '#']).next()?;
    (!host.is_empty() && !url.chars().any(char::is_whitespace)).then_some(url)
}

fn stream<T>(id: T, primary: &str, backups: &[String]) -> Option<(String, Track<T>)> {
    let urls = std::iter::once(primary).chain(backups.iter().map(String::as_str));
    let (url, cdn) = CdnRoutes::new(urls)?;
    Some((url, Track { id, cdn }))
}

const REGULAR: &str = "regular";
const DOLBY: &str = "dolby";
const FLAC: &str = "flac";

fn preferred_index(ranks: impl Iterator<Item = u32> + Clone, preferred: u32) -> usize {
    let ranks = ranks
        .enumerate()
        .filter(|&(_, rank)| rank != 126 || preferred == 126);
    ranks
        .clone()
        .filter(|&(_, rank)| rank <= preferred)
        .max_by_key(|&(_, rank)| rank)
        .or_else(|| ranks.min_by_key(|&(_, rank)| rank))
        .map_or(0, |(index, _)| index)
}

impl Source {
    /// Returns player indices. Use `audios.get(audio)` for sources without separate audio.
    pub(crate) fn preferred_tracks(
        &self,
        preferred_quality: Option<u32>,
        preferred_audio: Option<&str>,
    ) -> (usize, usize) {
        let video = preferred_quality.map_or(0, |quality| {
            preferred_index(self.video_tracks.iter().map(|track| track.id), quality)
        });
        let audio = match preferred_audio {
            None => [FLAC, REGULAR, DOLBY],
            Some(FLAC) => [FLAC, DOLBY, REGULAR],
            Some(DOLBY) => [DOLBY, REGULAR, FLAC],
            _ => [REGULAR, DOLBY, FLAC],
        }
        .into_iter()
        .find_map(|kind| self.audio_index(kind))
        .unwrap_or_default();
        (video, audio)
    }

    pub(crate) fn quality_id(&self, index: usize) -> Option<u32> {
        self.video_tracks.get(index).map(|track| track.id)
    }

    pub(crate) fn quality_short_label(&self, index: usize) -> Option<&'static str> {
        Some(match self.quality_id(index)? {
            127 => "8K",
            126 => "杜比视界",
            125 => "HDR",
            120 => "4K",
            116 => "1080P60",
            112 => "1080P+",
            80 => "1080P",
            74 => "720P60",
            64 => "720P",
            32 => "480P",
            16 => "360P",
            6 => "240P",
            _ => return None,
        })
    }

    pub(crate) fn audio_kind(&self, index: usize) -> Option<&'static str> {
        self.audio_tracks.get(index).map(|track| track.id)
    }

    fn audio_index(&self, kind: &str) -> Option<usize> {
        self.audio_tracks.iter().position(|track| track.id == kind)
    }

    pub(crate) fn audio_short_label(&self, index: usize) -> Option<&'static str> {
        Some(match self.audio_kind(index)? {
            REGULAR => "普通",
            DOLBY => "杜比音轨",
            FLAC => "Hi-Res",
            _ => return None,
        })
    }

    pub(crate) fn cdn(&self, track: CdnTrack) -> Option<&CdnRoutes> {
        Some(match (&self.live, track) {
            (Some(live), CdnTrack::Video(0)) => &live.cdn,
            (_, CdnTrack::Video(i)) => &self.video_tracks.get(i)?.cdn,
            (_, CdnTrack::Audio(i)) => &self.audio_tracks.get(i)?.cdn,
        })
    }

    pub(crate) fn playback_request(&self) -> Option<PlaybackRequest> {
        if let Some(live) = &self.live {
            return Some(PlaybackRequest::Live {
                room: live.room,
                qn: live.current_qn,
            });
        }
        if self.cid == 0 {
            return None;
        }
        if let Some(id) = self.episode {
            return Some(PlaybackRequest::Episode {
                id,
                cid: self.cid,
                preview: self.preview,
            });
        }
        (!self.bvid.is_empty()).then(|| PlaybackRequest::Video {
            bvid: self.bvid.clone(),
            cid: self.cid,
        })
    }

    fn restore_pin(&mut self, track: CdnTrack, old: &CdnRoutes) -> bool {
        if !old.manual() {
            return true;
        }
        let Some(host) = CdnProbe::host(&old.urls[old.current]) else {
            return false;
        };
        let Some(routes) = self.cdn(track) else {
            return false;
        };
        let matches = |url: &String| CdnProbe::host(url).as_ref() == Some(&host);
        let index = if routes.urls.get(old.current).is_some_and(matches) {
            Some(old.current)
        } else {
            routes.urls.iter().position(matches)
        };
        index.is_some_and(|i| self.select_cdn(track, Some(i)))
    }

    pub(crate) fn replace_streams(
        &mut self,
        mut fresh: Self,
        quality: usize,
        audio: usize,
    ) -> Option<(usize, usize)> {
        let video = match (&self.live, &fresh.live) {
            (Some(old), Some(new)) if old.room == new.room && old.current_qn == new.current_qn => 0,
            (None, None) => {
                let id = self.quality_id(quality)?;
                fresh.video_tracks.iter().position(|track| track.id == id)?
            }
            _ => return None,
        };
        let sound = match self.audio_kind(audio) {
            Some(kind) => fresh.audio_index(kind)?,
            None => 0,
        };
        if !fresh.restore_pin(CdnTrack::Video(video), self.cdn(CdnTrack::Video(quality))?)
            || self
                .cdn(CdnTrack::Audio(audio))
                .is_some_and(|old| !fresh.restore_pin(CdnTrack::Audio(sound), old))
        {
            return None;
        }
        self.live = fresh.live;
        self.videos = fresh.videos;
        self.audios = fresh.audios;
        self.video_tracks = fresh.video_tracks;
        self.audio_tracks = fresh.audio_tracks;
        Some((video, sound))
    }

    fn cdn_mut(&mut self, track: CdnTrack) -> Option<(&mut CdnRoutes, &mut String)> {
        Some(match (&mut self.live, track) {
            (Some(live), CdnTrack::Video(0)) => (&mut live.cdn, &mut self.videos.first_mut()?.1),
            (_, CdnTrack::Video(i)) => (
                &mut self.video_tracks.get_mut(i)?.cdn,
                &mut self.videos.get_mut(i)?.1,
            ),
            (_, CdnTrack::Audio(i)) => (
                &mut self.audio_tracks.get_mut(i)?.cdn,
                &mut self.audios.get_mut(i)?.1,
            ),
        })
    }

    pub(crate) fn select_cdn(&mut self, track: CdnTrack, choice: Option<usize>) -> bool {
        let Some((routes, url)) = self.cdn_mut(track) else {
            return false;
        };
        if let Some(index) = choice {
            if index >= routes.urls.len() {
                return false;
            }
            routes.switch(url, index);
        } else {
            routes.failed.fill(false);
        }
        routes.manual = choice.is_some();
        true
    }

    pub(crate) fn retry_video(&mut self, index: usize) -> Option<usize> {
        let (routes, url) = self.cdn_mut(CdnTrack::Video(index))?;
        if routes.manual() {
            return None;
        }
        if routes.advance(url) {
            return Some(index);
        }
        match self.quality_id(index)? {
            126 => self.video_tracks.iter().position(|t| t.id != 126),
            125 => self
                .video_tracks
                .iter()
                .position(|t| !matches!(t.id, 125 | 126)),
            _ => None,
        }
    }

    pub(crate) fn retry_audio(&mut self, index: usize) -> Option<usize> {
        let (routes, url) = self.cdn_mut(CdnTrack::Audio(index))?;
        if routes.manual() {
            return None;
        }
        if routes.advance(url) {
            return Some(index);
        }
        match self.audio_kind(index)? {
            FLAC => self
                .audio_index(REGULAR)
                .or_else(|| self.audio_index(DOLBY)),
            DOLBY => self.audio_index(REGULAR),
            _ => None,
        }
    }

    fn add_audio(&mut self, kind: &'static str, tracks: impl IntoIterator<Item = DashAudio>) {
        let Some((audio, url, track)) = tracks
            .into_iter()
            .filter_map(|audio| {
                let (url, track) = stream(kind, &audio.base_url, &audio.backup_urls)?;
                Some((audio, url, track))
            })
            .max_by_key(|(audio, _, _)| audio.bandwidth)
        else {
            return;
        };
        let label = match kind {
            DOLBY => "杜比音轨".into(),
            FLAC => "Hi-Res 无损".into(),
            _ => {
                let kbps = match audio.id {
                    30216 => 64,
                    30232 => 132,
                    30280 => 192,
                    _ => audio.bandwidth / 1000,
                };
                format!("普通 {kbps}K")
            }
        };
        self.audios.push((label, url));
        self.audio_tracks.push(track);
    }
    fn with_dash(
        mut self,
        dash: Option<Dash>,
        qualities: &[u32],
        labels: &[String],
    ) -> Result<Self, String> {
        let mut dash = dash.ok_or("没有可用的 DASH 流")?;
        dash.video.sort_by_key(|v| {
            // Dolby Vision dynamic metadata is not applied by the renderer.
            let priority = match v.id {
                125 => 2,
                126 => 0,
                _ => 1,
            };
            let preferred_codec = match v.id {
                125 | 126 => matches!(v.codecid, 12 | 13),
                _ => v.codecid == 7,
            };
            Reverse((priority, preferred_codec, v.bandwidth, v.id))
        });
        let mut seen = HashSet::new();
        for video in dash.video {
            if video.width == 0 || video.height == 0 || seen.contains(&video.id) {
                continue;
            }
            let Some((url, track)) = stream(video.id, &video.base_url, &video.backup_urls) else {
                continue;
            };
            seen.insert(video.id);
            let description = qualities
                .iter()
                .position(|id| *id == video.id)
                .and_then(|index| labels.get(index))
                .filter(|label| !label.trim().is_empty());
            let label = match video.id {
                126 => "杜比视界（仅基础层）".into(),
                125 if description.is_none() => "HDR".into(),
                _ => description
                    .cloned()
                    .unwrap_or_else(|| format!("{}P", video.height)),
            };
            self.videos.push((label, url));
            self.video_tracks.push(track);
        }
        if self.videos.is_empty() {
            return Err("没有可用的视频流".into());
        }
        self.add_audio(REGULAR, dash.audio);
        if let Some(dolby) = dash.dolby {
            self.add_audio(DOLBY, dolby.audio);
        }
        if let Some(flac) = dash.flac.filter(|flac| flac.display) {
            self.add_audio(FLAC, flac.audio);
        }
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rigili_bilibili::{DashVideo, PgcProgress, PgcUserStatus, RecommendVideo, VideoPage};
    use serde_json::{Value, json};

    type FixtureResult = Result<(), Box<dyn std::error::Error>>;

    fn video(id: u32, codecid: u32, bandwidth: u64, url: &str) -> DashVideo {
        DashVideo {
            id,
            codecid,
            bandwidth,
            base_url: url.into(),
            backup_urls: vec![],
            width: 1920,
            height: 1080,
            codecs: String::new(),
        }
    }

    fn dash() -> Dash {
        Dash {
            video: vec![video(80, 7, 1000, "https://cdn.invalid/avc")],
            audio: vec![],
            dolby: None,
            flac: None,
        }
    }

    impl Source {
        pub(crate) fn single_route_fixture(url: &str) -> Self {
            let mut tracks = dash();
            tracks.video[0].base_url = url.into();
            Self {
                bvid: "BVfixture".into(),
                cid: 42,
                ..Self::default()
            }
            .with_dash(Some(tracks), &[], &[])
            .expect("valid playback fixture")
        }

        pub(crate) fn cdn_fixture() -> Self {
            let mut dash = dash();
            dash.video[0].base_url = "https://v1.invalid/video".into();
            dash.video[0]
                .backup_urls
                .push("https://v2.invalid/video".into());
            dash.audio.push(DashAudio {
                id: 30280,
                bandwidth: 192000,
                codecs: String::new(),
                base_url: "https://a1.invalid/audio".into(),
                backup_urls: vec!["https://a2.invalid/audio".into()],
            });
            Self::default()
                .with_dash(Some(dash), &[], &[])
                .expect("valid CDN fixture")
        }
    }

    fn chapter_info() -> PlayerInfo {
        PlayerInfo {
            view_points: vec![rigili_bilibili::ViewPoint {
                kind: 2,
                from: Some(15.),
                to: None,
                content: "正片".into(),
            }],
            ..Default::default()
        }
    }

    #[test]
    fn refresh_targets_the_resolved_part_or_episode_and_never_a_local_file() {
        let mut source = Source::single_route_fixture("https://v.invalid/part");
        assert!(
            matches!(source.playback_request(), Some(PlaybackRequest::Video { bvid, cid: 42 }) if bvid == "BVfixture")
        );
        let id = EpisodeId {
            season_id: 3,
            ep_id: 7,
        };
        source.episode = Some(id);
        source.preview = true;
        assert!(
            matches!(source.playback_request(), Some(PlaybackRequest::Episode { id: ep, cid: 42, preview: true }) if ep == id)
        );
        assert!(Source::default().playback_request().is_none());
    }

    #[test]
    fn refresh_keeps_metadata_and_pinned_hosts_when_the_server_reorders_streams() -> FixtureResult {
        let mut current = Source::cdn_fixture();
        current.title = "选中的分 P".into();
        current.set_player_info(chapter_info());
        assert!(current.select_cdn(CdnTrack::Video(0), Some(1)));
        assert!(current.select_cdn(CdnTrack::Audio(0), Some(1)));
        let mut newer = dash();
        newer.video[0].base_url = "https://v2.invalid/video?new".into();
        newer.video[0]
            .backup_urls
            .push("https://v1.invalid/video?new".into());
        newer
            .video
            .push(video(125, 12, 2000, "https://v1.invalid/hdr"));
        newer.audio.push(DashAudio {
            id: 30280,
            bandwidth: 192000,
            codecs: String::new(),
            base_url: "https://a2.invalid/audio?new".into(),
            backup_urls: vec![],
        });
        let fresh = Source::default().with_dash(Some(newer.clone()), &[], &[])?;
        assert_eq!(current.replace_streams(fresh, 0, 0), Some((1, 0)));
        assert_eq!(current.title, "选中的分 P");
        assert_eq!(current.chapters.len(), 1);
        assert_eq!(current.videos[1].1, "https://v2.invalid/video?new");
        assert_eq!(current.audios[0].1, "https://a2.invalid/audio?new");
        assert_eq!(current.retry_video(1), None);
        assert_eq!(current.retry_audio(0), None);
        newer.audio[0].base_url = "https://other.invalid/audio".into();
        newer.video[0].base_url = "https://v2.invalid/video?later".into();
        let incompatible = Source::default().with_dash(Some(newer), &[], &[])?;
        assert_eq!(current.replace_streams(incompatible, 1, 0), None);
        assert_eq!(current.videos[1].1, "https://v2.invalid/video?new");
        assert_eq!(current.audios[0].1, "https://a2.invalid/audio?new");
        Ok(())
    }

    #[test]
    fn selects_usable_avc_per_quality_and_highest_regular_audio_first() -> Result<(), String> {
        let mut streams = dash();
        streams.video.extend([
            video(80, 12, 2000, "https://cdn.invalid/hevc"),
            video(120, 13, 4000, "https://cdn.invalid/4k"),
            video(64, 7, 500, "//cdn.invalid/720"),
            video(32, 7, 3000, "file:///private"),
        ]);
        streams.audio = vec![
            DashAudio {
                id: 30216,
                bandwidth: 64000,
                codecs: String::new(),
                base_url: "https://cdn.invalid/low".into(),
                backup_urls: vec![],
            },
            DashAudio {
                id: 30280,
                bandwidth: 192000,
                codecs: String::new(),
                base_url: String::new(),
                backup_urls: vec!["https://cdn.invalid/high".into()],
            },
        ];
        let source = Source::default().with_dash(
            Some(streams),
            &[120, 80],
            &["4K".into(), "高清".into()],
        )?;
        assert_eq!(source.videos.len(), 3);
        assert_eq!(
            source.videos[0],
            ("高清".into(), "https://cdn.invalid/avc".into())
        );
        assert_eq!(source.audios.len(), 1);
        assert_eq!(source.audios[0].1, "https://cdn.invalid/high");
        for (preferred, expected) in [
            (None, 80),
            (Some(120), 120),
            (Some(112), 80),
            (Some(74), 64),
            (Some(32), 64),
            (Some(127), 120),
        ] {
            let (quality, _) = source.preferred_tracks(preferred, None);
            assert_eq!(source.quality_id(quality), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn auto_hdr_keeps_sdr_and_uses_dolby_vision_only_on_request_or_as_last_resort() -> FixtureResult
    {
        let mut streams = dash();
        streams.video.push(video(126, 12, 5000, "//v.invalid/dv"));
        let sdr = Source::default().with_dash(Some(streams.clone()), &[], &[])?;
        assert_eq!(sdr.quality_id(sdr.preferred_tracks(None, None).0), Some(80));
        assert_eq!(
            sdr.quality_id(sdr.preferred_tracks(Some(127), None).0),
            Some(80)
        );
        let mut hdr = video(125, 12, 2000, "//v.invalid/hdr");
        hdr.backup_urls.push("//v.invalid/hdr2".into());
        streams
            .video
            .extend([hdr, video(125, 7, 3000, "//v.invalid/avc")]);
        let mut source = Source::default().with_dash(Some(streams), &[], &[])?;
        let (selected, _) = source.preferred_tracks(None, None);
        assert_eq!(
            source.videos[selected],
            ("HDR".into(), "https://v.invalid/hdr".into())
        );
        let (regular, _) = source.preferred_tracks(Some(80), None);
        assert_eq!(source.quality_id(regular), Some(80));
        let (dolby, _) = source.preferred_tracks(Some(126), None);
        assert_eq!(source.quality_id(dolby), Some(126));
        assert_eq!(source.retry_video(dolby), Some(selected));
        assert_eq!(source.retry_video(selected), Some(selected));
        assert_eq!(source.videos[selected].1, "https://v.invalid/hdr2");
        assert_eq!(source.retry_video(selected), Some(regular));
        assert_eq!(source.retry_video(regular), None);
        assert_eq!(source.preferred_tracks(Some(125), None).0, selected);
        Ok(())
    }

    #[test]
    fn legacy_preferences_round_trip_as_available_ids_not_menu_indices() -> FixtureResult {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/playurl.json"))?;
        let play: PlayUrl = serde_json::from_value(fixture["data"].take())?;
        let source = Source::default().with_dash(
            play.dash,
            &play.accept_quality,
            &play.accept_description,
        )?;
        let settings = json!({"preferred_quality": 120, "preferred_audio": "flac"});
        let (quality, audio) = source.preferred_tracks(
            serde_json::from_value(settings["preferred_quality"].clone())?,
            settings["preferred_audio"].as_str(),
        );
        assert_eq!(
            json!({
                "preferred_quality": source.quality_id(quality),
                "preferred_audio": source.audio_kind(audio),
            }),
            json!({"preferred_quality": 32, "preferred_audio": "regular"})
        );
        assert_eq!(source.quality_id(usize::MAX), None);
        assert_eq!(source.audio_kind(usize::MAX), None);
        Ok(())
    }

    fn audio_fixture() -> serde_json::Result<Dash> {
        serde_json::from_value(json!({
            "video": [{"id": 80, "width": 1920, "height": 1080, "bandwidth": 900000,
                "baseUrl": "//v.invalid/a", "backupUrl": [
                    "https://v.invalid/a", "file:///private", "//v.invalid/b",
                    " https://v.invalid/b ", "", "//v.invalid/c"
                ]}],
            "audio": [{"id": 30280, "bandwidth": 196608, "baseUrl": "//a.invalid/main"}],
            "dolby": {"audio": [
                {"id": 30250, "bandwidth": 100, "baseUrl": "//a.invalid/low"},
                {"id": 30250, "bandwidth": 200, "base_url": "file:///private",
                    "backup_url": ["", "//a.invalid/d1", "//a.invalid/d2"]},
                {"id": 30250, "bandwidth": 300, "baseUrl": "invalid"}
            ]},
            "flac": {"display": true, "audio": {
                "id": 30251, "bandwidth": 400, "baseUrl": "//a.invalid/f"
            }}
        }))
    }

    #[test]
    fn track_buttons_distinguish_quality_variants_and_keep_full_menu_names() -> FixtureResult {
        let mut dash = audio_fixture()?;
        dash.video.extend([
            video(116, 7, 1000, "//v.invalid/60"),
            video(112, 7, 500, "//v.invalid/plus"),
        ]);
        let source = Source::default().with_dash(
            Some(dash),
            &[112, 116, 80],
            &[
                "高清 1080P 高码率".into(),
                "高清 1080P60".into(),
                "高清 1080P".into(),
            ],
        )?;
        for (id, short, full) in [
            (80, "1080P", "高清 1080P"),
            (112, "1080P+", "高清 1080P 高码率"),
            (116, "1080P60", "高清 1080P60"),
        ] {
            let (index, _) = source.preferred_tracks(Some(id), None);
            assert_eq!(source.quality_short_label(index), Some(short));
            assert_eq!(source.videos[index].0, full);
        }
        for (kind, short) in [(REGULAR, "普通"), (DOLBY, "杜比音轨"), (FLAC, "Hi-Res")] {
            let (_, index) = source.preferred_tracks(None, Some(kind));
            assert_eq!(source.audio_short_label(index), Some(short));
        }
        Ok(())
    }

    #[test]
    fn falls_back_by_audio_tier_and_respects_flac_visibility() -> FixtureResult {
        let mut dash = audio_fixture()?;
        let choose = |dash: &Dash, preferred| -> Result<_, String> {
            let source = Source::default().with_dash(Some(dash.clone()), &[], &[])?;
            let (_, index) = source.preferred_tracks(None, Some(preferred));
            Ok(source.audio_kind(index))
        };
        assert_eq!(choose(&dash, "flac")?, Some("flac"));
        assert_eq!(choose(&dash, "unknown")?, Some("regular"));
        let mut no_dolby = dash.clone();
        no_dolby.dolby = None;
        assert_eq!(choose(&no_dolby, "dolby")?, Some("regular"));
        dash.flac.as_mut().ok_or("missing FLAC")?.display = false;
        assert_eq!(choose(&dash, "flac")?, Some("dolby"));
        dash.audio.clear();
        assert_eq!(choose(&dash, "regular")?, Some("dolby"));
        dash.dolby = None;
        assert_eq!(choose(&dash, "flac")?, None);
        Ok(())
    }

    #[test]
    fn auto_audio_uses_available_lossless_then_regular_without_overriding_preferences()
    -> FixtureResult {
        let mut dash = audio_fixture()?;
        let selected = |dash: &Dash, preferred| -> Result<_, String> {
            let source = Source::default().with_dash(Some(dash.clone()), &[], &[])?;
            let (_, audio) = source.preferred_tracks(None, preferred);
            Ok(source.audio_kind(audio))
        };
        assert_eq!(selected(&dash, None)?, Some(FLAC));
        assert_eq!(selected(&dash, Some(REGULAR))?, Some(REGULAR));
        assert_eq!(selected(&dash, Some(DOLBY))?, Some(DOLBY));
        dash.flac.as_mut().ok_or("missing FLAC")?.display = false;
        assert_eq!(selected(&dash, None)?, Some(REGULAR));
        dash.audio.clear();
        assert_eq!(selected(&dash, None)?, Some(DOLBY));
        dash.dolby = None;
        assert_eq!(selected(&dash, None)?, None);
        Ok(())
    }

    #[test]
    fn failed_audio_tries_its_backups_then_regular_without_consuming_video_urls() -> FixtureResult {
        let mut dash = audio_fixture()?;
        let flac = dash
            .flac
            .as_mut()
            .and_then(|f| f.audio.as_mut())
            .ok_or("missing FLAC")?;
        flac.backup_urls = vec!["//a.invalid/f".into(), "//a.invalid/f2".into()];
        let mut source = Source::default().with_dash(Some(dash), &[], &[])?;
        let (video, flac) = source.preferred_tracks(None, Some(FLAC));
        assert_eq!(source.retry_audio(flac), Some(flac));
        assert_eq!(source.audios[flac].1, "https://a.invalid/f2");
        let regular = source.retry_audio(flac).ok_or("missing fallback")?;
        assert_eq!(source.audio_kind(regular), Some(REGULAR));
        assert_eq!(source.retry_audio(regular), None);
        assert_eq!(source.retry_audio(usize::MAX), None);
        assert_eq!(source.preferred_tracks(None, Some(FLAC)), (video, flac));
        assert_eq!(source.videos[video].1, "https://v.invalid/a");
        assert_eq!(source.retry_video(video), Some(video));
        assert_eq!(source.videos[video].1, "https://v.invalid/b");
        Ok(())
    }

    #[test]
    fn audio_recovery_without_regular_terminates_after_dolby_backups() -> FixtureResult {
        let mut dash = audio_fixture()?;
        dash.audio.clear();
        let mut source = Source::default().with_dash(Some(dash), &[], &[])?;
        let (_, flac) = source.preferred_tracks(None, None);
        let dolby = source.retry_audio(flac).ok_or("missing fallback")?;
        assert_eq!(source.audio_kind(dolby), Some(DOLBY));
        assert_eq!(source.retry_audio(dolby), Some(dolby));
        assert_eq!(source.audios[dolby].1, "https://a.invalid/d2");
        assert_eq!(source.retry_audio(dolby), None);
        Ok(())
    }

    #[test]
    fn cdn_failover_is_per_track_deduplicated_and_finite() -> FixtureResult {
        let mut dash = audio_fixture()?;
        dash.video.push(video(64, 7, 500, "//v.invalid/other"));
        let mut source = Source::default().with_dash(Some(dash), &[], &[])?;
        let (v, a) = source.preferred_tracks(Some(80), Some("dolby"));
        let video = CdnTrack::Video(v);
        let urls = [
            "https://v.invalid/a",
            "https://v.invalid/b",
            "https://v.invalid/c",
        ];
        let routes = source.cdn(video).ok_or("missing video routes")?;
        assert_eq!(routes.urls().as_ref(), urls);
        assert_eq!(routes.current(), 0);
        assert!(!routes.manual());
        assert_eq!(source.videos[v].1, urls[0]);
        assert_eq!(source.retry_video(usize::MAX), None);
        assert_eq!(source.retry_audio(0), None);
        assert_eq!(source.retry_video(v), Some(v));
        assert_eq!(source.videos[v].1, urls[1]);
        assert_eq!(source.audios[a].1, "https://a.invalid/d1");
        assert_eq!(source.retry_audio(a), Some(a));
        assert_eq!(source.retry_audio(a), source.audio_index(REGULAR));
        assert_eq!(source.audios[a].1, "https://a.invalid/d2");
        assert_eq!(source.retry_video(v), Some(v));
        assert_eq!(source.retry_video(v), None);
        assert_eq!(source.videos[v].1, urls[2]);
        let routes = source.cdn(video).ok_or("missing video routes")?;
        assert_eq!(routes.urls().as_ref(), urls);
        assert_eq!(routes.current(), 2);
        assert_eq!(source.quality_id(v), Some(80));
        assert_eq!(source.audio_kind(a), Some("dolby"));
        Ok(())
    }

    #[test]
    fn manual_routes_are_independent_and_auto_keeps_the_current_url() -> FixtureResult {
        let mut dash = audio_fixture()?;
        dash.video.push(video(125, 12, 2000, "//v.invalid/hdr"));
        let mut source = Source::default().with_dash(Some(dash), &[], &[])?;
        let (v, a) = source.preferred_tracks(Some(80), Some(DOLBY));
        let video = CdnTrack::Video(v);
        let audio = CdnTrack::Audio(a);
        assert!(source.select_cdn(video, Some(1)));
        assert!(source.select_cdn(audio, Some(1)));
        assert!(!source.select_cdn(video, Some(3)));
        assert!(!source.select_cdn(CdnTrack::Audio(usize::MAX), None));
        for track in [video, audio] {
            let routes = source.cdn(track).ok_or("missing routes")?;
            assert!(routes.manual());
            assert_eq!(routes.current(), 1);
        }
        assert_eq!(source.retry_video(v), None);
        assert_eq!(source.retry_audio(a), None);
        assert!(source.select_cdn(video, None));
        assert!(!source.cdn(video).ok_or("missing video")?.manual());
        assert_eq!(source.videos[v].1, "https://v.invalid/b");
        assert_eq!(source.retry_video(v), Some(v));
        assert_eq!(source.videos[v].1, "https://v.invalid/a");
        assert_eq!(source.retry_video(v), Some(v));
        assert_eq!(source.videos[v].1, "https://v.invalid/c");
        assert_eq!(source.retry_video(v), None);
        assert_eq!(source.retry_audio(a), None);
        assert_eq!(source.audios[a].1, "https://a.invalid/d2");
        assert!(source.select_cdn(audio, None));
        assert_eq!(source.retry_audio(a), Some(a));
        assert_eq!(source.audios[a].1, "https://a.invalid/d1");
        assert_eq!(source.retry_audio(a), source.audio_index(REGULAR));
        Ok(())
    }

    #[test]
    fn pinning_blocks_downgrades_and_explicit_auto_retries_failed_routes() -> FixtureResult {
        let mut dash = audio_fixture()?;
        dash.video[0].id = 125;
        dash.video.push(video(80, 7, 500, "//v.invalid/sdr"));
        let mut source = Source::default().with_dash(Some(dash), &[], &[])?;
        let (hdr, flac) = source.preferred_tracks(None, None);
        let (sdr, _) = source.preferred_tracks(Some(80), None);
        let video = CdnTrack::Video(hdr);
        let audio = CdnTrack::Audio(flac);
        assert_eq!(source.retry_video(hdr), Some(hdr));
        assert!(source.select_cdn(video, Some(1)));
        assert!(source.select_cdn(audio, Some(0)));
        assert_eq!(source.retry_video(hdr), None);
        assert_eq!(source.retry_audio(flac), None);
        assert!(source.select_cdn(video, None));
        assert_eq!(source.retry_video(hdr), Some(hdr));
        assert_eq!(source.videos[hdr].1, "https://v.invalid/a");
        assert_eq!(source.retry_video(hdr), Some(hdr));
        assert_eq!(source.videos[hdr].1, "https://v.invalid/c");
        assert_eq!(source.retry_video(hdr), Some(sdr));
        assert!(source.select_cdn(video, Some(0)));
        assert_eq!(source.videos[hdr].1, "https://v.invalid/a");
        assert_eq!(source.retry_video(hdr), None);
        assert!(source.select_cdn(audio, None));
        assert_eq!(source.retry_audio(flac), source.audio_index(REGULAR));
        Ok(())
    }

    #[tokio::test]
    async fn only_missing_dash_gets_one_more_playback_request() -> FixtureResult {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/playurl.json"))?;
        let ready: PlayUrl = serde_json::from_value(fixture["data"].take())?;
        let missing: PlayUrl = serde_json::from_value(json!({"dash": null}))?;
        for (first, second, calls, playable) in [
            (&ready, &missing, 1, true),
            (&missing, &ready, 2, true),
            (&missing, &missing, 2, false),
        ] {
            let mut attempts = 0;
            let play = playback_url(|| {
                attempts += 1;
                std::future::ready(Ok(if attempts == 1 { first } else { second }.clone()))
            })
            .await?;
            assert_eq!(attempts, calls);
            assert_eq!(play.dash.is_some(), playable);
        }
        let mut attempts = 0;
        let denied = playback_url(|| {
            attempts += 1;
            std::future::ready(Err(ApiError::Bilibili {
                code: -101,
                message: "未登录".into(),
            }))
        })
        .await;
        assert!(denied.is_err_and(|error| error.is_login_required()));
        assert_eq!(attempts, 1);
        Ok(())
    }

    #[test]
    fn remembered_part_only_applies_to_default_opens() -> FixtureResult {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/view.json"))?;
        let detail = VideoDetail {
            view: serde_json::from_value(fixture["data"].take())?,
            ..Default::default()
        };
        let first = detail.view.cid;
        let second = detail.view.pages[1].cid;
        let open = |cid, last| {
            video_source(
                detail.clone(),
                &video_target(detail.view.bvid.clone(), cid),
                last,
            )
        };
        let source = open(0, Some(second))?;
        assert_eq!((source.cid, source.duration), (second, 2881.));
        assert_eq!(open(first, Some(second))?.cid, second);
        assert_eq!(open(second, Some(first))?.cid, second);
        assert_eq!(open(first, None)?.cid, first);
        assert_eq!(open(0, Some(99))?.cid, first);
        assert!(open(99, Some(second)).is_err());
        Ok(())
    }

    #[test]
    fn history_checks_the_current_parts_before_requesting_streams() -> FixtureResult {
        let mut fixture: Value =
            serde_json::from_str(include_str!("../../bilibili/fixtures/view.json"))?;
        let mut detail = VideoDetail {
            view: serde_json::from_value(fixture["data"].take())?,
            ..Default::default()
        };
        let bvid = detail.view.bvid.clone();
        let first = detail.view.cid;
        let second = detail.view.pages[1].cid;
        let history = |cid| Target::History {
            bvid: bvid.clone(),
            cid,
        };
        let uploads = video_target(bvid.clone(), 0);
        let resumed = video_source(detail.clone(), &history(second), Some(first))?;
        assert_eq!((resumed.cid, resumed.duration), (second, 2881.));
        assert_eq!(
            video_source(detail.clone(), &history(first), Some(second))?.cid,
            first
        );
        for last in [None, Some(second), Some(99)] {
            let expected = video_source(detail.clone(), &uploads, last)?;
            for cid in [0, 99] {
                let actual = video_source(detail.clone(), &history(cid), last)?;
                assert_eq!(
                    (actual.cid, actual.duration),
                    (expected.cid, expected.duration)
                );
            }
        }
        detail.view.pages.clear();
        let changed = video_source(detail.clone(), &history(second), Some(second))?;
        assert_eq!(
            (changed.cid, changed.duration),
            (first, detail.view.duration as f64)
        );
        detail.view.cid = 0;
        assert!(video_source(detail, &history(second), Some(second)).is_err());
        Ok(())
    }

    #[test]
    fn part_numbers_only_fill_blank_titles() {
        let mut page = VideoPage {
            cid: 22,
            page: 2,
            part: " 神秘p2 ".into(),
            duration: 22,
        };
        assert_eq!(part_label(&page), "神秘p2");
        page.part = "P2 手记".into();
        assert_eq!(part_label(&page), "P2 手记");
        page.part = "  ".into();
        assert_eq!(part_label(&page), "P2");
    }

    #[test]
    fn preserves_part_and_related_ids_and_uses_part_duration() -> Result<(), String> {
        let detail = VideoDetail {
            view: VideoInfo {
                bvid: "BV1".into(),
                aid: 8,
                cid: 11,
                duration: 600,
                pages: vec![
                    VideoPage {
                        cid: 11,
                        page: 1,
                        part: "A".into(),
                        duration: 500,
                    },
                    VideoPage {
                        cid: 22,
                        page: 2,
                        part: "B".into(),
                        duration: 100,
                    },
                ],
                ..Default::default()
            },
            related: vec![RecommendVideo {
                bvid: "BV2".into(),
                cid: 33,
                ..Default::default()
            }],
            ..Default::default()
        };
        let target = |cid| video_target("BV1".into(), cid);
        assert_eq!(video_source(detail.clone(), &target(0), None)?.cid, 11);
        assert!(video_source(detail.clone(), &target(99), None).is_err());
        let mut source = video_source(detail, &target(22), None)?;
        source.set_player_info(chapter_info());
        assert_eq!(source.chapters[0].title, "正片");
        let next = source.part_metadata(&target(11)).ok_or("missing part")?;
        assert!(next.chapters.is_empty() && next.subtitles.is_none());
        assert_eq!((source.aid, source.cid, source.duration), (8, 22, 100.));
        assert_eq!(source.parts[1].0, "B");
        assert_eq!(source.parts[1].1, video_target("BV1".into(), 22));
        assert_eq!(source.related()[0].bvid, "BV2");
        assert_eq!(source.related()[0].cid, 33);
        Ok(())
    }

    #[test]
    fn details_belong_to_the_current_video_and_keep_their_related_metadata() -> Result<(), String> {
        let mut detail = VideoDetail::default();
        detail.view.aid = 10;
        detail.view.cid = 20;
        detail.view.owner.mid = 30;
        detail.view.stat.reply = 24;
        detail.related = vec![
            RecommendVideo::default(),
            RecommendVideo {
                bvid: "BV2".into(),
                cid: 33,
                ..Default::default()
            },
        ];
        let mut source = video_source(detail.clone(), &video_target("BV1".into(), 0), None)?;
        assert_eq!(source.author(), Some(30));
        assert_eq!(source.comment_count(), 24);
        assert_eq!(source.related().len(), 1);
        assert_eq!(source.related()[0].bvid, "BV2");
        assert_eq!(source.related()[0].cid, 33);
        detail.view.stat.reply = 26;
        detail.view.bvid = "BV3".into();
        assert!(!source.update_detail(detail.clone()));
        detail.view.bvid = "BV1".into();
        detail.view.aid = 99;
        assert!(!source.update_detail(detail.clone()));
        assert_eq!(source.comment_count(), 24);
        detail.view.aid = 10;
        assert!(source.update_detail(detail));
        assert_eq!(source.comment_count(), 26);
        Ok(())
    }

    #[test]
    fn related_pages_skip_invalid_current_and_duplicate_videos_and_stop_at_the_end() {
        let video = |id: &str, cid| RecommendVideo {
            bvid: id.into(),
            cid,
            ..Default::default()
        };
        let mut source = Source {
            aid: 1,
            bvid: "BV1".into(),
            ..Default::default()
        };
        let mut detail = VideoDetail::default();
        detail.view.aid = 1;
        detail.view.bvid = "BV1".into();
        detail.related = vec![
            video("BV1", 1),
            video("BV2", 2),
            video("BV2", 3),
            video("", 4),
            video("BV3", 0),
        ];
        assert!(source.update_detail(detail));
        assert_eq!(source.next_related, Some(1));
        assert_eq!(source.related().len(), 1);
        source.append_related(vec![video("BV1", 1), video("BV2", 3), video("BV3", 4)], 3);
        assert_eq!(source.next_related, Some(2));
        assert_eq!(
            source.related().iter().map(|v| v.cid).collect::<Vec<_>>(),
            [2, 4]
        );
        let mut repeated = source.clone();
        repeated.append_related(vec![video("BV2", 2), video("BV3", 4)], 2);
        assert_eq!(repeated.next_related, None);
        source.append_related(vec![video("BV4", 5)], 3);
        assert_eq!(source.related().len(), 3);
        assert_eq!(source.next_related, None);
        assert_eq!(repeated.related().len(), 2);
    }

    #[test]
    fn explicit_seconds_override_milliseconds_and_resume_skips_edges() {
        let info = |ms| {
            Some(PlayerInfo {
                last_play_time: ms,
                ..Default::default()
            })
        };
        assert_eq!(
            resume(Some(0.), info(12000.).as_ref(), None, 100.),
            Some(0.)
        );
        assert_eq!(
            resume(None, info(12500.).as_ref(), Some(6.), 100.),
            Some(12.5)
        );
        assert_eq!(resume(None, info(2000.).as_ref(), None, 100.), None);
        assert_eq!(resume(None, info(90000.).as_ref(), None, 100.), None);
        assert_eq!(resume(None, None, Some(12.5), 100.), Some(12.5));
    }

    #[test]
    fn selects_exact_episode_or_season_progress_without_cross_episode_resume() -> Result<(), String>
    {
        let season = PgcSeason {
            season_id: 42,
            title: "番剧".into(),
            episodes: vec![
                PgcEpisode::default(),
                PgcEpisode {
                    ep_id: 1,
                    aid: 7,
                    cid: 11,
                    bvid: "BV1".into(),
                    ..Default::default()
                },
                PgcEpisode {
                    ep_id: 2,
                    aid: 8,
                    cid: 22,
                    bvid: "BV2".into(),
                    ..Default::default()
                },
            ],
            user_status: PgcUserStatus {
                progress: Some(PgcProgress {
                    last_ep_id: 2,
                    last_time_seconds: 15.,
                }),
            },
        };
        let play = PgcPlayUrl {
            dash: Some(dash()),
            timelength: 100_000,
            ..Default::default()
        };
        let build = |requested, play| {
            let ep = select_episode(&season, requested).ok_or("episode missing")?;
            episode_source(
                &season,
                ep,
                VideoDetail::default(),
                play,
                Some(chapter_info()),
                None,
            )
        };
        let source = build(None, play.clone())?;
        assert_eq!(
            (source.aid, source.cid, source.bvid.as_str()),
            (8, 22, "BV2")
        );
        assert_eq!(source.start, Some(15.));
        assert_eq!(source.chapters[0].title, "正片");
        assert_eq!(
            source.episode,
            Some(EpisodeId {
                season_id: 42,
                ep_id: 2
            })
        );
        assert!(!source.skip_history);
        let mut ambiguous = season.clone();
        ambiguous.episodes.push(season.episodes[2].clone());
        let duplicate = episode_source(
            &ambiguous,
            &season.episodes[2],
            VideoDetail::default(),
            play.clone(),
            None,
            None,
        )?;
        assert!(duplicate.skip_history);
        assert_eq!(source.quality_id(0), Some(80));
        assert_eq!(source.audio_kind(0), None);
        assert_eq!(source.parts.len(), 2);
        assert_eq!(source.parts[0].1, Target::Episode(1));
        let requested = redirect_episode("https://www.bilibili.com/bangumi/play/ep1?from=x#part")?;
        assert_eq!(build(requested, play.clone())?.start, None);
        assert!(build(Some(99), play.clone()).is_err());
        let preview = build(
            None,
            PgcPlayUrl {
                is_preview: 1,
                ..play.clone()
            },
        )?;
        assert!(preview.title.contains("试看"));
        assert!(preview.skip_history);
        assert_eq!(preview.start, None);
        assert!(
            build(
                None,
                PgcPlayUrl {
                    is_drm: true,
                    ..play
                }
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn live_retries_only_the_current_quality_on_backup_lines() -> Result<(), String> {
        let mut source = live_source(
            42,
            LivePlayback {
                current_qn: 400,
                qualities: vec![LiveQuality {
                    qn: 400,
                    label: "蓝光".into(),
                }],
                urls: vec![
                    "//a.invalid/main".into(),
                    "https://a.invalid/main".into(),
                    "file:///private".into(),
                    "https://b.invalid/backup".into(),
                ],
            },
        )?;
        assert_eq!(source.preferred_tracks(Some(80), Some(FLAC)), (0, 0));
        assert_eq!(source.videos.len(), 1);
        let video = CdnTrack::Video(0);
        assert!(source.cdn(CdnTrack::Audio(0)).is_none());
        assert!(!source.select_cdn(CdnTrack::Video(1), Some(0)));
        assert_eq!(source.cdn(video).ok_or("missing live")?.urls().len(), 2);
        assert_eq!(source.retry_video(1), None);
        assert_eq!(source.retry_video(0), Some(0));
        assert_eq!(
            source.videos[0],
            ("蓝光".into(), "https://b.invalid/backup".into())
        );
        assert_eq!(source.retry_video(0), None);
        assert!(source.select_cdn(video, Some(0)));
        assert_eq!(source.videos[0].1, "https://a.invalid/main");
        assert_eq!(source.retry_video(0), None);
        assert!(source.select_cdn(video, None));
        assert_eq!(source.retry_video(0), Some(0));
        assert_eq!(source.retry_video(0), None);
        Ok(())
    }

    #[test]
    fn keeps_local_and_live_inputs_separate_and_errors_private() -> Result<(), String> {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/src/source.rs");
        let mut local = local_source(file)?;
        assert_eq!(local.title, "source.rs");
        assert_eq!((local.aid, local.cid), (0, 0));
        assert!(Path::new(&local.videos[0].1).is_absolute());
        assert!(local.cdn(CdnTrack::Video(0)).is_none());
        assert!(!local.select_cdn(CdnTrack::Video(0), Some(0)));
        assert!(local_source(env!("CARGO_MANIFEST_DIR")).is_err());
        let url = "https://live.invalid/stream?token=private";
        assert!(local_source(url).is_err_and(|error| !error.contains("private")));
        assert!(
            live_source(
                123,
                LivePlayback {
                    urls: vec![file.into()],
                    ..Default::default()
                }
            )
            .is_err()
        );
        let live = live_source(
            123,
            LivePlayback {
                urls: vec![url.into()],
                ..Default::default()
            },
        )?;
        assert_eq!((live.aid, live.cid), (0, 0));
        assert_eq!(live.videos[0].1, url);
        assert!(live.audios.is_empty());
        for mut source in [local, live] {
            assert_eq!(source.preferred_tracks(Some(80), Some("flac")), (0, 0));
            assert_eq!(source.quality_id(0), None);
            assert_eq!(source.audio_kind(0), None);
            assert_eq!(source.retry_video(0), None);
            assert_eq!(source.retry_audio(0), None);
        }
        Ok(())
    }
}
