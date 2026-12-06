//! Named egresses (`[[network.egress]]`): outbound proxies a registered video may resolve and play
//! through, next to the `default` one from `[network] proxy`.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicI64, AtomicU64, Ordering},
};

use serde::{Deserialize, Serialize};

use crate::{
    config::Config,
    network::OutboundProxy,
    play::media_client,
    ratelimit::RateLimiter,
    resolver::{ResolveError, YtDlp},
};

/// The name of the egress `[network] proxy` (or no proxy) stands for. Reserved in config.
pub const DEFAULT_EGRESS: &str = "default";

/// Most characters in an egress name.
pub const MAX_NAME_LEN: usize = 32;

/// A checked egress name: lowercase `[a-z0-9-]{1,32}`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct EgressName(String);

/// Why a name was refused. The message never repeats the value.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EgressNameError {
    #[error("must be 1 to 32 characters of a to z, 0 to 9 and -")]
    Shape,
}

impl EgressName {
    /// Checks `raw` against `[a-z0-9-]{1,32}`. `default` passes here; config refuses it as a
    /// `[[network.egress]]` name separately.
    pub fn parse(raw: &str) -> Result<Self, EgressNameError> {
        if !(1..=MAX_NAME_LEN).contains(&raw.len())
            || !raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(EgressNameError::Shape);
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_default(&self) -> bool {
        self.0 == DEFAULT_EGRESS
    }
}

impl TryFrom<String> for EgressName {
    type Error = EgressNameError;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl Default for EgressName {
    /// The `default` egress.
    fn default() -> Self {
        Self(DEFAULT_EGRESS.to_owned())
    }
}

impl std::fmt::Display for EgressName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// One `[[network.egress]]` entry, checked.
#[derive(Debug, Clone)]
pub struct NamedEgress {
    pub name: EgressName,
    pub proxy: OutboundProxy,
}

/// Which refusal moved a lookup on to the next egress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    Geo,
    Proxy,
    Bot,
}

impl RefusalKind {
    pub(crate) const ALL: [Self; 3] = [Self::Geo, Self::Proxy, Self::Bot];
}

impl std::fmt::Display for RefusalKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Geo => "geo",
            Self::Proxy => "proxy",
            Self::Bot => "bot",
        })
    }
}

/// The last refusal an egress met.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Refusal {
    /// Unix seconds.
    pub at: i64,
    pub kind: RefusalKind,
}

/// What `GET /admin/api/egress` and the Health page show about one egress. No secrets.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EgressStatus {
    pub name: EgressName,
    /// [`OutboundProxy::redacted`], `None` for a `default` egress without a proxy.
    pub proxy: Option<String>,
    /// Unix seconds of the last lookup that worked through it.
    pub last_success: Option<i64>,
    pub last_refusal: Option<Refusal>,
    /// Seconds left on a pause the egress's limiter holds after a 429 or bot check.
    pub paused_for_secs: Option<f64>,
}

/// Every egress Tubarr knows, `default` first, each with its own limiter and media client.
pub struct Egresses {
    entries: Vec<EgressEntry>,
}

impl std::fmt::Debug for Egresses {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Egresses")
            .field("names", &self.names())
            .finish()
    }
}

pub(crate) struct EgressEntry {
    pub(crate) name: EgressName,
    proxy: Option<OutboundProxy>,
    pub(crate) limiter: Arc<RateLimiter>,
    pub(crate) ytdlp: YtDlp,
    pub(crate) client: reqwest::Client,
    last_success: AtomicI64,
    last_refusal: Mutex<Option<Refusal>>,
    pub(crate) plays: AtomicU64,
    pub(crate) resolve_failures: AtomicU64,
}

impl EgressEntry {
    fn new(
        name: EgressName,
        ytdlp: YtDlp,
        limiter: Arc<RateLimiter>,
        client: reqwest::Client,
    ) -> Self {
        Self {
            name,
            proxy: ytdlp.proxy.clone(),
            limiter,
            ytdlp,
            client,
            last_success: AtomicI64::new(0),
            last_refusal: Mutex::new(None),
            plays: AtomicU64::new(0),
            resolve_failures: AtomicU64::new(0),
        }
    }

    fn refusal(&self) -> std::sync::MutexGuard<'_, Option<Refusal>> {
        self.last_refusal.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Egresses {
    pub fn new(
        config: &Config,
        default_limiter: Arc<RateLimiter>,
        ytdlp: &YtDlp,
    ) -> Result<Self, reqwest::Error> {
        let mut entries = Vec::with_capacity(1 + config.network.egress.len());
        let default = YtDlp {
            proxy: config.network.proxy.clone(),
            ..ytdlp.clone()
        };
        entries.push(EgressEntry::new(
            EgressName::default(),
            default,
            default_limiter,
            media_client(config.network.proxy.as_ref())?,
        ));
        for egress in &config.network.egress {
            entries.push(EgressEntry::new(
                egress.name.clone(),
                YtDlp {
                    proxy: Some(egress.proxy.clone()),
                    ..ytdlp.clone()
                },
                Arc::new(RateLimiter::new(config.rate_limit_config())),
                media_client(Some(&egress.proxy))?,
            ));
        }
        Ok(Self { entries })
    }

    pub(crate) fn default_only(ytdlp: &YtDlp, limiter: Arc<RateLimiter>) -> Self {
        let client = media_client(ytdlp.proxy.as_ref()).unwrap_or_else(|_| reqwest::Client::new());
        Self {
            entries: vec![EgressEntry::new(
                EgressName::default(),
                ytdlp.clone(),
                limiter,
                client,
            )],
        }
    }

    pub(crate) fn default_entry(&self) -> &EgressEntry {
        &self.entries[0]
    }

    pub(crate) fn get(&self, name: &EgressName) -> Option<&EgressEntry> {
        self.entries.iter().find(|entry| &entry.name == name)
    }

    pub(crate) fn has_alternates(&self) -> bool {
        self.entries.len() > 1
    }

    pub(crate) fn all_paused(&self) -> bool {
        self.entries
            .iter()
            .all(|entry| entry.limiter.status().paused_for.is_some())
    }

    /// The names in config order, `default` first.
    pub fn names(&self) -> Vec<EgressName> {
        self.entries
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    /// The limiter lookups through `name` wait on. `default` answers the shared limiter.
    pub fn limiter(&self, name: &str) -> Option<&Arc<RateLimiter>> {
        self.entries
            .iter()
            .find(|entry| entry.name.as_str() == name)
            .map(|entry| &entry.limiter)
    }

    /// One line per egress, `default` first.
    pub fn status(&self) -> Vec<EgressStatus> {
        self.entries
            .iter()
            .map(|entry| {
                let last_success = entry.last_success.load(Ordering::Relaxed);
                EgressStatus {
                    name: entry.name.clone(),
                    proxy: entry.proxy.as_ref().map(|p| p.redacted().to_owned()),
                    last_success: (last_success != 0).then_some(last_success),
                    last_refusal: entry.refusal().clone(),
                    paused_for_secs: entry.limiter.status().paused_for.map(|d| d.as_secs_f64()),
                }
            })
            .collect()
    }

    pub(crate) fn record_success(&self, name: &EgressName, at: i64) {
        if let Some(entry) = self.get(name) {
            entry.last_success.fetch_max(at, Ordering::Relaxed);
        }
    }

    pub(crate) fn record_refusal(&self, name: &EgressName, kind: RefusalKind, at: i64) {
        if let Some(entry) = self.get(name) {
            let mut refusal = entry.refusal();
            if refusal.as_ref().is_none_or(|last| at >= last.at) {
                *refusal = Some(Refusal { at, kind });
            }
        }
    }
}

/// The refusal a different egress could fix, or `None` when the lookup should end.
pub fn refusal_kind(error: &ResolveError) -> Option<RefusalKind> {
    match error {
        ResolveError::GeoBlocked(_) => Some(RefusalKind::Geo),
        ResolveError::ProxyRefused(_) => Some(RefusalKind::Proxy),
        ResolveError::BotCheck(_) => Some(RefusalKind::Bot),
        _ => None,
    }
}
