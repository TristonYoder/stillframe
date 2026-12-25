//! Screen alert settings, state and mutes, and the mail the hosting gateway collects.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use chrono::{SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    access,
    alerts::{self, SendTo, WAIT_CHOICES},
    audit,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    reach::World,
    schedule,
    state::AppState,
};

type OpenRow = (String, String, String, Option<String>, String);
type EndedRow = (String, String, String, String, Option<String>, String);

fn names(json: &str) -> Vec<String> {
    serde_json::from_str(json).unwrap_or_default()
}

pub async fn get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    let open: Vec<OpenRow> = sqlx::query_as(
        "SELECT o.screen_id, s.name, o.started_at, o.alerted_at, o.emailed_to
         FROM screen_outages o JOIN screens s ON s.id = o.screen_id
         WHERE o.ended_at IS NULL AND o.back_since IS NULL ORDER BY o.started_at",
    )
    .fetch_all(&s.db)
    .await?;
    // Back online, but not yet long enough to close the outage.
    let back: Vec<EndedRow> = sqlx::query_as(
        "SELECT o.screen_id, s.name, o.started_at, o.back_since, o.alerted_at, o.emailed_to
         FROM screen_outages o JOIN screens s ON s.id = o.screen_id
         WHERE o.ended_at IS NULL AND o.back_since IS NOT NULL ORDER BY o.back_since DESC",
    )
    .fetch_all(&s.db)
    .await?;
    let ended: Vec<EndedRow> = sqlx::query_as(
        "SELECT o.screen_id, s.name, o.started_at, o.ended_at, o.alerted_at, o.emailed_to
         FROM screen_outages o JOIN screens s ON s.id = o.screen_id
         WHERE o.ended_at IS NOT NULL ORDER BY o.ended_at DESC LIMIT 100",
    )
    .fetch_all(&s.db)
    .await?;
    let muted: Vec<(String, String)> =
        sqlx::query_as("SELECT screen_id, until FROM alert_mutes WHERE until > ?")
            .bind(crate::util::now())
            .fetch_all(&s.db)
            .await?;
    let see = |id: &str| access::can_see_screen(&p, &w, id);
    let entries = schedule::all_entries(&s).await?;
    let mut offline = Vec::new();
    for (id, name, since, alerted, emailed) in open.into_iter().filter(|r| see(&r.0)) {
        let row = super::screens::fetch_row(&s, &id).await?;
        let playing = alerts::should_play(&w, &row, &entries, &s.org_tz(), Utc::now());
        let playlist = match playing {
            Some(on) => alerts::playlist_name(&s, on.playlist_id.as_deref()).await?,
            None => None,
        };
        offline.push(
            json!({ "screen_id": id, "screen_name": name, "since": since, "playlist": playlist,
                    "alerted_at": alerted, "emailed_to": names(&emailed) }),
        );
    }
    let history: Vec<Value> = ended
        .into_iter()
        .filter(|r| see(&r.0))
        .map(|(id, name, started, ended, alerted, emailed)| {
            json!({ "screen_id": id, "screen_name": name, "started_at": started,
                    "ended_at": ended, "alerted_at": alerted, "emailed_to": names(&emailed) })
        })
        .collect();
    let confirming: Vec<Value> = back
        .into_iter()
        .filter(|r| see(&r.0))
        .map(|(id, name, started, back, alerted, emailed)| {
            json!({ "screen_id": id, "screen_name": name, "started_at": started,
                    "back_since": back, "alerted_at": alerted, "emailed_to": names(&emailed) })
        })
        .collect();
    let muted: Vec<Value> = muted
        .into_iter()
        .filter(|r| see(&r.0))
        .map(|(id, until)| json!({ "screen_id": id, "until": until }))
        .collect();
    Ok(Json(json!({
        "settings": alerts::settings(&s).await?,
        "email_available": alerts::email_available(&s),
        "open": offline,
        "confirming": confirming,
        "history": history,
        "muted": muted,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Patch {
    email: Option<bool>,
    wait_minutes: Option<i64>,
    only_scheduled: Option<bool>,
    send_to: Option<SendTo>,
    morning_summary: Option<bool>,
    quiet_hours: Option<bool>,
    quiet_from: Option<String>,
    quiet_to: Option<String>,
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Patch>,
) -> ApiResult<Json<Value>> {
    p.require_admin()?;
    if input
        .wait_minutes
        .is_some_and(|m| !WAIT_CHOICES.contains(&m))
    {
        return Err(ApiError::unprocessable(
            "invalid_wait",
            "Pick 5, 10, 30 or 60 minutes.",
        ));
    }
    let _settings = s.settings_write.lock().await;
    let mut v = alerts::settings(&s).await?;
    v.email = input.email.unwrap_or(v.email);
    v.wait_minutes = input.wait_minutes.unwrap_or(v.wait_minutes);
    v.only_scheduled = input.only_scheduled.unwrap_or(v.only_scheduled);
    v.send_to = input.send_to.unwrap_or(v.send_to);
    v.morning_summary = input.morning_summary.unwrap_or(v.morning_summary);
    v.quiet_hours = input.quiet_hours.unwrap_or(v.quiet_hours);
    for (new, kept) in [
        (input.quiet_from, &mut v.quiet_from),
        (input.quiet_to, &mut v.quiet_to),
    ] {
        let Some(new) = new else { continue };
        let Some(time) = schedule::parse_time(&new) else {
            return Err(ApiError::unprocessable(
                "invalid_quiet_hours",
                "Pick a time for quiet hours.",
            ));
        };
        *kept = schedule::format_time(time);
    }
    if v.quiet_from == v.quiet_to {
        return Err(ApiError::unprocessable(
            "invalid_quiet_hours",
            "Quiet hours need two different times.",
        ));
    }
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    alerts::save_settings(&mut tx, &v).await?;
    tx.commit().await?;
    audit::record(&s, Some(&p), "screen_alerts.updated", None, json!(v)).await;
    Ok(Json(json!({
        "settings": v,
        "email_available": alerts::email_available(&s),
    })))
}

/// Anyone who may run the screen may quiet it until tomorrow.
async fn may_mute(s: &AppState, p: &Principal, screen: &str) -> ApiResult<chrono_tz::Tz> {
    super::assignments::require_user(p)?;
    let w = World::load(s).await?;
    let row = super::screens::fetch_row(s, screen).await?;
    access::require_screen(p, &w, screen, SpaceRole::Operator)?;
    Ok(schedule::screen_tz(&row, &s.org_tz()))
}

pub async fn mute(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let tz = may_mute(&s, &p, &id).await?;
    let until = alerts::until_tomorrow(Utc::now(), tz).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("INSERT INTO alert_mutes (screen_id, until) VALUES (?1, ?2) ON CONFLICT(screen_id) DO UPDATE SET until = ?2")
        .bind(&id)
        .bind(&until)
        .execute(&s.db)
        .await?;
    super::screens::broadcast_screen_updated(&s, &id).await;
    let name: String = sqlx::query_scalar("SELECT name FROM screens WHERE id = ?")
        .bind(&id)
        .fetch_one(&s.db)
        .await?;
    Ok(Json(
        json!({ "screen_id": id, "screen_name": name, "until": until }),
    ))
}

pub async fn unmute(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    may_mute(&s, &p, &id).await?;
    sqlx::query("DELETE FROM alert_mutes WHERE screen_id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
    super::screens::broadcast_screen_updated(&s, &id).await;
    Ok(StatusCode::NO_CONTENT)
}

fn require_gateway(p: &Principal) -> ApiResult<()> {
    if p.service {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("service_only"))
    }
}

/// A page of mail stops growing past this, so a large queue stays readable.
const PAGE_BYTES: usize = 256 * 1024;
const PAGE_MAILS: usize = 50;

#[derive(Deserialize)]
pub struct Page {
    after: Option<String>,
}

pub async fn outbox(
    State(s): State<AppState>,
    p: Principal,
    Query(page): Query<Page>,
) -> ApiResult<Json<Value>> {
    require_gateway(&p)?;
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT id, kind, payload, created_at FROM alert_outbox
         WHERE ?1 IS NULL
            OR (created_at, id) > (SELECT created_at, id FROM alert_outbox WHERE id = ?1)
         ORDER BY created_at, id LIMIT ?2",
    )
    .bind(&page.after)
    .bind(PAGE_MAILS as i64 + 1)
    .fetch_all(&s.db)
    .await?;
    let found = rows.len();
    let mut mails: Vec<Value> = vec![];
    let mut bytes = 0;
    for (id, kind, payload, created_at) in rows.into_iter().take(PAGE_MAILS) {
        bytes += payload.len();
        if bytes > PAGE_BYTES && !mails.is_empty() {
            break;
        }
        let mut v: Value = serde_json::from_str(&payload).unwrap_or_else(|_| json!({}));
        v["id"] = json!(id);
        v["kind"] = json!(kind);
        v["created_at"] = json!(created_at);
        mails.push(v);
    }
    let mut out = json!({ "mails": mails });
    if let Some(last) = mails.last().filter(|_| mails.len() < found) {
        out["next"] = last["id"].clone();
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sent {
    /// Who the gateway emailed, by name.
    #[serde(default)]
    emailed_to: Vec<String>,
}

pub async fn sent(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<Sent>,
) -> ApiResult<StatusCode> {
    require_gateway(&p)?;
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT kind, payload FROM alert_outbox WHERE id = ?")
            .bind(&id)
            .fetch_optional(&s.db)
            .await?;
    if let Some((kind, payload)) = row {
        if kind == "offline" {
            let v: Value = serde_json::from_str(&payload).unwrap_or_default();
            for line in v["screens"].as_array().into_iter().flatten() {
                sqlx::query("UPDATE screen_outages SET emailed_to = ? WHERE id = ?")
                    .bind(serde_json::to_string(&input.emailed_to)?)
                    .bind(line["outage_id"].as_str())
                    .execute(&s.db)
                    .await?;
            }
        }
        sqlx::query("DELETE FROM alert_outbox WHERE id = ?")
            .bind(&id)
            .execute(&s.db)
            .await?;
    }
    Ok(StatusCode::NO_CONTENT)
}
