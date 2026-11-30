//! Access decisions in one place. Routes call these instead of reaching for tables or assembling rules.
//! Every denial names the rule and, where useful, what fixes it.

use std::collections::HashSet;

use crate::{
    auth::{Principal, Role},
    error::{ApiError, ApiResult},
    library::{Access, Tree},
    reach::World,
};

/// The caller may see this screen.
pub fn can_see_screen(p: &Principal, w: &World, screen: &str) -> bool {
    p.server_admin || p.memberships.iter().any(|m| w.reaches(&m.team_id, screen))
}

/// The caller may operate this screen (a viewer sees it but may not operate it).
pub fn can_operate_screen(p: &Principal, w: &World, screen: &str) -> bool {
    p.server_admin
        || p.memberships
            .iter()
            .any(|m| m.role >= Role::Editor && w.reaches(&m.team_id, screen))
}

/// 404 when the screen is not visible to the caller, 403 when visible but not operable.
pub fn require_operate_screen(p: &Principal, w: &World, screen: &str) -> ApiResult<()> {
    if !can_see_screen(p, w, screen) {
        return Err(ApiError::not_found());
    }
    if !can_operate_screen(p, w, screen) {
        return Err(ApiError::forbidden()
            .because("screen_operator_required")
            .with("screen", screen));
    }
    Ok(())
}

/// Editor of any of these teams, or server admin.
pub fn can_edit_playlist_teams<'a>(
    p: &Principal,
    team_ids: impl IntoIterator<Item = &'a String>,
) -> bool {
    p.server_admin || team_ids.into_iter().any(|t| p.edits_team(t))
}

/// The caller may edit this playlist (editor of any of its teams, or server admin).
pub fn can_edit_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    w.playlist_teams
        .get(playlist)
        .is_some_and(|teams| can_edit_playlist_teams(p, teams))
}

/// Member of any of these teams.
pub fn can_view_playlist_teams<'a>(
    p: &Principal,
    team_ids: impl IntoIterator<Item = &'a String>,
) -> bool {
    team_ids.into_iter().any(|t| p.can_view(t))
}

/// The caller may view this playlist (member of any of its teams).
pub fn can_view_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    w.playlist_teams
        .get(playlist)
        .is_some_and(|teams| can_view_playlist_teams(p, teams))
}

/// A playlist is visible if the caller can view it, or it is available on a screen they can see.
pub fn can_see_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    can_view_playlist(p, w, playlist)
        || w.playlist_screens(playlist)
            .iter()
            .any(|s| can_see_screen(p, w, s))
}

/// Denial for a playlist the caller cannot see at all.
pub fn playlist_not_visible(playlist: &str) -> ApiError {
    ApiError::not_found()
        .because("playlist_not_visible")
        .with("playlist", playlist)
}

/// 404 when the caller is in none of the teams, 403 when they only view one.
pub fn require_edit_playlist_teams(
    p: &Principal,
    team_ids: &[String],
    playlist: Option<&str>,
) -> ApiResult<()> {
    if can_edit_playlist_teams(p, team_ids) {
        return Ok(());
    }
    let error = if can_view_playlist_teams(p, team_ids) {
        ApiError::forbidden()
            .because("playlist_edit_required")
            .with("team_ids", team_ids)
            .with("role", "editor")
    } else {
        ApiError::not_found().because("playlist_not_visible")
    };
    Err(match playlist {
        Some(playlist) => error.with("playlist", playlist),
        None => error,
    })
}

pub fn require_edit_playlist(p: &Principal, w: &World, playlist: &str) -> ApiResult<()> {
    if !can_edit_playlist(p, w, playlist) {
        return Err(ApiError::forbidden()
            .because("playlist_edit_required")
            .with("playlist", playlist)
            .with("team_ids", w.playlist_team_ids(playlist))
            .with("role", "editor"));
    }
    Ok(())
}

/// Whether a team may add media from `folder` to a playlist: its library lists the team.
pub fn team_reaches_folder(w: &World, tree: &Tree, team: &str, folder: &str) -> bool {
    w.teams.contains_key(team)
        && tree.folders.get(folder).is_some_and(|f| {
            tree.library_teams
                .get(&f.library_id)
                .is_some_and(|t| t.contains(team))
        })
}

/// Whether a team on the playlist may add media from this library.
pub fn can_add_library_media(
    w: &World,
    tree: &Tree,
    playlist_team_ids: &[String],
    library_id: &str,
) -> bool {
    let listed = tree.teams_of_library(library_id);
    playlist_team_ids
        .iter()
        .any(|t| listed.contains(t) && w.teams.contains_key(t))
}

/// Media ids a team may add to its playlists, from the media rows (id and folder) supplied by the caller.
pub fn usable_media_ids(
    w: &World,
    tree: &Tree,
    team: &str,
    rows: &[(String, Option<String>)],
) -> HashSet<String> {
    rows.iter()
        .filter(|(_, folder)| {
            folder
                .as_deref()
                .is_some_and(|f| team_reaches_folder(w, tree, team, f))
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Denial for media that cannot be added to a playlist: the library to put the team on, by id and name.
pub fn media_not_addable(
    media_id: &str,
    library_id: &str,
    library_name: &str,
    team_ids: &[String],
) -> ApiError {
    ApiError::unprocessable(
        "invalid_playlist",
        format!("media {media_id} is in library {library_name} which none of the playlist's teams may add from"),
    )
    .because("media_unreachable")
    .with("media", media_id)
    .with("library", library_id)
    .with("library_name", library_name)
    .with("team_ids", team_ids)
}

/// Whether the caller may add this media to a playlist shared with `playlist_team_ids`.
/// Media already in the playlist is always allowed by the caller (checked separately by the route).
pub fn media_addable_by_playlist_teams(
    w: &World,
    tree: &Tree,
    playlist_team_ids: &[String],
    m: &crate::models::Media,
) -> bool {
    tree.folders
        .get(m.folder_id.as_deref().unwrap_or(""))
        .is_some_and(|f| can_add_library_media(w, tree, playlist_team_ids, &f.library_id))
}

/// Folder access for a principal, with the library-team rule.
pub fn folder_access(p: &Principal, w: &World, tree: &Tree, folder: &str) -> Access {
    if !tree.folders.contains_key(folder) {
        return Access::None;
    }
    if p.server_admin {
        return Access::Edit;
    }
    p.memberships.iter().fold(Access::None, |best, m| {
        if team_reaches_folder(w, tree, &m.team_id, folder) {
            best.max(if m.role >= Role::Editor {
                Access::Edit
            } else {
                Access::View
            })
        } else {
            best
        }
    })
}

pub fn require_folder(
    p: &Principal,
    w: &World,
    tree: &Tree,
    folder: &str,
    min: Access,
) -> ApiResult<()> {
    match folder_access(p, w, tree, folder) {
        Access::None => Err(ApiError::not_found()
            .because("folder_unknown")
            .with("folder", folder)),
        a if a >= min => Ok(()),
        _ => Err(ApiError::forbidden()
            .because("folder_edit_required")
            .with("folder", folder)),
    }
}

/// A playlist is available on a screen when it and the screen share a content group.
pub fn playlist_available(w: &World, playlist: &str, screen: &str) -> bool {
    match (
        w.playlist_content_groups.get(playlist),
        w.screen_content_groups.get(screen),
    ) {
        (Some(p), Some(s)) => !p.is_disjoint(s),
        _ => false,
    }
}

/// Denial for a playlist that cannot be used on this screen: the groups that would have to match.
pub fn playlist_unavailable(
    w: &World,
    playlist: &str,
    screen: &str,
    reason: &'static str,
) -> ApiError {
    let groups = |set: Option<&HashSet<String>>| -> Vec<String> {
        let mut ids: Vec<String> = set.into_iter().flatten().cloned().collect();
        ids.sort();
        ids
    };
    ApiError::unprocessable(
        "playlist_unavailable",
        "playlist is not available on this screen",
    )
    .because(reason)
    .with("playlist", playlist)
    .with("screen", screen)
    .with(
        "playlist_content_groups",
        groups(w.playlist_content_groups.get(playlist)),
    )
    .with(
        "screen_content_groups",
        groups(w.screen_content_groups.get(screen)),
    )
}

/// Denial for a playlist not shared with any team the caller edits.
pub fn playlist_not_team(w: &World, playlist: &str) -> ApiError {
    ApiError::unprocessable(
        "playlist_unavailable",
        "playlist is not one of your team's playlists",
    )
    .because("not_team_playlist")
    .with("playlist", playlist)
    .with("team_ids", w.playlist_team_ids(playlist))
    .with("role", "editor")
}

/// Only a server admin may change which teams may add a library's media.
pub fn can_change_library_teams(p: &Principal) -> bool {
    p.server_admin
}

pub fn require_change_library_teams(p: &Principal, library: &str) -> ApiResult<()> {
    if can_change_library_teams(p) {
        Ok(())
    } else {
        Err(ApiError::forbidden()
            .because("admin_required")
            .with("library", library)
            .with("role", "admin"))
    }
}

/// The teams a playlist can be shared with: unique, known, and including one the caller edits.
/// `keep_own` is the update rule (replace the last team you edit and you lose the playlist).
pub fn check_playlist_teams(
    p: &Principal,
    ids: &[String],
    known: &HashSet<String>,
    keep_own: bool,
    playlist: Option<&str>,
) -> ApiResult<Vec<String>> {
    let mut teams: Vec<String> = vec![];
    for id in ids {
        if !teams.contains(id) {
            teams.push(id.clone());
        }
    }
    if teams.is_empty() {
        return Err(ApiError::unprocessable(
            "playlist_needs_team",
            "a playlist must be shared with at least one team",
        )
        .because("team_required")
        .with("team_ids", ids));
    }
    for t in &teams {
        if !known.contains(t) {
            return Err(ApiError::unprocessable(
                "unknown_team",
                format!("team {t} does not exist"),
            )
            .because("team_unknown")
            .with("team", t)
            .with("team_ids", &teams));
        }
    }
    if keep_own && !can_edit_playlist_teams(p, &teams) {
        return Err(ApiError::unprocessable(
            "playlist_needs_your_team",
            "keep at least one team you edit, or you could not change the playlist again",
        )
        .because("your_team_required")
        .with("team_ids", &teams)
        .with("role", "editor"));
    }
    if !keep_own {
        require_edit_playlist_teams(p, &teams, playlist)?;
    }
    Ok(teams)
}

/// The caller is a server admin.
pub fn require_admin(p: &Principal) -> ApiResult<()> {
    if p.server_admin {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("admin_required"))
    }
}

/// The caller is a server admin or a monitor key.
pub fn require_monitor(p: &Principal) -> ApiResult<()> {
    if p.server_admin || p.monitor {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("admin_required"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::{Kind, Membership},
        library::FolderRow,
        reach::TeamInfo,
    };

    fn world() -> World {
        let mut w = World::default();
        w.teams.insert(
            "t1".into(),
            TeamInfo {
                name: "A".into(),
                all: false,
                content_groups: ["g1".into()].into(),
            },
        );
        w.teams.insert(
            "t2".into(),
            TeamInfo {
                name: "B".into(),
                all: false,
                content_groups: ["g2".into()].into(),
            },
        );
        w.screen_content_groups
            .insert("s1".into(), ["g1".into()].into());
        w.screen_content_groups
            .insert("s2".into(), ["g2".into()].into());
        w.playlist_teams.insert("p1".into(), ["t1".into()].into());
        w.playlist_content_groups
            .insert("p1".into(), ["g1".into()].into());
        w.playlist_teams.insert("p2".into(), ["t2".into()].into());
        w.playlist_content_groups
            .insert("p2".into(), ["g2".into()].into());
        w
    }

    fn tree() -> Tree {
        let mut t = Tree::default();
        t.folders.insert(
            "f1".into(),
            FolderRow {
                id: "f1".into(),
                library_id: "lib1".into(),
                parent_id: None,
                name: "A".into(),
                created_at: "now".into(),
            },
        );
        t.folders.insert(
            "f2".into(),
            FolderRow {
                id: "f2".into(),
                library_id: "lib2".into(),
                parent_id: None,
                name: "B".into(),
                created_at: "now".into(),
            },
        );
        t.library_teams.insert("lib1".into(), ["t1".into()].into());
        t
    }

    fn user(team: &str, role: Role) -> Principal {
        Principal {
            kind: Kind::User,
            subject: "u".into(),
            display_name: None,
            email: None,
            server_admin: false,
            memberships: vec![Membership {
                team_id: team.into(),
                team_name: "T".into(),
                role,
            }],
            node_id: None,
            monitor: false,
            token_exp: None,
            owner: None,
        }
    }

    fn admin() -> Principal {
        let mut p = user("t1", Role::Admin);
        p.server_admin = true;
        p
    }

    #[test]
    fn screen_view_and_operate() {
        let w = world();
        let editor = user("t1", Role::Editor);
        let viewer = user("t1", Role::Viewer);
        assert!(can_see_screen(&editor, &w, "s1"));
        assert!(can_operate_screen(&editor, &w, "s1"));
        assert!(can_see_screen(&viewer, &w, "s1"));
        assert!(!can_operate_screen(&viewer, &w, "s1"));
        assert!(!can_see_screen(&editor, &w, "s2"));
    }

    #[test]
    fn operate_denial_names_rule() {
        let w = world();
        let viewer = user("t1", Role::Viewer);
        let err = require_operate_screen(&viewer, &w, "s1").unwrap_err();
        assert_eq!(err.code, "forbidden");
        assert_eq!(err.reason, Some("screen_operator_required"));
        assert_eq!(
            err.params.get("screen").and_then(|v| v.as_str()),
            Some("s1")
        );
    }

    #[test]
    fn playlist_edit_requires_team_editor() {
        let w = world();
        let editor = user("t1", Role::Editor);
        let other = user("t2", Role::Editor);
        assert!(can_edit_playlist(&editor, &w, "p1"));
        assert!(!can_edit_playlist(&other, &w, "p1"));
        assert!(require_edit_playlist(&editor, &w, "p1").is_ok());
        let err = require_edit_playlist(&other, &w, "p1").unwrap_err();
        assert_eq!(err.reason, Some("playlist_edit_required"));
        assert_eq!(
            err.params.get("playlist").and_then(|v| v.as_str()),
            Some("p1")
        );
    }

    #[test]
    fn playlist_view_see_and_edit_decisions() {
        let w = world();
        let editor = user("t1", Role::Editor);
        let viewer = user("t1", Role::Viewer);
        let other = user("t2", Role::Editor);
        assert!(can_view_playlist(&editor, &w, "p1"));
        assert!(can_view_playlist(&viewer, &w, "p1"));
        assert!(!can_view_playlist(&other, &w, "p1"));
        assert!(can_see_playlist(&other, &w, "p2"));
        assert!(!can_see_playlist(&editor, &w, "p2"));
        assert!(can_edit_playlist(&admin(), &w, "p2"));
        assert!(require_edit_playlist_teams(&editor, &["t1".into()], Some("p1")).is_ok());

        let viewer_denial =
            require_edit_playlist_teams(&viewer, &["t1".into()], Some("p1")).unwrap_err();
        assert_eq!(viewer_denial.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(viewer_denial.reason, Some("playlist_edit_required"));
        assert_eq!(
            viewer_denial.params.get("role").and_then(|v| v.as_str()),
            Some("editor")
        );
        let outsider_denial =
            require_edit_playlist_teams(&other, &["t1".into()], Some("p1")).unwrap_err();
        assert_eq!(outsider_denial.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(outsider_denial.reason, Some("playlist_not_visible"));
        assert_eq!(
            playlist_not_visible("p1")
                .params
                .get("playlist")
                .and_then(|v| v.as_str()),
            Some("p1")
        );
    }

    #[test]
    fn team_reaches_folder_and_usable_media() {
        let (w, t) = (world(), tree());
        assert!(team_reaches_folder(&w, &t, "t1", "f1"));
        assert!(!team_reaches_folder(&w, &t, "t2", "f1"));
        assert!(!team_reaches_folder(&w, &t, "t1", "f2"));
        assert!(!team_reaches_folder(&w, &t, "missing", "f1"));
        let rows = vec![
            ("m1".into(), Some("f1".into())),
            ("m2".into(), Some("f2".into())),
            ("m3".into(), None),
        ];
        assert_eq!(
            usable_media_ids(&w, &t, "t1", &rows),
            HashSet::from(["m1".into()])
        );
        assert!(usable_media_ids(&w, &t, "t2", &rows).is_empty());
    }

    fn media(folder: Option<&str>) -> crate::models::Media {
        crate::models::Media {
            id: "m1".into(),
            library_id: "lib1".into(),
            folder_id: folder.map(str::to_string),
            name: "file".into(),
            path: "file".into(),
            kind: "video".into(),
            sha256: String::new(),
            mime: "video/mp4".into(),
            width: None,
            height: None,
            duration_ms: None,
            codec: None,
            hdr: None,
            frame_rate: None,
            source_filename: None,
            source_sha256: None,
            thumbnail_sha256: None,
            size: 0,
            missing_at: None,
            created_by: None,
            created_at: "now".into(),
            missing: false,
            access: "",
        }
    }

    #[test]
    fn library_media_addition_needs_a_listed_playlist_team() {
        let (w, t) = (world(), tree());
        let teams = vec!["t1".into()];
        assert!(can_add_library_media(&w, &t, &teams, "lib1"));
        assert!(!can_add_library_media(&w, &t, &teams, "lib2"));
        assert!(!can_add_library_media(&w, &t, &["t2".into()], "lib1"));
        assert!(media_addable_by_playlist_teams(
            &w,
            &t,
            &teams,
            &media(Some("f1"))
        ));
        assert!(!media_addable_by_playlist_teams(
            &w,
            &t,
            &teams,
            &media(Some("f2"))
        ));
        assert!(!media_addable_by_playlist_teams(
            &w,
            &t,
            &teams,
            &media(None)
        ));
    }

    #[test]
    fn folder_access_and_denial() {
        let (w, t) = (world(), tree());
        let editor = user("t1", Role::Editor);
        let viewer = user("t1", Role::Viewer);
        let other = user("t2", Role::Editor);
        assert_eq!(folder_access(&editor, &w, &t, "f1"), Access::Edit);
        assert_eq!(folder_access(&viewer, &w, &t, "f1"), Access::View);
        assert_eq!(folder_access(&other, &w, &t, "f1"), Access::None);
        assert!(require_folder(&editor, &w, &t, "f1", Access::Edit).is_ok());
        let err = require_folder(&viewer, &w, &t, "f1", Access::Edit).unwrap_err();
        assert_eq!(err.reason, Some("folder_edit_required"));
        assert_eq!(
            err.params.get("folder").and_then(|v| v.as_str()),
            Some("f1")
        );
        let hidden = require_folder(&other, &w, &t, "f1", Access::View).unwrap_err();
        assert_eq!(hidden.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(hidden.reason, Some("folder_unknown"));
        assert_eq!(
            hidden.params.get("folder").and_then(|v| v.as_str()),
            Some("f1")
        );
    }

    #[test]
    fn media_denial_is_actionable() {
        let err = media_not_addable("m1", "lib2", "Second", &["t1".into()]);
        assert_eq!(err.code, "invalid_playlist");
        assert_eq!(err.reason, Some("media_unreachable"));
        assert_eq!(err.params.get("media").and_then(|v| v.as_str()), Some("m1"));
        assert_eq!(
            err.params.get("library").and_then(|v| v.as_str()),
            Some("lib2")
        );
        assert_eq!(
            err.params.get("library_name").and_then(|v| v.as_str()),
            Some("Second")
        );
        assert_eq!(
            err.params.get("team_ids").map(|v| v.to_string()).as_deref(),
            Some("[\"t1\"]")
        );
    }

    #[test]
    fn playlist_availability_and_denial() {
        let w = world();
        assert!(playlist_available(&w, "p1", "s1"));
        assert!(!playlist_available(&w, "p1", "s2"));
        assert!(!playlist_available(&w, "p1", "unknown"));
        let err = playlist_unavailable(&w, "p1", "s2", "not_on_screen");
        assert_eq!(err.code, "playlist_unavailable");
        assert_eq!(err.reason, Some("not_on_screen"));
        assert_eq!(
            err.params.get("playlist").and_then(|v| v.as_str()),
            Some("p1")
        );
        assert_eq!(
            err.params.get("screen").and_then(|v| v.as_str()),
            Some("s2")
        );
        assert_eq!(
            err.params
                .get("playlist_content_groups")
                .map(|v| v.to_string())
                .as_deref(),
            Some("[\"g1\"]")
        );
        assert_eq!(
            err.params
                .get("screen_content_groups")
                .map(|v| v.to_string())
                .as_deref(),
            Some("[\"g2\"]")
        );
        let not_team = playlist_not_team(&w, "p1");
        assert_eq!(not_team.reason, Some("not_team_playlist"));
        assert_eq!(
            not_team
                .params
                .get("team_ids")
                .map(|v| v.to_string())
                .as_deref(),
            Some("[\"t1\"]")
        );
        assert_eq!(
            not_team.params.get("role").and_then(|v| v.as_str()),
            Some("editor")
        );
    }

    #[test]
    fn library_teams_need_admin() {
        assert!(can_change_library_teams(&admin()));
        assert!(!can_change_library_teams(&user("t1", Role::Editor)));
        assert!(require_change_library_teams(&admin(), "lib1").is_ok());
        let err = require_change_library_teams(&user("t1", Role::Editor), "lib1").unwrap_err();
        assert_eq!(err.reason, Some("admin_required"));
        assert_eq!(
            err.params.get("library").and_then(|v| v.as_str()),
            Some("lib1")
        );
        assert_eq!(
            err.params.get("role").and_then(|v| v.as_str()),
            Some("admin")
        );
    }

    #[test]
    fn playlist_teams_are_deduplicated_known_and_editable() {
        let w = world();
        let known: HashSet<String> = ["t1".into(), "t2".into()].into();
        let editor = user("t1", Role::Editor);
        assert_eq!(
            check_playlist_teams(&editor, &["t1".into(), "t1".into()], &known, false, None)
                .unwrap(),
            vec!["t1"]
        );
        assert_eq!(
            check_playlist_teams(
                &user("t2", Role::Editor),
                &["t2".into()],
                &known,
                true,
                Some("p2")
            )
            .unwrap(),
            vec!["t2"]
        );

        let none = check_playlist_teams(&editor, &[], &known, false, None).unwrap_err();
        assert_eq!(none.code, "playlist_needs_team");
        assert_eq!(none.reason, Some("team_required"));
        let unknown =
            check_playlist_teams(&editor, &["nope".into()], &known, false, None).unwrap_err();
        assert_eq!(unknown.code, "unknown_team");
        assert_eq!(unknown.reason, Some("team_unknown"));
        assert_eq!(
            unknown.params.get("team").and_then(|v| v.as_str()),
            Some("nope")
        );

        let viewer_denial = check_playlist_teams(
            &user("t1", Role::Viewer),
            &["t1".into()],
            &known,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(viewer_denial.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(viewer_denial.reason, Some("playlist_edit_required"));
        let outsider_denial = check_playlist_teams(
            &user("t2", Role::Editor),
            &["t1".into()],
            &known,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(outsider_denial.status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(outsider_denial.reason, Some("playlist_not_visible"));
        let last_team = check_playlist_teams(
            &user("t2", Role::Editor),
            &["t1".into()],
            &known,
            true,
            Some("p1"),
        )
        .unwrap_err();
        assert_eq!(last_team.code, "playlist_needs_your_team");
        assert_eq!(last_team.reason, Some("your_team_required"));
        assert_eq!(
            last_team.params.get("role").and_then(|v| v.as_str()),
            Some("editor")
        );
        assert!(!can_edit_playlist_teams(
            &user("t2", Role::Editor),
            &["t1".into()]
        ));
        assert!(w.teams.contains_key("t1"));
    }

    #[test]
    fn admin_and_monitor_decisions() {
        assert!(require_admin(&admin()).is_ok());
        assert_eq!(
            require_admin(&user("t1", Role::Editor)).unwrap_err().reason,
            Some("admin_required")
        );
        let mut monitor = user("t1", Role::Viewer);
        monitor.monitor = true;
        assert!(require_monitor(&monitor).is_ok());
        assert_eq!(
            require_monitor(&user("t1", Role::Viewer))
                .unwrap_err()
                .reason,
            Some("admin_required")
        );
    }
}
