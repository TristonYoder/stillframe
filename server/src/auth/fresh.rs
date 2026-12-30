//! Re-checks of the caller's access inside the write that depends on it.

use super::*;

/// The caller as they are now. The principal is resolved from the token before the request
/// body arrives, and a body can be held back while the person loses access, so write routes
/// call this once the body is in, then run their usual checks on the result. Users get their
/// org role and space memberships re-read, and API keys are held again to what their creator
/// holds now.
pub async fn refreshed(state: &AppState, p: &Principal) -> ApiResult<Principal> {
    let mut conn = state.db.acquire().await?;
    require_fresh_key_conn(&mut conn, p).await?;
    if p.kind == Kind::ApiKey {
        drop(conn);
        return key_by_subject(state, &p.subject).await.map_err(|e| {
            if e.status == axum::http::StatusCode::UNAUTHORIZED {
                ApiError::access_changed()
            } else {
                e
            }
        });
    }
    if p.kind != Kind::User {
        return Ok(p.clone());
    }
    require_fresh_user_conn(&mut conn, p).await?;
    let Some(current) = last_known_roles_conn(&mut conn, state, &p.subject).await? else {
        return Err(ApiError::access_changed());
    };
    Ok(Principal {
        org_role: current.org_role,
        memberships: current.memberships,
        ..p.clone()
    })
}

/// Refuses a stale user token when the gateway has pushed newer access for this person.
/// This closes the in-flight grant window: a request parsed before removal must not write after.
pub async fn require_fresh_user_conn(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
) -> ApiResult<()> {
    if p.kind != Kind::User {
        return Ok(());
    }
    let Some(iat) = p.token_iat else {
        return Ok(());
    };
    let at: Option<i64> = sqlx::query_scalar("SELECT idp_groups_at FROM users WHERE subject = ?")
        .bind(&p.subject)
        .fetch_optional(&mut *conn)
        .await?;
    if at.is_some_and(|at| iat < at) {
        return Err(ApiError::access_changed());
    }
    Ok(())
}

/// For API-key principals, the key row must still exist (and not be expired) inside the granting tx.
pub async fn require_fresh_key_conn(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
) -> ApiResult<()> {
    let Some(id) = p.subject.strip_prefix("apikey:") else {
        return Ok(());
    };
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT expires_at FROM api_keys WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    match row {
        Some((exp,)) if exp.as_deref().is_none_or(|e| e > now().as_str()) => Ok(()),
        _ => Err(ApiError::access_changed()),
    }
}

pub(super) async fn memberships_of(
    state: &AppState,
    subject: &str,
    groups: &[String],
) -> Result<Vec<Membership>, ApiError> {
    let mut conn = state.db.acquire().await?;
    memberships_of_conn(&mut conn, subject, groups).await
}

/// Space roles: membership, then Everyone. Domain members always reach Everyone spaces.
async fn memberships_of_conn(
    conn: &mut sqlx::SqliteConnection,
    subject: &str,
    groups: &[String],
) -> Result<Vec<Membership>, ApiError> {
    let domain_member = groups.iter().any(|g| g == DOMAIN_MEMBER_GROUP);
    let spaces: Vec<(String, String, bool, Option<String>)> = sqlx::query_as(
        "SELECT s.id, s.name, s.everyone, m.role FROM spaces s
         LEFT JOIN space_members m ON m.space_id = s.id AND m.subject = ?
         ORDER BY s.position, s.name",
    )
    .bind(subject)
    .fetch_all(&mut *conn)
    .await?;
    let granted: Vec<(String, String, bool, Option<SpaceRole>)> = spaces
        .into_iter()
        .map(|(id, name, everyone, member)| {
            let role = member.as_deref().and_then(SpaceRole::parse);
            (id, name, everyone, role)
        })
        .collect();
    // Anyone with a role somewhere has their highest one in an Everyone space, up to editor.
    let shared = granted
        .iter()
        .filter_map(|(.., role)| *role)
        .max()
        .map(|r| r.min(SpaceRole::Editor))
        .max(domain_member.then_some(SpaceRole::Operator));
    Ok(granted
        .into_iter()
        .filter_map(|(space_id, space_name, everyone, role)| {
            let role = if everyone { role.max(shared) } else { role };
            role.map(|role| Membership {
                space_id,
                space_name,
                role,
            })
        })
        .collect())
}

pub(crate) async fn roles_for_groups_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    subject: &str,
    groups: &[String],
) -> ApiResult<Principal> {
    let org_role = state.oidc.as_ref().and_then(|o| o.org_role_for(groups));
    let memberships = memberships_of_conn(conn, subject, groups).await?;
    Ok(Principal {
        kind: Kind::User,
        subject: subject.to_string(),
        display_name: None,
        email: None,
        org_role,
        memberships,
        node_id: None,
        monitor: false,
        monitor_metrics: false,
        token_exp: None,
        token_iat: None,
        owner: None,
        guest_screen_id: None,
        service: false,
        acting_pairer: false,
    })
}

pub async fn last_known_roles_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    subject: &str,
) -> ApiResult<Option<Principal>> {
    if subject == BOOTSTRAP_SUBJECT {
        return Ok(Some(bootstrap_principal()));
    }
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(subject)
            .fetch_optional(&mut *conn)
            .await?;
    let groups: Vec<String> = match stored {
        Some(Some(groups)) => serde_json::from_str(&groups).unwrap_or_default(),
        _ if state.cfg.unknown_groups == crate::config::UnknownGroups::Empty => vec![],
        _ => return Ok(None),
    };
    Ok(Some(
        roles_for_groups_conn(conn, state, subject, &groups).await?,
    ))
}

/// `(role, space_ids, created_by)` of the calling key; `access_changed` when it is gone.
async fn key_grant_row(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
) -> ApiResult<(String, Option<String>, String)> {
    let Some(key_id) = p.subject.strip_prefix("apikey:") else {
        return Err(ApiError::access_changed());
    };
    let (role, space_ids, created_by, pairing): (String, Option<String>, String, bool) =
        sqlx::query_as("SELECT role, space_ids, created_by, pairing FROM api_keys WHERE id = ?")
            .bind(key_id)
            .fetch_optional(conn)
            .await?
            .ok_or_else(ApiError::access_changed)?;
    if !p.acting_pairer {
        return Ok((role, space_ids, created_by));
    }
    if !pairing {
        return Err(ApiError::access_changed());
    }
    // Admin of the pairing spaces only; `KeyGrant` still caps that at what the creator holds.
    let spaces: Vec<&str> = p.memberships.iter().map(|m| m.space_id.as_str()).collect();
    Ok((
        "admin".into(),
        Some(serde_json::to_string(&spaces)?),
        created_by,
    ))
}

/// `p` acting as a pairer, when it is a key with that scope and its maker still admins one of
/// its spaces.
pub async fn as_pairer(state: &AppState, p: &Principal) -> ApiResult<Option<Principal>> {
    let Some(key_id) = p.subject.strip_prefix("apikey:") else {
        return Ok(None);
    };
    let row: Option<(Option<String>, String)> =
        sqlx::query_as("SELECT space_ids, created_by FROM api_keys WHERE id = ? AND pairing")
            .bind(key_id)
            .fetch_optional(&state.db)
            .await?;
    let Some((space_ids, created_by)) = row else {
        return Ok(None);
    };
    let mut conn = state.db.acquire().await?;
    let creator = last_known_roles_conn(&mut conn, state, &created_by).await?;
    // Unreadable list = none, never wider.
    let listed: Option<Vec<String>> =
        space_ids.map(|j| serde_json::from_str(&j).unwrap_or_default());
    let all: Vec<(String, String)> =
        sqlx::query_as("SELECT id, name FROM spaces ORDER BY position, name")
            .fetch_all(&mut *conn)
            .await?;
    let memberships: Vec<Membership> = all
        .into_iter()
        .filter(|(id, _)| listed.as_ref().is_none_or(|l| l.contains(id)))
        .filter(|(id, _)| {
            creator
                .as_ref()
                .is_none_or(|c| c.role_in(id).is_some_and(|r| r >= SpaceRole::Admin))
        })
        .map(|(space_id, space_name)| Membership {
            space_id,
            space_name,
            role: SpaceRole::Admin,
        })
        .collect();
    Ok((!memberships.is_empty()).then(|| Principal {
        org_role: None,
        memberships,
        monitor: false,
        acting_pairer: true,
        ..p.clone()
    }))
}

/// What a calling key may do now: its own role, capped by what its creator holds.
struct KeyGrant {
    role: SpaceRole,
    wanted: Option<Vec<String>>,
    creator: Option<Principal>,
}

impl KeyGrant {
    async fn load(
        conn: &mut sqlx::SqliteConnection,
        state: &AppState,
        role: SpaceRole,
        space_ids: Option<String>,
        created_by: &str,
    ) -> ApiResult<Self> {
        let creator = last_known_roles_conn(conn, state, created_by).await?;
        let wanted = space_ids.map(|j| serde_json::from_str(&j).unwrap_or_default());
        Ok(Self {
            role,
            wanted,
            creator,
        })
    }

    /// An admin key for every space, while its creator is an org admin.
    fn everywhere(&self) -> bool {
        self.role == SpaceRole::Admin
            && self.wanted.is_none()
            && self.creator.as_ref().is_none_or(Principal::is_org_admin)
    }

    fn role_in(&self, space_id: &str) -> Option<SpaceRole> {
        if self.everywhere() {
            return Some(SpaceRole::Admin);
        }
        if self
            .wanted
            .as_ref()
            .is_some_and(|w| !w.iter().any(|s| s == space_id))
        {
            return None;
        }
        let creator_role = match &self.creator {
            Some(c) => c.role_in(space_id),
            None => Some(self.role),
        };
        creator_role.map(|r| r.min(self.role))
    }
}

/// Recompute the caller's effective role in `space` from the DB inside a granting tx.
/// API keys must still exist. Users are checked against stored idp groups + space_members rows.
pub async fn require_fresh_space_role_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    space_id: &str,
    min: SpaceRole,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let (role, space_ids, created_by) = key_grant_row(conn, p).await?;
            if role == "monitor" {
                return Err(ApiError::access_changed());
            }
            let role = SpaceRole::parse(&role).ok_or_else(ApiError::access_changed)?;
            let grant = KeyGrant::load(conn, state, role, space_ids, &created_by).await?;
            let effective = grant.role_in(space_id);
            if effective.is_some_and(|r| r >= min) {
                Ok(())
            } else {
                Err(ApiError::access_changed())
            }
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::access_changed());
            };
            if current.role_in(space_id).is_some_and(|r| r >= min) {
                Ok(())
            } else {
                Err(ApiError::access_changed())
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::access_changed()),
    }
}

pub async fn require_fresh_org_admin_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let (role, space_ids, created_by) = key_grant_row(conn, p).await?;
            let creator = last_known_roles_conn(&mut *conn, state, &created_by).await?;
            let creator_admin = creator.as_ref().is_none_or(Principal::is_org_admin);
            let ok = role == "admin" && space_ids.is_none() && creator_admin;
            if ok {
                Ok(())
            } else {
                Err(ApiError::access_changed())
            }
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::access_changed());
            };
            if current.is_org_admin() {
                Ok(())
            } else {
                Err(ApiError::access_changed())
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::access_changed()),
    }
}

/// Recomputes whether the caller still has an organization role (editor or admin) inside a tx.
pub async fn require_fresh_org_editor_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => require_fresh_org_admin_conn(conn, state, p).await,
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::access_changed());
            };
            if current.org_role.is_some() {
                Ok(())
            } else {
                Err(ApiError::access_changed())
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::access_changed()),
    }
}

type WriteTx = sqlx::Transaction<'static, sqlx::Sqlite>;

/// A write transaction for a caller who still edits `space_id`.
pub async fn begin_space_edit(
    state: &AppState,
    p: &Principal,
    space_id: &str,
) -> ApiResult<WriteTx> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_space_role_conn(&mut tx, state, p, space_id, SpaceRole::Editor).await?;
    Ok(tx)
}

/// A write transaction for a caller who is still an org admin.
pub async fn begin_org_admin(state: &AppState, p: &Principal) -> ApiResult<WriteTx> {
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_org_admin_conn(&mut tx, state, p).await?;
    Ok(tx)
}

/// Admin of every one of `spaces`; an empty list needs an org admin.
pub async fn require_fresh_admin_of_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    spaces: &[String],
) -> ApiResult<()> {
    if spaces.is_empty() {
        return require_fresh_org_admin_conn(conn, state, p).await;
    }
    for space_id in spaces {
        require_fresh_space_role_conn(conn, state, p, space_id, SpaceRole::Admin).await?;
    }
    Ok(())
}

/// Recomputes the caller's effective role in any of `spaces` inside a granting tx.
/// An empty list only succeeds for an org admin. Returns `access_changed` when none hold `min`.
pub async fn require_fresh_any_space_role_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    spaces: &[String],
    min: SpaceRole,
) -> ApiResult<()> {
    require_fresh_key_conn(&mut *conn, p).await?;
    if p.kind == Kind::User {
        require_fresh_user_conn(&mut *conn, p).await?;
    }
    if spaces.is_empty() {
        return require_fresh_org_admin_conn(&mut *conn, state, p).await;
    }
    for space_id in spaces {
        match require_fresh_space_role_conn(&mut *conn, state, p, space_id, min).await {
            Ok(()) => return Ok(()),
            Err(e) if e.reason == Some("access_changed") => {}
            Err(e) => return Err(e),
        }
    }
    Err(ApiError::access_changed())
}

pub async fn require_fresh_pair_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    space_ids: Option<&[String]>,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let (role, key_space_ids, created_by) = key_grant_row(conn, p).await?;
            if role == "monitor" {
                return Err(ApiError::access_changed());
            }
            let role = SpaceRole::parse(&role).ok_or_else(ApiError::access_changed)?;
            let grant = KeyGrant::load(conn, state, role, key_space_ids, &created_by).await?;
            let can_pair = |sid: &str| grant.role_in(sid).is_some_and(|r| r >= SpaceRole::Admin);
            let can_pair_some = if grant.everywhere() {
                true
            } else {
                let spaces: Vec<(String,)> = sqlx::query_as("SELECT id FROM spaces")
                    .fetch_all(&mut *conn)
                    .await?;
                spaces.iter().any(|(sid,)| can_pair(sid))
            };
            if !can_pair_some {
                return Err(ApiError::access_changed());
            }
            if let Some(targets) = space_ids {
                if !targets.iter().all(|sid| can_pair(sid)) {
                    return Err(ApiError::access_changed());
                }
            }
            Ok(())
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::access_changed());
            };
            let can_pair = current.is_org_admin()
                || current
                    .memberships
                    .iter()
                    .any(|m| m.role >= SpaceRole::Admin);
            if !can_pair {
                return Err(ApiError::access_changed());
            }
            if let Some(targets) = space_ids {
                if !current.is_org_admin() {
                    for sid in targets {
                        if !current.role_in(sid).is_some_and(|r| r >= SpaceRole::Admin) {
                            return Err(ApiError::access_changed());
                        }
                    }
                }
            }
            Ok(())
        }
        Kind::Device | Kind::Guest => Err(ApiError::access_changed()),
    }
}
