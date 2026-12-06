//! Named egresses: a registered video resolves through its egress list in order, falls back only on
//! refusals another exit could fix, and the `/play` relay fetches media through the egress that
//! resolved it. Each egress is a local recording proxy, the media host is a `.test` name only the
//! proxies answer, and the fake yt-dlp answers by the proxy it was given. Nothing reaches YouTube.

mod support;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use tubarr::{
    AppState,
    binaries::BinaryManager,
    config::Config,
    egress::{EgressName, RefusalKind, refusal_kind},
    ratelimit::Lane,
    resolver::classify,
    sabnzbd::{self, GrabWriter, Upload},
    store::{GrabStatus, MappingKind, NewMapping, NewRegistration, NewRelease, PinTarget},
};

const ID: &str = "0eD-GQCutAU";
const RELEASED: &str = "ldmPWRb-XcM";
const PASSWORD: &str = "hunter2-uk-exit";
const MEDIA_HOST: &str = "rr1.googlevideo.test";

const VIDEO: &[u8] = include_bytes!("fixtures/play/video-137.mp4");
const AUDIO: &[u8] = include_bytes!("fixtures/play/audio-140.mp4");

/// One recording proxy: the absolute URLs it was asked for, and the status it answers media with.
struct Exit {
    addr: std::net::SocketAddr,
    seen: Arc<Mutex<Vec<String>>>,
    media_status: Arc<Mutex<StatusCode>>,
    server: tokio::task::JoinHandle<()>,
}

impl Exit {
    async fn start() -> Self {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let media_status = Arc::new(Mutex::new(StatusCode::NOT_FOUND));
        let (log, status) = (seen.clone(), media_status.clone());
        let router = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
            let (log, status) = (log.clone(), status.clone());
            async move {
                log.lock().unwrap().push(uri.to_string());
                let status = *status.lock().unwrap();
                let mut response = if status == StatusCode::OK {
                    fixture_media(&uri, &headers)
                } else {
                    status.into_response()
                };
                response
                    .headers_mut()
                    .insert(header::CONNECTION, "close".parse().unwrap());
                response
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            addr,
            seen,
            media_status,
            server,
        }
    }

    async fn stop(&mut self) {
        self.server.abort();
        assert!((&mut self.server).await.unwrap_err().is_cancelled());
    }

    /// Media requests this exit carried.
    fn media(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|u| u.contains(MEDIA_HOST))
            .cloned()
            .collect()
    }
}

fn fixture_media(uri: &Uri, headers: &HeaderMap) -> Response {
    if uri.path() == "/captions" {
        return "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nCaption from uk.\n".into_response();
    }
    let itag = uri
        .query()
        .into_iter()
        .flat_map(|query| query.split('&'))
        .find_map(|param| param.strip_prefix("itag="));
    let data = match itag {
        Some("137") => VIDEO,
        Some("140") => AUDIO,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some((start, end)) = headers
        .get(header::RANGE)
        .and_then(|range| range.to_str().ok())
        .and_then(|range| range.strip_prefix("bytes="))
        .and_then(|range| range.split_once('-'))
        .and_then(|(start, end)| Some((start.parse::<usize>().ok()?, end.parse::<usize>().ok()?)))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let end = end.min(data.len() - 1);
    if start > end {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    (
        StatusCode::PARTIAL_CONTENT,
        [(
            header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{}", data.len()),
        )],
        &data[start..=end],
    )
        .into_response()
}

/// What the fake yt-dlp answers through one exit.
#[derive(Clone, Copy)]
enum Outcome {
    /// The lookup JSON, with stream URLs that stay valid for `valid` from now.
    Ok {
        valid: Duration,
    },
    Geo,
    Proxy,
    Bot,
    Removed,
    ConnectionRefused,
}

struct Kit {
    state: AppState,
    app: Router,
    dir: tempfile::TempDir,
    default: Exit,
    uk: Exit,
    us: Exit,
}

fn lookup_json(valid: Duration) -> Value {
    let expire = (SystemTime::now() + valid)
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let media = |itag: &str| {
        format!("http://{MEDIA_HOST}/videoplayback?expire={expire}&itag={itag}&video=VIDEO_ID")
    };
    json!({
        "id": "VIDEO_ID",
        "title": "Arsenal v Spurs | Highlights",
        "duration": 600.0,
        "subtitles": {
            "en": [{"ext": "vtt", "url": format!("http://{MEDIA_HOST}/captions")}]
        },
        "formats": [
            {"format_id": "137", "url": media("137"), "ext": "mp4", "vcodec": "avc1.640028",
             "acodec": "none", "protocol": "https", "height": 1080, "width": 1920},
            {"format_id": "140", "url": media("140"), "ext": "m4a", "vcodec": "none",
             "acodec": "mp4a.40.2", "protocol": "https"}
        ]
    })
}

/// The shell snippet the fake runs for `outcome`.
fn snippet(dir: &Path, port: u16, outcome: Outcome) -> String {
    let fail = |message: &str| {
        format!("printf '%s\\n' \"ERROR: [youtube] {ID}: {message}\" >&2\nexit 1\n")
    };
    match outcome {
        Outcome::Ok { valid } => {
            let file = dir.join(format!("lookup-{port}.json"));
            std::fs::write(&file, lookup_json(valid).to_string()).unwrap();
            format!("sed \"s/VIDEO_ID/$id/g\" '{}'\nexit 0\n", file.display())
        }
        Outcome::Geo => fail("The uploader has not made this video available in your country"),
        Outcome::Proxy => fail("Unavailable with a VPN or proxy"),
        Outcome::Bot => fail("Sign in to confirm you're not a bot. Use --cookies-from-browser"),
        Outcome::Removed => fail("Video unavailable. This video has been removed by the uploader"),
        Outcome::ConnectionRefused => {
            fail("Unable to download webpage: [Errno 111] Connection refused")
        }
    }
}

impl Kit {
    async fn new() -> Self {
        Self::with_pool(true).await
    }

    async fn with_pool(pool: bool) -> Self {
        let (default, uk, us) = (
            Exit::start().await,
            Exit::start().await,
            Exit::start().await,
        );
        let dir = support::temp_dir();
        let ytdlp = dir.path().join("yt-dlp");
        let script = format!(
            "#!/bin/sh\nfor arg in \"$@\"; do last=\"$arg\"; done\nid=\"${{last##*v=}}\"\nport=$(printf '%s' \"$ALL_PROXY\" | sed -e 's#/*$##' -e 's#.*:##')\n\
             printf '%s\\n' \"$port\" >> '{calls}'\n. '{dir}/outcome-'\"$port\"\n",
            calls = dir.path().join("calls").display(),
            dir = dir.path().display(),
        );
        support::install_executable(&ytdlp, script.as_bytes());
        let uk_file = dir.path().join("egress-uk");
        std::fs::write(&uk_file, format!("http://alice:{PASSWORD}@{}", uk.addr)).unwrap();
        let toml = format!(
            "public_url = \"http://localhost:8480\"\ndata_dir = {data:?}\ncomplete_dir = {complete:?}\n\
             [binaries]\nyt_dlp = {ytdlp:?}\n\
             [network]\nproxy = \"http://{default}\"\n\
             [[network.egress]]\nname = \"uk\"\nproxy_file = {uk_file:?}\n\
             [[network.egress]]\nname = \"us\"\nproxy = \"http://{us}\"\n",
            data = dir.path(),
            complete = dir.path().join("complete"),
            default = default.addr,
            us = us.addr,
        );
        let toml = if pool {
            toml.as_str()
        } else {
            toml.split("[[network.egress]]").next().unwrap()
        };
        let config = Config::from_toml(toml).unwrap();
        let db = tubarr::store::Db::open(&config.database_path())
            .await
            .unwrap();
        let binaries = Arc::new(BinaryManager::new(config.binaries.clone()).unwrap());
        let state = AppState::new(config, db, binaries).unwrap();
        let app = tubarr::app(state.clone());
        let kit = Self {
            state,
            app,
            dir,
            default,
            uk,
            us,
        };
        for exit in [&kit.default, &kit.uk, &kit.us] {
            kit.answer(
                exit,
                Outcome::Ok {
                    valid: Duration::from_secs(6 * 3600),
                },
            );
        }
        kit
    }

    fn answer(&self, exit: &Exit, outcome: Outcome) {
        let port = exit.addr.port();
        std::fs::write(
            self.dir.path().join(format!("outcome-{port}")),
            snippet(self.dir.path(), port, outcome),
        )
        .unwrap();
    }

    /// The exits yt-dlp ran through, in order, by name.
    fn runs(&self) -> Vec<&'static str> {
        let names: BTreeMap<String, &'static str> = [
            (self.default.addr.port().to_string(), "default"),
            (self.uk.addr.port().to_string(), "uk"),
            (self.us.addr.port().to_string(), "us"),
        ]
        .into();
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(|port| names.get(port).copied().unwrap_or("unknown"))
            .collect()
    }

    async fn register(&self, egress: &[&str]) {
        self.state
            .db
            .put_registration(&NewRegistration {
                video_id: ID.to_owned(),
                egress: egress
                    .iter()
                    .map(|e| EgressName::parse(e).unwrap())
                    .collect(),
                label: None,
                expires_at: None,
            })
            .await
            .unwrap();
    }

    async fn release(&self, kind: MappingKind, target: PinTarget, parts: &[&str]) {
        let (tvdb_id, tmdb_id) = match kind {
            MappingKind::Film => (None, Some(352_173)),
            _ => (Some(452_001), None),
        };
        let db = &self.state.db;
        let mapping = db
            .insert_mapping(&NewMapping {
                kind,
                tvdb_id,
                tmdb_id,
                title: "Test mapping".to_owned(),
                language: "English".to_owned(),
                channel_ids: vec![],
                episode_regex: None,
                excludes: vec![],
                min_duration_secs: None,
            })
            .await
            .unwrap();
        db.insert_release(&NewRelease {
            mapping_id: mapping.id,
            video_id: parts[0].to_owned(),
            part_ids: if parts.len() > 1 {
                parts.iter().map(|part| (*part).to_owned()).collect()
            } else {
                vec![]
            },
            target,
            year: None,
            imdb_id: None,
            video_title: "Test video".to_owned(),
            language: "English".to_owned(),
            height: 1080,
            size: None,
            published_at: 0,
        })
        .await
        .unwrap();
    }

    async fn play(&self, id: &str) -> StatusCode {
        let res = self.play_response(id).await;
        let status = res.status();
        let _ = res.into_body().collect().await;
        status
    }

    async fn play_response(&self, id: &str) -> Response {
        let mut req = Request::get(format!("/play/{id}"))
            .body(Body::empty())
            .unwrap();
        let peer: std::net::SocketAddr = "127.0.0.1:40000".parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(peer));
        self.app.clone().oneshot(req).await.unwrap()
    }

    fn paused(&self, egress: &str) -> bool {
        self.state
            .egresses
            .limiter(egress)
            .unwrap()
            .status()
            .paused_for
            .is_some()
    }
}

#[test]
fn only_geo_proxy_and_bot_refusals_move_on_to_another_egress() {
    let kind = |line: &str| {
        refusal_kind(&classify(
            &format!("ERROR: [youtube] {ID}: {line}"),
            Some(1),
        ))
    };
    for (line, expected) in [
        (
            "The uploader has not made this video available in your country",
            Some(RefusalKind::Geo),
        ),
        (
            "This video is not available in your country",
            Some(RefusalKind::Geo),
        ),
        ("Unavailable with a VPN or proxy", Some(RefusalKind::Proxy)),
        (
            "Video unavailable. This content isn't available with a VPN or proxy",
            Some(RefusalKind::Proxy),
        ),
        (
            "Sign in to confirm you're not a bot",
            Some(RefusalKind::Bot),
        ),
        ("Sign in to confirm your age", None),
        (
            "Video unavailable. This video has been removed by the uploader",
            None,
        ),
        ("Private video. Sign in if you've been granted access", None),
        (
            "Join this channel to get access to members-only content",
            None,
        ),
        ("HTTP Error 429: Too Many Requests", None),
    ] {
        assert_eq!(kind(line), expected, "{line}");
    }
    // A VPN refusal is about the exit, not the video: it is never remembered as settled.
    let vpn = classify(
        "ERROR: [youtube] x: Video unavailable. This content isn't available with a VPN or proxy",
        Some(1),
    );
    assert!(!vpn.is_settled(), "{vpn:?}");
}

#[tokio::test]
async fn a_geo_refusal_moves_on_and_the_relay_uses_the_egress_that_resolved() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Geo);
    kit.register(&["uk", "us"]).await;
    // The fake media host answers 404: only where the relay's requests went matters here.
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk", "us"]);
    assert!(
        !kit.us.media().is_empty(),
        "the relay never asked through us"
    );
    assert!(kit.uk.media().is_empty(), "{:?}", kit.uk.media());
    assert!(kit.default.media().is_empty(), "{:?}", kit.default.media());
}

#[tokio::test]
async fn mapped_plays_fall_back_and_reuse_the_working_egress() {
    for (kind, target, parts) in [
        (
            MappingKind::Show,
            PinTarget::Episode {
                season: 1,
                episode: 1,
            },
            [ID].as_slice(),
        ),
        (
            MappingKind::Film,
            PinTarget::Film,
            [RELEASED, ID].as_slice(),
        ),
    ] {
        let kit = Kit::new().await;
        kit.answer(&kit.default, Outcome::Geo);
        kit.release(kind, target, parts).await;

        // The fake media host answers 404. Its requests show which egress the relay used.
        kit.play(ID).await;
        assert_eq!(kit.runs(), ["default", "uk"]);
        assert!(!kit.uk.media().is_empty());
        assert!(kit.default.media().is_empty() && kit.us.media().is_empty());

        kit.play(ID).await;
        assert_eq!(kit.runs(), ["default", "uk"], "cached lookup");

        kit.state.db.purge_resolved(i64::MAX).await.unwrap();
        kit.play(ID).await;
        assert_eq!(
            kit.runs(),
            ["default", "uk", "uk"],
            "uk first after cache expiry"
        );

        kit.register(&["default"]).await;
        assert_eq!(
            kit.play(ID).await,
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
        );
        assert_eq!(kit.runs(), ["default", "uk", "uk", "default"]);
    }
}

#[tokio::test]
async fn matcher_cached_egress_plays_a_single_part_episode() {
    assert_matcher_cached_play(
        MappingKind::Show,
        PinTarget::Episode {
            season: 1,
            episode: 1,
        },
        &[ID],
    )
    .await;
}

#[tokio::test]
async fn matcher_cached_egress_plays_every_part_of_a_film() {
    assert_matcher_cached_play(MappingKind::Film, PinTarget::Film, &[RELEASED, ID]).await;
}

async fn assert_matcher_cached_play(kind: MappingKind, target: PinTarget, ids: &[&str]) {
    use support::mp4::{flat_tracks, source_media};

    let kit = Kit::new().await;
    kit.answer(&kit.default, Outcome::Geo);
    *kit.uk.media_status.lock().unwrap() = StatusCode::OK;
    kit.release(kind, target, ids).await;

    assert_eq!(
        kit.state.matcher.run_once().await.unwrap().lookups as usize,
        ids.len()
    );
    let before = kit.runs();
    assert_eq!(before, ["default", "uk"].repeat(ids.len()));
    for id in ids {
        let hit = kit
            .state
            .db
            .cached_resolved(id, tubarr::store::unix_now())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hit.egress.as_str(), "uk");
    }

    let response = kit.play_response(&ids.join(",")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
    let file = response.into_body().collect().await.unwrap().to_bytes();
    let [video, audio] = flat_tracks(&file);
    assert_eq!(video.bytes(&file), source_media(VIDEO).repeat(ids.len()));
    assert_eq!(audio.bytes(&file), source_media(AUDIO).repeat(ids.len()));
    assert_eq!(kit.runs(), before, "first play reused all matcher lookups");

    let media = kit.uk.media();
    for id in ids {
        assert!(media.iter().any(|url| url.contains(&format!("video={id}"))));
    }
    assert!(kit.default.media().is_empty() && kit.us.media().is_empty());
}

async fn prepare_matcher_cached_grab() -> Kit {
    let kit = Kit::new().await;
    kit.answer(&kit.default, Outcome::Geo);
    *kit.uk.media_status.lock().unwrap() = StatusCode::OK;
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;
    assert_eq!(kit.state.matcher.run_once().await.unwrap().lookups, 1);
    assert_eq!(kit.runs(), ["default", "uk"]);
    kit.answer(&kit.default, Outcome::Removed);
    kit
}

#[tokio::test]
async fn matcher_cached_grab_reuses_the_pool_for_validation_and_captions() {
    let kit = prepare_matcher_cached_grab().await;
    let answer = sabnzbd::add_file(
        &kit.state,
        &GrabWriter::new(&kit.state),
        Upload {
            nzb: format!("<nzb><head><meta type=\"tubarr-video\">{ID}</meta></head><file/></nzb>")
                .into_bytes(),
            file_name: None,
            category: Some("movies".to_owned()),
            nzbname: Some("Film".to_owned()),
        },
    )
    .await
    .unwrap();
    let id = answer["nzo_ids"][0].as_str().unwrap();
    let grab = kit.state.db.grab(id).await.unwrap().unwrap();
    assert_eq!(grab.status, GrabStatus::Completed);
    let folder = Path::new(&grab.storage_path);
    assert!(
        std::fs::read_to_string(folder.join("Film.strm"))
            .unwrap()
            .ends_with(&format!("/play/{ID}\n"))
    );
    assert!(
        std::fs::read_to_string(folder.join("Film.en.srt"))
            .unwrap()
            .contains("Caption from uk.")
    );
    assert_eq!(kit.runs(), ["default", "uk"]);
    assert!(kit.uk.media().iter().any(|url| url.ends_with("/captions")));
    assert!(kit.default.media().is_empty() && kit.us.media().is_empty());
}

#[tokio::test]
async fn matcher_cached_grab_reuses_the_pool_for_prebuilding_tables() {
    let kit = prepare_matcher_cached_grab().await;
    kit.state.play.prebuild(ID).await;
    let stats = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let stats = kit.state.play.prebuild_stats();
            if stats.finished + stats.retried + stats.failed > 0 {
                break stats;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("sample tables did not finish");
    assert_eq!(stats.finished, 1, "{stats:?}");
    assert_eq!(stats.tables_read, 2, "{stats:?}");
    assert_eq!(kit.runs(), ["default", "uk"]);
    assert!(!kit.uk.media().is_empty());
    assert!(kit.default.media().is_empty() && kit.us.media().is_empty());
}

#[tokio::test]
async fn an_imported_multipart_film_keeps_its_pool_after_release_replacement() {
    let kit = Kit::new().await;
    kit.answer(&kit.default, Outcome::Geo);
    let key = format!("{RELEASED},{ID}");
    kit.release(MappingKind::Film, PinTarget::Film, &[RELEASED, ID])
        .await;
    let db = &kit.state.db;
    let old = db.release_by_video(&key).await.unwrap().unwrap();

    assert!(db.delete_release(old.id).await.unwrap());
    db.insert_release(&NewRelease {
        mapping_id: old.mapping_id,
        video_id: "replacement".to_owned(),
        part_ids: vec![],
        target: PinTarget::Film,
        year: None,
        imdb_id: None,
        video_title: old.video_title,
        language: old.language,
        height: old.height,
        size: None,
        published_at: 1,
    })
    .await
    .unwrap();
    assert!(db.release_by_video(&key).await.unwrap().is_none());

    kit.play(&key).await;
    let runs = kit.runs();
    assert_eq!(runs.iter().filter(|&&exit| exit == "default").count(), 2);
    assert_eq!(runs.iter().filter(|&&exit| exit == "uk").count(), 2);
    assert!(!kit.uk.media().is_empty());
    assert!(kit.default.media().is_empty() && kit.us.media().is_empty());
}

#[tokio::test]
async fn a_media_connection_failure_releases_a_warm_preferred_egress() {
    let mut kit = Kit::new().await;
    kit.answer(&kit.default, Outcome::Geo);
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;

    kit.play(ID).await;
    assert_eq!(kit.runs(), ["default", "uk"]);
    assert!(!kit.uk.media().is_empty());
    kit.uk.stop().await;

    kit.answer(
        &kit.default,
        Outcome::Ok {
            valid: Duration::from_secs(6 * 3600),
        },
    );
    kit.answer(&kit.uk, Outcome::ConnectionRefused);
    assert_eq!(kit.play(ID).await, StatusCode::BAD_GATEWAY);
    assert_eq!(
        kit.runs(),
        ["default", "uk"],
        "the failed connection used cached URLs"
    );

    kit.play(ID).await;
    assert_eq!(kit.runs(), ["default", "uk", "default"]);
    assert!(!kit.default.media().is_empty());
}

#[tokio::test]
async fn a_lookup_connection_failure_releases_the_preferred_egress_after_expiry() {
    let kit = Kit::new().await;
    kit.answer(&kit.default, Outcome::Geo);
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;

    kit.play(ID).await;
    assert_eq!(kit.runs(), ["default", "uk"]);
    kit.state.db.purge_resolved(i64::MAX).await.unwrap();
    kit.answer(
        &kit.default,
        Outcome::Ok {
            valid: Duration::from_secs(6 * 3600),
        },
    );
    kit.answer(&kit.uk, Outcome::ConnectionRefused);

    assert_eq!(kit.play(ID).await, StatusCode::BAD_GATEWAY);
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["default", "uk", "uk", "default"]);
    assert!(!kit.default.media().is_empty());
}

#[tokio::test]
async fn proxy_and_bot_refusals_move_on_too() {
    for outcome in [Outcome::Proxy, Outcome::Bot] {
        let kit = Kit::new().await;
        kit.answer(&kit.uk, outcome);
        kit.register(&["uk", "us"]).await;
        kit.play(ID).await;
        assert_eq!(kit.runs(), ["uk", "us"]);
        assert!(!kit.us.media().is_empty());
        assert!(kit.uk.media().is_empty() && kit.default.media().is_empty());
    }
}

#[tokio::test]
async fn a_removed_video_does_not_move_on() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Removed);
    kit.register(&["uk", "us"]).await;
    assert_eq!(kit.play(ID).await, StatusCode::NOT_FOUND);
    assert_eq!(kit.runs(), ["uk"]);
    assert!(kit.us.media().is_empty() && kit.uk.media().is_empty());
}

#[tokio::test]
async fn every_egress_refusing_answers_with_the_last_refusal() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Geo);
    kit.answer(&kit.us, Outcome::Geo);
    kit.register(&["uk", "us"]).await;
    assert_eq!(
        kit.play(ID).await,
        StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS
    );
    assert_eq!(kit.runs(), ["uk", "us"]);
}

#[tokio::test]
async fn a_bot_check_pauses_only_its_own_egress() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Bot);
    kit.register(&["uk", "us"]).await;
    kit.play(ID).await;
    assert!(kit.paused("uk"));
    assert!(!kit.paused("us"));
    assert!(!kit.paused("default"));
    assert!(kit.state.limiter.status().paused_for.is_none());
    assert!(Arc::ptr_eq(
        kit.state.egresses.limiter("default").unwrap(),
        &kit.state.limiter
    ));
}

#[tokio::test]
async fn a_play_skips_a_paused_first_egress() {
    let kit = Kit::new().await;
    kit.register(&["uk", "us"]).await;
    kit.state
        .egresses
        .limiter("uk")
        .unwrap()
        .penalize(Duration::from_secs(900));

    tokio::time::timeout(Duration::from_secs(5), kit.play(ID))
        .await
        .expect("play waited for the uk pause");
    assert_eq!(kit.runs(), ["us"]);
    assert!(!kit.us.media().is_empty());
    assert!(kit.uk.media().is_empty() && kit.default.media().is_empty());
    assert!(kit.paused("uk"));
}

#[tokio::test]
async fn a_play_skips_a_paused_egress_during_fallback() {
    let kit = Kit::new().await;
    kit.register(&["uk", "us", "default"]).await;
    kit.answer(&kit.uk, Outcome::Geo);
    kit.state
        .egresses
        .limiter("us")
        .unwrap()
        .penalize(Duration::from_secs(900));

    tokio::time::timeout(Duration::from_secs(5), kit.play(ID))
        .await
        .expect("fallback waited for the us pause");
    assert_eq!(kit.runs(), ["uk", "default"]);
    assert!(!kit.default.media().is_empty());
    assert!(kit.uk.media().is_empty() && kit.us.media().is_empty());
    assert!(kit.paused("us"));
}

#[tokio::test]
async fn the_matcher_and_a_joining_play_skip_a_paused_middle_egress() {
    let kit = Kit::new().await;
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;
    kit.answer(&kit.default, Outcome::Geo);
    let outcome = kit
        .dir
        .path()
        .join(format!("outcome-{}", kit.default.addr.port()));
    let refusal = std::fs::read_to_string(&outcome).unwrap();
    let release = kit.dir.path().join("allow-refusal");
    std::fs::write(
        outcome,
        format!(
            "while [ ! -f '{}' ]; do sleep 0.01; done\n{refusal}",
            release.display()
        ),
    )
    .unwrap();
    kit.state
        .egresses
        .limiter("uk")
        .unwrap()
        .penalize(Duration::from_secs(900));

    let matcher = kit.state.matcher.clone();
    let matching = tokio::spawn(async move { matcher.run_once().await.unwrap() });
    tokio::time::timeout(Duration::from_secs(3), async {
        while kit.runs().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the matcher did not start on default");
    let play = kit.play(ID);
    tokio::pin!(play);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut play)
            .await
            .is_err(),
        "play completed before the shared lookup"
    );
    std::fs::write(release, "").unwrap();

    let (summary, status) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(matching, play)
    })
    .await
    .expect("the matcher and play waited for the uk pause");
    assert_eq!(summary.unwrap().lookups, 1);
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "the media fixture answers 404"
    );
    assert_eq!(kit.runs(), ["default", "us"]);
    assert!(!kit.us.media().is_empty());
}

#[tokio::test]
async fn the_matcher_uses_a_ready_egress_when_default_is_paused() {
    let kit = Kit::new().await;
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;
    kit.state.limiter.penalize(Duration::from_secs(900));

    let summary = tokio::time::timeout(Duration::from_secs(3), kit.state.matcher.run_once())
        .await
        .expect("the matcher waited for the default pause")
        .unwrap();
    assert_eq!(summary.lookups, 1);
    assert_eq!(kit.runs(), ["uk"]);
}

#[tokio::test]
async fn a_play_can_leave_a_background_flight_waiting_on_a_pause() {
    let kit = Kit::new().await;
    kit.release(MappingKind::Film, PinTarget::Film, &[ID]).await;
    let names = kit.state.egresses.names();
    for name in &names {
        kit.state
            .egresses
            .limiter(name.as_str())
            .unwrap()
            .penalize(Duration::from_secs(900));
    }

    let resolver = kit.state.resolver.clone();
    let resolving =
        tokio::spawn(async move { resolver.resolve_through(ID, &names, Lane::Background).await });
    tokio::time::timeout(Duration::from_secs(3), async {
        while kit.state.limiter.status().queued == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the background flight never reserved a lookup");

    let res = tokio::time::timeout(Duration::from_secs(3), kit.play_response(ID))
        .await
        .expect("play waited for the background flight's pause");
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(res.headers().contains_key(header::RETRY_AFTER));
    assert!(!resolving.is_finished());
    assert!(kit.runs().is_empty());
    resolving.abort();
}

#[tokio::test]
async fn a_play_with_every_egress_paused_retries_at_the_first_opening() {
    let kit = Kit::new().await;
    kit.register(&["uk", "us"]).await;
    let uk = kit.state.egresses.limiter("uk").unwrap();
    let us = kit.state.egresses.limiter("us").unwrap();
    uk.penalize(Duration::from_secs(120));
    us.penalize(Duration::from_secs(60));
    let before = us.play_next_in().as_secs();

    let res = kit.play_response(ID).await;

    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let retry_after: u64 = res.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let after = us.play_next_in().as_secs();
    assert!((after..=before).contains(&retry_after), "{retry_after}");
    assert!(kit.runs().is_empty());
}

#[tokio::test]
async fn a_play_of_a_released_video_uses_the_default_wait() {
    let kit = Kit::with_pool(false).await;
    kit.state
        .db
        .remember_released(&[RELEASED.to_owned()])
        .await
        .unwrap();
    kit.state.limiter.penalize(Duration::from_secs(60));
    let before = kit.state.limiter.play_next_in().as_secs();

    let res = kit.play_response(RELEASED).await;

    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let retry_after: u64 = res.headers()[header::RETRY_AFTER]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    let after = kit.state.limiter.play_next_in().as_secs();
    assert!((after..=before).contains(&retry_after), "{retry_after}");
    assert!(kit.runs().is_empty());
}

#[tokio::test]
async fn a_cached_lookup_never_crosses_to_another_egress() {
    let kit = Kit::new().await;
    kit.register(&["uk"]).await;
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk"]);
    assert!(!kit.uk.media().is_empty());

    // The same id again through uk is a cache hit.
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk"]);

    // Moved to us: the uk lookup is not used, us looks it up and carries the media.
    kit.register(&["us"]).await;
    let uk_media = kit.uk.media().len();
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk", "us"]);
    assert!(!kit.us.media().is_empty());
    assert_eq!(kit.uk.media().len(), uk_media);

    // The persistent cache keeps the egress with the lookup.
    let cached = kit
        .state
        .db
        .cached_resolved(ID, tubarr::store::unix_now())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cached.egress.as_str(), "us");
}

#[tokio::test]
async fn the_egress_that_worked_is_tried_first_next_time() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Geo);
    // URLs that expire too soon to cache, so each play looks the video up again.
    kit.answer(
        &kit.us,
        Outcome::Ok {
            valid: Duration::from_secs(600),
        },
    );
    kit.register(&["uk", "us"]).await;
    kit.play(ID).await;
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk", "us", "us"]);
}

#[tokio::test]
async fn a_refused_media_url_is_looked_up_again_through_the_same_list() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Geo);
    *kit.us.media_status.lock().unwrap() = StatusCode::FORBIDDEN;
    kit.register(&["uk", "us"]).await;
    kit.play(ID).await;
    assert_eq!(kit.runs(), ["uk", "us", "us"], "one refresh, us first");
    assert!(kit.us.media().len() >= 2, "{:?}", kit.us.media());
    assert!(kit.uk.media().is_empty() && kit.default.media().is_empty());
}

#[tokio::test]
async fn released_videos_keep_using_default_only() {
    let kit = Kit::new().await;
    kit.state
        .db
        .remember_released(&[RELEASED.to_owned()])
        .await
        .unwrap();
    kit.play(RELEASED).await;
    assert_eq!(kit.runs(), ["default"]);
    assert!(!kit.default.media().is_empty());
    assert!(kit.uk.media().is_empty() && kit.us.media().is_empty());
}

#[tokio::test]
async fn health_and_the_admin_list_show_each_egress_state_without_secrets() {
    let kit = Kit::new().await;
    kit.answer(&kit.uk, Outcome::Geo);
    kit.register(&["uk", "us"]).await;
    kit.play(ID).await;

    let report = tubarr::health::HealthReport::collect(&kit.state).await;
    let json = serde_json::to_value(&report).unwrap();
    let text = json.to_string();
    assert!(
        !text.contains(PASSWORD) && !text.contains("alice"),
        "{text}"
    );
    let egresses = json["egresses"].as_array().unwrap();
    let by_name = |name: &str| {
        egresses
            .iter()
            .find(|e| e["name"] == name)
            .unwrap_or_else(|| panic!("no {name} in {egresses:?}"))
            .clone()
    };
    assert_eq!(by_name("uk")["last_refusal"]["kind"], "geo");
    assert_eq!(by_name("uk")["proxy"], format!("http://{}", kit.uk.addr));
    assert!(by_name("us")["last_success"].is_i64());
    assert_eq!(by_name("default")["last_success"], Value::Null);
    // A refusing egress is a degraded line of its own. (The fake yt-dlp fails its version check,
    // so the overall status here is failing for that reason, not for the egress.)
    assert!(
        report.reasons.iter().any(|r| r.starts_with("egress uk: ")),
        "{:?}",
        report.reasons
    );
    assert!(
        !report.reasons.iter().any(|r| r.starts_with("egress us: ")),
        "{:?}",
        report.reasons
    );

    let metrics = tubarr::metrics::render(&kit.state).await;
    for line in [
        "tubarr_egress_fallbacks_total{kind=\"geo\"}",
        "tubarr_egress_resolve_failures_total{egress=\"uk\"}",
    ] {
        assert!(metrics.contains(line), "{line} missing");
    }
}
