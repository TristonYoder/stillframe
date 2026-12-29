//! `PUT /v1/users/{subject}/access`: the hosting gateway tells this server a person's sign-in groups
//! when they change (a removal, a demotion, a promotion) and for every member when it starts. The
//! server then holds that person's keys, invitations and approved device codes to those groups at
//! once, without waiting for them to sign in again.

use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    audit,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::now,
};

/// Groups one request may set, and the longest group name.
const MAX_GROUPS: usize = 100;
const MAX_GROUP_LEN: usize = 200;
const MAX_SUBJECT_LEN: usize = 255;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessInput {
    /// The groups the gateway puts in this person's tokens; `[]` is no org role.
    groups: Vec<String>,
}

pub async fn put_access(
    State(s): State<AppState>,
    p: Principal,
    Path(subject): Path<String>,
    ApiJson(input): ApiJson<AccessInput>,
) -> ApiResult<Json<Value>> {
    // Only the gateway's own token; never a key, a device, the bootstrap token or a person.
    if !p.service {
        return Err(ApiError::forbidden().because("service_only"));
    }
    if subject.is_empty() || subject.len() > MAX_SUBJECT_LEN {
        return Err(
            ApiError::bad_request("That user ID isn't valid. Check it and try again.")
                .because("subject_invalid"),
        );
    }
    if input.groups.len() > MAX_GROUPS || input.groups.iter().any(|g| g.len() > MAX_GROUP_LEN) {
        return Err(ApiError::bad_request(
            "Too many groups, or a group name is too long. Trim them and try again.",
        )
        .because("groups_invalid"));
    }
    let mut groups = input.groups;
    if !s.cfg.domain_members {
        groups.retain(|g| g != crate::auth::DOMAIN_MEMBER_GROUP);
    }
    groups.sort();
    groups.dedup();
    let groups_json = serde_json::to_string(&groups)?;

    // Serialised with key minting, so a key made while this runs is checked here or capped later.
    let _gate = s.key_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    // Compute holder inside the gated transaction so membership changes can't slip between
    // reading rights and applying them.
    let holder = crate::auth::roles_for_groups_conn(&mut tx, &s, &subject, &groups).await?;
    let removed_all = groups.is_empty();
    let member_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM space_members WHERE subject = ?")
            .bind(&subject)
            .fetch_one(&mut *tx)
            .await?;
    let spaces: Vec<String> = sqlx::query_scalar("SELECT id FROM spaces")
        .fetch_all(&mut *tx)
        .await?;
    let before: Option<Option<String>> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(&subject)
            .fetch_optional(&mut *tx)
            .await?;
    let changed = before.flatten().as_deref() != Some(groups_json.as_str());
    // When they change, a token issued before the next second no longer overwrites these groups,
    // nor acts with its own, nor grants rights: `iat` has whole seconds, so one signed earlier in
    // this second is older too. An unchanged push (the gateway sends one for everyone at startup)
    // leaves the time alone, so tokens already issued keep working.
    sqlx::query(
        "INSERT INTO users (subject, last_seen_at, idp_groups, idp_groups_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(subject) DO UPDATE SET idp_groups = ?3,
           idp_groups_at = CASE WHEN idp_groups IS ?3 THEN idp_groups_at
                                ELSE MAX(COALESCE(idp_groups_at, 0), ?4) END",
    )
    .bind(&subject)
    .bind(now())
    .bind(&groups_json)
    .bind(chrono::Utc::now().timestamp() + 1)
    .execute(&mut *tx)
    .await?;

    // Keys whose rights exceed what the person holds now go; the rest are capped on each use.
    // With no groups and no space memberships, none of their keys stay usable, even if re-added.
    let keys: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, role, space_ids FROM api_keys WHERE created_by = ? AND (expires_at IS NULL OR expires_at > ?)",
    )
    .bind(&subject)
    .bind(now())
    .fetch_all(&mut *tx)
    .await?;
    let mut revoked = vec![];
    for (id, name, role, space_ids) in keys {
        let remove = (removed_all && member_rows == 0)
            || super::api_keys::exceeds_holder(&holder, &role, space_ids.as_deref(), &spaces);
        if remove {
            sqlx::query("DELETE FROM api_keys WHERE id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            revoked.push((id, name));
        }
    }

    // Invitations go where the person no longer administers the space.
    let invites: Vec<(String, String)> =
        sqlx::query_as("SELECT id, space_id FROM space_invites WHERE created_by = ?")
            .bind(&subject)
            .fetch_all(&mut *tx)
            .await?;
    let mut dropped_invites = 0u64;
    for (id, space) in invites {
        if holder.role_in(&space).is_none_or(|r| r < SpaceRole::Admin) {
            dropped_invites += sqlx::query("DELETE FROM space_invites WHERE id = ?")
                .bind(&id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }
    }

    // Approved device codes not yet collected go unless the person still holds what they grant.
    let grants: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, grant_json FROM device_authorizations WHERE api_key_id IS NULL AND grant_json IS NOT NULL
           AND json_valid(grant_json) AND json_extract(grant_json, '$.created_by') = ?",
    )
    .bind(&subject)
    .fetch_all(&mut *tx)
    .await?;
    let mut dropped_grants = 0u64;
    for (id, grant) in grants {
        let held = serde_json::from_str::<super::api_keys::Grant>(&grant)
            .is_ok_and(|g| super::device_auth::grant_held_by(&holder, &g));
        if !held {
            dropped_grants += sqlx::query(
                "DELETE FROM device_authorizations WHERE id = ? AND api_key_id IS NULL",
            )
            .bind(&id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
    }
    // Dropping all rights also drops unfinished uploads so they can't keep holding storage.
    let drop_uploads = groups.is_empty();
    tx.commit().await?;
    drop(_gate);
    if drop_uploads {
        super::media::drop_uploads_for_subject(&s, &subject, None).await?;
    }

    // Sockets reconnect with what the person holds now: their keys' (capped, or refused once
    // revoked) and, when their groups changed, their own.
    if changed || !revoked.is_empty() {
        let keys: Vec<String> = sqlx::query_scalar("SELECT id FROM api_keys WHERE created_by = ?")
            .bind(&subject)
            .fetch_all(&s.db)
            .await?;
        for id in keys.iter().chain(revoked.iter().map(|(id, _)| id)) {
            s.hub.close_subject(&format!("apikey:{id}"));
            s.touched.lock().remove(&format!("apikey:{id}"));
        }
    }
    if changed {
        s.hub.close_subject(&subject);
    }

    if changed || !revoked.is_empty() || dropped_invites > 0 || dropped_grants > 0 {
        for (id, name) in &revoked {
            audit::record(
                &s,
                Some(&p),
                "api_key.revoked",
                Some(id),
                json!({ "name": name, "created_by": subject, "reason": "rights_lost" }),
            )
            .await;
        }
        audit::record(
            &s,
            Some(&p),
            "user.access_set",
            Some(&subject),
            json!({ "groups": groups, "revoked_api_keys": revoked.len(), "dropped_invites": dropped_invites, "dropped_grants": dropped_grants }),
        )
        .await;
    }
    Ok(Json(json!({
        "revoked_api_keys": revoked.len(),
        "dropped_invites": dropped_invites,
        "dropped_grants": dropped_grants,
    })))
}
