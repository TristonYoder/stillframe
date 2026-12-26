//! `GET /claim` with `code`. It shows well-formed codes without checking.

use axum::{
    extract::{RawQuery, State},
    http::{header, request::Parts, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::pairing::{is_code_shaped, normalize_code};
use crate::{state::AppState, util::random_token, BRAND_EDITOR_NAME, BRAND_NAME, BRAND_SLUG};

/// `RATE` requests per second per source, with `BURST` allowed at once.
const RATE: f64 = 0.5;
const BURST: f64 = 20.0;
/// Longest `code` value read. Six-character codes may include spaces or dashes.
const MAX_RAW: usize = 32;

#[derive(Deserialize)]
struct Query {
    code: Option<String>,
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Budget key with one bucket per source: an IPv4 address, or an IPv6 /64.
pub(super) fn source_key(kind: &str, ip: Option<&str>) -> String {
    use std::net::IpAddr;
    match ip.and_then(|ip| ip.parse::<IpAddr>().ok()) {
        Some(IpAddr::V6(v6)) => {
            let s = v6.segments();
            format!("{kind}\u{1f}{:x}:{:x}:{:x}:{:x}", s[0], s[1], s[2], s[3])
        }
        Some(ip) => format!("{kind}\u{1f}{ip}"),
        None => format!("{kind}\u{1f}unknown"),
    }
}

const STYLE: &str = "\
:root{color-scheme:dark light;--bg:#111114;--card:#1b1b20;--ink:#f5f5f7;--dim:#a1a1a8;--line:#2c2c34;--accent:#64d2ff;--on:#00212e}\
@media(prefers-color-scheme:light){:root{--bg:#f4f4f6;--card:#fff;--ink:#1d1d1f;--dim:#5f5f66;--line:#d9d9de;--accent:#0a6fb5;--on:#fff}}\
*{box-sizing:border-box}\
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;padding:24px;background:var(--bg);color:var(--ink);font:17px/1.5 -apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif}\
main{width:100%;max-width:420px;background:var(--card);border:1px solid var(--line);border-radius:20px;padding:32px 24px;text-align:center}\
.brand{margin:0 0 20px;color:var(--dim);font-size:14px;letter-spacing:.14em;text-transform:uppercase}\
.code{margin:0 0 16px;font:700 56px/1.1 ui-monospace,SFMono-Regular,Menlo,Consolas,monospace;letter-spacing:.06em;font-variant-numeric:tabular-nums}\
.code span+span{margin-left:.35em}\
p{margin:0 0 20px}\
.button{display:inline-block;padding:14px 28px;border-radius:999px;background:var(--accent);color:var(--on);font-weight:600;text-decoration:none}\
.button:focus-visible{outline:3px solid var(--ink);outline-offset:3px}\
.hint{margin:20px 0 0;color:var(--dim);font-size:15px}\
.hint a{color:var(--accent)}";

/// Content-Security-Policy allows no external content. Inline assets share a per-response nonce.
fn page(status: StatusCode, body: impl FnOnce(&str) -> String) -> Response {
    let nonce = random_token(16);
    let product = escape(BRAND_NAME);
    let html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
<meta name=\"color-scheme\" content=\"dark light\"><meta name=\"robots\" content=\"noindex\">\
<title>{product}</title><style nonce=\"{nonce}\">{STYLE}</style></head><body><main>\
<p class=\"brand\">{product}</p>{}</main></body></html>",
        body(&nonce)
    );
    let csp = format!(
        "default-src 'none'; style-src 'nonce-{nonce}'; script-src 'nonce-{nonce}'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    );
    let mut r = (status, html).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    if let Ok(v) = HeaderValue::from_str(&csp) {
        h.insert(header::CONTENT_SECURITY_POLICY, v);
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    r
}

pub async fn page_for(
    State(s): State<AppState>,
    parts: Parts,
    RawQuery(query): RawQuery,
) -> Response {
    let ip = super::device_auth::requester_ip(&s, &parts);
    let key = source_key("claim", ip.as_deref());
    if let Err(wait) = s.budgets.admit(&key, RATE, BURST) {
        let mut r = page(StatusCode::TOO_MANY_REQUESTS, |_| {
            "<p>Too many tries. Please wait a moment and scan the code again.</p>".into()
        });
        if let Ok(v) = HeaderValue::from_str(&wait.to_string()) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
        return r;
    }
    claim_page(query.as_deref(), None)
}

/// The `/claim` page for a raw query string, without rate limiting. Hosted gateways serve it too,
/// with where to get the editing app.
pub fn claim_page(query: Option<&str>, download: Option<&str>) -> Response {
    let editor = escape(BRAND_EDITOR_NAME);
    let get = download.map_or_else(String::new, |url| {
        format!(
            "<p class=\"hint\">Don't have {editor} yet?<br><a href=\"{}\">Get it for Mac or iPad</a></p>",
            escape(url)
        )
    });
    // Anything not code-shaped gets the same calm message.
    let code = query
        .and_then(|q| serde_urlencoded::from_str::<Query>(q).ok())
        .and_then(|q| q.code)
        .filter(|c| c.len() <= MAX_RAW)
        .map(|c| normalize_code(&c))
        .filter(|c| is_code_shaped(c));
    let Some(code) = code else {
        return page(StatusCode::OK, |_| {
            format!(
                "<p>This link doesn't carry a screen code. Open {editor} and enter the code shown on the screen.</p>{get}"
            )
        });
    };
    let (a, b) = code.split_at(3);
    let link = escape(&format!("{BRAND_SLUG}://claim?code={code}"));
    page(StatusCode::OK, |nonce| {
        format!(
            "<p class=\"code\"><span>{}</span><span>{}</span></p>\
<p>Enter this code in {editor} to add the screen</p>\
<a class=\"button\" id=\"open\" href=\"{link}\">Open {editor}</a>\
<p class=\"hint\">If {editor} doesn't open, open it yourself and type the code.</p>{get}\
<script nonce=\"{nonce}\">setTimeout(function(){{var a=document.getElementById(\"open\");if(a){{location.href=a.href}}}},900);</script>",
            escape(a),
            escape(b)
        )
    })
}
