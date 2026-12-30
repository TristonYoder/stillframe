//! The test server, fake storage and helpers shared by the test files.
// Each test binary uses its own part of this module.
#![allow(dead_code, unused_imports)]

pub use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
pub use http_body_util::BodyExt;
pub use screen_server::library::{reconcile_bucket_once, Reconciled};
pub use screen_server::util::sha256_hex;
pub use screen_server::{
    build_state,
    config::{Config, DefaultStorage},
    hub::Out,
    router,
    storage::S3Settings,
    AppState,
};
pub use serde_json::{json, Value};
pub use sha2::{Digest, Sha256};
pub use tower::ServiceExt;

pub type S3Store = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>;

pub fn default_storage(endpoint: &str) -> DefaultStorage {
    DefaultStorage {
        s3: S3Settings {
            endpoint: Some(endpoint.to_string()),
            region: "auto".into(),
            bucket: "media".into(),
            prefix: "signage".into(),
            path_style: true,
            access_key_id: "AKID".into(),
            cdn_base_url: None,
            part_size_mib: None,
        },
        secret: "SECRET".into(),
    }
}

/// What today's apps send.
pub const CURRENT_APP: &[(&str, &str)] = &[("x-stillframe-supports", "ndi")];

pub struct App {
    pub router: Router,
    pub token: String,
    pub state: AppState,
    pub folders: std::sync::Mutex<std::collections::HashMap<String, String>>,
    pub files: std::sync::atomic::AtomicUsize,
    /// The fake S3 behind default storage.
    pub endpoint: String,
    pub store: S3Store,
    pub _dir: tempfile::TempDir,
}

pub struct Resp {
    pub status: StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: bytes::Bytes,
}

impl Resp {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("not json: {:?}", self.body))
    }

    #[track_caller]
    pub fn expect(self, status: StatusCode) -> Self {
        assert_eq!(self.status, status, "{:?}", self.body);
        self
    }

    #[track_caller]
    pub fn ok(self) -> Self {
        self.expect(StatusCode::OK)
    }

    #[track_caller]
    pub fn created(self) -> Self {
        self.expect(StatusCode::CREATED)
    }

    #[track_caller]
    pub fn no_content(self) -> Self {
        self.expect(StatusCode::NO_CONTENT)
    }

    #[track_caller]
    pub fn found(self) -> Self {
        self.expect(StatusCode::FOUND)
    }

    #[track_caller]
    pub fn bad_request(self) -> Self {
        self.expect(StatusCode::BAD_REQUEST)
    }

    #[track_caller]
    pub fn unauthorized(self) -> Self {
        self.expect(StatusCode::UNAUTHORIZED)
    }

    #[track_caller]
    pub fn forbidden(self) -> Self {
        self.expect(StatusCode::FORBIDDEN)
    }

    #[track_caller]
    pub fn not_found(self) -> Self {
        self.expect(StatusCode::NOT_FOUND)
    }

    #[track_caller]
    pub fn conflict(self) -> Self {
        self.expect(StatusCode::CONFLICT)
    }

    #[track_caller]
    pub fn unprocessable_or_bad_request(self) -> Self {
        assert!(
            self.status == StatusCode::UNPROCESSABLE_ENTITY
                || self.status == StatusCode::BAD_REQUEST,
            "{:?}",
            self.body
        );
        self
    }

    #[track_caller]
    pub fn unprocessable(self) -> Self {
        self.expect(StatusCode::UNPROCESSABLE_ENTITY)
    }

    #[track_caller]
    pub fn forbidden_or_not_found(self) -> Self {
        assert!(
            self.status == StatusCode::FORBIDDEN || self.status == StatusCode::NOT_FOUND,
            "{:?}",
            self.body
        );
        self
    }

    /// The `id` of the returned object.
    #[track_caller]
    pub fn id(&self) -> String {
        self.json()["id"].as_str().unwrap().to_string()
    }

    pub fn error_code(&self) -> String {
        self.json()["code"].as_str().unwrap_or_default().to_string()
    }
}

impl App {
    pub async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// Server with fresh fake S3 storage, unless `tweak` changes it.
    pub async fn with(tweak: impl FnOnce(&mut Config)) -> Self {
        let (endpoint, store) = fake_s3().await;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config::defaults(dir.path().to_path_buf());
        cfg.bonjour = false;
        cfg.default_storage = Some(default_storage(&endpoint));
        tweak(&mut cfg);
        let state = build_state(cfg).await.unwrap();
        let token = state.bootstrap.clone().unwrap();
        Self {
            router: router(state.clone()),
            token,
            state,
            folders: Default::default(),
            files: Default::default(),
            endpoint,
            store,
            _dir: dir,
        }
    }

    /// A server with no default storage.
    pub async fn bare() -> Self {
        Self::with(|c| c.default_storage = None).await
    }

    /// Stops and restarts the server on same data directory with this default storage.
    pub async fn restart(self, storage: DefaultStorage) -> Self {
        let Self {
            router: old,
            token,
            state,
            folders,
            files,
            endpoint,
            store,
            _dir,
        } = self;
        drop(old);
        state.db.close().await;
        drop(state);
        let mut cfg = Config::defaults(_dir.path().to_path_buf());
        cfg.bonjour = false;
        cfg.default_storage = Some(storage);
        let state = build_state(cfg).await.unwrap();
        Self {
            router: router(state.clone()),
            token,
            state,
            folders,
            files,
            endpoint,
            store,
            _dir,
        }
    }

    /// Bytes behind `GET /v1/blobs/{sha}` after redirect. `None` if blob unknown.
    pub async fn blob(&self, sha: &str) -> Option<Vec<u8>> {
        let r = self.call("GET", &format!("/v1/blobs/{sha}"), None).await;
        if r.status == StatusCode::NOT_FOUND {
            return None;
        }
        let r = r.found();
        let url = r.headers[header::LOCATION].to_str().unwrap();
        let resp = reqwest::get(url).await.unwrap();
        assert!(resp.status().is_success(), "{url}: {}", resp.status());
        Some(resp.bytes().await.unwrap().to_vec())
    }

    pub async fn send(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Body,
        json: bool,
    ) -> Resp {
        let mut b = Request::builder().method(method).uri(uri);
        if let Some(t) = token {
            b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        if json {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let resp = self
            .router
            .clone()
            .oneshot(b.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        Resp {
            status,
            headers,
            body,
        }
    }

    pub async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> Resp {
        let t = self.token.clone();
        self.call_as(&t, method, uri, body).await
    }

    pub async fn call_as(&self, token: &str, method: &str, uri: &str, body: Option<Value>) -> Resp {
        match body {
            Some(v) => {
                self.send(
                    method,
                    uri,
                    Some(token),
                    CURRENT_APP,
                    Body::from(v.to_string()),
                    true,
                )
                .await
            }
            None => {
                self.send(method, uri, Some(token), CURRENT_APP, Body::empty(), false)
                    .await
            }
        }
    }

    /// Delete Now for everything in Recently Deleted.
    pub async fn empty_trash(&self) {
        for item in self.get("/v1/trash").await.as_array().unwrap() {
            let id = item["id"].as_str().unwrap();
            self.call("DELETE", &format!("/v1/trash/{id}"), None)
                .await
                .no_content();
        }
    }

    /// The body of a GET that must answer 200.
    pub async fn get(&self, uri: &str) -> Value {
        self.get_as(&self.token, uri).await
    }

    pub async fn get_as(&self, token: &str, uri: &str) -> Value {
        self.call_as(token, "GET", uri, None).await.ok().json()
    }

    pub async fn public(&self, method: &str, uri: &str) -> Resp {
        // Tests write a pairing poll as `/v1/pairing/{id}?secret=…` for brevity; the secret goes
        // where the apps send it, in the x-pairing-secret header (the URL form is refused).
        if let Some((path, secret)) = uri
            .strip_prefix("/v1/pairing/")
            .and_then(|rest| rest.split_once("?secret="))
        {
            let path = format!("/v1/pairing/{path}");
            return self
                .send(
                    method,
                    &path,
                    None,
                    &[("x-pairing-secret", secret)],
                    Body::empty(),
                    false,
                )
                .await;
        }
        self.send(method, uri, None, &[], Body::empty(), false)
            .await
    }

    /// A pairing poll exactly as given, with nothing moved to a header.
    pub async fn public_raw(&self, method: &str, uri: &str) -> Resp {
        self.send(method, uri, None, &[], Body::empty(), false)
            .await
    }

    /// A new space beside `Main`, which every server starts with.
    pub async fn space(&self) -> String {
        let n = self
            .files
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.new_space(json!({ "name": format!("Space {n}") }))
            .await
    }

    pub async fn new_space(&self, body: Value) -> String {
        self.call("POST", "/v1/spaces", Some(body))
            .await
            .created()
            .id()
    }

    /// Puts a screen in these spaces as org admin.
    pub async fn put_screen(&self, screen: &str, spaces: &[&str]) -> Resp {
        let r = self
            .call(
                "PUT",
                &format!("/v1/screens/{screen}/spaces"),
                Some(json!({ "space_ids": spaces })),
            )
            .await
            .ok();
        r
    }

    /// A playlist in `space` made by `token`. Returns its id.
    pub async fn playlist(&self, token: &str, space: &str, name: &str, items: Value) -> String {
        let r = self
            .call_as(
                token,
                "POST",
                "/v1/playlists",
                Some(json!({ "space_id": space, "name": name, "items": items })),
            )
            .await
            .created();
        r.id()
    }

    /// Signs a bucket blob, uploads it, and returns its sha.
    pub async fn upload_bucket_in(&self, token: &str, folder: Option<&str>, data: &[u8]) -> String {
        let sha = sha256_hex(data);
        let mut body = json!({ "sha256": sha, "size": data.len() });
        if let Some(folder) = folder {
            body["folder_id"] = json!(folder);
        }
        let up = self
            .call_as(token, "POST", "/v1/blobs/uploads", Some(body))
            .await
            .ok()
            .json();
        if !up["already_present"].as_bool().unwrap() {
            let mut req = reqwest::Client::new()
                .put(up["url"].as_str().unwrap())
                .body(data.to_vec());
            for (k, v) in up["headers"].as_object().unwrap() {
                req = req.header(k.as_str(), v.as_str().unwrap());
            }
            assert!(req.send().await.unwrap().status().is_success());
        }
        sha
    }

    pub async fn upload_bucket(&self, data: &[u8]) -> String {
        let token = self.token.clone();
        self.upload_bucket_in(&token, None, data).await
    }

    /// A top-level media folder of `space`, one per space.
    pub async fn folder(&self, space: &str) -> String {
        if let Some(f) = self.folders.lock().unwrap().get(space) {
            return f.clone();
        }
        let f = self
            .call(
                "POST",
                "/v1/media-folders",
                Some(json!({ "space_id": space, "name": format!("f-{space}") })),
            )
            .await
            .created()
            .id();
        self.folders
            .lock()
            .unwrap()
            .insert(space.to_string(), f.clone());
        f
    }

    /// Uploads bytes ready to register under `name`. Returns sha.
    pub async fn put_file(&self, folder: &str, name: &str, data: &[u8]) -> String {
        let sha = sha256_hex(data);
        let r = s3_target(self, folder, name, &sha, data.len() as i64)
            .await
            .ok();
        assert!(s3_put(&r.json(), data).await.status().is_success());
        sha
    }

    pub async fn media(
        &self,
        space: &str,
        kind: &str,
        mime: &str,
        data: &[u8],
    ) -> (String, String) {
        let folder = self.folder(space).await;
        self.media_in(&folder, kind, mime, data).await
    }

    pub async fn media_in(
        &self,
        folder: &str,
        kind: &str,
        mime: &str,
        data: &[u8],
    ) -> (String, String) {
        let n = self
            .files
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("file {n}");
        let sha = self.put_file(folder, &name, data).await;
        let r = self
            .call(
                "POST",
                "/v1/media",
                Some(json!({ "folder_id": folder, "name": name, "kind": kind, "sha256": sha, "mime": mime })),
            )
            .await.created();
        (r.id(), sha)
    }
}

pub fn pairing_poll(s: &Value) -> String {
    format!(
        "/v1/pairing/{}?secret={}",
        s["pairing_id"].as_str().unwrap(),
        s["secret"].as_str().unwrap()
    )
}

pub async fn pair(app: &App, space: &str, name: &str, playlist: Option<&str>) -> (String, String) {
    let s = start_pairing(app, None).await;
    let code = s["code"].as_str().unwrap();
    assert_eq!(code.len(), 6);
    assert!(code
        .chars()
        .all(|c| "23456789ABCDEFGHJKLMNPQRSTUVWXYZ".contains(c)));
    let poll = pairing_poll(&s);

    let r = app.public("GET", &poll).await;
    assert_eq!(r.json()["status"], "pending");
    let _r = app
        .send("GET", &format!("{poll}x"), None, &[], Body::empty(), false)
        .await
        .not_found();

    let _r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": "ZZZZZZ", "name": name })),
        )
        .await
        .not_found();
    let mut claim = json!({ "code": code.to_lowercase(), "name": name, "space_ids": [space] });
    if let Some(p) = playlist {
        claim["playlist_id"] = json!(p);
    }
    let r = app
        .call("POST", "/v1/pairing/claim", Some(claim))
        .await
        .created();
    let screen_id = r.id();
    assert_eq!(r.json()["online"], false);
    assert_eq!(r.json()["status"]["state"], "offline");

    let r = app.public("GET", &poll).await;
    let v = r.json();
    assert_eq!(v["status"], "claimed");
    assert_eq!(v["screen_id"], screen_id);
    let token = v["device_token"].as_str().unwrap().to_string();
    let r = app.public("GET", &poll).await;
    assert_eq!(r.json()["status"], "claimed");
    assert!(r.json().get("device_token").is_none());
    (screen_id, token)
}

pub async fn pair_node(app: &App, _team: &str, name: &str) -> (String, String) {
    let s = start_pairing(app, Some(json!({ "kind": "node" }))).await;
    let poll = pairing_poll(&s);
    let node = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": name })),
        )
        .await
        .created()
        .json();
    assert_eq!(node["screen_ids"], json!([]));
    assert_eq!(node["outputs"], json!([]));
    let node_id = node["id"].as_str().unwrap().to_string();

    let r = app.public("GET", &poll).await;
    let v = r.json();
    assert_eq!(v["status"], "claimed");
    assert_eq!(v["node_id"], node_id);
    assert!(v.get("screen_id").is_none());
    (node_id, v["device_token"].as_str().unwrap().to_string())
}

pub async fn pair_mode(app: &App, team: &str, name: &str, mode: &str) -> (String, String) {
    let s = app
        .send(
            "POST",
            "/v1/pairing",
            None,
            &[],
            Body::from(json!({ "kind": "node", "mode": mode }).to_string()),
            true,
        )
        .await
        .created()
        .json();
    let poll = pairing_poll(&s);
    let _ = team;
    let node = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": name })),
        )
        .await
        .created()
        .json();
    assert_eq!(node["mode"], mode);
    assert_eq!(node["assignments_version"], 0);
    let v = app.public("GET", &poll).await.json();
    (
        node["id"].as_str().unwrap().to_string(),
        v["device_token"].as_str().unwrap().to_string(),
    )
}

pub async fn outputs(app: &App, token: &str) {
    let _r = app
        .call_as(
            token,
            "PUT",
            "/v1/device/outputs",
            Some(json!([
                { "key": "a", "kind": "display", "name": "A" },
                { "key": "b", "kind": "external", "name": "B" },
                { "key": "dl", "kind": "decklink", "name": "DeckLink" },
                { "key": "v", "kind": "virtual", "name": "Virtual" },
            ])),
        )
        .await
        .ok();
}

/// Player node with outputs a, b, dl, v. Screen on `a`.
pub async fn player(app: &App, g: &str, name: &str) -> (String, String, String) {
    let (node, token) = pair_node(app, g, name).await;
    outputs(app, &token).await;
    let screen = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "a", "name": name })),
        )
        .await
        .created()
        .id();
    let _r = app
        .call(
            "PUT",
            &format!("/v1/screens/{screen}/spaces"),
            Some(json!({ "space_ids": [g] })),
        )
        .await
        .ok();
    (node, token, screen)
}

/// Studio-side admin replacement of a node's assignments.
pub async fn put_n(app: &App, node: &str, base: i64, list: Value) -> Resp {
    app.call(
        "PUT",
        &format!("/v1/nodes/{node}/assignments"),
        Some(json!({ "base_version": base, "assignments": list })),
    )
    .await
}

pub async fn version(app: &App, token: &str) -> i64 {
    app.call_as(token, "GET", "/v1/device/assignments", None)
        .await
        .json()["version"]
        .as_i64()
        .unwrap()
}

/// `GET` and `HEAD` on blob must agree.
pub async fn blob_status(app: &App, token: &str, sha: &str) -> StatusCode {
    let uri = format!("/v1/blobs/{sha}");
    let get = app.call_as(token, "GET", &uri, None).await.status;
    assert_eq!(app.call_as(token, "HEAD", &uri, None).await.status, get);
    get
}

/// Lobby image with thumbnail. Returns media id, file sha, thumbnail sha.
pub async fn image_with_thumbnail(app: &App, team: &str, name: &str) -> (String, String, String) {
    let folder = app.folder(team).await;
    let thumb = app
        .upload_bucket(format!("{name} thumbnail").as_bytes())
        .await;
    let file = app.put_file(&folder, name, name.as_bytes()).await;
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": name, "kind": "image", "sha256": file, "mime": "image/png", "thumbnail_sha256": thumb })),
        )
        .await;
    (id(&r), file, thumb)
}

pub const TEST_CLIENT_ID: &str = "screen-test";

/// Local OIDC provider. Discovery and JWKS. Loopback. Ed25519 per-run keys.
pub struct Idp {
    pub issuer: String,
    pub pkcs8: Vec<u8>,
}

impl Idp {
    pub async fn start() -> Self {
        use base64::Engine;
        use ring::signature::KeyPair;
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = ring::signature::Ed25519KeyPair::generate_pkcs8(&rng)
            .unwrap()
            .as_ref()
            .to_vec();
        let pair = ring::signature::Ed25519KeyPair::from_pkcs8(&pkcs8).unwrap();
        let x = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}", listener.local_addr().unwrap());
        let discovery = json!({ "issuer": issuer, "jwks_uri": format!("{issuer}/jwks") });
        let jwks = json!({ "keys": [{ "kty": "OKP", "crv": "Ed25519", "x": x, "kid": "test", "alg": "EdDSA", "use": "sig" }] });
        let idp = Router::new()
            .route(
                "/.well-known/openid-configuration",
                axum::routing::get(move || async move { axum::Json(discovery) }),
            )
            .route(
                "/jwks",
                axum::routing::get(move || async move { axum::Json(jwks) }),
            );
        tokio::spawn(async move { axum::serve(listener, idp).await.unwrap() });
        Self { issuer, pkcs8 }
    }

    pub fn token(&self, sub: &str, groups: &[&str]) -> String {
        self.token_for(TEST_CLIENT_ID, sub, groups)
    }

    /// Token with these claims added.
    pub fn token_claims(&self, sub: &str, groups: &[&str], extra: Value) -> String {
        let mut claims = json!({ "sub": sub, "iss": self.issuer, "aud": TEST_CLIENT_ID, "name": sub,
            "groups": groups, "iat": chrono::Utc::now().timestamp(),
            "exp": chrono::Utc::now().timestamp() + 3600 });
        for (k, v) in extra.as_object().unwrap() {
            claims[k] = v.clone();
        }
        self.sign(claims)
    }

    pub fn sign(&self, claims: Value) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA);
        header.kid = Some("test".into());
        jsonwebtoken::encode(
            &header,
            &claims,
            &jsonwebtoken::EncodingKey::from_ed_der(&self.pkcs8),
        )
        .unwrap()
    }

    pub fn token_for(&self, aud: &str, sub: &str, groups: &[&str]) -> String {
        self.token_with_exp(
            aud,
            sub,
            groups,
            json!(chrono::Utc::now().timestamp() + 3600),
        )
    }

    pub fn token_with_exp(&self, aud: &str, sub: &str, groups: &[&str], exp: Value) -> String {
        self.sign(
            json!({ "sub": sub, "iss": self.issuer, "aud": aud, "exp": exp, "name": sub,
            "groups": groups, "iat": chrono::Utc::now().timestamp() }),
        )
    }
}

/// Spaces Lobby and Kitchen. Tokens for org admin, Lobby editor/operator, Kitchen editor.
pub struct Org {
    pub app: App,
    pub idp: Idp,
    pub lobby: String,
    pub kitchen: String,
    pub le: String,
    pub lo: String,
    pub ke: String,
}

pub async fn org() -> Org {
    org_with(|_| {}).await
}

pub async fn org_with(tweak: impl FnOnce(&mut Config)) -> Org {
    let idp = Idp::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    let (endpoint, store) = fake_s3().await;
    cfg.default_storage = Some(default_storage(&endpoint));
    tweak(&mut cfg);
    cfg.oidc_issuer = Some(idp.issuer.clone());
    cfg.oidc_client_id = Some(TEST_CLIENT_ID.into());
    cfg.oidc_admin_groups = vec!["admins".into()];
    cfg.oidc_editor_groups = vec!["editors".into()];
    let state = build_state(cfg).await.unwrap();
    let app = App {
        router: router(state.clone()),
        token: idp.token("u-admin", &["admins"]),
        state,
        folders: Default::default(),
        files: Default::default(),
        endpoint,
        store,
        _dir: dir,
    };
    let lobby = app.new_space(json!({ "name": "Lobby" })).await;
    let kitchen = app.new_space(json!({ "name": "Kitchen" })).await;
    join(&app, &lobby, "u-lobby", "editor").await;
    join(&app, &lobby, "u-op", "operator").await;
    join(&app, &kitchen, "u-kitchen", "editor").await;
    let _r = app
        .call("PATCH", "/v1/settings", Some(json!({ "timezone": "UTC" })))
        .await
        .ok();
    Org {
        lobby,
        kitchen,
        le: idp.token("u-lobby", &["staff"]),
        lo: idp.token("u-op", &["staff"]),
        ke: idp.token("u-kitchen", &["staff"]),
        idp,
        app,
    }
}

/// Single pairing by admin into these spaces. Returns screen id and device token.
pub async fn pair_into(app: &App, name: &str, spaces: Value) -> (String, String) {
    let s = app.public("POST", "/v1/pairing").await.json();
    let screen = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": name, "space_ids": spaces })),
        )
        .await
        .created()
        .id();
    let poll = pairing_poll(&s);
    let token = app.public("GET", &poll).await.json()["device_token"]
        .as_str()
        .unwrap()
        .to_string();
    (screen, token)
}

pub async fn playlist_as(app: &App, token: &str, space: &str, name: &str) -> String {
    app.playlist(token, space, name, json!([])).await
}

pub fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_string())
        .collect()
}

/// Adds `subject` to the space as `role`, whether or not they have signed in yet.
pub async fn join(app: &App, space: &str, subject: &str, role: &str) {
    sqlx::query(
        "INSERT INTO space_members (space_id, subject, role, created_at) VALUES (?1, ?2, ?3, '2026-01-01T00:00:00.000Z')
         ON CONFLICT (space_id, subject) DO UPDATE SET role = ?3",
    )
    .bind(space)
    .bind(subject)
    .bind(role)
    .execute(&app.state.db)
    .await
    .unwrap();
}

/// Makes `u-lobby-admin` an admin of Lobby. Returns their sign-in.
pub async fn space_admin(o: &Org) -> String {
    join(&o.app, &o.lobby, "u-lobby-admin", "admin").await;
    o.idp.token("u-lobby-admin", &[])
}

pub async fn me(app: &App, token: &str) -> Value {
    app.call_as(token, "GET", "/v1/me", None).await.json()
}

pub fn at(days: i64, hour: u32) -> String {
    let d = chrono::Utc::now().date_naive() + chrono::Duration::days(days);
    format!("{}T{hour:02}:00", d.format("%Y-%m-%d"))
}

pub async fn folder_as(
    app: &App,
    token: &str,
    space: &str,
    parent: Option<&str>,
    name: &str,
) -> Resp {
    let mut body = json!({ "space_id": space, "name": name });
    if let Some(p) = parent {
        body["parent_id"] = json!(p);
    }
    app.call_as(token, "POST", "/v1/media-folders", Some(body))
        .await
}

pub async fn file_as(app: &App, token: &str, folder: &str, name: &str, data: &[u8]) -> Resp {
    let sha = sha256_hex(data);
    let up = app
        .call_as(token, "POST", "/v1/media/uploads", Some(json!({ "folder_id": folder, "name": name, "sha256": sha, "size": data.len(), "mime": "image/png" })))
        .await;
    if up.status != StatusCode::OK {
        return up;
    }
    let up = up.json();
    if !up["already_present"].as_bool().unwrap() {
        assert!(s3_put(&up, data).await.status().is_success());
    }
    app.call_as(token, "POST", "/v1/media", Some(json!({ "folder_id": folder, "name": name, "kind": "image", "sha256": sha, "mime": "image/png" })))
        .await
}

/// Bucket key of media row. Never in API.
pub async fn object_key(app: &App, media: &str) -> String {
    sqlx::query_scalar("SELECT object_key FROM media WHERE id = ?")
        .bind(media)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

/// Bytes fake S3 holds for bucket key under prefix.
pub fn stored(app: &App, key: &str) -> Option<Vec<u8>> {
    app.store
        .lock()
        .unwrap()
        .get(&format!("signage/{key}"))
        .cloned()
}

pub fn id(r: &Resp) -> String {
    assert!(r.status.is_success(), "{} {:?}", r.status, r.body);
    r.id()
}

/// Tiny S3. Checksums. Copies. Multipart. GET. HEAD. DELETE. ListObjectsV2.
pub async fn fake_s3() -> (
    String,
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
) {
    fake_s3_with(false, false).await
}

pub type S3Log = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

pub async fn fake_s3_with(r2: bool, bad_checksum: bool) -> (String, S3Store) {
    fake_s3_serve(r2, bad_checksum, S3Log::default()).await
}

/// Keyed by endpoint and object key.
pub type ModifiedTimes = std::collections::HashMap<(String, String), String>;

/// Last-modified times the fake S3 lists, by endpoint and key. Objects put through it get the
/// time of the PUT; objects a test inserts straight into the store were written long ago.
pub static S3_MODIFIED: std::sync::LazyLock<std::sync::Mutex<ModifiedTimes>> =
    std::sync::LazyLock::new(Default::default);
/// Endpoints whose fake S3 refuses to delete or abort anything.
pub static S3_REFUSE_DELETE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(Default::default);
pub const S3_LONG_AGO: &str = "2000-01-01T00:00:00.000Z";

/// Sets when the fake S3 behind `endpoint` says `key` (with its prefix) was last written.
pub fn set_s3_modified(endpoint: &str, key: &str, at: chrono::DateTime<chrono::Utc>) {
    S3_MODIFIED.lock().unwrap().insert(
        (endpoint.to_string(), key.to_string()),
        at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    );
}

pub async fn fake_s3_serve(r2: bool, bad_checksum: bool, log: S3Log) -> (String, S3Store) {
    use axum::{extract::Request as AxReq, response::IntoResponse};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let ep = endpoint.clone();
    use base64::Engine;
    type Store = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>;
    type Meta = std::sync::Arc<
        std::sync::Mutex<std::collections::HashMap<String, (Option<String>, Option<String>)>>,
    >;
    struct Upload {
        key: String,
        meta_sha: Option<String>,
        checksums: bool,
        parts: std::collections::BTreeMap<u32, (Vec<u8>, String)>,
    }
    type Uploads = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Upload>>>;
    let store: Store = Default::default();
    let s2 = store.clone();
    let meta: Meta = Default::default();
    let uploads: Uploads = Default::default();
    let checks_checksum = !r2 && !bad_checksum;
    let return_checksum = !r2;
    let handler = move |req: AxReq| {
        let store = s2.clone();
        let meta = meta.clone();
        let uploads = uploads.clone();
        let log = log.clone();
        let ep = ep.clone();
        async move {
            let touch = |key: &str| set_s3_modified(&ep, key, chrono::Utc::now());
            let method = req.method().clone();
            let uri = req.uri().clone();
            let headers = req.headers().clone();
            let path = percent_decode(uri.path().trim_start_matches('/'));
            let (_, key) = path.split_once('/').unwrap_or((path.as_str(), ""));
            let key = key.to_string();
            let query = uri.query().unwrap_or_default().to_string();
            let copy = match (
                headers.contains_key("x-amz-copy-source"),
                query.contains("uploadId"),
            ) {
                (false, _) => "",
                (true, false) => " copy",
                (true, true) => " part-copy",
            };
            log.lock().unwrap().push(format!("{method}{copy}"));
            let body = req.into_body().collect().await.unwrap().to_bytes().to_vec();
            let b64 =
                |d: &[u8]| base64::engine::general_purpose::STANDARD.encode(Sha256::digest(d));
            let param = |name: &str| {
                query
                    .split('&')
                    .find_map(|kv| kv.strip_prefix(&format!("{name}=")))
                    .map(percent_decode)
            };
            let header = |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_string());
            let source = |src: String| {
                let src = percent_decode(src.trim_start_matches('/'));
                src.split_once('/').unwrap().1.to_string()
            };
            let xml_ns = "xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"";
            if method == "POST" && query.split('&').any(|kv| kv.starts_with("uploads")) {
                let id = uuid::Uuid::new_v4().simple().to_string();
                let up = Upload {
                    key: key.clone(),
                    meta_sha: header("x-amz-meta-sha256"),
                    checksums: header("x-amz-checksum-algorithm").is_some(),
                    parts: Default::default(),
                };
                uploads.lock().unwrap().insert(id.clone(), up);
                return format!("<?xml version=\"1.0\"?><InitiateMultipartUploadResult {xml_ns}><Bucket>media</Bucket><Key>{key}</Key><UploadId>{id}</UploadId></InitiateMultipartUploadResult>").into_response();
            }
            if let Some(upload_id) = param("uploadId") {
                let mut ups = uploads.lock().unwrap();
                match method.as_str() {
                    "PUT" => {
                        let Some(up) = ups.get_mut(&upload_id) else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let n: u32 = param("partNumber").unwrap().parse().unwrap();
                        if let Some(src) = header("x-amz-copy-source") {
                            let data = store.lock().unwrap().get(&source(src)).cloned().unwrap();
                            let range = header("x-amz-copy-source-range").unwrap();
                            let (a, b) =
                                range.trim_start_matches("bytes=").split_once('-').unwrap();
                            let part = data
                                [a.parse::<usize>().unwrap()..=b.parse::<usize>().unwrap()]
                                .to_vec();
                            let etag = format!("\"{}\"", hex::encode(&Sha256::digest(&part)[..16]));
                            up.parts.insert(n, (part, etag.clone()));
                            return format!("<?xml version=\"1.0\"?><CopyPartResult {xml_ns}><ETag>{}</ETag></CopyPartResult>", etag.replace('"', "&quot;")).into_response();
                        }
                        // R2 has no part SHA-256. Other stores want it when named.
                        if r2 && header("x-amz-checksum-sha256").is_some() {
                            return StatusCode::NOT_IMPLEMENTED.into_response();
                        }
                        if up.checksums && header("x-amz-checksum-sha256").is_none() {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        if header("x-amz-checksum-sha256").is_some_and(|c| c != b64(&body)) {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        let etag = format!("\"{}\"", hex::encode(&Sha256::digest(&body)[..16]));
                        up.parts.insert(n, (body, etag.clone()));
                        return ([(header::ETAG, etag)]).into_response();
                    }
                    "POST" => {
                        let Some(up) = ups.remove(&upload_id) else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let text = String::from_utf8(body).unwrap();
                        let mut data = vec![];
                        let mut digests = vec![];
                        for chunk in text.split("<Part>").skip(1) {
                            let field = |t: &str| {
                                chunk
                                    .split(&format!("<{t}>"))
                                    .nth(1)
                                    .and_then(|r| r.split(&format!("</{t}>")).next())
                                    .map(String::from)
                            };
                            let n: u32 = field("PartNumber").unwrap().parse().unwrap();
                            let Some((part, etag)) = up.parts.get(&n) else {
                                return "<Error><Code>InvalidPart</Code></Error>".into_response();
                            };
                            if field("ETag").as_deref() != Some(etag.as_str()) {
                                return "<Error><Code>InvalidPart</Code></Error>".into_response();
                            }
                            if up.checksums && field("ChecksumSHA256") != Some(b64(part)) {
                                return StatusCode::BAD_REQUEST.into_response();
                            }
                            digests.extend_from_slice(&Sha256::digest(part));
                            data.extend_from_slice(part);
                        }
                        let checksum = up
                            .checksums
                            .then(|| format!("{}-{}", b64(&digests), up.parts.len()));
                        touch(&up.key);
                        store.lock().unwrap().insert(up.key.clone(), data);
                        meta.lock()
                            .unwrap()
                            .insert(up.key.clone(), (checksum, up.meta_sha.clone()));
                        return format!("<?xml version=\"1.0\"?><CompleteMultipartUploadResult {xml_ns}><ETag>\"x\"</ETag></CompleteMultipartUploadResult>").into_response();
                    }
                    "DELETE" if S3_REFUSE_DELETE.lock().unwrap().contains(&ep) => {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    "DELETE" => {
                        ups.remove(&upload_id);
                        return StatusCode::NO_CONTENT.into_response();
                    }
                    "GET" => {
                        let Some(up) = ups.get(&upload_id) else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let parts: String = up
                            .parts
                            .iter()
                            .map(|(n, (data, etag))| {
                                format!(
                                    "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag><Size>{}</Size></Part>",
                                    etag.replace('"', "&quot;"),
                                    data.len()
                                )
                            })
                            .collect();
                        return format!(
                            "<?xml version=\"1.0\"?><ListPartsResult {xml_ns}>{parts}</ListPartsResult>"
                        )
                        .into_response();
                    }
                    _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
                }
            }
            match method.as_str() {
                "GET" if query.contains("list-type=2") => {
                    let prefix = query
                        .split('&')
                        .find_map(|kv| kv.strip_prefix("prefix="))
                        .map(percent_decode)
                        .unwrap_or_default();
                    let mut keys: Vec<String> = store
                        .lock()
                        .unwrap()
                        .keys()
                        .filter(|k| k.starts_with(&prefix))
                        .cloned()
                        .collect();
                    keys.sort();
                    // Pages by `max-keys`; the token is the last key of the page before.
                    let after = param("continuation-token").unwrap_or_default();
                    let max: usize = param("max-keys")
                        .and_then(|m| m.parse().ok())
                        .unwrap_or(1000);
                    let rest: Vec<&String> = keys
                        .iter()
                        .filter(|k| k.as_str() > after.as_str())
                        .collect();
                    let page = &rest[..rest.len().min(max)];
                    let truncated = rest.len() > page.len();
                    let items: String = {
                        let times = S3_MODIFIED.lock().unwrap();
                        let data = store.lock().unwrap();
                        page.iter()
                            .map(|k| {
                                let modified = times
                                    .get(&(ep.clone(), (*k).clone()))
                                    .map(String::as_str)
                                    .unwrap_or(S3_LONG_AGO);
                                let size = data.get(*k).map_or(0, Vec::len);
                                let k = k.replace('&', "&amp;").replace('<', "&lt;");
                                format!("<Contents><Key>{k}</Key><LastModified>{modified}</LastModified><Size>{size}</Size></Contents>")
                            })
                            .collect()
                    };
                    let next = match (truncated, page.last()) {
                        (true, Some(last)) => {
                            format!("<NextContinuationToken>{last}</NextContinuationToken>")
                        }
                        _ => String::new(),
                    };
                    format!("<?xml version=\"1.0\"?><ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\"><IsTruncated>{truncated}</IsTruncated>{next}{items}</ListBucketResult>").into_response()
                }
                "PUT" => {
                    let copied_meta = header("x-amz-copy-source").and_then(|src| {
                        meta.lock()
                            .unwrap()
                            .get(&source(src))
                            .map(|m| (None, m.1.clone()))
                    });
                    let data = match header("x-amz-copy-source") {
                        Some(src) => match store.lock().unwrap().get(&source(src)) {
                            Some(d) => d.clone(),
                            None => return StatusCode::NOT_FOUND.into_response(),
                        },
                        None => body,
                    };
                    match copied_meta {
                        Some(m) => {
                            meta.lock().unwrap().insert(key.clone(), m);
                        }
                        None => {
                            let checksum = return_checksum.then(|| b64(&data));
                            meta.lock()
                                .unwrap()
                                .insert(key.clone(), (checksum, header("x-amz-meta-sha256")));
                        }
                    };
                    if checks_checksum {
                        if let Some(c) = headers.get("x-amz-checksum-sha256") {
                            if c.to_str().unwrap() != b64(&data) {
                                return StatusCode::BAD_REQUEST.into_response();
                            }
                        }
                    }
                    touch(&key);
                    store.lock().unwrap().insert(key, data);
                    StatusCode::OK.into_response()
                }
                "HEAD" => match store.lock().unwrap().get(&key) {
                    Some(d) => {
                        let (checksum, meta_sha) = meta
                            .lock()
                            .unwrap()
                            .get(&key)
                            .cloned()
                            .unwrap_or((Some(b64(d)), None));
                        let mut h = axum::http::HeaderMap::new();
                        h.insert(header::CONTENT_LENGTH, d.len().into());
                        if let Some(c) = checksum {
                            h.insert("x-amz-checksum-sha256", c.parse().unwrap());
                        }
                        if let Some(m) = meta_sha {
                            h.insert("x-amz-meta-sha256", m.parse().unwrap());
                        }
                        h.into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                "GET" => match store.lock().unwrap().get(&key) {
                    Some(d) => match header("range").and_then(|r| byte_range(&r, d.len())) {
                        Some((a, b)) => {
                            (StatusCode::PARTIAL_CONTENT, d[a..b].to_vec()).into_response()
                        }
                        None => d.clone().into_response(),
                    },
                    None => StatusCode::NOT_FOUND.into_response(),
                },
                "DELETE" if S3_REFUSE_DELETE.lock().unwrap().contains(&ep) => {
                    StatusCode::FORBIDDEN.into_response()
                }
                "DELETE" => {
                    S3_MODIFIED
                        .lock()
                        .unwrap()
                        .remove(&(ep.clone(), key.clone()));
                    store.lock().unwrap().remove(&key);
                    meta.lock().unwrap().remove(&key);
                    StatusCode::NO_CONTENT.into_response()
                }
                _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
            }
        }
    };
    tokio::spawn(async move {
        axum::serve(listener, Router::new().fallback(handler))
            .await
            .unwrap();
    });
    (endpoint, store)
}

/// `bytes=a-b` or `bytes=a-` as a slice range.
pub fn byte_range(header: &str, len: usize) -> Option<(usize, usize)> {
    let (a, b) = header.strip_prefix("bytes=")?.split_once('-')?;
    let a: usize = a.parse().ok()?;
    let b = b.parse::<usize>().map_or(len, |b| (b + 1).min(len));
    (a < b).then_some((a, b))
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

pub async fn s3_target(app: &App, folder: &str, name: &str, sha: &str, size: i64) -> Resp {
    app.call(
        "POST",
        "/v1/media/uploads",
        Some(json!({ "folder_id": folder, "name": name, "sha256": sha, "size": size, "mime": "image/png" })),
    )
    .await
}

pub async fn s3_put(up: &Value, data: &[u8]) -> reqwest::Response {
    let mut req = reqwest::Client::new()
        .put(up["url"].as_str().unwrap())
        .body(data.to_vec());
    for (k, v) in up["headers"].as_object().unwrap() {
        req = req.header(k.as_str(), v.as_str().unwrap());
    }
    req.send().await.unwrap()
}

pub const DEVICE_GRANT: &str = "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code";

pub async fn device_start(app: &App) -> Value {
    let form = [
        ("content-type", "application/x-www-form-urlencoded"),
        ("user-agent", "Companion/5.1"),
    ];
    let r = app
        .send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &form,
            Body::from("client_id=Stream%20Deck%20at%20FOH&scope=x"),
            false,
        )
        .await
        .ok();
    assert_eq!(r.headers.get("cache-control").unwrap(), "no-store");
    r.json()
}

/// One token poll. Clears throttle. Tests need not sleep.
pub async fn device_poll(app: &App, device_code: &str, unthrottled: bool) -> Resp {
    if unthrottled {
        sqlx::query("UPDATE device_authorizations SET last_polled_at = NULL")
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    let form = [("content-type", "application/x-www-form-urlencoded")];
    app.send(
        "POST",
        "/v1/auth/token",
        None,
        &form,
        Body::from(format!("{DEVICE_GRANT}&device_code={device_code}")),
        false,
    )
    .await
}

pub fn many<T>(n: usize, f: impl Fn(usize) -> T) -> Vec<T> {
    (0..n).map(f).collect()
}

/// Lobby/Kitchen screens. Group in Lobby holds both. Org admin.
pub struct Grouped {
    pub o: Org,
    pub front: String,
    pub front_token: String,
    pub back: String,
    pub back_token: String,
    pub group: String,
}

pub async fn make_group(
    app: &App,
    token: &str,
    name: &str,
    spaces: &[&str],
    screens: &[&str],
) -> Resp {
    app.call_as(
        token,
        "POST",
        "/v1/screen-groups",
        Some(json!({ "name": name, "space_ids": spaces, "screen_ids": screens })),
    )
    .await
}

pub async fn grouped() -> Grouped {
    let o = org().await;
    let (front, front_token) = pair_into(&o.app, "Front", json!([o.lobby])).await;
    let (back, back_token) = pair_into(&o.app, "Back", json!([o.kitchen])).await;
    let r = make_group(&o.app, &o.app.token, "Both", &[&o.lobby], &[&front, &back])
        .await
        .created();
    let group = id(&r);
    Grouped {
        o,
        front,
        front_token,
        back,
        back_token,
        group,
    }
}

/// What screen holds and plays.
pub async fn holds(app: &App, token: &str) -> (Vec<String>, Option<String>) {
    let m = app
        .call_as(token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    (
        m["available_playlist_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect(),
        m["playlist"]["id"].as_str().map(String::from),
    )
}

pub async fn start_pairing(app: &App, body: Option<Value>) -> Value {
    let r = match body {
        Some(b) => {
            app.send(
                "POST",
                "/v1/pairing",
                None,
                &[],
                Body::from(b.to_string()),
                true,
            )
            .await
        }
        None => app.public("POST", "/v1/pairing").await,
    };
    let r = r.created();
    r.json()
}

pub async fn get_page(app: &App, uri: &str) -> Resp {
    app.public("GET", uri).await
}

pub async fn node_version(app: &App, node: &str) -> i64 {
    sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(node)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

/// `PUT /v1/users/{subject}/access` as the hosting gateway.
pub async fn gateway_access(o: &Org, subject: &str, groups: Value) -> Resp {
    let gateway = o.idp.token("stillframe-gateway", &["org-admin"]);
    o.app
        .call_as(
            &gateway,
            "PUT",
            &format!("/v1/users/{subject}/access"),
            Some(json!({ "groups": groups })),
        )
        .await
}

pub async fn make_key(app: &App, token: &str, body: Value) -> String {
    app.call_as(token, "POST", "/v1/api-keys", Some(body))
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Serves the app on a real port, for sockets.
pub async fn serve(app: &App) -> std::net::SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    addr
}

/// Restores a Recently Deleted entry; gives what had to be left out.
pub async fn restore(app: &App, item: &Value) -> Value {
    let id = item["id"].as_str().unwrap();
    app.call("POST", &format!("/v1/trash/{id}/restore"), None)
        .await
        .ok()
        .json()
}

pub type Zip = zip::ZipArchive<std::io::Cursor<Vec<u8>>>;

/// Downloads the copy of the organization behind a download link.
pub async fn open_zip(link: &Value) -> Zip {
    let url = link["url"].as_str().unwrap();
    let bytes = reqwest::get(url).await.unwrap().bytes().await.unwrap();
    zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap()
}

pub fn unzip(zip: &mut Zip, to: &std::path::Path) {
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let path = to.join(entry.enclosed_name().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::io::copy(&mut entry, &mut std::fs::File::create(path).unwrap()).unwrap();
    }
}
