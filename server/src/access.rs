//! Access decisions in one place. Routes call these instead of reaching for tables or assembling rules.
//! Every denial names the rule and, where useful, what fixes it.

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
    p.server_admin || p.memberships.iter().any(|m| m.role >= Role::Editor && w.reaches(&m.team_id, screen))
}

/// 404 when the screen is not visible to the caller, 403 when visible but not operable.
pub fn require_operate_screen(p: &Principal, w: &World, screen: &str) -> ApiResult<()> {
    if !can_see_screen(p, w, screen) {
        return Err(ApiError::not_found());
    }
    if !can_operate_screen(p, w, screen) {
        return Err(
            ApiError::forbidden()
                .because("screen_operator_required")
                .with("screen", screen),
        );
    }
    Ok(())
}

/// The caller may edit this playlist (editor of any of its teams, or server admin).
pub fn can_edit_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    p.server_admin || w.playlist_teams.get(playlist).is_some_and(|teams| teams.iter().any(|t| p.edits_team(t)))
}

/// The caller may view this playlist (member of any of its teams).
pub fn can_view_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    w.playlist_teams.get(playlist).is_some_and(|teams| teams.iter().any(|t| p.can_view(t)))
}

/// A playlist is visible if the caller can view it, or it is available on a screen they can see.
pub fn can_see_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    can_view_playlist(p, w, playlist) || w.playlist_screens(playlist).iter().any(|s| can_see_screen(p, w, s))
}

pub fn require_edit_playlist(p: &Principal, w: &World, playlist: &str) -> ApiResult<()> {
    if !can_edit_playlist(p, w, playlist) {
        return Err(
            ApiError::forbidden()
                .because("playlist_edit_required")
                .with("playlist", playlist),
        );
    }
    Ok(())
}

/// Whether a team on the playlist may add media from this library.
pub fn can_add_library_media(w: &World, tree: &Tree, playlist_team_ids: &[String], library_id: &str) -> bool {
    let listed = tree.teams_of_library(library_id);
    playlist_team_ids.iter().any(|t| listed.contains(t) && w.teams.contains_key(t))
}

/// Denial for media that cannot be added to a playlist because no playlist team is listed on its library.
pub fn media_not_addable(media_id: &str) -> ApiError {
    ApiError::unprocessable(
        "invalid_playlist",
        format!("media {media_id} is in a library none of the playlist's teams may add from"),
    )
    .because("media_unreachable")
    .with("media", media_id)
}

/// Whether the caller may add this media to a playlist shared with `playlist_team_ids`.
/// Media already in the playlist is always allowed by the caller (checked separately by the route).
pub fn media_addable_by_playlist_teams(w: &World, tree: &Tree, playlist_team_ids: &[String], m: &crate::models::Media) -> bool {
    tree.folders
        .get(m.folder_id.as_deref().unwrap_or(""))
        .is_some_and(|f| can_add_library_media(w, tree, playlist_team_ids, &f.library_id))
}

/// Folder access for a principal, with the library-team rule.
pub fn folder_access(p: &Principal, w: &World, tree: &Tree, folder: &str) -> Access {
    tree.access(p, w, folder)
}

pub fn require_folder(p: &Principal, w: &World, tree: &Tree, folder: &str, min: Access) -> ApiResult<()> {
    match folder_access(p, w, tree, folder) {
        Access::None => Err(ApiError::not_found()),
        a if a >= min => Ok(()),
        _ => Err(ApiError::forbidden().because("folder_edit_required").with("folder", folder)),
    }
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
    use crate::auth::{Membership, Principal};
    use crate::reach::{TeamInfo, World};

    fn world() -> World {
        let mut w = World::default();
        w.teams.insert("t1".into(), TeamInfo { name: "A".into(), all: false, content_groups: ["g1".into()].into() });
        w.teams.insert("t2".into(), TeamInfo { name: "B".into(), all: false, content_groups: ["g2".into()].into() });
        w.screen_content_groups.insert("s1".into(), ["g1".into()].into());
        w.screen_content_groups.insert("s2".into(), ["g2".into()].into());
        w.playlist_teams.insert("p1".into(), ["t1".into()].into());
        w.playlist_content_groups.insert("p1".into(), ["g1".into()].into());
        w
    }

    fn user(team: &str, role: Role) -> Principal {
        Principal {
            kind: crate::auth::Kind::User,
            subject: "u".into(),
            display_name: None,
            email: None,
            server_admin: false,
            memberships: vec![Membership { team_id: team.into(), team_name: "T".into(), role }],
            node_id: None,
            monitor: false,
            token_exp: None,
            owner: None,
        }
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
    }

    #[test]
    fn playlist_edit_requires_team_editor() {
        let w = world();
        let editor = user("t1", Role::Editor);
        let other = user("t2", Role::Editor);
        assert!(can_edit_playlist(&editor, &w, "p1"));
        assert!(!can_edit_playlist(&other, &w, "p1"));
        let err = require_edit_playlist(&other, &w, "p1").unwrap_err();
        assert_eq!(err.reason, Some("playlist_edit_required"));
    }

    #[test]
    fn media_denial_is_actionable() {
        let err = media_not_addable("m1");
        assert_eq!(err.code, "invalid_playlist");
        assert_eq!(err.reason, Some("media_unreachable"));
        assert_eq!(err.params.get("media").and_then(|v| v.as_str()), Some("m1"));
    }
}
