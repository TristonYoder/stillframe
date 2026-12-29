//! Snapshot of spaces, groups, members + playlists; what plays where.

use std::collections::{HashMap, HashSet};

use crate::{
    error::{ApiError, ApiResult},
    schedule::Entry,
    state::AppState,
};

#[derive(Clone, Debug, Default)]
pub struct SpaceInfo {
    pub name: String,
    /// All screens are in it.
    pub everyone: bool,
    pub position: i64,
}

/// The group of every screen.
pub const ALL_GROUP: &str = "all";
/// Prefix of the group of every screen in one space.
pub const SPACE_GROUP: &str = "space:";

/// A stored group: id, name, background, its skipped screens, when it was set.
type GroupRow = (String, String, Option<String>, String, Option<String>);

#[derive(Clone, Debug, Default)]
pub struct GroupInfo {
    pub name: String,
    pub spaces: HashSet<String>,
    pub screens: HashSet<String>,
    /// `all` or `space:<id>`: its members follow from spaces and can't be edited.
    pub automatic: bool,
    pub fallback: Option<String>,
    /// Members the background leaves alone.
    pub fallback_skip: HashSet<String>,
    pub fallback_set_at: String,
}

/// How an entry gets to a screen. Naming the screen beats naming a group it is in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reach {
    Group,
    Screen,
}

#[derive(Default)]
pub struct World {
    pub spaces: HashMap<String, SpaceInfo>,
    /// Every screen, with every space it is in (Everyone spaces included).
    pub screen_spaces: HashMap<String, HashSet<String>>,
    pub playlist_space: HashMap<String, String>,
    /// Stored and automatic screen groups.
    pub groups: HashMap<String, GroupInfo>,
}

impl World {
    pub async fn load(s: &AppState) -> ApiResult<World> {
        let mut w = World::default();
        let spaces: Vec<(String, String, bool, i64)> =
            sqlx::query_as("SELECT id, name, everyone, position FROM spaces")
                .fetch_all(&s.db)
                .await?;
        for (id, name, everyone, position) in spaces {
            w.spaces.insert(
                id,
                SpaceInfo {
                    name,
                    everyone,
                    position,
                },
            );
        }
        let screens: Vec<String> = sqlx::query_scalar("SELECT id FROM screens")
            .fetch_all(&s.db)
            .await?;
        for id in screens {
            w.add_screen(&id, std::iter::empty());
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT screen_id, space_id FROM screen_spaces")
                .fetch_all(&s.db)
                .await?;
        for (screen, space) in rows {
            w.screen_spaces.entry(screen).or_default().insert(space);
        }
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, space_id FROM playlists")
            .fetch_all(&s.db)
            .await?;
        w.playlist_space = rows.into_iter().collect();

        let custom: Vec<GroupRow> = sqlx::query_as(
            "SELECT id, name, fallback_playlist_id, fallback_skip_screen_ids, fallback_set_at FROM screen_groups",
        )
        .fetch_all(&s.db)
        .await?;
        w.add_automatic_groups();
        for (id, name, fallback, skip, set_at) in custom {
            let automatic = id == ALL_GROUP || id.starts_with(SPACE_GROUP);
            if automatic && !w.groups.contains_key(&id) {
                continue;
            }
            let g = w.groups.entry(id).or_default();
            if !automatic {
                g.name = name;
            }
            g.fallback = fallback;
            g.fallback_skip = serde_json::from_str(&skip).unwrap_or_default();
            g.fallback_set_at = set_at.unwrap_or_default();
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT group_id, space_id FROM screen_group_spaces")
                .fetch_all(&s.db)
                .await?;
        for (group, space) in rows {
            if let Some(g) = w.groups.get_mut(&group) {
                g.spaces.insert(space);
            }
        }
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT group_id, screen_id FROM screen_group_screens")
                .fetch_all(&s.db)
                .await?;
        for (group, screen) in rows {
            if let Some(g) = w.groups.get_mut(&group) {
                g.screens.insert(screen);
            }
        }
        Ok(w)
    }

    /// Records a screen in these spaces, plus every Everyone space.
    pub fn add_screen<'a>(&mut self, screen: &str, spaces: impl IntoIterator<Item = &'a str>) {
        let mut set: HashSet<String> = spaces.into_iter().map(String::from).collect();
        set.extend(
            self.spaces
                .iter()
                .filter(|(_, s)| s.everyone)
                .map(|(id, _)| id.clone()),
        );
        self.screen_spaces.insert(screen.to_string(), set);
    }

    /// `all` and one group per space, from the spaces and screens recorded so far.
    pub fn add_automatic_groups(&mut self) {
        let all = GroupInfo {
            name: "All screens".into(),
            spaces: self.spaces.keys().cloned().collect(),
            screens: self.screen_spaces.keys().cloned().collect(),
            automatic: true,
            ..GroupInfo::default()
        };
        self.groups.insert(ALL_GROUP.into(), all);
        let per_space: Vec<(String, GroupInfo)> = self
            .spaces
            .iter()
            .map(|(id, space)| {
                let group = GroupInfo {
                    name: format!("All screens in {}", space.name),
                    spaces: [id.clone()].into(),
                    screens: self.space_screens(id).into_iter().collect(),
                    automatic: true,
                    ..GroupInfo::default()
                };
                (format!("{SPACE_GROUP}{id}"), group)
            })
            .collect();
        self.groups.extend(per_space);
    }

    pub fn spaceless(&self, screen: &str) -> bool {
        self.screen_spaces.get(screen).is_none_or(HashSet::is_empty)
    }

    pub fn spaces_of(&self, screen: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .screen_spaces
            .get(screen)
            .into_iter()
            .flatten()
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    pub fn screen_in(&self, screen: &str, space: &str) -> bool {
        self.screen_spaces
            .get(screen)
            .is_some_and(|s| s.contains(space))
    }

    pub fn space_screens(&self, space: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .screen_spaces
            .keys()
            .filter(|sc| self.screen_in(sc, space))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    pub fn available_on(&self, screen: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .playlist_space
            .keys()
            .filter(|p| crate::access::playlist_available(self, p, screen))
            .cloned()
            .collect();
        ids.sort();
        ids
    }

    /// The groups a screen is in.
    pub fn groups_of(&self, screen: &str) -> Vec<String> {
        self.groups
            .iter()
            .filter(|(_, g)| g.screens.contains(screen))
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn in_group(&self, screen: &str, group: &str) -> bool {
        self.groups
            .get(group)
            .is_some_and(|g| g.screens.contains(screen))
    }

    /// Every screen an entry names, by itself or through a group, whether or not it plays there.
    pub fn named_screens(&self, e: &Entry) -> HashSet<String> {
        let mut out: HashSet<String> = e
            .screen_ids
            .iter()
            .filter(|s| self.screen_spaces.contains_key(*s))
            .cloned()
            .collect();
        for g in e.group_ids.iter().filter_map(|g| self.groups.get(g)) {
            out.extend(g.screens.iter().cloned());
        }
        out
    }

    /// Whether entry plays + `Reach`; unspaced/skipped no; playlist checks.
    pub fn applies(&self, e: &Entry, screen: &str) -> Option<Reach> {
        if self.spaceless(screen) || e.skip_screen_ids.iter().any(|s| s == screen) {
            return None;
        }
        let playlist = e.playlist_id.as_deref();
        if e.screen_ids.iter().any(|s| s == screen)
            && playlist.is_none_or(|p| crate::access::playlist_available(self, p, screen))
        {
            return Some(Reach::Screen);
        }
        e.group_ids
            .iter()
            .any(|g| {
                self.in_group(screen, g)
                    && playlist.is_none_or(|p| crate::access::playlist_on_group(self, p, g))
            })
            .then_some(Reach::Group)
    }

    /// Whether a group's background is meant for this member.
    pub fn background_applies(&self, group: &str, screen: &str) -> bool {
        self.groups.get(group).is_some_and(|g| {
            g.screens.contains(screen)
                && !g.fallback_skip.contains(screen)
                && !self.spaceless(screen)
                && g.fallback
                    .as_deref()
                    .is_some_and(|p| crate::access::playlist_on_group(self, p, group))
        })
    }

    /// The groups offering a screen a background, the newest first.
    pub fn background_groups(&self, screen: &str) -> Vec<&str> {
        let mut ids: Vec<(&str, &str)> = self
            .groups
            .iter()
            .filter(|(id, _)| self.background_applies(id, screen))
            .map(|(id, g)| (g.fallback_set_at.as_str(), id.as_str()))
            .collect();
        ids.sort_by(|a, b| b.cmp(a));
        ids.into_iter().map(|(_, id)| id).collect()
    }

    /// What plays on a screen when nothing is scheduled: its own background, else a group's.
    pub fn background(&self, screen: &str, own: Option<&str>) -> Option<String> {
        own.filter(|p| crate::access::playlist_available(self, p, screen))
            .map(String::from)
            .or_else(|| {
                let group = self.background_groups(screen).into_iter().next()?;
                self.groups.get(group)?.fallback.clone()
            })
    }

    /// Override holds; group overrides need membership + playlist on group.
    pub fn override_holds(
        &self,
        screen: &str,
        playlist: Option<&str>,
        group: Option<&str>,
    ) -> bool {
        match group {
            None => playlist.is_none_or(|p| crate::access::playlist_available(self, p, screen)),
            Some(g) => {
                self.in_group(screen, g)
                    && playlist.is_none_or(|p| {
                        !self.spaceless(screen) && crate::access::playlist_on_group(self, p, g)
                    })
            }
        }
    }
}

/// Non-Everyone spaces for `ids`, from DB; for outside-request broadcasts.
pub async fn without_everyone(s: &AppState, ids: &[String]) -> ApiResult<Vec<String>> {
    without_everyone_conn(&mut *s.db.acquire().await?, ids).await
}

/// The same on the caller's connection, for use inside a transaction.
pub async fn without_everyone_conn(
    conn: &mut sqlx::SqliteConnection,
    ids: &[String],
) -> ApiResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM spaces WHERE NOT everyone AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(ids)?)
    .fetch_all(conn)
    .await?)
}

pub async fn screen_space_ids(s: &AppState, screen: &str) -> ApiResult<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT space_id FROM screen_spaces WHERE screen_id = ?1
         UNION SELECT id FROM spaces WHERE everyone AND EXISTS (SELECT 1 FROM screens WHERE id = ?1)",
    )
    .bind(screen)
    .fetch_all(&s.db)
    .await?)
}

/// Validates space ids: all must exist. Returns them deduplicated.
pub async fn check_spaces(s: &AppState, ids: &[String]) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for id in ids {
        if out.contains(id) {
            continue;
        }
        let found: Option<String> = sqlx::query_scalar("SELECT id FROM spaces WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await?;
        if found.is_none() {
            return Err(unknown_space(id));
        }
        out.push(id.clone());
    }
    Ok(out)
}

pub fn unknown_space(id: &str) -> ApiError {
    ApiError::unprocessable(
        "invalid_space",
        format!("Space {id} doesn't exist. Refresh and pick another."),
    )
    .because("space_unknown")
    .with("space", id)
}
