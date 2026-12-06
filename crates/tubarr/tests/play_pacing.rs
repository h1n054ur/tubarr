//! Reads of one stream URL are paced, and a 401 in the middle of a read is googlevideo's request
//! rate limit rather than a dead URL (#59). googlevideo answers 401 once a URL gets about 100 range
//! requests within a second or two. The fake googlevideo here applies the same rule with a small
//! count and a short window, and serves the fixture files with every fragment padded past
//! `MOOF_GAP`, so each fragment's moof is its own request as on a real episode.

mod support;

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use support::mp4::{be32, walk};
use tubarr::{
    activity::{Activity, ActivityLog, StreamStage},
    play::{PlayConfig, PlayState, router},
    ratelimit::{RateLimitConfig, RateLimiter},
    resolver::{MemoryCache, Resolver, YtDlp},
    store::Db,
};

const ID: &str = "0eD-GQCutAU";
/// Bytes added to the end of every fragment, more than `MOOF_GAP` (512 KiB), so no two moof reads
/// are joined into one request.
const PAD: u32 = 600_000;

static VIDEO: LazyLock<Vec<u8>> =
    LazyLock::new(|| padded(include_bytes!("fixtures/play/video-137.mp4"), PAD));
static AUDIO: LazyLock<Vec<u8>> =
    LazyLock::new(|| padded(include_bytes!("fixtures/play/audio-140.mp4"), PAD));

/// A fragmented MP4 with `extra` zero bytes at the end of every mdat, the sidx sizes grown to
/// match and the mfra left out (its offsets would be stale, and Tubarr does not read it). The
/// fixtures set default-base-is-moof, so the sample offsets stay right.
fn padded(src: &[u8], extra: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for (kind, start, end) in walk(src, 0, src.len()) {
        let b = &src[start..end];
        match kind.as_str() {
            "sidx" => {
                let mut s = b.to_vec();
                // Header, version and flags, reference id, timescale, then the earliest
                // presentation time and first offset (32 bits each in version 0, 64 in 1).
                let reserved = if s[8] == 0 { 28 } else { 36 };
                let count = u16::from_be_bytes([s[reserved + 2], s[reserved + 3]]) as usize;
                for i in 0..count {
                    let at = reserved + 4 + i * 12;
                    let v = be32(&s, at);
                    let size = (v & 0x7fff_ffff) + extra;
                    s[at..at + 4].copy_from_slice(&((v & 0x8000_0000) | size).to_be_bytes());
                }
                out.extend_from_slice(&s);
            }
            "mdat" => {
                assert_ne!(be32(b, 0), 1, "the fixtures use 32-bit mdat sizes");
                out.extend_from_slice(&(b.len() as u32 + extra).to_be_bytes());
                out.extend_from_slice(&b[4..]);
                out.resize(out.len() + extra as usize, 0);
            }
            "mfra" => {}
            _ => out.extend_from_slice(b),
        }
    }
    out
}

/// One request the fake googlevideo saw, and what it answered.
#[derive(Debug, Clone)]
struct Seen {
    at: Instant,
    file: String,
    sig: String,
    range: String,
    status: StatusCode,
}

/// Requests to one URL, counted from 1, that are answered with `status`.
#[derive(Debug, Clone)]
struct Refusal {
    /// `v.mp4` or `a.mp4`, or both when `None`.
    file: Option<&'static str>,
    sig: &'static str,
    /// The first refused request number.
    from: usize,
    /// The last refused request number, or every later one when `None`.
    to: Option<usize>,
    status: StatusCode,
    /// Only reads that do not start at byte 0, so the head reads still work.
    past_head: bool,
}

impl Refusal {
    /// Every request to `sig`, both files.
    fn all(sig: &'static str, status: StatusCode) -> Self {
        Self {
            file: None,
            sig,
            from: 1,
            to: None,
            status,
            past_head: false,
        }
    }

    /// Requests to the video file of `sig` from number `from` on.
    fn video_from(sig: &'static str, from: usize, status: StatusCode) -> Self {
        Self {
            file: Some("v.mp4"),
            sig,
            from,
            to: None,
            status,
            past_head: false,
        }
    }
}

#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<Seen>>,
    /// Arrival times by URL (`<file> sig=<sig>`), for the request numbers and the rate rule.
    arrivals: Mutex<HashMap<String, Vec<Instant>>>,
    /// googlevideo's trip: a request that makes more than `.0` to its URL within `.1` answers 401.
    /// Refused requests count too.
    rate: Mutex<Option<(usize, Duration)>>,
    refusals: Mutex<Vec<Refusal>>,
}

impl Upstream {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn trip_above(&self, max: usize, window: Duration) {
        *self.rate.lock().unwrap() = Some((max, window));
    }

    fn refuse(&self, refusal: Refusal) {
        self.refusals.lock().unwrap().push(refusal);
    }

    /// The requests answered `status`.
    fn answered(&self, status: StatusCode) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.status == status)
            .collect()
    }

    /// How often each range of `file` and `sig` was asked for.
    fn range_counts(&self, file: &str, sig: &str) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for s in self.seen() {
            if s.file == file && s.sig == sig {
                *counts.entry(s.range).or_default() += 1;
            }
        }
        counts
    }

    fn sig_seen(&self, sig: &str) -> bool {
        self.seen().iter().any(|s| s.sig == sig)
    }
}

async fn upstream_file(
    State(up): State<Arc<Upstream>>,
    Path(name): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let sig = query.get("sig").cloned().unwrap_or_default();
    let data: &[u8] = match name.as_str() {
        "v.mp4" => &VIDEO,
        "a.mp4" => &AUDIO,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let range = headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let now = Instant::now();
    let (number, recent) = {
        let mut arrivals = up.arrivals.lock().unwrap();
        let times = arrivals.entry(format!("{name} sig={sig}")).or_default();
        times.push(now);
        let window = up.rate.lock().unwrap().map(|(_, w)| w);
        let recent = window.map_or(0, |w| {
            times.iter().filter(|t| now.duration_since(**t) < w).count()
        });
        (times.len(), recent)
    };
    let refused = up
        .refusals
        .lock()
        .unwrap()
        .iter()
        .find(|r| {
            r.file.is_none_or(|f| f == name)
                && r.sig == sig
                && number >= r.from
                && r.to.is_none_or(|to| number <= to)
                && !(r.past_head && range.starts_with("bytes=0-"))
        })
        .map(|r| r.status);
    let tripped = up.rate.lock().unwrap().is_some_and(|(max, _)| recent > max);
    let status = match (refused, tripped) {
        (Some(status), _) => status,
        (None, true) => StatusCode::UNAUTHORIZED,
        (None, false) => StatusCode::PARTIAL_CONTENT,
    };
    up.seen.lock().unwrap().push(Seen {
        at: now,
        file: name.clone(),
        sig,
        range: range.clone(),
        status,
    });
    if status != StatusCode::PARTIAL_CONTENT {
        return status.into_response();
    }
    let (a, b) = range
        .strip_prefix("bytes=")
        .and_then(|r| r.split_once('-'))
        .expect("Tubarr always sends a range");
    let start: usize = a.parse().unwrap();
    let end = b
        .parse::<usize>()
        .map_or(data.len() - 1, |e| e.min(data.len() - 1));
    (
        StatusCode::PARTIAL_CONTENT,
        [(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{}", data.len()),
        )],
        data[start..=end].to_vec(),
    )
        .into_response()
}

async fn spawn(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn info(upstream: SocketAddr, sig: u32) -> String {
    let expire = (SystemTime::now() + Duration::from_secs(6 * 3600))
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let url = |file: &str| format!("http://{upstream}/{file}?expire={expire}&sig={sig}");
    serde_json::json!({
        "id": ID,
        "title": "Kabhi Main Kabhi Tum Episode 1",
        "duration": 6,
        "formats": [
            {"format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2",
             "protocol": "https", "filesize": AUDIO.len(), "url": url("a.mp4")},
            {"format_id": "137", "ext": "mp4", "vcodec": "avc1.640028", "acodec": "none",
             "protocol": "https", "filesize": VIDEO.len(), "url": url("v.mp4")}
        ]
    })
    .to_string()
}

/// The play settings a test runs with: `rate` reads per second per stream URL, and rate refusals
/// waited out for `wait` up to `retries` times.
fn config(rate: u32, wait: Duration, retries: u32) -> PlayConfig {
    PlayConfig {
        stream_reads_per_second: rate,
        rate_refusal_wait: wait,
        rate_refusal_retries: retries,
        ..PlayConfig::default()
    }
}

/// Fast enough that pacing never shows: for tests about refusals only.
const UNPACED: u32 = 1000;

struct Harness {
    dir: tempfile::TempDir,
    _db_dir: tempfile::TempDir,
    upstream: Arc<Upstream>,
    activity: Arc<ActivityLog>,
    /// Seconds the resolver's clock runs ahead of the real one.
    skew: Arc<AtomicU64>,
    base: String,
    client: reqwest::Client,
}

impl Harness {
    /// A fake yt-dlp that answers its n-th call with `info-<n>.json` (or `info-2.json` after the
    /// second), each lookup handing out signature n.
    async fn new(config: PlayConfig) -> Self {
        let upstream = Arc::new(Upstream::default());
        let up_addr = spawn(
            Router::new()
                .route("/{name}", get(upstream_file))
                .with_state(upstream.clone()),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        for sig in 1..=2 {
            std::fs::write(
                dir.path().join(format!("info-{sig}.json")),
                info(up_addr, sig),
            )
            .unwrap();
        }
        let d = dir.path().display().to_string();
        let script = format!(
            "#!/bin/sh\nn=$(($(cat '{d}/count' 2>/dev/null || echo 0) + 1))\necho $n > '{d}/count'\n\
             f='{d}/info-'$n.json\n[ -f \"$f\" ] || f='{d}/info-2.json'\ncat \"$f\"\n"
        );
        let path = dir.path().join("yt-dlp");
        support::install_executable(&path, script.as_bytes());
        let limiter = Arc::new(RateLimiter::new(RateLimitConfig {
            interval: Duration::from_millis(1),
            burst: 100,
            max_jitter: Duration::ZERO,
        }));
        let skew = Arc::new(AtomicU64::new(0));
        let clock_skew = skew.clone();
        let resolver = Arc::new(
            Resolver::new(YtDlp::new(path), limiter, MemoryCache::new()).with_clock(Arc::new(
                move || SystemTime::now() + Duration::from_secs(clock_skew.load(Ordering::Relaxed)),
            )),
        );
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open(&db_dir.path().join("tubarr.db")).await.unwrap();
        let activity = Arc::new(ActivityLog::new(db));
        let state = Arc::new(
            PlayState::new(resolver, config, None)
                .unwrap()
                .with_activity(activity.clone()),
        );
        let addr = spawn(router(state)).await;
        Self {
            dir,
            _db_dir: db_dir,
            upstream,
            activity,
            skew,
            base: format!("http://{addr}/play/{ID}"),
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap(),
        }
    }

    fn ytdlp_calls(&self) -> u32 {
        std::fs::read_to_string(self.dir.path().join("count"))
            .map(|s| s.trim().parse().unwrap())
            .unwrap_or(0)
    }

    /// The fresh lookup hands out the same signature as the first.
    fn same_urls_on_refresh(&self) {
        std::fs::copy(
            self.dir.path().join("info-1.json"),
            self.dir.path().join("info-2.json"),
        )
        .unwrap();
    }

    /// Moves the resolver's clock `secs` ahead.
    fn advance(&self, secs: u64) {
        self.skew.fetch_add(secs, Ordering::Relaxed);
    }

    /// A `HEAD` of the whole file, which reads both heads and sample tables.
    async fn head(&self) -> StatusCode {
        self.client.head(&self.base).send().await.unwrap().status()
    }

    async fn get(&self, range: Option<&str>) -> reqwest::Response {
        let mut req = self.client.get(&self.base);
        if let Some(r) = range {
            req = req.header(header::RANGE, r);
        }
        req.send().await.unwrap()
    }

    /// The stream refusals in Activity, oldest first.
    async fn refusals(&self) -> Vec<Activity> {
        let (events, total) = self
            .activity
            .page(Some("stream_refused"), 50, 0)
            .await
            .unwrap();
        assert_eq!(events.len() as i64, total);
        events.into_iter().rev().map(|e| e.activity).collect()
    }
}

/// googlevideo's trip, scaled down: a third request to one URL within 250 ms answers 401.
const TRIP_MAX: usize = 2;
const TRIP_WINDOW: Duration = Duration::from_millis(250);
/// One read per 200 ms per URL keeps at most two in any 250 ms window.
const UNDER_TRIP: u32 = 5;

#[tokio::test]
async fn the_fake_trips_on_unpaced_reads() {
    // The control for the next test: without pacing the moof reads go out together and trip the
    // rule, as Tubarr's 16 reads in flight tripped googlevideo.
    let h = Harness::new(config(UNPACED, Duration::from_millis(10), 0)).await;
    h.upstream.trip_above(TRIP_MAX, TRIP_WINDOW);
    let _ = h.head().await;
    assert!(
        !h.upstream.answered(StatusCode::UNAUTHORIZED).is_empty(),
        "unpaced reads did not trip the fake: {:?}",
        h.upstream.seen()
    );
}

#[tokio::test]
async fn paced_reads_of_one_url_stay_under_the_trip() {
    let h = Harness::new(config(UNDER_TRIP, Duration::from_millis(10), 0)).await;
    h.upstream.trip_above(TRIP_MAX, TRIP_WINDOW);

    let started = Instant::now();
    assert_eq!(h.head().await, StatusCode::OK);
    let built = started.elapsed();
    assert_eq!(h.upstream.answered(StatusCode::UNAUTHORIZED).len(), 0);
    assert_eq!(h.ytdlp_calls(), 1);
    // Each fragment's moof was its own request, so the rule had something to trip on.
    let video_reads = h.upstream.range_counts("v.mp4", "1").len();
    let audio_reads = h.upstream.range_counts("a.mp4", "1").len();
    assert_eq!(
        (video_reads, audio_reads),
        (4, 5),
        "head and moof reads per file"
    );
    // Paced per URL, not across them: the audio file's five reads take four gaps of 200 ms, all
    // nine reads in one queue would take eight.
    assert!(
        built < Duration::from_millis(1400),
        "the build took {built:?}, as if both files shared one pace"
    );

    // The chunk reads of a full play share the same pace.
    let res = h.get(None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let length: usize = res.headers()[header::CONTENT_LENGTH]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(res.bytes().await.unwrap().len(), length);
    assert_eq!(
        h.upstream.answered(StatusCode::UNAUTHORIZED).len(),
        0,
        "{:?}",
        h.upstream.seen()
    );
    assert_eq!(h.ytdlp_calls(), 1);
    assert!(h.refusals().await.is_empty());
}

#[tokio::test]
async fn a_rate_refusal_mid_read_waits_and_resumes_without_a_lookup() {
    let wait = Duration::from_millis(300);
    let h = Harness::new(config(UNPACED, wait, 2)).await;
    // The head read and the first moof read work, the next moof read trips once.
    h.upstream.refuse(Refusal {
        to: Some(3),
        ..Refusal::video_from("1", 3, StatusCode::UNAUTHORIZED)
    });

    assert_eq!(h.head().await, StatusCode::OK);
    assert_eq!(h.ytdlp_calls(), 1, "a rate refusal is not a dead URL");
    assert!(!h.upstream.sig_seen("2"));
    let seen = h.upstream.seen();
    let refused = seen
        .iter()
        .find(|s| s.status == StatusCode::UNAUTHORIZED)
        .expect("the third video read was refused");
    let again = seen
        .iter()
        .find(|s| s.file == "v.mp4" && s.range == refused.range && s.at > refused.at)
        .expect("the refused read was asked for again");
    assert_eq!(again.status, StatusCode::PARTIAL_CONTENT);
    assert!(
        again.at.duration_since(refused.at) >= wait,
        "asked again after {:?}, before the wait was over",
        again.at.duration_since(refused.at)
    );
    // It went on from the refused read: nothing read before it was read again.
    for (range, n) in h.upstream.range_counts("v.mp4", "1") {
        let expected = if range == refused.range { 2 } else { 1 };
        assert_eq!(n, expected, "{range}");
    }
    assert!(
        h.refusals().await.is_empty(),
        "a play that recovered is no refusal"
    );
}

#[tokio::test]
async fn a_401_on_the_first_request_still_looks_the_video_up_again() {
    // A long wait shows up as a slow play if the 401 were waited out instead.
    let h = Harness::new(config(UNPACED, Duration::from_secs(10), 2)).await;
    h.upstream
        .refuse(Refusal::all("1", StatusCode::UNAUTHORIZED));

    let started = Instant::now();
    assert_eq!(h.head().await, StatusCode::OK);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(h.ytdlp_calls(), 2);
    for file in ["v.mp4", "a.mp4"] {
        for (range, n) in h.upstream.range_counts(file, "1") {
            assert_eq!(n, 1, "{file} {range} was asked for again");
        }
    }
}

#[tokio::test]
async fn a_403_or_410_mid_read_still_looks_the_video_up_again() {
    for status in [StatusCode::FORBIDDEN, StatusCode::GONE] {
        let h = Harness::new(config(UNPACED, Duration::from_secs(10), 2)).await;
        h.upstream.refuse(Refusal::video_from("1", 3, status));

        let started = Instant::now();
        assert_eq!(h.head().await, StatusCode::OK, "{status}");
        assert!(started.elapsed() < Duration::from_secs(5), "{status}");
        assert_eq!(h.ytdlp_calls(), 2, "{status}");
        for (range, n) in h.upstream.range_counts("v.mp4", "1") {
            assert_eq!(n, 1, "{status}: {range} was asked for again");
        }
    }
}

#[tokio::test]
async fn rate_refusals_are_retried_a_bounded_number_of_times() {
    for retries in [2, 0] {
        let h = Harness::new(config(UNPACED, Duration::from_millis(20), retries)).await;
        // From the second moof read on, this URL answers nothing but 401.
        h.upstream
            .refuse(Refusal::video_from("1", 3, StatusCode::UNAUTHORIZED));

        assert_eq!(h.head().await, StatusCode::OK, "retries {retries}");
        // Then the fresh lookup, as before #59.
        assert_eq!(h.ytdlp_calls(), 2, "retries {retries}");
        let refused: Vec<usize> = h
            .upstream
            .range_counts("v.mp4", "1")
            .into_iter()
            .filter(|(range, _)| !range.starts_with("bytes=0-"))
            .map(|(_, n)| n)
            .collect();
        let most = refused.iter().copied().max().unwrap_or(0);
        assert_eq!(
            most,
            retries as usize + 1,
            "the read given up on was asked for once and then {retries} more times: {:?}",
            h.upstream.seen()
        );
    }
}

#[tokio::test]
async fn a_401_long_after_the_last_read_looks_the_video_up_at_once() {
    let h = Harness::new(config(UNPACED, Duration::from_secs(10), 2)).await;
    assert_eq!(h.head().await, StatusCode::OK);
    // Two hours on, the file is checked before its header is served. The URL last worked long
    // before any rate window, so its 401 means a replaced file, as before #59.
    h.advance(2 * 3600);
    h.upstream
        .refuse(Refusal::all("1", StatusCode::UNAUTHORIZED));

    let started = Instant::now();
    let res = h.get(Some("bytes=0-99")).await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(h.ytdlp_calls(), 2);
}

#[tokio::test]
async fn a_refused_play_is_recorded_in_activity_with_status_and_stage() {
    let refused = |status: u16, stage| Activity::StreamRefused {
        video_id: ID.to_owned(),
        status,
        stage,
    };

    // The issue's case: the head read refused on both lookups.
    let h = Harness::new(config(UNPACED, Duration::from_millis(10), 2)).await;
    h.upstream
        .refuse(Refusal::all("1", StatusCode::UNAUTHORIZED));
    h.same_urls_on_refresh();
    assert_eq!(h.head().await, StatusCode::BAD_GATEWAY);
    assert_eq!(h.refusals().await, [refused(401, StreamStage::Header)]);

    // The heads read, the moof reads refused on both lookups.
    let h = Harness::new(config(UNPACED, Duration::from_millis(10), 2)).await;
    h.upstream.refuse(Refusal {
        past_head: true,
        ..Refusal::video_from("1", 1, StatusCode::FORBIDDEN)
    });
    h.same_urls_on_refresh();
    assert_eq!(h.head().await, StatusCode::BAD_GATEWAY);
    assert_eq!(h.refusals().await, [refused(403, StreamStage::SampleTable)]);

    // Built and playing, then the sample data refused on both lookups: the stream is cut.
    let h = Harness::new(config(UNPACED, Duration::from_millis(10), 2)).await;
    assert_eq!(h.head().await, StatusCode::OK);
    h.upstream.refuse(Refusal::all("1", StatusCode::FORBIDDEN));
    h.same_urls_on_refresh();
    let res = h.get(Some("bytes=-100")).await;
    assert_eq!(res.status(), StatusCode::PARTIAL_CONTENT);
    assert!(res.bytes().await.is_err(), "the stream was not cut");
    assert_eq!(h.refusals().await, [refused(403, StreamStage::Chunk)]);
}

#[test]
fn defaults_pace_under_the_observed_trip() {
    let d = PlayConfig::default();
    assert_eq!(d.stream_reads_per_second, 30);
    assert_eq!(d.rate_refusal_wait, Duration::from_secs(3));
    assert_eq!(d.rate_refusal_retries, 2);
}

#[test]
fn stream_refusals_serialize_with_their_kind_status_and_stage() {
    let event = Activity::StreamRefused {
        video_id: ID.to_owned(),
        status: 401,
        stage: StreamStage::SampleTable,
    };
    assert_eq!(event.kind(), "stream_refused");
    assert_eq!(
        serde_json::to_value(&event).unwrap(),
        serde_json::json!({
            "kind": "stream_refused",
            "video_id": ID,
            "status": 401,
            "stage": "sample_table",
        })
    );
    for (stage, name) in [
        (StreamStage::Header, "header"),
        (StreamStage::SampleTable, "sample_table"),
        (StreamStage::Chunk, "chunk"),
    ] {
        assert_eq!(serde_json::to_value(stage).unwrap(), name);
    }
}
