//! Server info, org settings, branding, health and the audit log.

mod common;
use common::*;

#[tokio::test]
async fn info_is_public_and_the_bootstrap_token_is_org_admin() {
    let app = App::new().await;
    let v = app.public("GET", "/v1/info").await.ok().json();
    assert_eq!(v["slug"], "stillframe");
    assert_eq!(v["api_version"], 1);
    assert!(v["server_id"].as_str().unwrap().len() == 36);

    let r = app.public("GET", "/v1/me").await.unauthorized();
    assert_eq!(r.json()["code"], "unauthorized");

    let r = app.call("GET", "/v1/me", None).await;
    assert_eq!(r.json()["kind"], "bootstrap");
    assert_eq!(r.json()["org_role"], "admin");
    assert_eq!(
        r.json()["memberships"],
        json!([{ "space_id": "main", "space_name": "Main", "role": "admin" }])
    );
}

#[tokio::test]
async fn a_standalone_server_is_one_organization() {
    let app = App::new().await;
    let org_id = app.public("GET", "/v1/info").await.json()["server_id"]
        .as_str()
        .unwrap()
        .to_string();

    let r = app.call("GET", "/v1/me/organizations", None).await.ok();
    assert_eq!(
        r.json(),
        json!({
            "organizations": [{ "id": org_id, "name": "Stillframe", "space_count": 1, "role": "admin" }],
            "can_create": false,
            "invites": [],
        })
    );
    let _r = app
        .public("GET", "/v1/me/organizations")
        .await
        .unauthorized();

    let team = app.space().await;
    app.space().await;
    let r = app.call("GET", "/v1/me/organizations", None).await;
    assert_eq!(r.json()["organizations"][0]["space_count"], 3);

    let r = app
        .call(
            "POST",
            "/v1/organizations",
            Some(json!({ "name": "Example", "timezone": "UTC", "first_space_name": "Production" })),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["code"], "not_supported");
    let _r = app
        .call("POST", "/v1/invites/abc/accept", None)
        .await
        .not_found();

    // `X-Organization`. Absent or matching accepted. Mismatch returns `organization_not_found`.
    let t = app.token.clone();
    let _r = app
        .send(
            "GET",
            "/v1/spaces",
            Some(&t),
            &[("X-Organization", &org_id)],
            Body::empty(),
            false,
        )
        .await
        .ok();
    for uri in ["/v1/spaces", "/v1/me", "/v1/settings", "/v1/ws"] {
        let r = app
            .send(
                "GET",
                uri,
                Some(&t),
                &[("X-Organization", "other-org")],
                Body::empty(),
                false,
            )
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri}");
        assert_eq!(r.json()["code"], "organization_not_found", "{uri}");
    }
    // The org listing itself is never scoped.
    let _r = app
        .send(
            "GET",
            "/v1/me/organizations",
            Some(&t),
            &[("X-Organization", "other-org")],
            Body::empty(),
            false,
        )
        .await
        .ok();

    // Devices ignore the header. The manifest names the org.
    let (_, device) = pair(&app, &team, "Hall", None).await;
    let r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&device),
            &[("X-Organization", "other-org")],
            Body::empty(),
            false,
        )
        .await
        .ok();
    assert_eq!(r.json()["organization_id"], org_id.as_str());
    assert_eq!(r.json()["organization_name"], "Stillframe");
    let etag = r.headers[header::ETAG].to_str().unwrap().to_string();
    let _r = app
        .call_as(&device, "GET", "/v1/me/organizations", None)
        .await
        .forbidden();

    // Renaming the org changes the manifest.
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "org_name": "Example Org" })),
    )
    .await;
    let r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&device),
            &[("If-None-Match", &etag)],
            Body::empty(),
            false,
        )
        .await
        .ok();
    assert_eq!(r.json()["organization_name"], "Example Org");
}

#[tokio::test]
async fn hosted_only_operations_are_not_supported() {
    let app = App::new().await;
    let id = "00000000-0000-4000-8000-000000000000";
    let calls: [(&str, String, Option<Value>); 17] = [
        ("GET", "/v1/organization/members".into(), None),
        (
            "PUT",
            format!("/v1/organization/members/{id}"),
            Some(json!({ "role": "admin" })),
        ),
        ("DELETE", format!("/v1/organization/members/{id}"), None),
        (
            "POST",
            "/v1/organization/invites".into(),
            Some(json!({ "email": "a@example.org", "role": "editor" })),
        ),
        ("GET", "/v1/organization/storage".into(), None),
        ("PUT", "/v1/organization/storage".into(), Some(json!({}))),
        ("DELETE", "/v1/organization/storage".into(), None),
        ("DELETE", "/v1/me".into(), None),
        ("GET", "/v1/organization/invites".into(), None),
        ("DELETE", format!("/v1/organization/invites/{id}"), None),
        ("DELETE", "/v1/organization/membership".into(), None),
        (
            "DELETE",
            "/v1/organization".into(),
            Some(json!({ "confirm": "x" })),
        ),
        ("GET", "/v1/organization/billing".into(), None),
        ("POST", "/v1/organization/billing/checkout".into(), None),
        ("POST", "/v1/organization/billing/portal".into(), None),
        ("GET", "/v1/organization/billing/invoices".into(), None),
        ("GET", "/v1/organization/audit-log".into(), None),
    ];
    for (method, uri, body) in calls {
        let r = app.call(method, &uri, body).await.forbidden();
        assert_eq!(r.json()["code"], "not_supported", "{method} {uri}");
        assert_eq!(r.json()["reason"], "hosted_only", "{method} {uri}");
    }
    // Deleting the account changed nothing.
    let _r = app.call("GET", "/v1/me", None).await.ok();
}

#[tokio::test]
async fn org_settings_first_run() {
    let app = App::new().await;
    let v = app.get("/v1/settings").await;
    assert_eq!(v["configured"], false);
    assert_eq!(v["org_name"], "Stillframe");
    assert_eq!(v["locked"], json!([]));
    assert!(v["timezone"]
        .as_str()
        .unwrap()
        .parse::<chrono_tz::Tz>()
        .is_ok());

    let r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "timezone": "Mars/Base" })),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "invalid_timezone");
    let _r = app
        .call("PATCH", "/v1/settings", Some(json!({ "org_name": "  " })))
        .await
        .bad_request();
    let _r = app
        .call("PATCH", "/v1/settings", Some(json!({ "name": "typo" })))
        .await
        .bad_request();

    let r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "org_name": " Example Org ", "timezone": "America/Chicago" })),
        )
        .await
        .ok();
    assert_eq!(r.json()["org_name"], "Example Org");
    assert_eq!(r.json()["timezone"], "America/Chicago");
    assert_eq!(r.json()["configured"], true);

    let team = app.space().await;
    let r = app
        .call("GET", &format!("/v1/schedule?space_id={team}"), None)
        .await;
    assert_eq!(r.json()["timezone"], "America/Chicago");
    let r = app.call("GET", "/v1/me/organizations", None).await;
    assert_eq!(r.json()["organizations"][0]["name"], "Example Org");
}

#[tokio::test]
async fn org_picture_is_set_shown_and_removed() {
    let o = org().await;
    let app = &o.app;
    let picture = b"a picture";
    let sha = sha256_hex(picture);
    let set = |sha: &str| Some(json!({ "image_sha256": sha }));

    let r = app.call("PATCH", "/v1/settings", set(&sha)).await;
    assert_eq!(
        r.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "not uploaded yet"
    );
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": picture.len() })),
        )
        .await
        .json();
    assert!(s3_put(&up, picture).await.status().is_success());
    let _r = app
        .call("PATCH", "/v1/settings", set("nope"))
        .await
        .bad_request();
    let r = app.call_as(&o.le, "PATCH", "/v1/settings", set(&sha)).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "admins only");
    assert_eq!(
        app.call("PATCH", "/v1/settings", set(&sha))
            .await
            .ok()
            .json()["image_sha256"],
        json!(sha)
    );
    let orgs = app.call("GET", "/v1/me/organizations", None).await.json();
    assert_eq!(orgs["organizations"][0]["image_sha256"], json!(sha));
    // The bootstrap token's account has a plain name.
    let plain = App::new().await;
    let me = plain.call("GET", "/v1/me", None).await.json();
    assert_eq!(me["display_name"], "Server Admin", "{me}");

    // Anyone signed in may see it.
    let _r = app
        .call_as(&o.le, "GET", &format!("/v1/blobs/{sha}"), None)
        .await
        .found();

    assert!(app
        .call("PATCH", "/v1/settings", set(""))
        .await
        .ok()
        .json()
        .get("image_sha256")
        .is_none());
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0, "the removed picture is deleted");
}

#[tokio::test]
async fn org_settings_from_env_are_locked() {
    let app = App::with(|c| {
        c.org_name = Some("Example Org".into());
        c.org_timezone = Some("Europe/London".into());
    })
    .await;
    let r = app.call("GET", "/v1/settings", None).await;
    let v = r.json();
    assert_eq!(v["org_name"], "Example Org");
    assert_eq!(v["timezone"], "Europe/London");
    assert_eq!(v["configured"], true);
    assert_eq!(v["locked"], json!(["org_name", "timezone"]));
    for body in [json!({ "org_name": "Other" }), json!({ "timezone": "UTC" })] {
        let r = app
            .call("PATCH", "/v1/settings", Some(body))
            .await
            .conflict();
        assert_eq!(r.json()["code"], "setting_locked");
    }
}

/// Every operation in api/openapi.yaml is routed. Secured operations answer 401 without token.
#[tokio::test]
async fn contract_operations_are_routed() {
    let spec = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../api/openapi.yaml"))
        .unwrap();
    let mut ops: Vec<(String, String, bool)> = vec![];
    let mut path = None;
    for line in spec.lines() {
        if line == "components:" {
            break;
        }
        if let Some(p) = line.strip_prefix("  /").and_then(|l| l.strip_suffix(':')) {
            path = Some(format!("/{p}"));
        } else if let (Some(p), Some(m)) = (
            &path,
            line.strip_prefix("    ").and_then(|l| l.strip_suffix(':')),
        ) {
            if ["get", "post", "put", "patch", "delete", "head"].contains(&m) {
                ops.push((m.to_uppercase(), p.clone(), true));
            }
        } else if line.trim() == "security: []" {
            ops.last_mut().unwrap().2 = false;
        }
    }
    assert!(ops.len() > 40, "parsed {} operations", ops.len());
    let app = App::new().await;
    let id = "00000000-0000-4000-8000-000000000000";
    for (method, path, secured) in ops.iter().filter(|o| o.2) {
        let uri = path
            .split('/')
            .map(|seg| {
                if seg.starts_with('{') {
                    if seg == "{sha256}" {
                        "0".repeat(64)
                    } else {
                        id.to_string()
                    }
                } else {
                    seg.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("/");
        let r = app
            .send(method, &uri, None, &[], Body::empty(), false)
            .await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} (secured: {secured})"
        );
    }
}

#[tokio::test]
async fn health_and_metrics() {
    let o = org().await;
    let app = &o.app;
    let r = app.public("GET", "/healthz").await;
    assert_eq!(
        (r.status, r.json()["status"].as_str()),
        (StatusCode::OK, Some("ok"))
    );
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/metrics", None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.public("GET", "/v1/metrics").await.status,
        StatusCode::UNAUTHORIZED
    );
    let r = app.call("GET", "/v1/metrics", None).await.ok();
    let text = String::from_utf8(r.body.to_vec()).unwrap();
    for want in [
        "stillframe_screens 0",
        "stillframe_db_schema_version 47",
        "stillframe_build_info{version=",
        "stillframe_http_responses_total{method=\"GET\",status=\"403\"} 1",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    assert!(
        !text.contains(&o.lobby),
        "route templates in labels, never ids"
    );
}

#[tokio::test]
async fn old_audit_rows_are_pruned_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = || {
        let mut c = Config::defaults(dir.path().to_path_buf());
        c.bonjour = false;
        c
    };
    let first = build_state(cfg()).await.unwrap();
    sqlx::query("INSERT INTO audit_log (id, at, action) VALUES ('old', '2020-01-01T00:00:00.000Z', 'api_key.created'), ('new', ?, 'api_key.created')")
        .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .execute(&first.db)
        .await
        .unwrap();
    first.db.close().await;
    drop(first);
    let again = build_state(cfg()).await.unwrap();
    let ids: Vec<(String,)> = sqlx::query_as("SELECT id FROM audit_log")
        .fetch_all(&again.db)
        .await
        .unwrap();
    assert_eq!(ids, vec![("new".to_string(),)]);
}

#[tokio::test]
async fn retention_sweep_deletes_in_batches_and_leaves_writers_room() {
    let app = App::new().await;
    let db = &app.state.db;
    let base = chrono::Utc::now();
    let stamp =
        |at: chrono::DateTime<chrono::Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let now = stamp(base);
    let long_ago = stamp(base - chrono::Duration::days(91));
    for (id, name) in [("s", "S"), ("t", "T")] {
        sqlx::query("INSERT INTO screens (id, name, created_at) VALUES (?, ?, ?)")
            .bind(id)
            .bind(name)
            .bind(&now)
            .execute(db)
            .await
            .unwrap();
    }
    // 3000 recent. 2500 removed. Batches. Ten expired.
    // Three other-screen. Per-screen cap.
    for i in 0..3000 {
        sqlx::query("INSERT INTO screen_events (id, screen_id, kind, created_at) VALUES (?, 's', 'test', ?)")
            .bind(format!("ev-{i:04}"))
            .bind(stamp(base + chrono::Duration::milliseconds(i)))
            .execute(db)
            .await
            .unwrap();
    }
    for i in 0..10 {
        sqlx::query("INSERT INTO screen_events (id, screen_id, kind, created_at) VALUES (?, 's', 'test', ?)")
            .bind(format!("old-{i}"))
            .bind(&long_ago)
            .execute(db)
            .await
            .unwrap();
    }
    for i in 0..3 {
        sqlx::query("INSERT INTO screen_events (id, screen_id, kind, created_at) VALUES (?, 't', 'test', ?)")
            .bind(format!("other-{i}"))
            .bind(&now)
            .execute(db)
            .await
            .unwrap();
    }
    // Old resolved/dismissed. Open/recent stay.
    for (id, at, resolved, dismissed) in [
        (
            "note-old-resolved",
            long_ago.clone(),
            Some(now.clone()),
            None,
        ),
        (
            "note-old-dismissed",
            long_ago.clone(),
            None,
            Some(now.clone()),
        ),
        ("note-old-open", long_ago, None, None),
        ("note-new-resolved", now.clone(), Some(now.clone()), None),
    ] {
        sqlx::query("INSERT INTO notices (id, kind, created_at, resolved_at, dismissed_at) VALUES (?, 'test', ?, ?, ?)")
            .bind(id)
            .bind(at)
            .bind(resolved)
            .bind(dismissed)
            .execute(db)
            .await
            .unwrap();
    }
    for (id, at) in [
        ("key-old", stamp(base - chrono::Duration::days(31))),
        ("key-new", stamp(base + chrono::Duration::days(1))),
    ] {
        sqlx::query("INSERT INTO api_keys (id, name, token_hash, role, created_by, created_at, expires_at) VALUES (?, 'k', ?, 'viewer', 'admin', ?, ?)")
            .bind(id)
            .bind(format!("hash-{id}"))
            .bind(&now)
            .bind(at)
            .execute(db)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO api_keys (id, name, token_hash, role, created_by, created_at) VALUES ('key-never', 'k', 'hash-key-never', 'viewer', 'admin', ?)")
        .bind(&now)
        .execute(db)
        .await
        .unwrap();
    for i in 0..5 {
        let at = if i < 3 {
            stamp(base - chrono::Duration::days(401))
        } else {
            now.clone()
        };
        sqlx::query("INSERT INTO audit_log (id, at, action, detail) VALUES (?, ?, 'test', '{}')")
            .bind(format!("audit-{i}"))
            .bind(at)
            .execute(db)
            .await
            .unwrap();
    }

    // Writer racing sweep. Batches yield.
    let writer_db = db.clone();
    let writer_at = stamp(base + chrono::Duration::hours(1));
    let writer = tokio::spawn(async move {
        tokio::task::yield_now().await;
        sqlx::query("INSERT INTO screen_events (id, screen_id, kind, created_at) VALUES ('writer', 't', 'test', ?)")
            .bind(writer_at)
            .execute(&writer_db)
            .await
            .unwrap();
    });
    screen_server::limits::sweep(&app.state).await.unwrap();
    writer.await.unwrap();

    let kept: Vec<String> = sqlx::query_as::<_, (String,)>(
        "SELECT id FROM screen_events WHERE screen_id = 's' ORDER BY id",
    )
    .fetch_all(db)
    .await
    .unwrap()
    .into_iter()
    .map(|(id,)| id)
    .collect();
    let expected: Vec<String> = (2500..3000).map(|i| format!("ev-{i:04}")).collect();
    assert_eq!(
        kept, expected,
        "the newest 500 per screen survive, and nothing older"
    );
    let (other,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM screen_events WHERE screen_id = 't'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(
        other, 4,
        "the other screen keeps its rows plus the concurrent write"
    );
    let (writer,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM screen_events WHERE id = 'writer'")
            .fetch_one(db)
            .await
            .unwrap();
    assert_eq!(writer, 1);
    let notices: Vec<String> = sqlx::query_as::<_, (String,)>("SELECT id FROM notices ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|(id,)| id)
        .collect();
    assert_eq!(notices, ["note-new-resolved", "note-old-open"]);
    let keys: Vec<String> = sqlx::query_as::<_, (String,)>("SELECT id FROM api_keys ORDER BY id")
        .fetch_all(db)
        .await
        .unwrap()
        .into_iter()
        .map(|(id,)| id)
        .collect();
    assert_eq!(keys, ["key-never", "key-new"]);
    let (audit,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM audit_log WHERE id LIKE 'audit-%'")
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(audit, 2);
    let indexes: Vec<String> =
        sqlx::query_scalar("SELECT name FROM pragma_index_list('screen_events')")
            .fetch_all(db)
            .await
            .unwrap();
    assert!(
        indexes
            .iter()
            .any(|name| name == "screen_events_screen_created"),
        "{indexes:?}"
    );
}

/// Removes per-response nonce. Pages can compare.
fn page_text(r: &Resp) -> String {
    let text = String::from_utf8(r.body.to_vec()).unwrap();
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("nonce=\"") {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 7..];
        rest = &tail[tail.find('"').unwrap() + 1..];
    }
    out.push_str(rest);
    out
}

#[tokio::test]
async fn the_claim_page_shows_only_a_well_formed_code() {
    let app = App::new().await;
    let editor = screen_server::BRAND_EDITOR_NAME;
    let slug = screen_server::BRAND_SLUG;

    let r = get_page(&app, "/claim?code=H7K4PW").await.ok();
    let html = String::from_utf8(r.body.to_vec()).unwrap();
    assert!(html.contains("<span>H7K</span><span>4PW</span>"), "{html}");
    assert!(html.contains(&format!("Enter this code in {editor} to add the screen")));
    assert!(html.contains(&format!("href=\"{slug}://claim?code=H7K4PW\"")));
    assert!(
        html.contains("prefers-color-scheme:light"),
        "dark and light"
    );
    assert!(
        !html.contains("http://") && !html.contains("https://"),
        "no external requests"
    );
    assert!(r.headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("text/html"));
    let csp = r.headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
    assert!(csp.contains("default-src 'none'") && csp.contains("frame-ancestors 'none'"));
    assert!(
        !csp.contains("unsafe-inline") && !csp.contains('*'),
        "{csp}"
    );
    let nonce = csp
        .split("'nonce-")
        .nth(1)
        .unwrap()
        .split('\'')
        .next()
        .unwrap();
    assert!(html.contains(&format!("nonce=\"{nonce}\"")));
    assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(r.headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");

    // Lower case. Space. Dash.
    for q in ["h7k4pw", "h7k+4pw", "H7K-4PW", "%20h7k%204pw"] {
        let r = get_page(&app, &format!("/claim?code={q}")).await;
        assert!(
            String::from_utf8_lossy(&r.body).contains("<span>H7K</span><span>4PW</span>"),
            "{q}"
        );
    }

    // Calm message. Nothing typed repeated.
    let generic = page_text(&get_page(&app, "/claim").await);
    assert!(generic.contains("doesn't carry a screen code"));
    for q in [
        "code=",
        "code=H7K4P",
        "code=H7K4PWX",
        "code=H7K4P0",
        "code=H7K4PL",
        "code=%3Cscript%3Ealert(1)%3C%2Fscript%3E",
        "code=%22%3E%3Cimg%20src%3Dx%3E",
        "code=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "other=H7K4PW",
        "code=%ff%fe",
    ] {
        let r = get_page(&app, &format!("/claim?{q}")).await;
        assert_eq!(r.status, StatusCode::OK, "{q}");
        assert_eq!(page_text(&r), generic, "{q}");
        assert!(r.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    }

    // The exported function serves the same page; only the per-response nonce differs.
    {
        let page = screen_server::claim_page(Some("code=h7k-4pw"), None);
        assert_eq!(page.status(), StatusCode::OK);
        let html = page.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&html);
        assert!(html.contains("H7K"));
        assert!(html.contains("4PW"));
        let routed = app.public("GET", "/claim?code=h7k-4pw").await.ok();
        // Only the per-response nonce differs.
        let strip = |h: &str| {
            let start = h.find("nonce=\"").unwrap() + 7;
            let nonce = &h[start..start + h[start..].find('"').unwrap()];
            h.replace(nonce, "N")
        };
        assert_eq!(strip(&html), strip(&String::from_utf8_lossy(&routed.body)));
    }

    // A hosting gateway adds where to get the editing app; a server alone links nowhere.
    {
        let page =
            screen_server::claim_page(Some("code=h7k-4pw"), Some("https://example.org/start"));
        let html = page.into_body().collect().await.unwrap().to_bytes();
        let html = String::from_utf8_lossy(&html);
        assert!(html.contains("href=\"https://example.org/start\""));
        assert!(!page_text(&get_page(&app, "/claim?code=h7k-4pw").await).contains("yet?"));
    }

    // No existence check. Pending/invented match.
    let s = start_pairing(&app, None).await;
    let real = s["code"].as_str().unwrap().to_string();
    let other = if real == "H7K4PW" { "H7K4PX" } else { "H7K4PW" };
    let a = page_text(&get_page(&app, &format!("/claim?code={real}")).await);
    let b = page_text(&get_page(&app, &format!("/claim?code={other}")).await);
    assert_eq!(
        a.replace(&real[..3], "AAA").replace(&real[3..], "BBB"),
        b.replace(&other[..3], "AAA").replace(&other[3..], "BBB")
    );
    // Signs nobody in. Claims nothing.
    let r = app.public("GET", &pairing_poll(&s)).await;
    assert_eq!(r.json()["status"], "pending");
}

#[tokio::test]
async fn the_claim_page_is_rate_limited() {
    let app = App::new().await;
    let mut limited = None;
    for _ in 0..40 {
        let r = get_page(&app, "/claim?code=H7K4PW").await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(r);
            break;
        }
        assert_eq!(r.status, StatusCode::OK);
    }
    let r = limited.expect("a flood is slowed down");
    assert!(r.headers.contains_key(header::RETRY_AFTER));
    assert!(r.headers.contains_key(header::CONTENT_SECURITY_POLICY));
    assert!(!String::from_utf8_lossy(&r.body).contains("H7K"));
}

#[tokio::test]
async fn the_org_picks_one_of_the_themes() {
    let o = org().await;
    let app = &o.app;
    let r = app.call("GET", "/v1/settings", None).await;
    assert_eq!(r.json()["theme"], "gaff", "the default");
    let ids = [
        "gaff",
        "aurora",
        "contour",
        "contour-bands",
        "daylight-paper",
        "daylight-sun",
        "playful-pastel",
        "paper-light",
        "cool-white",
        "charcoal",
        "warm-dark",
    ];
    for id in ids {
        let r = app
            .call("PATCH", "/v1/settings", Some(json!({ "theme": id })))
            .await;
        assert_eq!(r.status, StatusCode::OK, "{id}: {:?}", r.body);
        assert_eq!(r.json()["theme"], id);
    }
    for bad in ["", "Aurora", "neon", "contour_bands", "../x"] {
        let r = app
            .call("PATCH", "/v1/settings", Some(json!({ "theme": bad })))
            .await;
        assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        assert_eq!(r.json()["code"], "invalid_theme");
    }
    let r = app
        .call_as(
            &o.le,
            "PATCH",
            "/v1/settings",
            Some(json!({ "theme": "charcoal" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "admins only");
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/settings", None).await.json()["theme"],
        "warm-dark"
    );

    // Manifest theme. ETag changes.
    let (_screen, token) = pair_into(app, "Front", json!([o.lobby])).await;
    let m = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert_eq!(m.json()["theme"], "warm-dark");
    assert_eq!(m.json()["organization_name"], app.state.org_name());
    let etag = m.headers[header::ETAG].to_str().unwrap().to_string();
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "theme": "cool-white" })),
    )
    .await;
    let r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("if-none-match", &etag)],
            Body::empty(),
            false,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "a new theme is a new manifest");
    assert_eq!(r.json()["theme"], "cool-white");
}

#[tokio::test]
async fn the_theme_survives_a_restart() {
    let app = App::new().await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "theme": "cool-white" })),
        )
        .await
        .ok();
    let endpoint = app.endpoint.clone();
    let app = app.restart(default_storage(&endpoint)).await;
    assert_eq!(
        app.call("GET", "/v1/settings", None).await.json()["theme"],
        "cool-white"
    );
    // Invalid stored theme. Default.
    sqlx::query("UPDATE settings SET value = 'neon' WHERE key = 'org_theme'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let app = app.restart(default_storage(&endpoint)).await;
    assert_eq!(
        app.call("GET", "/v1/settings", None).await.json()["theme"],
        "gaff"
    );
}

/// `len`-byte blob. Any content. `token`.
async fn logo_blob(app: &App, token: &str, seed: &str, len: usize) -> String {
    let mut data = seed.as_bytes().to_vec();
    data.resize(len.max(data.len()), 0);
    app.upload_bucket_in(token, None, &data).await
}

async fn blob_rows(app: &App) -> i64 {
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    n
}

#[tokio::test]
async fn the_org_logo_is_shown_before_sign_in() {
    let app = App::new().await;
    let get = |variant: &str| {
        let uri = format!("/v1/info/logo/{variant}");
        let app = &app;
        async move { app.public("GET", &uri).await }
    };
    assert_eq!(get("light").await.status, StatusCode::NOT_FOUND);

    let light = logo_blob(&app, &app.token, "light", 64).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "logo_light_sha256": light })),
    )
    .await;
    let r = get("light").await.found();
    let url = r.headers[header::LOCATION].to_str().unwrap();
    assert!(url.starts_with(&app.endpoint) && url.contains(&light));
    assert_eq!(get("dark").await.status, StatusCode::NOT_FOUND);
    assert_eq!(get("other").await.status, StatusCode::NOT_FOUND);

    // Only logo. Blob needs token.
    let uri = format!("/v1/blobs/{light}");
    let _r = app.public("GET", &uri).await.unauthorized();
}

#[tokio::test]
async fn the_org_logo_is_a_pair_that_devices_may_read() {
    let o = org().await;
    let app = &o.app;
    let (front, front_token) = pair_into(app, "Front", json!([o.lobby])).await;
    let (_n, plain) = pair_node(app, "", "Mini").await;
    let _ = front;
    let light = logo_blob(app, &app.token, "light", 64).await;
    let dark = logo_blob(app, &app.token, "dark", 64).await;
    let set = |v: Value| app.call("PATCH", "/v1/settings", Some(v));

    // Unset device can't read. People follow rules.
    assert_eq!(
        blob_status(app, &front_token, &light).await,
        StatusCode::NOT_FOUND
    );
    let r = set(json!({ "logo_light_sha256": light, "logo_dark_sha256": dark }))
        .await
        .ok();
    assert_eq!(r.json()["logo_light_sha256"], json!(light));
    assert_eq!(r.json()["logo_dark_sha256"], json!(dark));
    assert_eq!(
        app.call("GET", "/v1/settings", None).await.json()["logo_dark_sha256"],
        json!(dark)
    );
    let r = app
        .call_as(
            &o.le,
            "PATCH",
            "/v1/settings",
            Some(json!({ "logo_light_sha256": "" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "org admins only");

    for sha in [&light, &dark] {
        assert_eq!(
            blob_status(app, &front_token, sha).await,
            StatusCode::FOUND,
            "a device"
        );
        assert_eq!(
            blob_status(app, &plain, sha).await,
            StatusCode::FOUND,
            "even one with no screen"
        );
        assert_eq!(
            blob_status(app, &o.le, sha).await,
            StatusCode::FOUND,
            "a person"
        );
        assert_eq!(
            blob_status(app, &o.ke, sha).await,
            StatusCode::FOUND,
            "a person elsewhere"
        );
    }
    let m = app
        .call_as(&front_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(
        m["logos"],
        json!({ "org": { "light": light, "dark": dark }, "spaces": {} })
    );

    // Invalid sha. Missing. Too big. Unrelated unchanged.
    for (bad, status) in [
        ("nope", StatusCode::BAD_REQUEST),
        (&"a".repeat(64), StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let r = set(json!({ "logo_dark_sha256": bad })).await;
        assert_eq!(r.status, status, "{bad}");
    }
    let big = logo_blob(app, &app.token, "big", 1024 * 1024 + 1).await;
    let r = set(json!({ "logo_dark_sha256": big }))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "logo_too_large");
    assert_eq!(r.json()["params"]["max_bytes"], 1024 * 1024);
    let exact = logo_blob(app, &app.token, "exact", 1024 * 1024).await;
    let r = set(json!({ "logo_dark_sha256": exact })).await;
    assert_eq!(r.status, StatusCode::OK, "1 MiB is allowed: {:?}", r.body);
    assert_eq!(
        r.json()["logo_light_sha256"],
        json!(light),
        "the other side stays"
    );

    // Clear side. Unreferenced blob. Oversize swept.
    let before = blob_rows(app).await;
    assert!(set(json!({ "logo_dark_sha256": "" }))
        .await
        .ok()
        .json()
        .get("logo_dark_sha256")
        .is_none());
    assert_eq!(
        blob_rows(app).await,
        before - 1,
        "the exact-size logo was collected"
    );
    assert_eq!(
        blob_status(app, &front_token, &light).await,
        StatusCode::FOUND
    );
    // Replacement. Old file. Pair.
    let newer = logo_blob(app, &app.token, "newer", 64).await;
    set(json!({ "logo_light_sha256": newer })).await;
    assert_eq!(blob_status(app, &o.le, &light).await, StatusCode::NOT_FOUND);
    set(json!({ "logo_light_sha256": "" })).await;
    let m = app
        .call_as(&front_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(m["logos"], json!({ "spaces": {} }));
    assert_eq!(
        blob_status(app, &front_token, &newer).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn space_logos_are_for_space_admins_and_the_devices_in_the_space() {
    let o = org().await;
    let app = &o.app;
    let studio = app.new_space(json!({ "name": "Studio" })).await;
    join(app, &studio, "u-studio", "admin").await;
    let sa = o.idp.token("u-studio", &[]);
    let (screen, studio_token) = pair_into(app, "Studio TV", json!([studio])).await;
    let (_lobby_screen, lobby_token) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let (_x, bare) = pair_into(app, "Loose", json!([])).await;
    let (node, watcher) = pair_mode(app, &o.lobby, "iPad", "controller").await;
    outputs(app, &watcher).await;

    let light = logo_blob(app, &sa, "studio light", 64).await;
    let dark = logo_blob(app, &sa, "studio dark", 64).await;
    let patch = |token: &str, id: &str, v: Value| {
        let token = token.to_string();
        let id = id.to_string();
        async move {
            app.call_as(&token, "PATCH", &format!("/v1/spaces/{id}"), Some(v))
                .await
        }
    };
    let both = json!({ "logo_light_sha256": light, "logo_dark_sha256": dark });

    // Editor. Admin elsewhere. Device. Own admin.
    assert_eq!(
        patch(&o.le, &o.lobby, both.clone()).await.status,
        StatusCode::FORBIDDEN,
        "editor"
    );
    assert_eq!(
        patch(&sa, &o.lobby, both.clone()).await.status,
        StatusCode::NOT_FOUND,
        "no role in that space"
    );
    assert_eq!(
        patch(&studio_token, &studio, both.clone()).await.status,
        StatusCode::FORBIDDEN,
        "device"
    );
    let r = patch(&sa, &studio, json!({ "name": "Renamed" })).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "everything but the logo is the org admin's"
    );
    let r = patch(
        &sa,
        &studio,
        json!({ "name": "Renamed", "logo_light_sha256": light }),
    )
    .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a logo does not smuggle other changes in"
    );
    let r = patch(&sa, &studio, json!({})).await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "an empty patch stays the org admin's"
    );
    let r = patch(&sa, &studio, json!({ "logo_light_sha256": "a".repeat(64) })).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "not uploaded");
    let big = logo_blob(app, &sa, "too big", 1024 * 1024 + 1).await;
    let r = patch(&sa, &studio, json!({ "logo_dark_sha256": big }))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "logo_too_large");

    // People/own devices. Before/after.
    assert_eq!(
        blob_status(app, &studio_token, &light).await,
        StatusCode::NOT_FOUND,
        "not set yet"
    );
    let r = patch(&sa, &studio, both.clone()).await.ok();
    assert_eq!(r.json()["logo_light_sha256"], json!(light));
    assert_eq!(r.json()["logo_dark_sha256"], json!(dark));
    assert_eq!(
        app.call_as(&sa, "GET", &format!("/v1/spaces/{studio}"), None)
            .await
            .json()["logo_dark_sha256"],
        json!(dark)
    );

    for sha in [&light, &dark] {
        assert_eq!(
            blob_status(app, &studio_token, sha).await,
            StatusCode::FOUND,
            "plays in the space"
        );
        assert_eq!(
            blob_status(app, &lobby_token, sha).await,
            StatusCode::NOT_FOUND,
            "plays in another space"
        );
        assert_eq!(
            blob_status(app, &bare, sha).await,
            StatusCode::NOT_FOUND,
            "plays in no space"
        );
        assert_eq!(
            blob_status(app, &watcher, sha).await,
            StatusCode::NOT_FOUND,
            "no job on the screen yet"
        );
        assert_eq!(
            blob_status(app, &o.le, sha).await,
            StatusCode::FOUND,
            "people may read logos"
        );
    }
    let m = app
        .call_as(&studio_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(
        m["logos"]["spaces"],
        json!({ studio.clone(): { "light": light, "dark": dark } })
    );
    let m = app
        .call_as(&lobby_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(
        m["logos"]["spaces"],
        json!({}),
        "only the screen's own spaces"
    );

    // Confidence. Logo. Stopping.
    let r = put_n(
        app,
        &node,
        0,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    assert_eq!(blob_status(app, &watcher, &light).await, StatusCode::FOUND);
    let m = app
        .call_as(
            &watcher,
            "GET",
            &format!("/v1/device/manifest?screen_id={screen}"),
            None,
        )
        .await
        .json();
    assert_eq!(m["logos"]["spaces"][&studio]["light"], json!(light));
    put_n(app, &node, r.json()["version"].as_i64().unwrap(), json!([])).await;
    assert_eq!(
        blob_status(app, &watcher, &light).await,
        StatusCode::NOT_FOUND
    );

    // Null/empty. Side/pair. Org admin.
    let r = patch(&sa, &studio, json!({ "logo_dark_sha256": null }))
        .await
        .ok();
    assert!(r.json().get("logo_dark_sha256").is_none());
    assert_eq!(r.json()["logo_light_sha256"], json!(light));
    assert_eq!(
        blob_status(app, &o.le, &dark).await,
        StatusCode::NOT_FOUND,
        "its blob is collected"
    );
    let m = app
        .call_as(&studio_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(
        m["logos"]["spaces"],
        json!({ studio.clone(): { "light": light } })
    );
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{studio}"),
            Some(json!({ "logo_light_sha256": "", "name": "Studio B" })),
        )
        .await
        .ok();
    assert!(r.json().get("logo_light_sha256").is_none());
    assert_eq!(r.json()["name"], "Studio B");
    assert_eq!(
        blob_status(app, &studio_token, &light).await,
        StatusCode::NOT_FOUND
    );

    // Deleted space. Logos.
    let again = logo_blob(app, &app.token, "again", 64).await;
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{studio}"),
            Some(json!({ "logo_light_sha256": again })),
        )
        .await
        .ok();
    let before = blob_rows(app).await;
    let _r = app
        .call("DELETE", &format!("/v1/spaces/{studio}"), None)
        .await
        .no_content();
    assert_eq!(blob_rows(app).await, before - 1);
}

#[tokio::test]
async fn blob_cleanup_keeps_logos() {
    let o = org().await;
    let app = &o.app;
    let org_logo = logo_blob(app, &app.token, "org", 32).await;
    let space_logo = logo_blob(app, &app.token, "space", 32).await;
    let loose = logo_blob(app, &app.token, "loose", 32).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "logo_dark_sha256": org_logo })),
    )
    .await;
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{}", o.lobby),
            Some(json!({ "logo_light_sha256": space_logo })),
        )
        .await
        .ok();
    sqlx::query("UPDATE bucket_blobs SET created_at = '2020-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::library::sweep_bucket_blobs_once(&app.state).await;
    let shas: Vec<(String,)> = sqlx::query_as("SELECT sha256 FROM bucket_blobs ORDER BY sha256")
        .fetch_all(&app.state.db)
        .await
        .unwrap();
    let mut want = vec![org_logo, space_logo];
    want.sort();
    assert_eq!(shas.into_iter().map(|(s,)| s).collect::<Vec<_>>(), want);
    assert!(!want.contains(&loose));
}

#[tokio::test]
async fn a_screen_in_one_space_wears_that_spaces_theme() {
    let app = App::new().await;
    let kids = app.space().await;
    let other = app.space().await;
    let (screen, token) = pair(&app, &kids, "Lobby", None).await;
    let theme = |token: String| {
        let app = &app;
        async move {
            let r = app
                .call_as(&token, "GET", "/v1/device/manifest", None)
                .await
                .ok();
            r.json()["theme"].as_str().unwrap().to_string()
        }
    };
    assert_eq!(theme(token.clone()).await, "gaff");

    let path = format!("/v1/spaces/{kids}");
    let r = app
        .call("PATCH", &path, Some(json!({ "theme": "neon" })))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "invalid_theme");

    let r = app
        .call("PATCH", &path, Some(json!({ "theme": "charcoal" })))
        .await
        .ok();
    assert_eq!(r.json()["theme"], "charcoal");
    assert_eq!(theme(token.clone()).await, "charcoal");

    // With two spaces, org applies. Same as logo.
    app.put_screen(&screen, &[&kids, &other]).await;
    assert_eq!(theme(token.clone()).await, "gaff");
    // The manifest still names each space's own theme, for the chooser.
    let m = app.get_as(&token, "/v1/device/manifest").await;
    let spaces = m["spaces"].as_array().unwrap();
    let of = |id: &str| spaces.iter().find(|s| s["id"] == id).unwrap().clone();
    assert_eq!(of(&kids)["theme"], "charcoal");
    assert!(of(&other).get("theme").is_none(), "no own theme");
    app.put_screen(&screen, &[&kids]).await;
    assert_eq!(theme(token.clone()).await, "charcoal");

    let r = app
        .call("PATCH", &path, Some(json!({ "theme": null })))
        .await;
    assert!(r.json().get("theme").is_none(), "{:?}", r.body);
    assert_eq!(theme(token).await, "gaff");
}

fn mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// The pin as a client computes it from the certificate it was shown.
fn spki_pin(der: &[u8]) -> String {
    use x509_parser::prelude::{FromDer, X509Certificate};
    let (_, cert) = X509Certificate::from_der(der).unwrap();
    sha256_hex(cert.public_key().raw)
}

#[tokio::test]
async fn the_tls_key_and_pin_survive_restarts_and_certificate_renewal() {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    use std::os::unix::fs::PermissionsExt;

    let app = App::new().await;
    let pin = app.public("GET", "/v1/info").await.ok().json()["tls_pin"]
        .as_str()
        .expect("tls_pin in /v1/info")
        .to_string();
    let dir = app._dir.path().join("tls");
    let (key_path, cert_path) = (dir.join("key.pem"), dir.join("cert.pem"));
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&key_path), 0o600);
    assert_eq!(mode(&cert_path), 0o644);
    let cert_pin = || spki_pin(&CertificateDer::from_pem_file(&cert_path).unwrap());
    assert_eq!(cert_pin(), pin);

    let key = std::fs::read_to_string(&key_path).unwrap();
    let first = std::fs::read(&cert_path).unwrap();
    let mut cfg = Config::defaults(app._dir.path().to_path_buf());
    let load = |cfg: &Config| screen_server::tls::load(cfg).map(|t| t.unwrap().pin);
    assert_eq!(load(&cfg).unwrap(), pin);
    assert_eq!(std::fs::read(&cert_path).unwrap(), first, "cert reused");

    // An expired and an unreadable certificate are both re-issued from the same key.
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.not_before = rcgen::date_time_ymd(2000, 1, 1);
    params.not_after = rcgen::date_time_ymd(2001, 1, 1);
    let expired = params
        .self_signed(&rcgen::KeyPair::from_pem(&key).unwrap())
        .unwrap()
        .pem();
    for broken in [expired.as_str(), "garbage"] {
        std::fs::write(&cert_path, broken).unwrap();
        assert_eq!(load(&cfg).unwrap(), pin);
        assert_ne!(std::fs::read_to_string(&cert_path).unwrap(), broken);
        assert_eq!(cert_pin(), pin);
    }
    assert_eq!(std::fs::read_to_string(&key_path).unwrap(), key);

    // An operator's own pair is used as is, and needs both halves.
    cfg.tls_cert_file = Some(cert_path.clone());
    assert!(load(&cfg).is_err());
    cfg.tls_key_file = Some(key_path.clone());
    assert_eq!(load(&cfg).unwrap(), pin);
    cfg.tls_cert_file = None;
    cfg.tls_key_file = None;

    for loose in [0o640, 0o604, 0o700] {
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(loose)).unwrap();
        let e = load(&cfg).unwrap_err().to_string();
        assert!(e.contains("chmod 600"), "{e}");
    }

    // A damaged key is never replaced, since that would change the pin.
    std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(&key_path, "garbage").unwrap();
    assert!(load(&cfg).is_err());
    assert_eq!(std::fs::read_to_string(&key_path).unwrap(), "garbage");
}

#[tokio::test]
async fn tls_is_off_when_set_off_or_on_a_unix_socket() {
    let off: fn(&mut Config) = |c| c.tls = false;
    let unix: fn(&mut Config) = |c| c.listen = Some("unix:/unused.sock".into());
    for tweak in [off, unix] {
        let app = App::with(tweak).await;
        let v = app.public("GET", "/v1/info").await.ok().json();
        assert!(v.get("tls_pin").is_none(), "{v}");
        assert!(!app._dir.path().join("tls").exists());
    }
}

/// Accepts exactly the server whose key matches the pin, as the apps do.
#[derive(Debug)]
struct PinVerifier(String, rustls::crypto::CryptoProvider);

impl rustls::client::danger::ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if spki_pin(end_entity) == self.0 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("pin mismatch".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.1.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.1.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.1.signature_verification_algorithms.supported_schemes()
    }
}

async fn tls_connect(
    addr: std::net::SocketAddr,
    pin: &str,
) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.clone().into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(PinVerifier(pin.into(), provider)))
        .with_no_client_auth();
    let tcp = tokio::net::TcpStream::connect(addr).await?;
    tokio_rustls::TlsConnector::from(std::sync::Arc::new(config))
        .connect(addr.ip().into(), tcp)
        .await
}

/// One HTTP/1.1 exchange; returns the status line and body.
async fn exchange(
    mut io: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    request: &str,
    body: &str,
) -> (String, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let text = format!(
        "{request} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    io.write_all(text.as_bytes()).await.unwrap();
    let mut out = vec![];
    io.read_to_end(&mut out).await.unwrap();
    let out = String::from_utf8(out).unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    let status = head.lines().next().unwrap().to_string();
    (status, serde_json::from_str(body).unwrap())
}

#[tokio::test]
async fn one_port_serves_pinned_tls_and_plain_http() {
    let app = App::new().await;
    let pin = app.state.tls.as_ref().unwrap().pin.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (state, router) = (app.state.clone(), app.router.clone());
    let server = tokio::spawn(async move {
        screen_server::tls::serve_tcp(listener, state.tls.as_ref(), router, async {
            let _ = stopped.await;
        })
        .await
    });

    // A connection that says nothing must not hold up the others.
    let silent = tokio::net::TcpStream::connect(addr).await.unwrap();

    let start = "POST /v1/auth/device_authorization";
    let tls = tls_connect(addr, &pin).await.unwrap();
    let (status, secure) = exchange(tls, start, r#"{"client_name":"tls"}"#).await;
    assert!(status.contains("200"), "{status}");
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (status, plain) = exchange(tcp, start, r#"{"client_name":"plain"}"#).await;
    assert!(status.contains("200"), "{status}");
    assert!(tls_connect(addr, &"0".repeat(64)).await.is_err());

    // The handlers saw the peer's address on both.
    for started in [secure, plain] {
        let code = started["user_code"].as_str().unwrap();
        let uri = format!("/v1/api-keys/claim/preview?user_code={code}");
        let v = app.call("GET", &uri, None).await.ok().json();
        assert_eq!(v["requester_ip"], "127.0.0.1", "{v}");
    }

    drop(silent);
    stop.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .expect("graceful shutdown")
        .unwrap()
        .unwrap();
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
}
