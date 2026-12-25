//! What a broadcast needs from YouTube, behind a trait so the rest can be tested without it.

use crate::tube::media_cache::MediaFetchError;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use mchub_youtube::live::{
    broadcast_id, hls_segment_durations, live_segment_url, select_live_formats,
    smallest_hls_rendition, LiveCaption, LiveFacts,
};
use mchub_youtube::{
    validate_googlevideo_url, ClientProfile, ExtractedPlayer, FormatSelection, MediaFormat,
    YouTubeEngine, YouTubeError,
};
use reqwest::Method;

/// One extraction of a broadcast: where its segments are fetched and until when.
#[derive(Clone, Debug)]
pub struct Source {
    /// Which run of the broadcast this is; media times are only comparable within one.
    pub run: String,
    pub facts: LiveFacts,
    pub formats: FormatSelection,
    pub hls_url: Option<String>,
    pub profile: ClientProfile,
    /// Unix time the URLs stop working.
    pub expires_at: i64,
}

/// Something a player can ask segments of.
pub enum Representation<'a> {
    Media(&'a MediaFormat),
    Caption(&'a LiveCaption),
}

impl Source {
    /// `None` when the player has nothing a DASH player could follow the broadcast with.
    pub fn new(player: &ExtractedPlayer, profile: &ClientProfile, max_height: u16) -> Option<Self> {
        let facts = player.live.clone()?;
        let formats = select_live_formats(&player.formats, max_height);
        if !formats.supports_dash() {
            return None;
        }
        let lead = formats.video.first()?;
        Some(Self {
            run: broadcast_id(&lead.url).unwrap_or_else(|| player.video.video_id.clone()),
            expires_at: lead
                .url_expiry()
                .unwrap_or_else(|| player.expires_at.timestamp()),
            facts,
            formats,
            hls_url: player.hls_manifest_url.clone(),
            profile: profile.clone(),
        })
    }

    pub fn representation(&self, id: &str) -> Option<Representation<'_>> {
        self.formats
            .video
            .iter()
            .chain(&self.formats.audio)
            .find(|f| f.representation_id() == id)
            .map(Representation::Media)
            .or_else(|| {
                let caption = self.facts.captions.iter().find(|c| c.id == id);
                caption.map(Representation::Caption)
            })
    }

    /// The format segment headers are read from. Its times are the broadcast's: the smallest
    /// picture, and fMP4 if there is any, because that also says how long a segment is.
    pub fn clock_format(&self) -> &MediaFormat {
        let smallest = |mp4: bool| {
            self.formats
                .video
                .iter()
                .rev()
                .find(|f| !mp4 || f.mime_type == "video/mp4")
        };
        smallest(true)
            .or_else(|| smallest(false))
            .unwrap_or(&self.formats.audio[0])
    }

    pub fn segment_ms(&self) -> u64 {
        (self.facts.segment_secs * 1000.0).round().max(100.0) as u64
    }
}

/// The player's answer about a broadcast somebody is already watching.
pub struct Refreshed {
    pub on_air: bool,
    pub source: Option<Source>,
}

/// Part of a segment to fetch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    /// Response headers only.
    Head,
    /// The first bytes, up to this many.
    Start(u64),
    /// Everything from this offset on.
    From(u64),
}

pub struct Answer {
    pub status: u16,
    pub len: Option<u64>,
    /// The newest segment there is, and when it starts.
    pub head_seq: Option<u64>,
    pub head_ms: Option<u64>,
    /// The segment this answer holds.
    pub seq: Option<u64>,
    pub body: BoxStream<'static, Result<Bytes, MediaFetchError>>,
}

pub trait Origin: Send + Sync + 'static {
    /// Segment `seq` of a format, or whatever is newest. YouTube holds a request for the
    /// segment after the newest one until it exists.
    fn get(
        &self,
        url: &str,
        profile: &ClientProfile,
        seq: Option<u64>,
        part: Part,
    ) -> BoxFuture<'static, Result<Answer, MediaFetchError>>;

    /// Exact lengths of the segments in the HLS window, and the number of the first one.
    fn durations(&self, source: &Source) -> BoxFuture<'static, Option<(u64, Vec<u64>)>>;

    /// YouTube refused `url` of `source` before its time. Call it before [`Self::refresh`], which
    /// then does not come back with URLs of the same limited session.
    fn refused(&self, video_id: &str, source: &Source, url: &str);

    /// Asks the player again. `awaited`: a viewer's segment waits for the answer.
    fn refresh(
        &self,
        video_id: &str,
        awaited: bool,
    ) -> BoxFuture<'static, Result<Refreshed, YouTubeError>>;
}

pub struct YouTubeOrigin(pub YouTubeEngine);

impl Origin for YouTubeOrigin {
    fn get(
        &self,
        url: &str,
        profile: &ClientProfile,
        seq: Option<u64>,
        part: Part,
    ) -> BoxFuture<'static, Result<Answer, MediaFetchError>> {
        let url = match seq {
            Some(seq) => live_segment_url(url, seq),
            None => validate_googlevideo_url(url),
        };
        let http = self.0.media_http().clone();
        let headers = profile.media_headers();
        Box::pin(async move {
            let url = url.map_err(|e| MediaFetchError::Upstream(e.to_string()))?;
            let itag = url.query_pairs().find(|(k, _)| k == "itag");
            let itag = itag.map(|(_, v)| v.into_owned()).unwrap_or_default();
            let (method, range) = match part {
                Part::Head => (Method::HEAD, None),
                Part::Start(len) => (Method::GET, Some(format!("bytes=0-{}", len - 1))),
                Part::From(0) => (Method::GET, None),
                Part::From(at) => (Method::GET, Some(format!("bytes={at}-"))),
            };
            let mut request = http
                .request(method, url)
                .header("Accept", "*/*")
                .header("Accept-Encoding", "identity");
            for (name, value) in headers {
                request = request.header(name, value);
            }
            if let Some(range) = range {
                request = request.header("Range", range);
            }
            // The engine's error text has the signed URL removed.
            let failed =
                |e: reqwest::Error| MediaFetchError::Upstream(YouTubeError::from(e).to_string());
            let asked = std::time::Instant::now();
            let response = request.send().await.map_err(failed)?;
            tracing::trace!(seq, ?part, itag, status = %response.status(), ms = asked.elapsed().as_millis() as u64, "live request");
            let number = |name: &str| response.headers().get(name)?.to_str().ok()?.parse().ok();
            Ok(Answer {
                status: response.status().as_u16(),
                len: response.content_length(),
                head_seq: number("x-head-seqnum"),
                head_ms: number("x-head-time-millis"),
                seq: number("x-sequence-num"),
                body: response
                    .bytes_stream()
                    .map(move |chunk| chunk.map_err(failed))
                    .boxed(),
            })
        })
    }

    fn durations(&self, source: &Source) -> BoxFuture<'static, Option<(u64, Vec<u64>)>> {
        let engine = self.0.clone();
        let master = source.hls_url.clone();
        let client = source.profile.key.clone();
        Box::pin(async move {
            let (text, base) = engine
                .fetch_hls_playlist(&master?, Some(&client))
                .await
                .ok()?;
            let rendition = smallest_hls_rendition(&text, &base)?;
            let (text, _) = engine
                .fetch_hls_playlist(rendition.as_str(), Some(&client))
                .await
                .ok()?;
            hls_segment_durations(&text)
        })
    }

    fn refused(&self, video_id: &str, source: &Source, url: &str) {
        let mut formats = source.formats.video.iter().chain(&source.formats.audio);
        if let Some(format) = formats.find(|f| f.url == url) {
            self.0
                .note_media_refused(video_id, &source.profile.key, format);
        }
    }

    fn refresh(
        &self,
        video_id: &str,
        awaited: bool,
    ) -> BoxFuture<'static, Result<Refreshed, YouTubeError>> {
        let engine = self.0.clone();
        let video_id = video_id.to_string();
        Box::pin(async move {
            let (player, profile) = engine.refresh_player(&video_id, awaited).await?;
            Ok(Refreshed {
                on_air: player.is_live,
                source: Source::new(&player, &profile, engine.config().max_height),
            })
        })
    }
}
