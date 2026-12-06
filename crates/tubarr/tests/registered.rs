//! Registered videos: `/admin/api/registered`, `/admin/api/egress`, the `/play` gate for them and
//! their expiry by housekeeping. The egress proxies here are never reached: no test resolves.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use tubarr::{
    AppState,
    binaries::BinaryManager,
    config::Config,
    store::{Db, NewRegistration},
};

const KEY: &str = "test-admin-key";
const ID: &str = "0eD-GQCutAU";
const OTHER: &str = "ldmPWRb-XcM";
const PASSWORD: &str = "hunter2-egress";

/// Invalid registrations use the same status as other invalid admin input.
const INVALID: StatusCode = StatusCode::UNPROCESSABLE_ENTITY;

struct Kit {
    app: axum::Router,
    state: AppState,
    db: Db,
    dir: tempfile::TempDir,
}

async fn kit() -> Kit {
    let dir = tempfile::tempdir().unwrap();
    let key_file = dir.path().join("key");
    std::fs::write(&key_file, KEY).unwrap();
    let uk_file = dir.path().join("egress-uk");
    std::fs::write(&uk_file, format!("http://alice:{PASSWORD}@127.0.0.1:9")).unwrap();
    let toml = format!(
        "public_url = \"http://localhost:8480\"\ndata_dir = {data:?}\ncomplete_dir = {complete:?}\napi_key_file = {key_file:?}\n\
         [network]\nproxy = \"http://127.0.0.1:7\"\n\
         [[network.egress]]\nname = \"uk\"\nproxy_file = {uk_file:?}\n\
         [[network.egress]]\nname = \"us\"\nproxy = \"socks5h://127.0.0.1:8\"\n",
        data = dir.path(),
        complete = dir.path().join("complete"),
    );
    let config = Config::from_toml(&toml).unwrap();
    let db = Db::open(&config.database_path()).await.unwrap();
    let binaries = std::sync::Arc::new(BinaryManager::new(config.binaries.clone()).unwrap());
    let state = AppState::new(config, db.clone(), binaries).unwrap();
    let app = tubarr::app(state.clone());
    Kit {
        app,
        state,
        db,
        dir,
    }
}

async fn call_with_key(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    key: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(path);
    if let Some(key) = key {
        req = req.header("x-api-key", key);
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    call_with_key(app, method, path, body, Some(KEY)).await
}

async fn play_status(app: &axum::Router, id: &str) -> StatusCode {
    let mut req = Request::builder()
        .method("HEAD")
        .uri(format!("/play/{id}"))
        .body(Body::empty())
        .unwrap();
    // A loopback peer, which the default play_allowed_networks lets through.
    let peer: std::net::SocketAddr = "127.0.0.1:40000".parse().unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(peer));
    app.clone().oneshot(req).await.unwrap().status()
}

fn uk(name: &str) -> tubarr::egress::EgressName {
    tubarr::egress::EgressName::parse(name).unwrap()
}

#[tokio::test]
async fn put_creates_then_replaces_and_get_reads_it_back() {
    let k = kit().await;
    let (status, body) = call(
        &k.app,
        "PUT",
        &format!("/admin/api/registered/{ID}"),
        Some(json!({"egress": ["uk", "us"], "label": "Arsenal v Spurs highlights", "expires_at": "2099-01-01T00:00:00Z"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["video_id"], ID);
    assert_eq!(body["egress"], json!(["uk", "us"]));
    assert_eq!(body["label"], "Arsenal v Spurs highlights");
    assert_eq!(body["expires_at"], "2099-01-01T00:00:00Z");
    let created = body["created_at"].clone();
    assert!(created.is_string(), "{body}");

    let (status, body) = call(
        &k.app,
        "PUT",
        &format!("/admin/api/registered/{ID}"),
        Some(json!({"egress": ["us"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["egress"], json!(["us"]));
    assert_eq!(
        body["label"],
        Value::Null,
        "a replace drops what it does not send"
    );
    assert_eq!(body["expires_at"], Value::Null);
    assert_eq!(body["created_at"], created, "a replace keeps created_at");

    let stored = k.db.registration(ID).await.unwrap().unwrap();
    assert_eq!(stored.egress, vec![uk("us")]);

    let (status, page) = call(&k.app, "GET", "/admin/api/registered", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["video_id"], ID);
}

#[tokio::test]
async fn bad_input_is_refused_and_nothing_is_stored() {
    let k = kit().await;
    let put = |id: &str, body: Value| {
        let app = k.app.clone();
        let path = format!("/admin/api/registered/{id}");
        async move { call(&app, "PUT", &path, Some(body)).await }
    };
    for (id, body, said) in [
        ("short", json!({"egress": ["uk"]}), "video id"),
        ("0eD-GQCutA%2F", json!({"egress": ["uk"]}), "video id"),
        (ID, json!({"egress": ["nl"]}), "nl"),
        (ID, json!({"egress": []}), "egress"),
        (ID, json!({"egress": ["uk", "uk"]}), "egress"),
        (
            ID,
            json!({"egress": ["uk"], "expires_at": "2001-01-01T00:00:00Z"}),
            "expires_at",
        ),
        (
            ID,
            json!({"egress": ["uk"], "expires_at": "tomorrow"}),
            "expires_at",
        ),
        (
            ID,
            json!({"egress": ["uk"], "label": "x".repeat(201)}),
            "label",
        ),
    ] {
        let (status, err) = put(id, body.clone()).await;
        assert_eq!(status, INVALID, "{id} {body}: {err}");
        let message = err["error"].as_str().unwrap_or_default();
        assert!(message.contains(said), "{id} {body}: {message}");
    }
    // `default` is an egress like any other in a registration.
    let (status, _) = put(ID, json!({"egress": ["default"]})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        k.db.registration(ID).await.unwrap().unwrap().egress,
        vec![tubarr::egress::EgressName::default()]
    );
    assert!(k.db.registration(OTHER).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_answers_204_then_404() {
    let k = kit().await;
    let path = format!("/admin/api/registered/{ID}");
    let (status, _) = call(&k.app, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    call(&k.app, "PUT", &path, Some(json!({"egress": ["uk"]}))).await;
    let (status, _) = call(&k.app, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(&k.app, "DELETE", &path, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(k.db.registration(ID).await.unwrap().is_none());
}

#[tokio::test]
async fn every_route_needs_the_admin_key() {
    let k = kit().await;
    let put_path = format!("/admin/api/registered/{ID}");
    for (method, path, body) in [
        ("GET", "/admin/api/registered", None),
        ("PUT", put_path.as_str(), Some(json!({"egress": ["uk"]}))),
        ("DELETE", put_path.as_str(), None),
        (
            "POST",
            "/admin/api/registered/bulk",
            Some(json!({"put": [], "delete": []})),
        ),
        ("GET", "/admin/api/egress", None),
    ] {
        for key in [None, Some("wrong")] {
            let (status, _) = call_with_key(&k.app, method, path, body.clone(), key).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path} {key:?}");
        }
    }
    assert!(k.db.registration(ID).await.unwrap().is_none());
}

#[tokio::test]
async fn the_list_pages_by_video_id() {
    let k = kit().await;
    let ids = ["ccccccccccc", "aaaaaaaaaaa", "bbbbbbbbbbb"];
    for id in ids {
        let (status, _) = call(
            &k.app,
            "PUT",
            &format!("/admin/api/registered/{id}"),
            Some(json!({"egress": ["uk"]})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, page) = call(
        &k.app,
        "GET",
        "/admin/api/registered?limit=2&offset=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page["total"], 3);
    let got: Vec<&str> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["video_id"].as_str().unwrap())
        .collect();
    assert_eq!(got, ["bbbbbbbbbbb", "ccccccccccc"]);
    let (status, _) = call(&k.app, "GET", "/admin/api/registered?limit=101", None).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "the shared paging rules"
    );
}

#[tokio::test]
async fn bulk_applies_everything_in_one_transaction() {
    let k = kit().await;
    call(
        &k.app,
        "PUT",
        &format!("/admin/api/registered/{OTHER}"),
        Some(json!({"egress": ["uk"]})),
    )
    .await;
    let (status, body) = call(
        &k.app,
        "POST",
        "/admin/api/registered/bulk",
        Some(json!({
            "put": [
                {"video_id": ID, "egress": ["us", "uk"], "label": "a"},
                {"video_id": "aaaaaaaaaaa", "egress": ["uk"]}
            ],
            "delete": [OTHER, "bbbbbbbbbbb"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["put"], 2);
    assert_eq!(body["deleted"], 1, "only rows that existed count");
    assert_eq!(
        k.db.registration(ID).await.unwrap().unwrap().egress,
        vec![uk("us"), uk("uk")]
    );
    assert!(k.db.registration(OTHER).await.unwrap().is_none());

    // One bad entry refuses the whole call: nothing of it lands.
    let (status, err) = call(
        &k.app,
        "POST",
        "/admin/api/registered/bulk",
        Some(json!({
            "put": [
                {"video_id": "ddddddddddd", "egress": ["uk"]},
                {"video_id": "eeeeeeeeeee", "egress": ["nl"]}
            ],
            "delete": [ID]
        })),
    )
    .await;
    assert_eq!(status, INVALID, "{err}");
    assert!(
        err["error"].as_str().unwrap().contains("eeeeeeeeeee"),
        "{err}"
    );
    assert!(k.db.registration("ddddddddddd").await.unwrap().is_none());
    assert!(k.db.registration(ID).await.unwrap().is_some());
}

#[tokio::test]
async fn bulk_is_capped_at_1000_items() {
    let k = kit().await;
    let id = |n: usize| format!("{n:0>11}");
    let put: Vec<Value> = (0..600)
        .map(|n| json!({"video_id": id(n), "egress": ["uk"]}))
        .collect();
    let delete: Vec<String> = (600..1000).map(id).collect();
    let (status, body) = call(
        &k.app,
        "POST",
        "/admin/api/registered/bulk",
        Some(json!({"put": put, "delete": delete})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "1000 together is allowed: {body}");
    assert_eq!(body["put"], 600);

    let mut over = delete.clone();
    over.push(id(1000));
    let (status, err) = call(
        &k.app,
        "POST",
        "/admin/api/registered/bulk",
        Some(json!({"put": put, "delete": over})),
    )
    .await;
    assert_eq!(status, INVALID, "{err}");
    assert!(err["error"].as_str().unwrap().contains("1000"), "{err}");
}

#[tokio::test]
async fn the_egress_list_shows_names_and_redacted_proxies_only() {
    let k = kit().await;
    let (status, body) = call(&k.app, "GET", "/admin/api/egress", None).await;
    assert_eq!(status, StatusCode::OK);
    let text = body.to_string();
    assert!(
        !text.contains(PASSWORD) && !text.contains("alice"),
        "{text}"
    );
    let list = body.as_array().unwrap();
    let names: Vec<&str> = list.iter().map(|e| e["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["default", "uk", "us"]);
    assert_eq!(list[0]["proxy"], "http://127.0.0.1:7");
    assert_eq!(list[1]["proxy"], "http://127.0.0.1:9");
    assert_eq!(list[2]["proxy"], "socks5h://127.0.0.1:8");
    for e in list {
        assert_eq!(e["last_success"], Value::Null);
        assert_eq!(e["last_refusal"], Value::Null);
        assert_eq!(e["paused_for_secs"], Value::Null);
    }
}

#[tokio::test]
async fn play_refuses_unknown_and_expired_registrations_before_any_lookup() {
    let k = kit().await;
    // No yt-dlp is installed in this kit: a lookup would answer 502, a refusal answers 404.
    assert_eq!(play_status(&k.app, ID).await, StatusCode::NOT_FOUND);

    let now = tubarr::store::unix_now();
    k.db.put_registration(&NewRegistration {
        video_id: ID.to_owned(),
        egress: vec![uk("uk")],
        label: None,
        expires_at: Some(now - 60),
    })
    .await
    .unwrap();
    assert_eq!(
        play_status(&k.app, ID).await,
        StatusCode::NOT_FOUND,
        "expired"
    );

    k.db.put_registration(&NewRegistration {
        video_id: ID.to_owned(),
        egress: vec![uk("uk")],
        label: None,
        expires_at: Some(now + 3600),
    })
    .await
    .unwrap();
    assert_ne!(
        play_status(&k.app, ID).await,
        StatusCode::NOT_FOUND,
        "a registered video gets past the gate"
    );
    // A list of parts plays only when every part may.
    assert_eq!(
        play_status(&k.app, &format!("{ID},{OTHER}")).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn housekeeping_drops_expired_registrations_only() {
    let k = kit().await;
    let now = tubarr::store::unix_now();
    for (id, expires_at) in [
        (ID, Some(now - 1)),
        (OTHER, Some(now + 3600)),
        ("aaaaaaaaaaa", None),
    ] {
        k.db.put_registration(&NewRegistration {
            video_id: id.to_owned(),
            egress: vec![uk("uk")],
            label: None,
            expires_at,
        })
        .await
        .unwrap();
    }
    let swept = tubarr::housekeeping::pass(&k.db, &k.state.config)
        .await
        .unwrap();
    assert_eq!(swept.registrations, 1);
    assert!(k.db.registration(ID).await.unwrap().is_none());
    assert!(k.db.registration(OTHER).await.unwrap().is_some());
    assert!(k.db.registration("aaaaaaaaaaa").await.unwrap().is_some());
    let _ = k.dir.path();
}

async fn register_for_tables(kit: &Kit, video_id: &str, expires_at: Option<i64>) {
    kit.db
        .put_registration(&NewRegistration {
            video_id: video_id.to_owned(),
            egress: vec![uk("uk")],
            label: None,
            expires_at,
        })
        .await
        .unwrap();
}

fn sample_table(kit: &Kit, video_id: &str, format: &str) -> std::path::PathBuf {
    let dir = kit.state.config.play_index_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let path = tubarr::play::table::cache_path(&dir, video_id, format, 100);
    std::fs::write(&path, b"sample table").unwrap();
    path
}

#[tokio::test]
async fn startup_does_not_release_videos_with_registration_rows_and_sample_tables() {
    let k = kit().await;
    let legacy = "aaaaaaaaaaa";
    register_for_tables(&k, ID, None).await;
    register_for_tables(&k, OTHER, Some(tubarr::store::unix_now() - 60)).await;
    for id in [ID, OTHER, legacy] {
        sample_table(&k, id, "137");
    }

    k.state.play.remember_indexed_videos().await;

    for id in [ID, OTHER] {
        assert!(!k.db.all_released(&[id.to_owned()]).await.unwrap(), "{id}");
    }
    assert!(k.db.all_released(&[legacy.to_owned()]).await.unwrap());
}

#[tokio::test]
async fn deleting_registration_removes_sample_tables_and_keeps_the_video_refused() {
    let k = kit().await;
    register_for_tables(&k, ID, None).await;
    register_for_tables(&k, OTHER, None).await;
    let video = sample_table(&k, ID, "137");
    let audio = sample_table(&k, ID, "140");
    let bulk = sample_table(&k, OTHER, "137");

    let (status, _) = call(
        &k.app,
        "DELETE",
        &format!("/admin/api/registered/{ID}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(!video.exists() && !audio.exists());
    assert!(bulk.exists());

    let (status, body) = call(
        &k.app,
        "POST",
        "/admin/api/registered/bulk",
        Some(json!({"delete": [OTHER]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["deleted"], 1);
    assert!(!bulk.exists());

    k.state.play.remember_indexed_videos().await;
    for id in [ID, OTHER] {
        assert_eq!(play_status(&k.app, id).await, StatusCode::NOT_FOUND, "{id}");
    }
}

#[tokio::test]
async fn deleting_registration_keeps_sample_tables_of_an_already_released_video() {
    let k = kit().await;
    k.db.remember_released(&[ID.to_owned()]).await.unwrap();
    register_for_tables(&k, ID, None).await;
    let table = sample_table(&k, ID, "137");

    let (status, _) = call(
        &k.app,
        "DELETE",
        &format!("/admin/api/registered/{ID}"),
        None,
    )
    .await;

    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(k.db.registration(ID).await.unwrap().is_none());
    assert!(k.db.all_released(&[ID.to_owned()]).await.unwrap());
    assert!(table.exists());
}

#[tokio::test]
async fn housekeeping_removes_sample_tables_when_it_expires_a_registration() {
    let k = kit().await;
    let expired = Some(tubarr::store::unix_now() - 60);
    register_for_tables(&k, ID, expired).await;
    register_for_tables(&k, OTHER, expired).await;
    k.db.remember_released(&[OTHER.to_owned()]).await.unwrap();
    let video = sample_table(&k, ID, "137");
    let audio = sample_table(&k, ID, "140");
    let released = sample_table(&k, OTHER, "137");

    let swept = tubarr::housekeeping::pass(&k.db, &k.state.config)
        .await
        .unwrap();

    assert_eq!(swept.registrations, 2);
    assert!(!video.exists() && !audio.exists());
    assert!(released.exists());
    k.state.play.remember_indexed_videos().await;
    assert_eq!(play_status(&k.app, ID).await, StatusCode::NOT_FOUND);
}
