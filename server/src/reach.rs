//! Reach and availability: which teams reach which screens, and which playlists show on them.

use std::collections::{HashMap, HashSet};

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    schedule::Entry,
    state::AppState,
};

#[derive(Clone, Debug, Default)]
pub struct TeamInfo {
    pub name: String,
    pub all: bool,
    pub content_groups: HashSet<String>,
}

/// How an entry matches a screen; higher beats lower within a tier.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    TeamWide,
    ContentGroup,
    Screen,
}

/// A snapshot of the org's content groups and reach, loaded per request.
#[derive(Default)]
pub struct World {
    pub teams: HashMap<String, TeamInfo>,
    pub screen_content_groups: HashMap<String, HashSet<String>>,
    pub playlist_content_groups: HashMap<String, HashSet<String>>,
    /// Every team a playlist is assigned to (always at least one).
    pub playlist_teams: HashMap<String, HashSet<String>>,
}

impl World {
    pub async fn load(s: &AppState) -> ApiResult<World> {
        let mut w = World::default();
        let teams: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, name, screen_access FROM teams")
                .fetch_all(&s.db)
                .await?;
        for (id, name, access) in teams {
            w.teams.insert(
                id,
                TeamInfo {
                    name,
                    all: access == "all",
                    content_groups: HashSet::new(),
                },
            );
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT team_id, content_group_id FROM team_content_groups")
                .fetch_all(&s.db)
                .await?;
        for (team, content_group) in rows {
            if let Some(t) = w.teams.get_mut(&team) {
                t.content_groups.insert(content_group);
            }
        }
        let screens: Vec<(String,)> = sqlx::query_as("SELECT id FROM screens")
            .fetch_all(&s.db)
            .await?;
        for (id,) in screens {
            w.screen_content_groups.insert(id, HashSet::new());
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT screen_id, content_group_id FROM screen_content_groups")
                .fetch_all(&s.db)
                .await?;
        for (screen, content_group) in rows {
            w.screen_content_groups
                .entry(screen)
                .or_default()
                .insert(content_group);
        }
        let playlists: Vec<(String,)> = sqlx::query_as("SELECT id FROM playlists")
            .fetch_all(&s.db)
            .await?;
        for (id,) in playlists {
            w.playlist_content_groups.insert(id.clone(), HashSet::new());
            w.playlist_teams.insert(id, HashSet::new());
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT playlist_id, team_id FROM playlist_teams")
                .fetch_all(&s.db)
                .await?;
        for (pl, team) in rows {
            w.playlist_teams.entry(pl).or_default().insert(team);
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT playlist_id, content_group_id FROM playlist_content_groups")
                .fetch_all(&s.db)
                .await?;
        for (pl, content_group) in rows {
            w.playlist_content_groups
                .entry(pl)
                .or_default()
                .insert(content_group);
        }
        Ok(w)
    }

    fn content_groups_of(&self, screen: &str) -> Option<&HashSet<String>> {
        self.screen_content_groups.get(screen)
    }

    pub fn ungrouped(&self, screen: &str) -> bool {
        self.content_groups_of(screen).is_none_or(|t| t.is_empty())
    }

    /// Ungrouped screens grant nothing: no team reaches them, `screen_access: all` included.
    pub fn reaches(&self, team: &str, screen: &str) -> bool {
        let (Some(t), Some(content_groups)) =
            (self.teams.get(team), self.content_groups_of(screen))
        else {
            return false;
        };
        !content_groups.is_empty() && (t.all || !t.content_groups.is_disjoint(content_groups))
    }

    pub fn screen_teams(&self, screen: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .teams
            .keys()
            .filter(|t| self.reaches(t, screen))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    pub fn team_screens(&self, team: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .screen_content_groups
            .keys()
            .filter(|s| self.reaches(team, s))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    pub fn available_on(&self, screen: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .playlist_content_groups
            .keys()
            .filter(|p| crate::access::playlist_available(self, p, screen))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Screens a playlist is available on.
    pub fn playlist_screens(&self, playlist: &str) -> Vec<String> {
        self.screen_content_groups
            .keys()
            .filter(|s| crate::access::playlist_available(self, playlist, s))
            .cloned()
            .collect()
    }

    pub fn playlist_in_team(&self, playlist: &str, team: &str) -> bool {
        self.playlist_teams
            .get(playlist)
            .is_some_and(|t| t.contains(team))
    }

    pub fn playlist_team_ids(&self, playlist: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .playlist_teams
            .get(playlist)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// Whether `team` may put the content group `content_group` on its playlists or entries.
    pub fn team_holds(&self, team: &str, content_group: &str) -> bool {
        self.teams
            .get(team)
            .is_some_and(|t| t.all || t.content_groups.contains(content_group))
    }

    /// How an entry targets a screen, ignoring reach and availability.
    pub fn target(&self, e: &Entry, screen: &str) -> Option<Match> {
        if e.screen_ids.is_empty() && e.content_group_ids.is_empty() {
            return Some(Match::TeamWide);
        }
        if e.screen_ids.iter().any(|s| s == screen) {
            return Some(Match::Screen);
        }
        let content_groups = self.content_groups_of(screen)?;
        e.content_group_ids
            .iter()
            .any(|t| content_groups.contains(t))
            .then_some(Match::ContentGroup)
    }

    /// Whether an entry plays on a screen: its team reaches the screen, it targets it, and its playlist
    /// (if any) is available there. Ungrouped screens play nothing.
    pub fn applies(&self, e: &Entry, screen: &str) -> Option<Match> {
        if self.ungrouped(screen) || !self.reaches(&e.team_id, screen) {
            return None;
        }
        if e.playlist_id
            .as_deref()
            .is_some_and(|p| !crate::access::playlist_available(self, p, screen))
        {
            return None;
        }
        self.target(e, screen)
    }
}

impl Principal {
    pub fn sees_screen(&self, w: &World, screen: &str) -> bool {
        crate::access::can_see_screen(self, w, screen)
    }

    pub fn operates_screen(&self, w: &World, screen: &str) -> bool {
        crate::access::can_operate_screen(self, w, screen)
    }

    /// The team an operator acts for on a screen (for the activity log).
    pub fn acting_team(&self, w: &World, screen: &str) -> Option<String> {
        self.memberships
            .iter()
            .find(|m| m.role >= crate::auth::Role::Editor && w.reaches(&m.team_id, screen))
            .map(|m| m.team_id.clone())
    }

    pub fn edits_team(&self, team: &str) -> bool {
        self.role_in(team)
            .is_some_and(|r| r >= crate::auth::Role::Editor)
    }

    /// 404 if the caller can't see the screen, 403 if they see it but can't operate it.
    pub fn require_operate(&self, w: &World, screen: &str) -> ApiResult<()> {
        crate::access::require_operate_screen(self, w, screen)
    }

    /// Server admin, or a `monitor` key (which may read metrics and nothing else).
    pub fn require_monitor(&self) -> ApiResult<()> {
        crate::access::require_monitor(self)
    }

    pub fn require_admin(&self) -> ApiResult<()> {
        crate::access::require_admin(self)
    }
}

/// Teams reaching a screen, straight from the database (for broadcasts outside a request).
pub async fn screen_team_ids(s: &AppState, screen: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM teams WHERE screen_access = 'all' AND EXISTS (SELECT 1 FROM screen_content_groups WHERE screen_id = ?1) \
         UNION SELECT tt.team_id FROM team_content_groups tt JOIN screen_content_groups st ON st.content_group_id = tt.content_group_id WHERE st.screen_id = ?1",
    )
    .bind(screen)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Validates content group ids: all must exist. Returns them deduplicated.
pub async fn check_content_groups(s: &AppState, ids: &[String]) -> ApiResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = vec![];
    for id in ids {
        if !seen.insert(id.clone()) {
            continue;
        }
        let found: Option<(String,)> = sqlx::query_as("SELECT id FROM content_groups WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await?;
        if found.is_none() {
            return Err(ApiError::unprocessable(
                "invalid_content_group",
                format!("content group {id} does not exist"),
            )
            .because("content_group_unknown")
            .with("content_group", id));
        }
        out.push(id.clone());
    }
    Ok(out)
}
