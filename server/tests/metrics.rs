//! Metrics names and labels, screen reports, and the opt-in report.

mod common;

use std::collections::BTreeSet;

use common::*;
use futures_util::SinkExt;
use screen_server::{metrics, telemetry};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

async fn serve(app: &App) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str, agent: &str) -> Socket {
    let mut req = format!("ws://{addr}/v1/ws?token={token}")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("user-agent", agent.parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

async fn say(socket: &mut Socket, message: Value) {
    socket
        .send(Message::Text(message.to_string().into()))
        .await
        .unwrap();
}

async fn reports(app: &App, screen: &str) -> Value {
    for _ in 0..100 {
        let v = app.get(&format!("/v1/screens/{screen}/report")).await;
        if !v["latest"].is_null() {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no report arrived");
}

/// `name{label,label}` for every sample: what dashboards and alerts depend on.
fn shape(text: &str) -> BTreeSet<String> {
    text.lines()
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .map(|l| {
            let head = l.rsplit_once(' ').unwrap().0;
            let Some((name, labels)) = head.split_once('{') else {
                return head.to_string();
            };
            let keys: Vec<&str> = labels
                .trim_end_matches('}')
                .split("\",")
                .map(|kv| kv.split('=').next().unwrap())
                .collect();
            format!("{name}{{{}}}", keys.join(","))
        })
        .collect()
}

#[tokio::test]
async fn names_and_labels_stay_as_dashboards_expect() {
    let app = App::with(|c| c.max_storage_bytes = Some(1 << 30)).await;
    let space = app.space().await;
    let (screen, device) = pair(&app, &space, "Lobby TV", None).await;
    let addr = serve(&app).await;
    let mut socket = connect(addr, &device, "Player/7 CFNetwork/1").await;
    say(
        &mut socket,
        json!({ "type": "screen_report", "screen_id": screen,
                "report": { "app_version": "1.2", "os_version": "tvOS 26.0" } }),
    )
    .await;
    reports(&app, &screen).await;
    let text = metrics::render(&app.state).await;
    let mut got = shape(&text);
    // Only where /proc is.
    got.retain(|n| !n.starts_with("process_"));
    let want: BTreeSet<String> = [
        "alert_outbox_depth",
        "api_keys",
        "build_info{version}",
        "db_schema_version",
        "deck_syncs_total{result}",
        "device_codes_pending",
        "dropped_frames_total",
        "http_request_duration_seconds_bucket{method,route,le}",
        "http_request_duration_seconds_count{method,route}",
        "http_request_duration_seconds_sum{method,route}",
        "http_requests_total{method,route,status}",
        "http_responses_total{method,status}",
        "media_upload_bytes_total",
        "media_uploads_total{result}",
        "nodes",
        "nodes_online",
        "node_sockets",
        "playback_errors_total",
        "screens",
        "screens_by_version{version,os}",
        "screens_offline",
        "screens_online",
        "spaces",
        "storage_bytes",
        "storage_quota_bytes",
        "uptime_seconds",
        "user_sockets",
        "websocket_connections{client}",
    ]
    .iter()
    .map(|n| format!("stillframe_{n}"))
    .collect();
    assert_eq!(got, want);
    for line in [
        "stillframe_websocket_connections{client=\"player\"} 1",
        "stillframe_screens_online 1",
        "stillframe_screens_by_version{version=\"1.2\",os=\"tvOS 26.0\"} 1",
        "route=\"/v1/screens/{id}/report\"",
    ] {
        assert!(text.contains(line), "missing {line} in:\n{text}");
    }
    for id in [screen.as_str(), space.as_str(), "Lobby"] {
        assert!(!text.contains(id), "no ids or names in labels: {id}");
    }
}

#[tokio::test]
async fn the_metrics_listener_serves_nothing_else() {
    let app = App::new().await;
    let only = metrics::router(app.state.clone());
    let get = |path: &str| {
        only.clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
    };
    assert_eq!(get("/metrics").await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        get("/v1/screens").await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    // And the public router has no open `/metrics`.
    assert_eq!(
        app.public("GET", "/metrics").await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_screen_report_is_cleaned_kept_and_only_from_its_own_device() {
    let app = App::new().await;
    let space = app.space().await;
    let (screen, device) = pair(&app, &space, "Lobby TV", None).await;
    let (other, _) = pair(&app, &space, "Kitchen TV", None).await;
    let addr = serve(&app).await;
    let mut socket = connect(addr, &device, "Player/7").await;
    say(
        &mut socket,
        json!({ "type": "screen_report", "screen_id": other, "report": { "app_version": "9" } }),
    )
    .await;
    say(
        &mut socket,
        json!({ "type": "screen_report", "screen_id": screen, "report": {
            "app_version": "1.2", "app_build": "40", "model": "Apple TV <Pat's>",
            "uptime_seconds": 90, "cache_filled_percent": 250, "display_width": 3840,
            "display_height": 2160, "playback_errors": 3,
            "last_error": "Could not read /Users/pat/Movies" } }),
    )
    .await;
    let v = reports(&app, &screen).await;
    assert_eq!(v["latest"]["model"], "Apple TV Pats");
    assert_eq!(v["latest"]["cache_filled_percent"], 100);
    assert_eq!(v["latest"]["last_error"], "other");
    assert_eq!(v["latest"]["display_width"], 3840);
    assert!(v["latest"]["reported_at"].is_string());
    assert_eq!(v["history"].as_array().unwrap().len(), 1);
    assert!(app.get(&format!("/v1/screens/{other}/report")).await["latest"].is_null());
    assert_eq!(
        app.public("GET", &format!("/v1/screens/{screen}/report"))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn counts_grow_by_what_is_new() {
    let app = App::new().await;
    let space = app.space().await;
    let (screen, _) = pair(&app, &space, "Lobby TV", None).await;
    let report = |uptime, errors, syncs| screen_server::reports::ScreenReport {
        uptime_seconds: Some(uptime),
        playback_errors: Some(errors),
        syncs: Some(syncs),
        ..Default::default()
    };
    for r in [report(100, 5, 2), report(400, 7, 3), report(30, 1, 1)] {
        screen_server::reports::record(&app.state, &screen, r)
            .await
            .unwrap();
    }
    let text = metrics::render(&app.state).await;
    // The first report only sets the baseline; a restart counts from zero.
    assert!(
        text.contains("stillframe_playback_errors_total 3\n"),
        "{text}"
    );
    assert!(text.contains("stillframe_deck_syncs_total{result=\"ok\"} 2\n"));
}

#[tokio::test]
async fn telemetry_is_off_unless_turned_on() {
    assert!(!Config::defaults("x".into()).telemetry);
    let app = App::new().await;
    telemetry::send_if_due(&app.state, &telemetry::Errors::default()).await;
    assert!(!app.state.cfg.data_dir.join("telemetry.json").exists());
}

#[tokio::test]
async fn telemetry_sends_one_clean_report_a_day() {
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/report", listener.local_addr().unwrap());
    let sink = got.clone();
    let receiver = Router::new().route(
        "/v1/report",
        axum::routing::post(move |axum::Json(v): axum::Json<Value>| async move {
            sink.lock().unwrap().push(v);
        }),
    );
    tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let app = App::with(|c| {
        c.telemetry = true;
        c.telemetry_url = url;
        c.org_name = Some("Grace Hall".into());
    })
    .await;
    let space = app.space().await;
    pair(&app, &space, "Pat's TV", None).await;
    let errors = telemetry::Errors::default();
    errors.add(
        "error",
        "/Users/pat/dev/stillframe/server/src/alerts.rs",
        12,
    );
    telemetry::send_if_due(&app.state, &errors).await;
    telemetry::send_if_due(&app.state, &errors).await;
    let got = got.lock().unwrap();
    assert_eq!(got.len(), 1);
    let report: telemetry::Report = serde_json::from_value(got[0].clone()).unwrap();
    report.validate().unwrap();
    assert_eq!(report.errors[0].location, "src/alerts.rs:12");
    assert_eq!(report.counts.screens, "1");
    assert!(report.features.contains(&"nodes".to_string()));
    let text = got[0].to_string();
    for private in ["Grace", "Pat", "/Users", "http://", &space] {
        assert!(!text.contains(private), "{private} in {text}");
    }
}

#[test]
fn locations_lose_everything_but_the_source_path() {
    assert_eq!(
        telemetry::scrub_location(
            "/home/pat/.cargo/registry/src/index-1/ring-0.17.0+build.1/src/lib.rs",
            4
        ),
        "ring-0.17.0+build.1/src/lib.rs:4"
    );
    for (file, want) in [
        ("src/hub.rs", "src/hub.rs:7"),
        (
            "/home/pat/code/server/src/routes/ws.rs",
            "src/routes/ws.rs:7",
        ),
        (
            "/Users/pat/.cargo/registry/src/index.crates.io-1949/sqlx-0.9.0/src/pool.rs",
            "sqlx-0.9.0/src/pool.rs:7",
        ),
        ("C:\\Users\\Pat Smith\\x\\src\\a.rs", "src/a.rs:7"),
        ("/Users/pat/notes.txt", "src/unknown.rs:0"),
        ("https://example.com/src/a b.rs", "src/unknown.rs:0"),
        ("src/pat@example.com.rs", "src/unknown.rs:0"),
    ] {
        assert_eq!(telemetry::scrub_location(file, 7), want, "{file}");
    }
}

#[test]
fn error_events_keep_the_place_and_never_the_message() {
    use tracing_subscriber::layer::SubscriberExt;
    let errors = telemetry::Errors::default();
    let subscriber = tracing_subscriber::registry().with(errors.clone());
    tracing::subscriber::with_default(subscriber, || {
        tracing::error!(email = "pat@example.com", "Grace Hall failed");
        tracing::warn!("not an error");
    });
    let seen = errors.take();
    assert_eq!(seen.len(), 1);
    let text = serde_json::to_string(&seen).unwrap();
    // A test file is not under `src/`, so even its name is dropped.
    assert!(text.contains("src/unknown.rs:0"), "{text}");
    assert!(!text.contains("Grace") && !text.contains('@'), "{text}");
}

#[test]
fn a_report_with_anything_unexpected_is_refused() {
    let good = json!({
        "schema": 1, "install_id": "6f1c1a1e-2f0b-4a53-9a44-0c6b7e5d9a01", "version": "0.1.0",
        "os": "linux", "arch": "x86_64",
        "counts": { "organizations": "1", "screens": "2-5", "spaces": "1" },
        "features": ["schedule"],
        "errors": [{ "kind": "panic", "location": "src/a.rs:1", "version": "0.1.0", "count": 1 }]
    });
    let parse = |v: Value| serde_json::from_value::<telemetry::Report>(v);
    parse(good.clone()).unwrap().validate().unwrap();
    for (pointer, value) in [
        ("/install_id", json!("pat")),
        ("/os", json!("Pat's Mac")),
        ("/counts/screens", json!("3")),
        ("/features", json!(["Grace Hall"])),
        ("/errors/0/location", json!("/Users/pat/a.rs:1")),
        ("/errors/0/kind", json!("pat@example.com")),
        ("/version", json!("https://example.com")),
    ] {
        let mut bad = good.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        assert!(parse(bad).unwrap().validate().is_err(), "{pointer}");
    }
    let mut extra = good;
    extra["org_name"] = json!("Grace Hall");
    assert!(parse(extra).is_err());
}

#[tokio::test]
async fn odd_versions_share_one_label() {
    let app = App::new().await;
    let space = app.space().await;
    let (screen, device) = pair(&app, &space, "Lobby TV", None).await;
    let addr = serve(&app).await;
    let mut socket = connect(addr, &device, "Player/7 CFNetwork/1").await;
    say(
        &mut socket,
        json!({ "type": "screen_report", "screen_id": screen,
                "report": { "app_version": "1.0 (beta)", "os_version": "x".repeat(50) } }),
    )
    .await;
    reports(&app, &screen).await;
    let text = metrics::render(&app.state).await;
    assert!(
        text.contains("stillframe_screens_by_version{version=\"other\",os=\"other\"} 1"),
        "{text}"
    );
}

#[tokio::test]
async fn the_listener_waits_for_its_address() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = taken.local_addr().unwrap();
    let app = App::new().await;
    let listen = metrics::Listen::parse(&addr.to_string()).unwrap();
    tokio::spawn(metrics::serve(listen, metrics::router(app.state.clone())));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    drop(taken);
    for _ in 0..100 {
        if let Ok(r) = reqwest::get(format!("http://{addr}/metrics")).await {
            assert_eq!(r.status(), 200);
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("never listened");
}
