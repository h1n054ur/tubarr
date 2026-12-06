//! Turning a YouTube video id into stream addresses and metadata.
//!
//! Every lookup uses an egress's limiter and can land in the resolve cache. Jellyfin often probes
//! a stream before playing it, so concurrent requests for the same id and egress list share a run.

mod cache;
mod fallback;
mod ytdlp;

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use serde::Serialize;

use tokio::{
    sync::{OnceCell, watch},
    time::Instant,
};

pub use cache::{CachePolicy, MemoryCache, ResolveCache};
pub use fallback::{Fallback, FallbackStats, PoToken, Step, StepCounts, Sticky, StickyStatus};
pub use ytdlp::{
    AUDIO_FORMATS, Resolved, StreamFormat, Subtitle, VIDEO_FORMATS, VideoMeta, YtDlp, classify,
    is_unfinished_live, parse, url_expiry,
};

use crate::{
    activity::{Activity, ActivityLog},
    egress::{EgressEntry, EgressName, Egresses, refusal_kind},
    health::Events,
    metrics::METRICS,
    ratelimit::{Lane, RateLimiter},
    store::unix_now,
};

/// How the reason of an unplayable mark for a members-only or Premium-only video starts, so a
/// channel list that shows the video open can find the mark.
pub const MEMBERS_ONLY: &str = "video is for members or Premium only: ";

/// Why a lookup failed. Cloneable because one failed run answers every request waiting on it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    #[error("not a YouTube video id: {0:?}")]
    InvalidId(String),
    #[error("video unavailable: {0}")]
    Unavailable(String),
    #[error("video blocked in this country: {0}")]
    GeoBlocked(String),
    #[error("video refused through a VPN or proxy: {0}")]
    ProxyRefused(String),
    #[error("rate limited by YouTube: {0}")]
    RateLimited(String),
    #[error("YouTube asked for a bot check: {0}")]
    BotCheck(String),
    #[error("video is age restricted: {0}")]
    AgeRestricted(String),
    /// For channel members or YouTube Premium only. Many channels open such an upload to everyone
    /// after a while, so it is looked up again.
    #[error("{MEMBERS_ONLY}{0}")]
    MembersOnly(String),
    #[error("video {video_id} has no {missing}")]
    NoFormats {
        video_id: String,
        missing: &'static str,
    },
    /// Live now, an upcoming premiere, or a finished stream YouTube is still processing: none of
    /// the formats Tubarr joins exist until it is done.
    #[error("livestream still processing")]
    Live,
    #[error("yt-dlp did not finish within {0:?}")]
    Timeout(Duration),
    #[error("no lookup slot is free, the next one starts in {}s", .0.as_secs())]
    Busy(Duration),
    #[error("cannot run {binary}: {message}")]
    Spawn { binary: String, message: String },
    #[error("cannot read yt-dlp output: {0}")]
    Parse(String),
    #[error("yt-dlp failed (exit code {exit_code:?}): {message}")]
    Failed {
        exit_code: Option<i32>,
        message: String,
    },
}

/// What kind of failure a [`ResolveError`] is, without the message. Health events and Discord
/// cards carry this, since the message is yt-dlp's own wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    InvalidId,
    Unavailable,
    GeoBlocked,
    ProxyRefused,
    RateLimited,
    BotCheck,
    AgeRestricted,
    MembersOnly,
    NoFormats,
    Live,
    Timeout,
    Busy,
    Spawn,
    Parse,
    Failed,
}

impl ResolveError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::InvalidId(_) => ErrorKind::InvalidId,
            Self::Unavailable(_) => ErrorKind::Unavailable,
            Self::GeoBlocked(_) => ErrorKind::GeoBlocked,
            Self::ProxyRefused(_) => ErrorKind::ProxyRefused,
            Self::RateLimited(_) => ErrorKind::RateLimited,
            Self::BotCheck(_) => ErrorKind::BotCheck,
            Self::AgeRestricted(_) => ErrorKind::AgeRestricted,
            Self::MembersOnly(_) => ErrorKind::MembersOnly,
            Self::NoFormats { .. } => ErrorKind::NoFormats,
            Self::Live => ErrorKind::Live,
            Self::Timeout(_) => ErrorKind::Timeout,
            Self::Busy(_) => ErrorKind::Busy,
            Self::Spawn { .. } => ErrorKind::Spawn,
            Self::Parse(_) => ErrorKind::Parse,
            Self::Failed { .. } => ErrorKind::Failed,
        }
    }

    /// YouTube is pushing back on this IP, so every lookup should slow down.
    pub fn is_throttle(&self) -> bool {
        matches!(self, Self::RateLimited(_) | Self::BotCheck(_))
    }

    /// Worth asking again with a PO token or cookies: a throttle, or a request to sign in that is
    /// not about age (an age check needs a verified account, not a fallback).
    /// An answer about the video itself that asking again soon will not change, so it is
    /// remembered for a while instead of costing a lookup on every play attempt.
    pub fn is_settled(&self) -> bool {
        matches!(
            self,
            Self::NoFormats { .. }
                | Self::Live
                | Self::Unavailable(_)
                | Self::AgeRestricted(_)
                | Self::MembersOnly(_)
        )
    }

    /// A settled answer that a later lookup may still change: YouTube had not offered H.264 video
    /// or AAC audio yet, as with brand-new uploads that get them only after VP9 and AV1, the
    /// video is a livestream that has not finished, or it is for members or Premium only so far.
    pub fn retry_later(&self) -> bool {
        matches!(
            self,
            Self::NoFormats { .. } | Self::Live | Self::MembersOnly(_)
        )
    }

    fn is_transport_failure(&self) -> bool {
        match self {
            Self::Timeout(_) => true,
            Self::Failed { message, .. } => {
                let message = message.to_ascii_lowercase();
                [
                    "connection refused",
                    "connection reset",
                    "connection timed out",
                    "unable to connect to proxy",
                    "network is unreachable",
                ]
                .iter()
                .any(|reason| message.contains(reason))
            }
            _ => false,
        }
    }

    pub fn needs_fallback(&self) -> bool {
        self.is_throttle()
            || matches!(self, Self::Failed { message, .. } if message.to_lowercase().contains("sign in"))
    }
}

/// A failed canary lookup: the error and the fallback step it ended on (none when no step ran).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct ProbeFailure {
    pub error: ResolveError,
    pub step: Option<Step>,
}

impl From<ResolveError> for ProbeFailure {
    fn from(error: ResolveError) -> Self {
        Self { error, step: None }
    }
}

/// A YouTube id is 11 characters of base64url. Checking it keeps odd input away from yt-dlp.
pub fn is_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Whether `hit` has other stream URLs than `stale`, so it can stand in for a fresh lookup.
fn replaces(stale: &Resolved, hit: &Resolved) -> bool {
    stale.egress != hit.egress
        || stale.video.url != hit.video.url
        || stale.audio.url != hit.audio.url
}

/// Wall clock used for cache validity, replaceable in tests.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

type Flight = Arc<SharedLookup>;

#[derive(Default)]
struct SharedLookup {
    result: OnceCell<Result<Resolved, ResolveError>>,
    pause_until: watch::Sender<Option<Instant>>,
}

impl SharedLookup {
    async fn resolve(
        &self,
        lookup: impl Future<Output = Result<Resolved, ResolveError>>,
        max_wait: Option<Duration>,
    ) -> Result<Resolved, ResolveError> {
        let result = self.result.get_or_init(|| lookup);
        let Some(max_wait) = max_wait else {
            return result.await.clone();
        };
        let mut pauses = self.pause_until.subscribe();
        tokio::select! {
            biased;
            result = result => result.clone(),
            wait = async {
                loop {
                    let until = *pauses.borrow_and_update();
                    if let Some(wait) =
                        until.map(|until| until.saturating_duration_since(Instant::now()))
                        && wait > max_wait
                    {
                        break wait;
                    }
                    pauses.changed().await.expect("the shared lookup holds the sender");
                }
            } => Err(ResolveError::Busy(wait)),
        }
    }
}

/// Clears the published pause when the token arrives or the flight owner is cancelled.
struct WaitingOnPause<'a>(&'a watch::Sender<Option<Instant>>);

impl Drop for WaitingOnPause<'_> {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

async fn acquire(entry: &EgressEntry, lane: Lane, flight: Option<&SharedLookup>) {
    let _waiting = flight.and_then(|flight| {
        let status = entry.limiter.status();
        status.paused_for?;
        flight
            .pause_until
            .send_replace(Some(Instant::now() + status.next_in));
        Some(WaitingOnPause(&flight.pause_until))
    });
    entry.limiter.acquire_in(lane).await;
}

const MAX_LAST_WORKED: usize = 10_000;

enum EgressPreference {
    Worked(EgressName),
    Failed(EgressName),
}

impl EgressPreference {
    fn name(&self) -> &EgressName {
        match self {
            Self::Worked(name) | Self::Failed(name) => name,
        }
    }
}

fn flight_key(video_id: &str, egress: &[EgressName]) -> String {
    let names: Vec<_> = egress.iter().map(EgressName::as_str).collect();
    format!("{video_id}@{}", names.join(","))
}

fn next_egress<'a>(
    entries: &mut &[&'a EgressEntry],
    max_wait: Option<Duration>,
) -> Result<&'a EgressEntry, ResolveError> {
    let mut retry_after: Option<Duration> = None;
    let mut candidate = None;
    for (index, &entry) in entries.iter().enumerate() {
        if let Some(max_wait) = max_wait {
            let wait = entry.limiter.play_next_in();
            if wait > max_wait {
                retry_after = Some(retry_after.map_or(wait, |shortest| shortest.min(wait)));
                continue;
            }
        }
        if entries.len() == 1 || entry.limiter.status().paused_for.is_none() {
            candidate = Some((index, entry));
            break;
        }
        candidate.get_or_insert((index, entry));
    }
    if let Some((index, entry)) = candidate {
        *entries = &entries[index + 1..];
        return Ok(entry);
    }
    match retry_after {
        Some(wait) => Err(ResolveError::Busy(wait)),
        None => Err(ResolveError::Failed {
            exit_code: None,
            message: "no configured egress is allowed".into(),
        }),
    }
}

/// Resolves video ids through the cache, the rate limiter and yt-dlp.
pub struct Resolver<C> {
    egresses: Arc<Egresses>,
    last_worked: Mutex<HashMap<String, EgressPreference>>,
    cache: C,
    policy: CachePolicy,
    /// How long every lookup is held after YouTube answers with a 429 or a bot check.
    throttle_pause: Duration,
    clock: Clock,
    flights: Mutex<HashMap<String, Flight>>,
    /// Settled failures by video id, with when they stop being answered from memory.
    settled: Mutex<HashMap<String, (ResolveError, SystemTime)>>,
    settled_for: Duration,
    fallback: Fallback,
    fallback_stats: FallbackStats,
    sticky: Sticky,
    events: Events,
    activity: Option<Arc<ActivityLog>>,
    cache_hits: AtomicU64,
    lookups: AtomicU64,
    failures: AtomicU64,
}

/// Lookup counters since start, for the Health page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ResolverStats {
    /// Requests answered from the cache without running yt-dlp.
    pub cache_hits: u64,
    /// Fresh lookups, counted once across all egresses and fallback steps.
    pub lookups: u64,
    /// Fresh lookups that failed on every step they tried.
    pub failures: u64,
}

impl<C> std::fmt::Debug for Resolver<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolver")
            .field("ytdlp", &self.egresses.default_entry().ytdlp)
            .field("policy", &self.policy)
            .field("throttle_pause", &self.throttle_pause)
            .field("fallback", &self.fallback)
            .finish_non_exhaustive()
    }
}

impl<C: ResolveCache> Resolver<C> {
    pub fn new(ytdlp: YtDlp, limiter: Arc<RateLimiter>, cache: C) -> Self {
        Self {
            egresses: Arc::new(Egresses::default_only(&ytdlp, limiter)),
            last_worked: Mutex::new(HashMap::new()),
            cache,
            policy: CachePolicy::default(),
            throttle_pause: Duration::from_secs(15 * 60),
            clock: Arc::new(SystemTime::now),
            flights: Mutex::new(HashMap::new()),
            settled: Mutex::new(HashMap::new()),
            settled_for: Duration::from_secs(30 * 60),
            fallback: Fallback::default(),
            fallback_stats: FallbackStats::default(),
            sticky: Sticky::default(),
            events: Events::new(),
            activity: None,
            cache_hits: AtomicU64::new(0),
            lookups: AtomicU64::new(0),
            failures: AtomicU64::new(0),
        }
    }

    pub fn with_egresses(mut self, egresses: Arc<Egresses>) -> Self {
        self.egresses = egresses;
        self
    }

    pub(crate) fn egresses(&self) -> &Arc<Egresses> {
        &self.egresses
    }

    pub(crate) fn with_activity(mut self, activity: Arc<ActivityLog>) -> Self {
        self.activity = Some(activity);
        self
    }

    pub fn with_fallback(mut self, fallback: Fallback) -> Self {
        self.fallback = fallback;
        self
    }

    /// Where the resolver reports a use of the cookies step.
    pub fn with_events(mut self, events: Events) -> Self {
        self.events = events;
        self
    }

    pub fn fallback(&self) -> &Fallback {
        &self.fallback
    }

    pub fn fallback_stats(&self) -> &FallbackStats {
        &self.fallback_stats
    }

    /// yt-dlp processes running now, lookups and the watcher's listings together.
    pub fn processes_running(&self) -> usize {
        self.egresses.default_entry().ytdlp.processes.running()
    }

    /// The fallback step lookups start at for now, if any.
    pub fn sticky(&self) -> Option<StickyStatus> {
        self.sticky.status()
    }

    pub fn stats(&self) -> ResolverStats {
        ResolverStats {
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            lookups: self.lookups.load(Ordering::Relaxed),
            failures: self.failures.load(Ordering::Relaxed),
        }
    }

    pub fn with_policy(mut self, policy: CachePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_throttle_pause(mut self, pause: Duration) -> Self {
        self.throttle_pause = pause;
        self
    }

    /// How long a settled failure (no usable formats, unavailable) is answered without a lookup.
    pub fn with_settled_for(mut self, settled_for: Duration) -> Self {
        self.settled_for = settled_for;
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    /// The time on the clock lookups are cached by.
    pub fn now(&self) -> SystemTime {
        (self.clock)()
    }

    pub fn limiter(&self) -> &Arc<RateLimiter> {
        &self.egresses.default_entry().limiter
    }

    /// The cached lookup for `video_id`, or a fresh one through the default egress.
    pub async fn resolve(&self, video_id: &str) -> Result<Resolved, ResolveError> {
        self.resolve_through(video_id, &[EgressName::default()], Lane::Background)
            .await
    }

    /// The shared lookup for mapped videos in the matcher and grab pipeline.
    pub(crate) async fn resolve_mapped(&self, video_id: &str) -> Result<Resolved, ResolveError> {
        self.resolve_through(video_id, &self.egresses.names(), Lane::Background)
            .await
    }

    /// Resolve through the given egresses. Concurrent calls for the same id and list share one
    /// yt-dlp lookup. If the caller that started it goes away, the next waiter takes over.
    pub async fn resolve_through(
        &self,
        video_id: &str,
        egress: &[EgressName],
        lane: Lane,
    ) -> Result<Resolved, ResolveError> {
        self.resolve_in(video_id, egress, lane, None).await
    }

    /// Resolve in the play lane through the default egress.
    pub async fn resolve_for_play(
        &self,
        video_id: &str,
        max_wait: Duration,
    ) -> Result<Resolved, ResolveError> {
        self.resolve_for_play_through(video_id, &[EgressName::default()], max_wait)
            .await
    }

    /// Ahead of queued background lookups. Returns Busy when every allowed egress would wait
    /// longer than `max_wait` to start, or a shared pool lookup is paused beyond that budget.
    pub async fn resolve_for_play_through(
        &self,
        video_id: &str,
        egress: &[EgressName],
        max_wait: Duration,
    ) -> Result<Resolved, ResolveError> {
        self.resolve_in(video_id, egress, Lane::Play, Some(max_wait))
            .await
    }

    async fn resolve_in(
        &self,
        video_id: &str,
        egress: &[EgressName],
        lane: Lane,
        max_wait: Option<Duration>,
    ) -> Result<Resolved, ResolveError> {
        if !is_video_id(video_id) {
            return Err(ResolveError::InvalidId(video_id.chars().take(64).collect()));
        }
        if let Some(hit) = self.cached_in(video_id, egress).await {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        if let Some(e) = self.settled_failure(video_id) {
            return Err(e);
        }

        let entries = self.ordered_egresses(video_id, egress);
        let key = flight_key(video_id, egress);
        let flight = self.flight(&key, &entries, max_wait)?;
        let result = flight
            .resolve(
                self.lookup(video_id, egress, None, lane, max_wait, &flight),
                max_wait,
            )
            .await;
        self.land(&key, &flight);
        result
    }

    async fn cached_in(&self, video_id: &str, egress: &[EgressName]) -> Option<Resolved> {
        self.cache
            .get(video_id, self.now())
            .await
            .filter(|hit| egress.contains(&hit.egress) && self.egresses.get(&hit.egress).is_some())
    }

    fn ordered_egresses(&self, video_id: &str, egress: &[EgressName]) -> Vec<&EgressEntry> {
        let mut entries: Vec<_> = egress
            .iter()
            .filter_map(|name| self.egresses.get(name))
            .collect();
        let last_worked = self.last_worked.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(last) = last_worked.get(video_id)
            && let Some(index) = entries.iter().position(|entry| &entry.name == last.name())
        {
            match last {
                EgressPreference::Worked(_) => entries[..=index].rotate_right(1),
                EgressPreference::Failed(_) => entries[index..].rotate_left(1),
            }
        }
        entries
    }

    fn remember_egress(&self, video_id: &str, preference: EgressPreference) {
        let mut last_worked = self.last_worked.lock().unwrap_or_else(|e| e.into_inner());
        if let EgressPreference::Failed(name) = &preference
            && last_worked
                .get(video_id)
                .is_some_and(|last| last.name() != name)
        {
            return;
        }
        if last_worked.len() >= MAX_LAST_WORKED
            && !last_worked.contains_key(video_id)
            && let Some(old) = last_worked.keys().next().cloned()
        {
            last_worked.remove(&old);
        }
        last_worked.insert(video_id.to_owned(), preference);
    }

    /// The stream could not connect. A later lookup can choose a different exit.
    pub(crate) async fn media_connection_failed(
        &self,
        video_id: &str,
        egress: &EgressName,
        url: &str,
    ) {
        if self.egresses.has_alternates() {
            self.remember_egress(video_id, EgressPreference::Failed(egress.clone()));
            self.cache.discard_stream(video_id, egress, url).await;
        }
    }

    fn flight(
        &self,
        key: &str,
        mut entries: &[&EgressEntry],
        max_wait: Option<Duration>,
    ) -> Result<Flight, ResolveError> {
        let mut flights = self.lock_flights();
        if let Some(flight) = flights.get(key) {
            return Ok(flight.clone());
        }
        if max_wait.is_some() {
            next_egress(&mut entries, max_wait)?;
        }
        Ok(flights.entry(key.to_owned()).or_default().clone())
    }

    /// The remembered settled failure for `video_id`, if it has not run out.
    fn settled_failure(&self, video_id: &str) -> Option<ResolveError> {
        let now = (self.clock)();
        let mut settled = self.settled.lock().unwrap_or_else(|e| e.into_inner());
        settled.retain(|_, (_, until)| *until > now);
        settled.get(video_id).map(|(e, _)| e.clone())
    }

    /// A fresh lookup to replace `stale`, whose stream URLs YouTube has started refusing. Shares the
    /// single flight with [`Self::resolve`], and a newer cached entry than `stale` is used as is, so
    /// several streams failing at once cost one yt-dlp run. Only a playing stream needs this, so it
    /// takes the play lane, and answers [`ResolveError::Busy`] like [`Self::resolve_for_play`] when
    /// it would first wait longer than `max_wait`.
    pub async fn refresh(
        &self,
        stale: &Resolved,
        max_wait: Duration,
    ) -> Result<Resolved, ResolveError> {
        self.refresh_through(stale, &[EgressName::default()], max_wait)
            .await
    }

    /// Refresh a refused stream through the same allowed egresses as its original play.
    pub async fn refresh_through(
        &self,
        stale: &Resolved,
        egress: &[EgressName],
        max_wait: Duration,
    ) -> Result<Resolved, ResolveError> {
        let video_id = stale.meta.id.as_str();
        if let Some(hit) = self.cached_in(video_id, egress).await
            && replaces(stale, &hit)
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        let entries = self.ordered_egresses(video_id, egress);
        let key = flight_key(video_id, egress);
        let flight = self.flight(&key, &entries, Some(max_wait))?;
        let result = flight
            .resolve(
                self.lookup(
                    video_id,
                    egress,
                    Some(stale),
                    Lane::Play,
                    Some(max_wait),
                    &flight,
                ),
                Some(max_wait),
            )
            .await;
        self.land(&key, &flight);
        result
    }

    /// Removes a finished flight unless a newer one has taken its place.
    fn land(&self, key: &str, flight: &Flight) {
        if !flight.result.initialized() {
            return;
        }
        let mut flights = self.lock_flights();
        if flights.get(key).is_some_and(|f| Arc::ptr_eq(f, flight)) {
            flights.remove(key);
        }
    }

    async fn lookup(
        &self,
        video_id: &str,
        egress: &[EgressName],
        stale: Option<&Resolved>,
        lane: Lane,
        max_wait: Option<Duration>,
        flight: &SharedLookup,
    ) -> Result<Resolved, ResolveError> {
        // A flight that finished between our cache miss and joining the map has filled the cache.
        if let Some(hit) = self.cached_in(video_id, egress).await
            && stale.is_none_or(|s| replaces(s, &hit))
        {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(hit);
        }
        let entries = self.ordered_egresses(video_id, egress);
        self.fresh(video_id, &entries, lane, max_wait, Some(flight))
            .await
            .map(|(resolved, _)| resolved)
            .map_err(|f| f.error)
    }

    /// A fresh default lookup that skips the cache, for the canary. Returns the step that worked.
    pub async fn probe(&self, video_id: &str) -> Result<Step, ProbeFailure> {
        if !is_video_id(video_id) {
            return Err(ResolveError::InvalidId(video_id.chars().take(64).collect()).into());
        }
        self.fresh(
            video_id,
            &[self.egresses.default_entry()],
            Lane::Background,
            None,
            None,
        )
        .await
        .map(|(_, step)| step)
    }

    /// Take one token per egress and run the existing fallback ladder through that egress.
    async fn fresh(
        &self,
        video_id: &str,
        mut entries: &[&EgressEntry],
        lane: Lane,
        max_wait: Option<Duration>,
        flight: Option<&SharedLookup>,
    ) -> Result<(Resolved, Step), ProbeFailure> {
        let multiple_egresses = entries.len() > 1;
        let waiting = flight.filter(|_| multiple_egresses && lane == Lane::Background);
        let mut entry = next_egress(&mut entries, max_wait)?;
        acquire(entry, lane, waiting).await;
        self.lookups.fetch_add(1, Ordering::Relaxed);
        let started = std::time::Instant::now();
        let result = loop {
            tracing::debug!(video_id, egress = %entry.name, "running yt-dlp");
            let result = self
                .fallback
                .run(
                    &entry.ytdlp,
                    video_id,
                    &self.fallback_stats,
                    &self.sticky,
                    &self.events,
                    lane,
                )
                .await;
            let Err(failure) = &result else {
                break result;
            };
            entry.resolve_failures.fetch_add(1, Ordering::Relaxed);
            let e = &failure.error;
            if e.is_throttle() {
                tracing::warn!(video_id, egress = %entry.name, error = %e, pause = ?self.throttle_pause, "YouTube is throttling, pausing lookups");
                entry.limiter.penalize(self.throttle_pause);
            } else {
                tracing::info!(video_id, egress = %entry.name, error = %e, "lookup failed");
            }
            let Some(kind) = refusal_kind(e) else {
                break result;
            };
            let Ok(next) = next_egress(&mut entries, max_wait) else {
                break result;
            };
            self.egresses.record_refusal(&entry.name, kind, unix_now());
            METRICS.egress_fallbacks[kind as usize].inc();
            if let Some(activity) = &self.activity {
                activity.record(Activity::EgressFallback {
                    video_id: video_id.to_owned(),
                    from: entry.name.to_string(),
                    kind,
                    to: Some(next.name.to_string()),
                });
            }
            tracing::info!(video_id, from = %entry.name, to = %next.name, %kind, "trying the next egress");
            entry = next;
            acquire(entry, lane, waiting).await;
        };
        METRICS.lookup_seconds.observe(started.elapsed());
        match result {
            Ok((mut resolved, step)) => {
                resolved.egress = entry.name.clone();
                self.egresses.record_success(&entry.name, unix_now());
                if multiple_egresses {
                    self.remember_egress(video_id, EgressPreference::Worked(entry.name.clone()));
                }

                let now = self.now();
                match self.policy.valid_until(&resolved, now) {
                    Some(until) => self.cache.put(resolved.clone(), now, until).await,
                    None => tracing::warn!(video_id, "stream URLs expire too soon to cache"),
                }
                self.settled
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(video_id);
                Ok((resolved, step))
            }
            Err(failure) => {
                self.failures.fetch_add(1, Ordering::Relaxed);
                let e = &failure.error;
                if multiple_egresses && e.is_transport_failure() {
                    self.remember_egress(video_id, EgressPreference::Failed(entry.name.clone()));
                }
                if e.is_settled() {
                    let until = self.now() + self.settled_for;
                    self.settled
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(video_id.to_owned(), (e.clone(), until));
                }
                Err(failure)
            }
        }
    }

    fn lock_flights(&self) -> std::sync::MutexGuard<'_, HashMap<String, Flight>> {
        self.flights.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_default_lookup_does_not_record_a_preferred_egress() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("yt-dlp");
        std::fs::write(
            &script,
            r#"#!/bin/sh
cat <<'JSON'
{"id":"0eD-GQCutAU","title":"Test video","formats":[
    {"format_id":"137","url":"https://media.test/video","vcodec":"avc1"},
    {"format_id":"140","url":"https://media.test/audio","acodec":"mp4a"}
]}
JSON
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let resolver = Resolver::new(
            YtDlp::new(script),
            Arc::new(RateLimiter::new(Default::default())),
            MemoryCache::new(),
        );

        resolver.resolve("0eD-GQCutAU").await.unwrap();

        assert!(resolver.last_worked.lock().unwrap().is_empty());
    }

    #[test]
    fn video_ids_are_checked() {
        assert!(is_video_id("0eD-GQCutAU"));
        assert!(is_video_id("ldmPWRb-XcM"));
        assert!(is_video_id("-abc_def123"));
        assert!(!is_video_id("short"));
        assert!(!is_video_id("0eD-GQCutA/"));
        assert!(!is_video_id("0eD-GQCutAUx"));
    }
}
