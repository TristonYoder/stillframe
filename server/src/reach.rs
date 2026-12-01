//! A snapshot of spaces and what is in them: which screens are in which, and which playlists show where.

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

#[derive(Default)]
pub struct World {
    pub spaces: HashMap<String, SpaceInfo>,
    /// Every screen, with every space it is in (Everyone spaces included).
    pub screen_spaces: HashMap<String, HashSet<String>>,
    pub playlist_space: HashMap<String, String>,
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
        let screens: Vec<(String,)> = sqlx::query_as("SELECT id FROM screens")
            .fetch_all(&s.db)
            .await?;
        for (id,) in screens {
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

    pub fn spaceless(&self, screen: &str) -> bool {
        self.screen_spaces.get(screen).is_none_or(|s| s.is_empty())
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

    /// Screens a playlist is available on.
    pub fn playlist_screens(&self, playlist: &str) -> Vec<String> {
        self.screen_spaces
            .keys()
            .filter(|s| crate::access::playlist_available(self, playlist, s))
            .cloned()
            .collect()
    }

    /// Whether an entry plays on a screen: it names it, the screen is in a space, and its playlist (if any) is
    /// available there.
    pub fn applies(&self, e: &Entry, screen: &str) -> bool {
        e.screen_ids.iter().any(|s| s == screen)
            && !self.spaceless(screen)
            && e.playlist_id
                .as_deref()
                .is_none_or(|p| crate::access::playlist_available(self, p, screen))
    }
}

/// The spaces a screen is in, straight from the database (for broadcasts outside a request).
pub async fn screen_space_ids(s: &AppState, screen: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT space_id FROM screen_spaces WHERE screen_id = ?1
         UNION SELECT id FROM spaces WHERE everyone AND EXISTS (SELECT 1 FROM screens WHERE id = ?1)",
    )
    .bind(screen)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Validates space ids: all must exist. Returns them deduplicated.
pub async fn check_spaces(s: &AppState, ids: &[String]) -> ApiResult<Vec<String>> {
    let mut out: Vec<String> = vec![];
    for id in ids {
        if out.contains(id) {
            continue;
        }
        let found: Option<(String,)> = sqlx::query_as("SELECT id FROM spaces WHERE id = ?")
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
    ApiError::unprocessable("invalid_space", format!("space {id} does not exist"))
        .because("space_unknown")
        .with("space", id)
}
