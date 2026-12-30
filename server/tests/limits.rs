//! Budgets, caps and quotas, including under concurrency.

mod common;
use common::*;

fn assert_quota(r: &Resp, what: &str, max: i64) {
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY, "{:?}", r.body);
    let v = r.json();
    assert_eq!(v["code"].as_str(), Some("quota_exceeded"), "{:?}", r.body);
    assert_eq!(v["params"]["what"].as_str(), Some(what), "{:?}", r.body);
    assert_eq!(v["params"]["max"].as_i64(), Some(max), "{:?}", r.body);
}

#[tokio::test]
async fn pairing_and_claims_are_bounded() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    // Wrong pairing codes per person.
    for _ in 0..8 {
        let _r = app
            .call_as(
                &la,
                "POST",
                "/v1/pairing/claim",
                Some(json!({ "code": "NOPE22", "name": "X", "space_ids": [o.lobby] })),
            )
            .await
            .not_found();
    }
    let r = app
        .call_as(
            &la,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": "NOPE22", "name": "X", "space_ids": [o.lobby] })),
        )
        .await;
    assert_eq!(
        (r.status, r.json()["code"].as_str()),
        (StatusCode::TOO_MANY_REQUESTS, Some("too_many_attempts"))
    );
    // Separate from key claims. Other people unaffected.
    let _r = app
        .call_as(
            &la,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": "BBBB-BBBB", "name": "X" })),
        )
        .await
        .not_found();
    let _r = app
        .call_as(
            &app.token,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": "NOPE22", "name": "X", "space_ids": [o.kitchen] })),
        )
        .await
        .not_found();
    // Unauthenticated starts can't fill the table.
    waiting_pairings(app, 5_000, None).await;
    let r = app
        .public("POST", "/v1/pairing")
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers["retry-after"], "5");
    assert_eq!(r.json()["params"]["retry_after_secs"], 5);
}

/// Inserts `n` unclaimed pairing codes asked for from `ip`.
async fn waiting_pairings(app: &App, n: i64, ip: Option<&str>) {
    sqlx::query("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < ?) INSERT INTO pairings (id, code, secret_hash, expires_at, created_at, requester_ip) SELECT 'w' || i, 'w' || i, '', '2999-01-01T00:00:00.000Z', '', ? FROM s")
        .bind(n)
        .bind(ip)
        .execute(&app.state.db)
        .await
        .unwrap();
}

async fn pairing_from(app: &App, ip: &str, body: &'static str) -> Resp {
    let headers = [("x-forwarded-for", ip)];
    app.send(
        "POST",
        "/v1/pairing",
        None,
        &headers,
        Body::from(body),
        false,
    )
    .await
}

#[tokio::test]
async fn a_source_may_hold_one_more_code_per_device_paired_there() {
    let app = App::with(|c| c.trust_forwarded_for = true).await;
    sqlx::query("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 20) INSERT INTO nodes (id, name, token_hash, created_at, last_ip) SELECT 'n' || i, 'n', 'h' || i, '', '192.0.2.1' FROM s")
        .execute(&app.state.db)
        .await
        .unwrap();
    waiting_pairings(&app, 119, Some("192.0.2.1")).await;
    let _r = pairing_from(&app, "192.0.2.1", "").await.created();
    let r = pairing_from(&app, "192.0.2.1", "")
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        r.json()["message"],
        "This address has too many pairing codes waiting. Finish pairing one, or try again in a few seconds."
    );
    let _r = pairing_from(&app, "192.0.2.2", "").await.created();
}

#[tokio::test]
async fn starts_are_budgeted_per_source_and_refill_by_the_second() {
    let app = App::with(|c| c.trust_forwarded_for = true).await;
    // A refused body still spends a start and leaves no code waiting.
    let mut admitted = 0;
    let refused = loop {
        let r = pairing_from(&app, "192.0.2.1", "x").await;
        if r.status != StatusCode::BAD_REQUEST || admitted > 500 {
            break r;
        }
        admitted += 1;
    };
    assert!((100..=150).contains(&admitted), "{admitted}");
    let r = refused.expect(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.json()["code"], "too_many_requests");
    assert_eq!(r.headers["retry-after"], "1");
    assert_eq!(r.json()["params"]["retry_after_secs"], 1);
    let _r = pairing_from(&app, "192.0.2.2", "").await.created();
}

#[tokio::test]
async fn guess_limit_holds_under_bursts_and_cannot_be_reset() {
    let o = org().await;
    let app = &o.app;
    let start = device_start(app).await;
    // 40 wrong. Budget passes. Rest refused.
    let calls = many(40, |_| {
        app.call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": "ZZZZ-ZZZZ", "name": "X" })),
        )
    });
    let results = futures_util::future::join_all(calls).await;
    let wrong = results
        .iter()
        .filter(|r| r.status == StatusCode::NOT_FOUND)
        .count();
    let limited = results
        .iter()
        .filter(|r| r.status == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!(
        (wrong, limited),
        (8, 32),
        "the budget is reserved before the lookup, so a burst cannot slip past it"
    );
    assert_eq!(
        app.call(
            "GET",
            "/v1/audit-log?action=api_key.claim_failed&limit=500",
            None
        )
        .await
        .json()
        .as_array()
        .unwrap()
        .len(),
        8
    );
    // Even the right code is now refused, and only for that person.
    let right = json!({ "user_code": start["user_code"], "name": "X" });
    let r = app
        .call_as(&o.le, "POST", "/v1/api-keys/claim", Some(right.clone()))
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.json()["code"], "too_many_attempts");
    assert!(r.json()["params"]["retry_after_secs"].as_u64().unwrap() > 0);
    app.call_as(&o.ke, "POST", "/v1/api-keys/claim", Some(right))
        .await
        .created();

    // Right answer doesn't refund. 7 wrong. 1 right. 8th wrong.
    let o2 = org().await;
    let app2 = &o2.app;
    let start2 = device_start(app2).await;
    for _ in 0..7 {
        assert_eq!(
            app2.call_as(
                &o2.le,
                "POST",
                "/v1/api-keys/claim",
                Some(json!({ "user_code": "ZZZZ-ZZZZ", "name": "X" }))
            )
            .await
            .status,
            StatusCode::NOT_FOUND
        );
    }
    let _r = app2
        .call_as(
            &o2.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start2["user_code"], "name": "Mine" })),
        )
        .await
        .created();
    let r = app2
        .call_as(
            &o2.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": "ZZZZ-ZZZZ", "name": "X" })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "the 8th wrong guess still counts"
    );
    let again = device_start(app2).await;
    let r = app2
        .call_as(
            &o2.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": again["user_code"], "name": "Late" })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "so the person is locked out, even for a right code"
    );
    // Previews draw on budget.
    let _r = app2
        .call_as(
            &o2.le,
            "GET",
            "/v1/api-keys/claim/preview?user_code=ZZZZ-ZZZZ",
            None,
        )
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn one_address_cannot_take_every_pending_code() {
    let app = App::with(|c| c.trust_forwarded_for = true).await;
    let from = |ip: &'static str| {
        let app = &app;
        async move {
            app.send(
                "POST",
                "/v1/auth/device_authorization",
                None,
                &[("x-forwarded-for", ip)],
                Body::empty(),
                false,
            )
            .await
        }
    };
    for _ in 0..100 {
        assert_eq!(from("203.0.113.9").await.status, StatusCode::OK);
    }
    assert_eq!(
        from("203.0.113.9").await.status,
        StatusCode::TOO_MANY_REQUESTS,
        "that address has its share"
    );
    assert_eq!(
        from("198.51.100.7").await.status,
        StatusCode::OK,
        "and someone else still gets a code"
    );
    // Only last hop believed. Client can't invent earlier address.
    assert_eq!(
        from("1.2.3.4, 203.0.113.9").await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    // Approver shown address.
    let start = app
        .send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &[("x-forwarded-for", "192.0.2.55")],
            Body::empty(),
            false,
        )
        .await
        .json();
    let r = app
        .call(
            "GET",
            &format!(
                "/v1/api-keys/claim/preview?user_code={}",
                start["user_code"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(r.json()["requester_ip"], "192.0.2.55");
    // Without setting, header ignored.
    let plain = App::new().await;
    let r = plain
        .send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &[
                ("x-forwarded-for", "192.0.2.55"),
                ("x-forwarded-proto", "javascript"),
                ("host", "evil.example\"><b>"),
            ],
            Body::empty(),
            false,
        )
        .await
        .json();
    let r2 = plain
        .call(
            "GET",
            &format!(
                "/v1/api-keys/claim/preview?user_code={}",
                r["user_code"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert!(r2.json()["requester_ip"].is_null());
    assert!(
        r["verification_uri"]
            .as_str()
            .unwrap()
            .starts_with("http://evil.example"),
        "{}",
        r["verification_uri"]
    );
    assert!(!r["verification_uri"]
        .as_str()
        .unwrap()
        .contains(['<', '>', '"']));
}

#[tokio::test]
async fn stuck_sockets_are_dropped_cleanly_and_the_user_cap_is_atomic() {
    let app = App::new().await;
    let hub = &app.state.hub;
    // Node stops reading. Dropped. Reconnect not offline.
    let (old, _held) = hub.register_node("n1");
    for i in 0..1100 {
        if !hub.send_node("n1", &json!({ "type": "x", "i": i })) {
            break;
        }
    }
    assert!(!hub.is_online("n1"), "the stuck connection was removed");
    let (_new, _rx) = hub.register_node("n1");
    assert!(
        !hub.unregister_node("n1", old),
        "the old socket's cleanup does not report the new connection offline"
    );
    assert!(hub.is_online("n1"));

    // Closing subject removes sockets. Full queues okay.
    let principal = screen_server::auth::authenticate(&app.state, &app.token)
        .await
        .unwrap();
    let (_c, _held_user) = hub.register_user(principal.clone());
    for i in 0..1100 {
        hub.broadcast_all(&json!({ "type": "x", "i": i }));
    }
    assert_eq!(
        hub.user_sockets(&principal.subject),
        0,
        "a user socket that stopped reading was dropped"
    );
    let (_c2, mut rx) = hub.register_user(principal.clone());
    assert_eq!(hub.user_sockets(&principal.subject), 1);
    hub.close_subject(&principal.subject);
    assert_eq!(hub.user_sockets(&principal.subject), 0);
    assert!(matches!(rx.recv().await, Some(Out::Close)));
    // The stuck socket gets exactly its queue; everyone else is unaffected.
    {
        let principal = screen_server::auth::authenticate(&app.state, &app.token)
            .await
            .unwrap();
        let (_conn, mut rx) = app.state.hub.register_user(principal.clone());
        let (_conn2, mut healthy) = app.state.hub.register_user(principal);
        for i in 0..1100 {
            app.state
                .hub
                .broadcast_all(&json!({ "type": "node_updated", "node_id": i }));
            // Healthy socket keeps up.
            while let Ok(Out::Msg(_)) = healthy.try_recv() {}
        }
        let mut got = 0;
        while let Some(Out::Msg(_)) = rx.recv().await {
            got += 1;
        }
        assert_eq!(
            got, 1024,
            "the stuck socket got its queue's worth, then its sender was dropped"
        );
        app.state
            .hub
            .broadcast_all(&json!({ "type": "node_updated" }));
        assert!(
            matches!(healthy.try_recv(), Ok(Out::Msg(_))),
            "everyone else is unaffected"
        );
    }
    // The cap holds in a burst.
    {
        let app = App::new().await;
        let principal = screen_server::auth::authenticate(&app.state, &app.token)
            .await
            .unwrap();
        let handles: Vec<_> = (0..40)
            .map(|_| app.state.hub.try_register_user(principal.clone(), 20))
            .collect();
        assert_eq!(handles.iter().filter(|h| h.is_some()).count(), 20);
        assert_eq!(app.state.hub.user_sockets(&principal.subject), 20);
    }
}

#[tokio::test]
async fn source_caps_hold_in_a_burst_and_count_ipv6_by_64() {
    // Caps locked. Burst can't all pass.
    let app = App::with(|c| c.trust_forwarded_for = true).await;
    let start = |ip: &'static str| {
        let app = &app;
        async move {
            app.send(
                "POST",
                "/v1/auth/device_authorization",
                None,
                &[("x-forwarded-for", ip)],
                Body::empty(),
                false,
            )
            .await
        }
    };
    let results = futures_util::future::join_all(many(150, |_| start("203.0.113.9"))).await;
    assert_eq!(
        results
            .iter()
            .filter(|r| r.status == StatusCode::OK)
            .count(),
        100,
        "one address, a hundred codes, even in a burst"
    );
    // IPv6 by /64. Same prefix no help.
    for i in 0..100 {
        assert_eq!(
            app.send(
                "POST",
                "/v1/auth/device_authorization",
                None,
                &[("x-forwarded-for", &format!("2001:db8:1:2::{i:x}"))],
                Body::empty(),
                false
            )
            .await
            .status,
            StatusCode::OK
        );
    }
    assert_eq!(
        app.send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &[("x-forwarded-for", "2001:db8:1:2:ffff::1")],
            Body::empty(),
            false
        )
        .await
        .status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        app.send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &[("x-forwarded-for", "2001:db8:1:3::1")],
            Body::empty(),
            false
        )
        .await
        .status,
        StatusCode::OK,
        "a different /64 is a different source"
    );
    // Last header line. Last element. Client entries first.
    let r = app
        .send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &[
                ("x-forwarded-for", "6.6.6.6"),
                ("x-forwarded-for", "198.51.100.77"),
            ],
            Body::empty(),
            false,
        )
        .await
        .json();
    let seen = app
        .call(
            "GET",
            &format!(
                "/v1/api-keys/claim/preview?user_code={}",
                r["user_code"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(seen.json()["requester_ip"], "198.51.100.77");
    // Same for pairing.
    let pairing = |ip: &'static str| {
        let app = &app;
        async move {
            app.send(
                "POST",
                "/v1/pairing",
                None,
                &[("x-forwarded-for", ip)],
                Body::empty(),
                false,
            )
            .await
        }
    };
    let results = futures_util::future::join_all(many(150, |_| pairing("192.0.2.200"))).await;
    assert_eq!(
        results
            .iter()
            .filter(|r| r.status == StatusCode::CREATED)
            .count(),
        100
    );
}

#[tokio::test]
async fn a_person_s_key_cap_holds_under_concurrency_and_parallel_approvals() {
    let o = org().await;
    let app = &o.app;
    // 60 creates. One person. Cap.
    let results = futures_util::future::join_all(many(60, |i| {
        app.call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": format!("k{i}") })),
        )
    }))
    .await;
    assert_eq!(
        results
            .iter()
            .filter(|r| r.status == StatusCode::CREATED)
            .count(),
        25
    );
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/api-keys", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        25
    );
    // Each refusal says why, and others are unaffected.
    for r in results.iter().filter(|r| r.status != StatusCode::CREATED) {
        assert_eq!(
            (r.status, r.json()["code"].as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, Some("too_many_keys"))
        );
    }
    app.call_as(
        &o.ke,
        "POST",
        "/v1/api-keys",
        Some(json!({ "name": "mine" })),
    )
    .await
    .created();
    // Collection. Parallel approvals can't exceed cap.
    let o = org().await;
    let app = &o.app;
    let mut starts = vec![];
    for _ in 0..30 {
        starts.push(device_start(app).await);
    }
    for (i, st) in starts.iter().enumerate() {
        let r = app
            .call_as(
                &o.le,
                "POST",
                "/v1/api-keys/claim",
                Some(json!({ "user_code": st["user_code"], "name": format!("d{i}") })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{i}: {:?}", r.body);
    }
    let polls = futures_util::future::join_all(
        starts
            .iter()
            .map(|st| device_poll(app, st["device_code"].as_str().unwrap(), true)),
    )
    .await;
    let ok = polls.iter().filter(|r| r.status == StatusCode::OK).count();
    let denied = polls
        .iter()
        .filter(|r| r.json()["error"] == "access_denied")
        .count();
    assert_eq!(
        (ok, denied),
        (25, 5),
        "collection enforces the cap the approval could not"
    );
}

// A second connection taken inside a write transaction starves the pool under load.
#[tokio::test]
async fn keys_and_the_audit_log_need_only_one_database_connection() {
    let o = org().await;
    let app = &o.app;
    let start = device_start(app).await;
    let mut held = vec![];
    for _ in 1..app.state.db.options().get_max_connections() {
        held.push(app.state.db.acquire().await.unwrap());
    }
    let work = async {
        app.call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "one" })),
        )
        .await
        .created();
        app.call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start["user_code"], "name": "two" })),
        )
        .await
        .created();
        app.call("GET", "/v1/audit-log", None).await.ok();
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), work)
        .await
        .expect("a request waited for a second connection");
}

#[tokio::test]
async fn previews_have_their_own_budget_and_are_audited_once() {
    let o = org().await;
    let app = &o.app;
    let start = device_start(app).await;
    let uri = format!(
        "/v1/api-keys/claim/preview?user_code={}",
        start["user_code"].as_str().unwrap()
    );
    // A burst audits once; all 30 previews of the budget still answer.
    for r in
        futures_util::future::join_all(many(8, |_| app.call_as(&o.le, "GET", &uri, None))).await
    {
        assert_eq!(r.status, StatusCode::OK);
    }
    for _ in 8..30 {
        assert_eq!(
            app.call_as(&o.le, "GET", &uri, None).await.status,
            StatusCode::OK
        );
    }
    assert_eq!(
        app.call_as(&o.le, "GET", &uri, None).await.status,
        StatusCode::TOO_MANY_REQUESTS,
        "looking at a code is not free"
    );
    assert_eq!(
        app.call("GET", "/v1/audit-log?action=api_key.previewed", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        1,
        "one audit row per code, however often it is previewed"
    );
    // Other person unaffected. Right code. Guess budget.
    assert_eq!(
        app.call_as(&o.ke, "GET", &uri, None).await.status,
        StatusCode::OK
    );
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": "ZZZZ-ZZZZ", "name": "x" })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "guesses are counted separately"
    );
}

#[tokio::test]
async fn a_device_cannot_bloat_the_database_over_http() {
    let app = App::new().await;
    let g = app.space().await;
    let (_node, token) = pair_node(&app, &g, "Mini").await;
    let out = |i: usize| json!({ "key": format!("o{i}"), "kind": "display", "name": format!("Out {i}"), "role": "program" });
    let many_outputs: Vec<Value> = (0..65).map(out).collect();
    let r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/outputs",
            Some(json!(many_outputs)),
        )
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("too_many_outputs"))
    );
    let mut long = out(1);
    long["name"] = json!("x".repeat(300));
    let r = app
        .call_as(&token, "PUT", "/v1/device/outputs", Some(json!([long])))
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("field_too_long")),
        "the body limit catches long names"
    );
    let fine: Vec<Value> = (0..64).map(out).collect();
    assert_eq!(
        app.call_as(&token, "PUT", "/v1/device/outputs", Some(json!(fine)))
            .await
            .status,
        StatusCode::OK
    );
    // Device can own only so many screens.
    app.call(
        "PATCH",
        &format!("/v1/nodes/{_node}"),
        Some(json!({ "max_screens": 64 })),
    )
    .await
    .ok();
    for i in 0..64 {
        app.state.budgets.clear(); // Write budget has own test.
        let r = app
            .call_as(
                &token,
                "POST",
                "/v1/device/screens",
                Some(json!({ "output_key": format!("o{i}"), "name": format!("S{i}") })),
            )
            .await;
        assert_eq!(r.status, StatusCode::CREATED, "{i}: {:?}", r.body);
    }
    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "o0", "name": "one more" })),
        )
        .await;
    assert_eq!(r.json()["reason"], "screen_limit", "{:?}", r.body);
}

#[tokio::test]
async fn writes_are_budgeted_per_principal_and_reads_are_not() {
    let app = App::new().await;
    let g = app.space().await;
    let (_node, token) = pair_node(&app, &g, "Mini").await;
    let mut limited = None;
    for i in 0..40 {
        let r = app
            .call_as(&token, "PUT", "/v1/device/outputs", Some(json!([])))
            .await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(i);
            assert_eq!(r.json()["code"], "rate_limited");
            break;
        }
    }
    assert!(
        matches!(limited, Some(n) if (15..=30).contains(&n)),
        "a device gets a burst of about 20 writes, got {limited:?}"
    );
    for _ in 0..60 {
        assert_eq!(
            app.call_as(&token, "GET", "/v1/device/node", None)
                .await
                .status,
            StatusCode::OK,
            "reads are not budgeted"
        );
    }
}

#[tokio::test]
async fn a_persons_keys_and_sessions_share_one_socket_cap() {
    let o = org_with(|c| c.max_user_sockets = 4).await;
    let app = &o.app;
    let mut keys = vec![];
    for i in 0..3 {
        let r = app
            .call_as(
                &o.le,
                "POST",
                "/v1/api-keys",
                Some(json!({ "name": format!("k{i}"), "role": "operator" })),
            )
            .await
            .created();
        keys.push(r.json()["token"].as_str().unwrap().to_string());
    }
    let person = screen_server::auth::authenticate(&app.state, &o.le)
        .await
        .unwrap();
    let mut key_principals = vec![];
    for token in &keys {
        key_principals.push(
            screen_server::auth::authenticate(&app.state, token)
                .await
                .unwrap(),
        );
    }
    // OIDC `sub`. `api_keys.created_by`. Key owner.
    assert!(person.owner.is_none());
    assert!(key_principals
        .iter()
        .all(|k| k.owner.as_deref() == Some(person.subject.as_str())));
    assert!(key_principals
        .iter()
        .all(|k| k.subject.starts_with("apikey:")));

    let cap = app.state.cfg.max_user_sockets;
    let mut held = vec![];
    for p in std::iter::once(person.clone()).chain(key_principals.iter().cloned()) {
        let socket = app.state.hub.try_register_user(p, cap);
        assert!(
            socket.is_some(),
            "each credential opens one socket up to the shared cap"
        );
        held.push(socket.unwrap());
    }
    assert_eq!(
        app.state.hub.user_sockets(&person.subject),
        cap,
        "the keys' sockets count towards the person"
    );

    // Cap. Everyone refused. Route 429 `too_many_sockets`.
    for p in std::iter::once(&person).chain(key_principals.iter()) {
        assert!(app.state.hub.try_register_user(p.clone(), cap).is_none());
    }

    // Other person. Own cap. Release one. One key back.
    let other = screen_server::auth::authenticate(&app.state, &o.ke)
        .await
        .unwrap();
    let other_socket = app
        .state
        .hub
        .try_register_user(other.clone(), cap)
        .expect("another person is unaffected");
    assert_eq!(app.state.hub.user_sockets(&other.subject), 1);
    app.state.hub.unregister_user(other_socket.0);
    app.state.hub.unregister_user(held.pop().unwrap().0);
    assert!(app
        .state
        .hub
        .try_register_user(key_principals[2].clone(), cap)
        .is_some());
}

#[tokio::test]
async fn device_assignments_are_bounded_and_screens_are_counted_for_life() {
    let app = App::new().await;
    let g = app.space().await;
    let (_node, token) = pair_node(&app, &g, "Mini").await;
    let out = |i: usize| json!({ "key": format!("o{i}"), "kind": "display", "name": format!("Out {i}"), "role": "program" });
    let outs: Vec<Value> = (0..64).map(out).collect();
    assert_eq!(
        app.call_as(&token, "PUT", "/v1/device/outputs", Some(json!(outs)))
            .await
            .status,
        StatusCode::OK
    );
    let base = app
        .call_as(&token, "GET", "/v1/device/assignments", None)
        .await
        .json()["version"]
        .as_i64()
        .unwrap();
    let off = |i: usize| json!({ "output_key": format!("o{i}"), "job": "off" });
    // Too many. Over-long. Off no output.
    let many: Vec<Value> = (0..65).map(off).collect();
    let r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/assignments",
            Some(json!({ "base_version": base, "assignments": many })),
        )
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("too_many_items")),
        "{:?}",
        r.body
    );
    let r = app.call_as(&token, "PUT", "/v1/device/assignments", Some(json!({ "base_version": base, "assignments": [{ "output_key": "x".repeat(300), "job": "off" }] }))).await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("assignment_too_long")
        ),
        "{:?}",
        r.body
    );
    let r = app.call_as(&token, "PUT", "/v1/device/assignments", Some(json!({ "base_version": base, "assignments": [{ "output_key": "o1", "job": "off", "settings": { "format": "y".repeat(300) } }] }))).await;
    assert!(
        matches!(
            r.json()["reason"].as_str(),
            Some("field_too_long" | "assignment_too_long")
        ),
        "{:?}",
        r.body
    );

    // 64 screens for life. Release doesn't free.
    app.call(
        "PATCH",
        &format!("/v1/nodes/{_node}"),
        Some(json!({ "max_screens": 64 })),
    )
    .await
    .ok();
    let mut made = 0;
    for i in 0..70 {
        app.state.budgets.clear(); // Write budget has own test.
        let r = app
            .call_as(
                &token,
                "POST",
                "/v1/device/screens",
                Some(json!({ "output_key": format!("o{}", i % 64), "name": format!("S{i}") })),
            )
            .await;
        if r.status == StatusCode::CREATED {
            made += 1;
            let v = app
                .call_as(&token, "GET", "/v1/device/assignments", None)
                .await
                .json()["version"]
                .as_i64()
                .unwrap();
            let r = app
                .call_as(
                    &token,
                    "PUT",
                    "/v1/device/assignments",
                    Some(json!({ "base_version": v, "assignments": [off(i % 64)] })),
                )
                .await;
            assert_eq!(r.status, StatusCode::OK, "{i}: {:?}", r.body);
        } else {
            assert_eq!(r.status, StatusCode::CONFLICT, "{i}: {:?}", r.body);
            assert_eq!(r.json()["reason"], "screen_limit", "{i}: {:?}", r.body);
            break;
        }
    }
    assert_eq!(made, 64, "release-and-recreate does not get round the cap");
}

#[tokio::test]
async fn key_operations_are_rate_limited_and_the_cap_ignores_expired_keys() {
    let o = org().await;
    let app = &o.app;
    // 60 create/revoke per 15 minutes. Then 429. No unlimited audit.
    let mut ops = 0;
    loop {
        let r = app
            .call_as(
                &o.lo,
                "POST",
                "/v1/api-keys",
                Some(json!({ "name": "x", "role": "operator" })),
            )
            .await;
        if r.status != StatusCode::CREATED {
            assert_eq!(
                (r.status, r.json()["code"].as_str()),
                (StatusCode::TOO_MANY_REQUESTS, Some("too_many_attempts")),
                "{:?}",
                r.body
            );
            break;
        }
        ops += 1;
        let id = r.json()["key"]["id"].as_str().unwrap().to_string();
        ops += 1;
        if app
            .call_as(&o.lo, "DELETE", &format!("/v1/api-keys/{id}"), None)
            .await
            .status
            != StatusCode::NO_CONTENT
        {
            break;
        }
        assert!(ops <= 200, "no limit hit");
    }
    assert_eq!(ops, 60);
    // Expired keys don't use up key cap.
    for i in 0..25 {
        assert_eq!(
            app.call_as(
                &o.ke,
                "POST",
                "/v1/api-keys",
                Some(json!({ "name": format!("k{i}") }))
            )
            .await
            .status,
            StatusCode::CREATED
        );
    }
    assert_eq!(
        app.call_as(
            &o.ke,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "26th" }))
        )
        .await
        .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    sqlx::query("UPDATE api_keys SET expires_at = '2001-01-01T00:00:00.000Z' WHERE created_by = 'u-kitchen'").execute(&app.state.db).await.unwrap();
    assert_eq!(
        app.call_as(
            &o.ke,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "fresh" }))
        )
        .await
        .status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn ipv4_clients_on_a_dual_stack_bind_are_not_one_source() {
    let app = App::with(|c| c.trust_forwarded_for = true).await;
    let from = |ip: String| {
        let app = &app;
        async move {
            app.send(
                "POST",
                "/v1/auth/device_authorization",
                None,
                &[("x-forwarded-for", ip.as_str())],
                Body::empty(),
                false,
            )
            .await
            .status
        }
    };
    // Fourteen IPv4. IPv4-mapped IPv6. Own source.
    for i in 1..=14 {
        assert_eq!(
            from(format!("::ffff:203.0.113.{i}")).await,
            StatusCode::OK,
            "{i}"
        );
    }
    // Two spellings. One address.
    for _ in 0..100 {
        assert_eq!(from("198.51.100.1".into()).await, StatusCode::OK);
    }
    assert_eq!(
        from("::ffff:198.51.100.1".into()).await,
        StatusCode::TOO_MANY_REQUESTS
    );
}

#[tokio::test]
async fn many_keys_share_their_makers_write_budget_and_repeated_keys_are_refused() {
    let o = org().await;
    let app = &o.app;
    let mut keys = vec![];
    for i in 0..3 {
        let r = app
            .call_as(
                &o.le,
                "POST",
                "/v1/api-keys",
                Some(json!({ "name": format!("k{i}"), "role": "editor" })),
            )
            .await
            .created();
        keys.push(r.json()["token"].as_str().unwrap().to_string());
    }
    app.state.budgets.clear();
    // Limiter direct. Refill 40/second. Slow requests can't trigger.
    let mut principals = vec![];
    for key in &keys {
        principals.push(
            screen_server::auth::authenticate(&app.state, key)
                .await
                .unwrap(),
        );
    }
    let mut ok = 0;
    for n in 0..600 {
        if screen_server::limits::admit_write(&app.state, &principals[n % 3]).is_err() {
            break;
        }
        ok += 1;
    }
    assert!(
        (190..=260).contains(&ok),
        "three keys from one person get about one allowance (200 burst), not three: {ok}"
    );
    app.state.budgets.clear();
    let r = app
        .send(
            "POST",
            "/v1/api-keys",
            Some(&o.le),
            &[("content-type", "application/json")],
            Body::from(r#"{"name":"d","role":"operator","role":"editor"}"#),
            true,
        )
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("duplicate_field")),
        "{:?}",
        r.body
    );
}

#[tokio::test]
async fn heavy_requests_are_capped_per_principal() {
    let app = App::new().await;
    app.state.heavy.add_permits(3); // Test independent of core count.
    let principal = |subject: &str, owner: Option<&str>| screen_server::auth::Principal {
        kind: if owner.is_some() {
            screen_server::auth::Kind::ApiKey
        } else {
            screen_server::auth::Kind::User
        },
        subject: subject.into(),
        display_name: None,
        email: None,
        org_role: None,
        memberships: vec![],
        node_id: None,
        monitor: false,
        monitor_metrics: false,
        token_exp: None,
        token_iat: None,
        owner: owner.map(str::to_string),
        guest_screen_id: None,
        service: false,
        acting_pairer: false,
    };
    let alice = principal("alice", None);
    let held = screen_server::limits::heavy(&app.state, &alice)
        .await
        .unwrap();
    let busy = screen_server::limits::heavy(&app.state, &alice)
        .await
        .err()
        .unwrap();
    assert_eq!(
        (busy.status, busy.code, busy.reason),
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            Some("per_principal_limit")
        )
    );
    // Other person admitted. Alice holds permit.
    let other = screen_server::limits::heavy(&app.state, &principal("bob", None))
        .await
        .unwrap();
    drop(held);
    let again = screen_server::limits::heavy(&app.state, &alice)
        .await
        .unwrap();
    drop(again);
    drop(other);
    assert!(app.state.heavy_active.lock().is_empty());
}

#[tokio::test]
async fn space_quotas_are_per_space_and_org_admins_keep_the_global_backstop() {
    let o = org_with(|c| {
        c.max_playlists_per_space = 1;
        c.max_playlist_folders_per_space = 1;
        c.max_schedule_entries_per_space = 1;
    })
    .await;
    let app = &o.app;

    let _lobby = playlist_as(app, &o.le, &o.lobby, "Lobby one").await;
    assert_quota(
        &app.call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Lobby two", "items": [] })),
        )
        .await,
        "playlists",
        1,
    );
    let _kitchen = playlist_as(app, &o.ke, &o.kitchen, "Kitchen one").await;
    // Org admin. No space cap. Global only.
    let _r = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Admin one", "items": [] })),
        )
        .await
        .created();

    let folder = |space: &str, name: &str| json!({ "space_id": space, "name": name });
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlist-folders",
            Some(folder(&o.lobby, "Lobby folder")),
        )
        .await
        .created();
    assert_quota(
        &app.call_as(
            &o.le,
            "POST",
            "/v1/playlist-folders",
            Some(folder(&o.lobby, "Lobby folder two")),
        )
        .await,
        "playlist folders",
        1,
    );
    let _r = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/playlist-folders",
            Some(folder(&o.kitchen, "Kitchen folder")),
        )
        .await
        .created();
    let _r = app
        .call(
            "POST",
            "/v1/playlist-folders",
            Some(folder(&o.lobby, "Admin folder")),
        )
        .await
        .created();

    let (front, _) = pair_into(app, "Front", json!([o.lobby])).await;
    let (back, _) = pair_into(app, "Back", json!([o.kitchen])).await;
    let weekly = |screen: &str| json!({ "screen_ids": [screen], "kind": "weekly", "days": [1], "start_time": "10:00", "end_time": "11:00" });
    let _r = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(weekly(&front)))
        .await
        .created();
    assert_quota(
        &app.call_as(&o.le, "POST", "/v1/schedule", Some(weekly(&front)))
            .await,
        "schedule entries",
        1,
    );
    let _r = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(weekly(&back)))
        .await
        .created();
    let mut later = weekly(&front);
    later["start_time"] = json!("12:00");
    later["end_time"] = json!("13:00");
    let _r = app
        .call("POST", "/v1/schedule", Some(later))
        .await
        .created();
}

#[tokio::test]
async fn media_quota_is_per_person() {
    let o = org_with(|c| c.max_media_per_person = 1).await;
    let app = &o.app;
    let lobby_folder = app.folder(&o.lobby).await;
    let kitchen_folder = app.folder(&o.kitchen).await;
    let _r = file_as(app, &o.le, &lobby_folder, "lobby.png", b"lobby")
        .await
        .created();
    assert_quota(
        &file_as(app, &o.le, &lobby_folder, "lobby2.png", b"lobby2").await,
        "media files",
        1,
    );
    let _r = file_as(app, &o.ke, &kitchen_folder, "kitchen.png", b"kitchen")
        .await
        .created();
}

async fn claim_single_as(app: &App, token: &str, name: &str, space: &str) -> Resp {
    let start = app.public("POST", "/v1/pairing").await.json();
    app.call_as(
        token,
        "POST",
        "/v1/pairing/claim",
        Some(json!({ "code": start["code"], "name": name, "space_ids": [space] })),
    )
    .await
}

#[tokio::test]
async fn pairing_claims_are_capped_per_person() {
    let o = org_with(|c| c.max_nodes_per_person = 1).await;
    let app = &o.app;
    let _r = claim_single_as(app, &app.token, "Admin screen", &o.lobby)
        .await
        .created();
    assert_quota(
        &claim_single_as(app, &app.token, "Admin screen two", &o.lobby).await,
        "devices",
        1,
    );
    let la = space_admin(&o).await;
    // Others can pair. Claimed node records claimer.
    let _r = claim_single_as(app, &la, "Lobby screen", &o.lobby)
        .await
        .created();
    let _r = claim_single_as(
        app,
        &o.idp.token("u-ka", &["admins"]),
        "Kitchen screen",
        &o.kitchen,
    )
    .await
    .created();
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM nodes WHERE created_by IS NOT NULL")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 3, "the refused claim made no node");
}

#[tokio::test]
async fn one_person_s_key_rows_stay_bounded_and_long_expired_keys_are_not_listed() {
    let o = org().await;
    let app = &o.app;
    sqlx::raw_sql(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < 150)
         INSERT INTO api_keys (id, name, token_hash, role, space_ids, created_by, created_at, expires_at)
         SELECT 'old-' || x, 'old', 'hash-' || x, 'editor', NULL, 'u-lobby',
                '2026-01-01T00:00:00.000Z', printf('2026-02-%02dT00:00:00.000Z', 1 + x % 28) FROM n",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let recent = (chrono::Utc::now() - chrono::Duration::hours(1))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE api_keys SET expires_at = ? WHERE id = 'old-1'")
        .bind(&recent)
        .execute(&app.state.db)
        .await
        .unwrap();
    make_key(app, &o.le, json!({ "name": "deck", "role": "editor" })).await;
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE created_by = 'u-lobby'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(rows, 100, "the oldest expired keys made room");
    let kept: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM api_keys WHERE id = 'old-1')")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(kept, "the most recently expired stay");

    // The list leaves out keys that expired more than a day ago, unless asked.
    let listed = app.get_as(&o.le, "/v1/api-keys").await;
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{names:?}");
    let all = app.get_as(&o.le, "/v1/api-keys?include_expired=true").await;
    assert_eq!(all.as_array().unwrap().len(), 100);
    // An org admin sees everyone's, bounded the same way.
    let admin = app.get("/v1/api-keys").await;
    assert_eq!(admin.as_array().unwrap().len(), 2);
}
