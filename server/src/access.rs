//! Access decisions in one place. Routes call these instead of reaching for tables or assembling rules.
//! Every denial names the rule and, where useful, what fixes it.
//!
//! What you can't see is 404; what you can see but not change is 403.

use crate::{
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiResult},
    library::{Access, Tree},
    reach::World,
};

/// The caller has a role in the space.
pub fn can_see_space(p: &Principal, space: &str) -> bool {
    p.role_in(space).is_some()
}

fn space_denial(min: SpaceRole) -> &'static str {
    match min {
        SpaceRole::Operator => "space_operator_required",
        SpaceRole::Editor => "space_editor_required",
        SpaceRole::Admin => "space_admin_required",
    }
}

/// At least `min` in the space: 404 without any role there, 403 with a lower one.
pub fn require_space(p: &Principal, space: &str, min: SpaceRole) -> ApiResult<()> {
    match p.role_in(space) {
        None => Err(ApiError::not_found()
            .because("space_not_visible")
            .with("space", space)),
        Some(r) if r >= min => Ok(()),
        Some(_) => Err(ApiError::forbidden()
            .because(space_denial(min))
            .with("space", space)
            .with("role", min)),
    }
}

/// The caller's role on a screen: the highest in any of its spaces. An org admin administers every screen,
/// including one in no space.
pub fn screen_role(p: &Principal, w: &World, screen: &str) -> Option<SpaceRole> {
    if !w.screen_spaces.contains_key(screen) {
        return None;
    }
    if p.is_org_admin() {
        return Some(SpaceRole::Admin);
    }
    w.screen_spaces
        .get(screen)?
        .iter()
        .filter_map(|s| p.role_in(s))
        .max()
}

/// The caller may see this screen.
pub fn can_see_screen(p: &Principal, w: &World, screen: &str) -> bool {
    screen_role(p, w, screen).is_some()
}

/// At least `min` on the screen: operator changes what is playing, editor schedules, sets the background and
/// renames.
pub fn require_screen(p: &Principal, w: &World, screen: &str, min: SpaceRole) -> ApiResult<()> {
    match screen_role(p, w, screen) {
        None => Err(ApiError::not_found()),
        Some(r) if r >= min => Ok(()),
        Some(_) => Err(ApiError::forbidden()
            .because(match min {
                SpaceRole::Operator => "screen_operator_required",
                SpaceRole::Editor => "screen_editor_required",
                SpaceRole::Admin => "screen_admin_required",
            })
            .with("screen", screen)
            .with("role", min)),
    }
}

/// A schedule entry is seen by whoever sees any of its screens.
pub fn can_see_entry(p: &Principal, w: &World, screens: &[String]) -> bool {
    p.is_org_admin() || screens.iter().any(|s| can_see_screen(p, w, s))
}

/// Editing or deleting an entry needs editor on every screen it names.
pub fn can_edit_entry(p: &Principal, w: &World, screens: &[String]) -> bool {
    p.is_org_admin()
        || (!screens.is_empty()
            && screens
                .iter()
                .all(|s| screen_role(p, w, s).is_some_and(|r| r >= SpaceRole::Editor)))
}

/// 404 for an entry on screens the caller can't see, 403 when they can't edit every one.
pub fn require_edit_entry(p: &Principal, w: &World, screens: &[String]) -> ApiResult<()> {
    if can_edit_entry(p, w, screens) {
        return Ok(());
    }
    if !can_see_entry(p, w, screens) {
        return Err(ApiError::not_found());
    }
    let mut e = ApiError::forbidden()
        .because("screen_editor_required")
        .with("role", SpaceRole::Editor);
    if let Some(screen) = screens.iter().find(|s| {
        screen_role(p, w, s).is_none_or(|r| r < SpaceRole::Editor) && can_see_screen(p, w, s)
    }) {
        e = e.with("screen", screen);
    }
    Err(e)
}

/// A device is seen through its screens, or through the spaces it was paired into.
pub fn can_see_node<'a>(
    p: &Principal,
    w: &World,
    screens: impl IntoIterator<Item = &'a String>,
    spaces: impl IntoIterator<Item = &'a String>,
) -> bool {
    p.is_org_admin()
        || screens.into_iter().any(|s| can_see_screen(p, w, s))
        || spaces.into_iter().any(|s| can_see_space(p, s))
}

/// A playlist is available on a screen when its space is one of the screen's spaces.
pub fn playlist_available(w: &World, playlist: &str, screen: &str) -> bool {
    w.playlist_space
        .get(playlist)
        .is_some_and(|space| w.screen_in(screen, space))
}

/// Denial for a playlist that cannot be used on this screen: its space and the screen's.
pub fn playlist_unavailable(
    w: &World,
    playlist: &str,
    screen: &str,
    reason: &'static str,
) -> ApiError {
    let mut e = ApiError::unprocessable(
        "playlist_unavailable",
        "playlist is not available on this screen",
    )
    .because(reason)
    .with("playlist", playlist)
    .with("screen", screen)
    .with("screen_space_ids", w.spaces_of(screen));
    if let Some(space) = w.playlist_space.get(playlist) {
        e = e.with("space", space);
    }
    e
}

/// The caller has a role in the playlist's space.
pub fn can_see_playlist(p: &Principal, w: &World, playlist: &str) -> bool {
    w.playlist_space
        .get(playlist)
        .is_some_and(|s| can_see_space(p, s))
}

/// Denial for a playlist the caller cannot see (or that does not exist).
pub fn playlist_not_visible(playlist: &str) -> ApiError {
    ApiError::not_found()
        .because("playlist_not_visible")
        .with("playlist", playlist)
}

pub fn require_see_playlist(p: &Principal, w: &World, playlist: &str) -> ApiResult<()> {
    if can_see_playlist(p, w, playlist) {
        Ok(())
    } else {
        Err(playlist_not_visible(playlist))
    }
}

/// Changing a playlist of `space`: 404 without a role there, 403 below editor.
pub fn require_edit_playlist(p: &Principal, space: &str, playlist: &str) -> ApiResult<()> {
    match p.role_in(space) {
        None => Err(playlist_not_visible(playlist)),
        Some(r) if r >= SpaceRole::Editor => Ok(()),
        Some(_) => Err(ApiError::forbidden()
            .because("playlist_edit_required")
            .with("playlist", playlist)
            .with("space", space)
            .with("role", SpaceRole::Editor)),
    }
}

/// What the caller may do with a space's playlists and playlist folders.
pub fn content_access(p: &Principal, space: &str) -> Access {
    match p.role_in(space) {
        None => Access::None,
        Some(SpaceRole::Operator) => Access::View,
        Some(_) => Access::Edit,
    }
}

/// What the caller may do with media of `space`. A deleted file can only be looked at.
pub fn media_access(p: &Principal, space: &str, missing: bool) -> Option<&'static str> {
    match content_access(p, space) {
        Access::None => None,
        Access::Edit if !missing => Some("edit"),
        _ => Some("view"),
    }
}

/// A playlist uses only media of its own space; anything it already holds stays allowed.
pub fn media_usable(playlist_space: &str, media_space: &str, already_used: bool) -> bool {
    already_used || playlist_space == media_space
}

/// Denial for media that cannot be added to a playlist of `space`.
pub fn media_not_addable(media_id: &str, space: &str) -> ApiError {
    ApiError::unprocessable(
        "invalid_playlist",
        format!("media {media_id} is not in the playlist's space; copy or move it there first"),
    )
    .because("media_unreachable")
    .with("media", media_id)
    .with("space", space)
}

/// A folder is its space's.
pub fn folder_access(p: &Principal, tree: &Tree, folder: &str) -> Access {
    tree.folders
        .get(folder)
        .map_or(Access::None, |f| content_access(p, &f.space_id))
}

pub fn require_folder(p: &Principal, tree: &Tree, folder: &str, min: Access) -> ApiResult<()> {
    match folder_access(p, tree, folder) {
        Access::None => Err(ApiError::not_found()
            .because("folder_unknown")
            .with("folder", folder)),
        a if a >= min => Ok(()),
        _ => Err(ApiError::forbidden()
            .because("folder_edit_required")
            .with("folder", folder)),
    }
}

/// Pairing a new device: an org admin into any spaces (or none), a space admin only into spaces they administer.
/// `None` for `spaces` asks only whether the caller may pair at all.
pub fn require_pair(p: &Principal, spaces: Option<&[String]>) -> ApiResult<()> {
    if p.is_org_admin() {
        return Ok(());
    }
    if !p.memberships.iter().any(|m| m.role == SpaceRole::Admin) {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    let Some(spaces) = spaces else {
        return Ok(());
    };
    if spaces.is_empty() {
        return Err(ApiError::unprocessable(
            "space_required",
            "choose a space you administer for the new screen",
        ));
    }
    for space in spaces {
        require_space(p, space, SpaceRole::Admin)?;
    }
    Ok(())
}

/// A key never exceeds its creator: they hold at least `role` in every space it names.
pub fn spaces_not_held<'a>(
    p: &Principal,
    role: SpaceRole,
    spaces: &'a [String],
) -> Option<&'a String> {
    spaces
        .iter()
        .find(|s| p.role_in(s).is_none_or(|r| r < role))
}

/// The caller is an org admin.
pub fn require_admin(p: &Principal) -> ApiResult<()> {
    if p.is_org_admin() {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("admin_required"))
    }
}

/// The caller is an org admin or a monitor key.
pub fn require_monitor(p: &Principal) -> ApiResult<()> {
    if p.is_org_admin() || p.monitor {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("admin_required"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::{Kind, Membership, OrgRole},
        library::FolderRow,
        reach::SpaceInfo,
    };
    use axum::http::StatusCode;

    /// Spaces `a` and `b`; screen `sa` in a, `sb` in b, `both` in the two, `bare` in none.
    fn world() -> World {
        let mut w = World::default();
        for id in ["a", "b"] {
            w.spaces.insert(
                id.into(),
                SpaceInfo {
                    name: id.to_uppercase(),
                    everyone: false,
                    position: 0,
                },
            );
        }
        w.add_screen("sa", ["a"]);
        w.add_screen("sb", ["b"]);
        w.add_screen("both", ["a", "b"]);
        w.add_screen("bare", []);
        w.playlist_space.insert("pa".into(), "a".into());
        w.playlist_space.insert("pb".into(), "b".into());
        w
    }

    fn user(space: &str, role: SpaceRole) -> Principal {
        Principal {
            kind: Kind::User,
            subject: "u".into(),
            display_name: None,
            email: None,
            org_role: None,
            memberships: vec![Membership {
                space_id: space.into(),
                space_name: "S".into(),
                role,
            }],
            node_id: None,
            monitor: false,
            token_exp: None,
            owner: None,
        }
    }

    fn org(role: OrgRole) -> Principal {
        let mut p = user("a", SpaceRole::Operator);
        p.memberships.clear();
        p.org_role = Some(role);
        p
    }

    #[test]
    fn org_roles_reach_every_space() {
        let editor = org(OrgRole::Editor);
        assert_eq!(editor.role_in("b"), Some(SpaceRole::Editor));
        assert!(require_space(&editor, "b", SpaceRole::Editor).is_ok());
        assert_eq!(
            require_space(&editor, "b", SpaceRole::Admin)
                .unwrap_err()
                .reason,
            Some("space_admin_required")
        );
        let mut both = org(OrgRole::Editor);
        both.memberships = user("a", SpaceRole::Admin).memberships;
        assert_eq!(
            both.role_in("a"),
            Some(SpaceRole::Admin),
            "the highest wins"
        );
        assert_eq!(org(OrgRole::Admin).role_in("b"), Some(SpaceRole::Admin));
    }

    #[test]
    fn space_denials_say_whether_it_exists_for_you() {
        let op = user("a", SpaceRole::Operator);
        let hidden = require_space(&op, "b", SpaceRole::Operator).unwrap_err();
        assert_eq!(
            (hidden.status, hidden.reason),
            (StatusCode::NOT_FOUND, Some("space_not_visible"))
        );
        let low = require_space(&op, "a", SpaceRole::Editor).unwrap_err();
        assert_eq!(
            (low.status, low.reason),
            (StatusCode::FORBIDDEN, Some("space_editor_required"))
        );
    }

    #[test]
    fn screens_take_the_best_role_of_their_spaces() {
        let w = world();
        let op = user("a", SpaceRole::Operator);
        assert!(require_screen(&op, &w, "sa", SpaceRole::Operator).is_ok());
        assert!(require_screen(&op, &w, "both", SpaceRole::Operator).is_ok());
        let err = require_screen(&op, &w, "sa", SpaceRole::Editor).unwrap_err();
        assert_eq!(err.reason, Some("screen_editor_required"));
        assert_eq!(err.params["screen"], "sa");
        for hidden in ["sb", "bare", "nope"] {
            assert_eq!(
                require_screen(&op, &w, hidden, SpaceRole::Operator)
                    .unwrap_err()
                    .status,
                StatusCode::NOT_FOUND,
                "{hidden}"
            );
        }
        assert!(
            !can_see_screen(&org(OrgRole::Editor), &w, "bare"),
            "a screen in no space is the org admin's"
        );
        assert!(can_see_screen(&org(OrgRole::Admin), &w, "bare"));
        assert!(!can_see_screen(&org(OrgRole::Admin), &w, "nope"));
    }

    #[test]
    fn entries_are_seen_by_any_screen_and_edited_with_every_one() {
        let w = world();
        let editor = user("a", SpaceRole::Editor);
        let mixed = ["sa".to_string(), "sb".to_string()];
        assert!(can_see_entry(&editor, &w, &mixed));
        assert!(!can_edit_entry(&editor, &w, &mixed));
        assert_eq!(
            require_edit_entry(&editor, &w, &mixed).unwrap_err().status,
            StatusCode::FORBIDDEN
        );
        assert!(require_edit_entry(&editor, &w, &["sa".into(), "both".into()]).is_ok());
        assert_eq!(
            require_edit_entry(&editor, &w, &["sb".into()])
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert!(!can_edit_entry(&editor, &w, &[]));
    }

    #[test]
    fn playlists_show_on_screens_of_their_space() {
        let mut w = world();
        assert!(playlist_available(&w, "pa", "sa"));
        assert!(playlist_available(&w, "pa", "both"));
        assert!(!playlist_available(&w, "pa", "sb"));
        assert!(!playlist_available(&w, "pa", "bare"));
        assert_eq!(w.available_on("both"), vec!["pa", "pb"]);
        let err = playlist_unavailable(&w, "pa", "sb", "not_on_screen");
        assert_eq!(err.params["space"], "a");
        assert_eq!(err.params["screen_space_ids"], serde_json::json!(["b"]));
        // An Everyone space holds every screen.
        w.spaces.get_mut("a").unwrap().everyone = true;
        w.add_screen("bare", []);
        assert!(playlist_available(&w, "pa", "bare"));
        assert!(!w.spaceless("bare"));
    }

    #[test]
    fn playlist_view_and_edit_denials() {
        let w = world();
        let op = user("a", SpaceRole::Operator);
        assert!(require_see_playlist(&op, &w, "pa").is_ok());
        assert_eq!(
            require_see_playlist(&op, &w, "pb").unwrap_err().reason,
            Some("playlist_not_visible")
        );
        assert_eq!(
            require_edit_playlist(&op, "a", "pa").unwrap_err().reason,
            Some("playlist_edit_required")
        );
        assert_eq!(
            require_edit_playlist(&op, "b", "pb").unwrap_err().status,
            StatusCode::NOT_FOUND
        );
        assert!(require_edit_playlist(&user("a", SpaceRole::Editor), "a", "pa").is_ok());
    }

    #[test]
    fn media_stays_in_its_space() {
        assert!(media_usable("a", "a", false));
        assert!(!media_usable("a", "b", false));
        assert!(media_usable("a", "b", true), "what is already there stays");
        let err = media_not_addable("m1", "a");
        assert_eq!(err.code, "invalid_playlist");
        assert_eq!(err.reason, Some("media_unreachable"));
        let editor = user("a", SpaceRole::Editor);
        assert_eq!(media_access(&editor, "a", false), Some("edit"));
        assert_eq!(media_access(&editor, "a", true), Some("view"));
        assert_eq!(
            media_access(&user("a", SpaceRole::Operator), "a", false),
            Some("view")
        );
        assert_eq!(media_access(&editor, "b", false), None);
    }

    #[test]
    fn folder_access_and_denial() {
        let mut t = Tree::default();
        t.folders.insert(
            "f1".into(),
            FolderRow {
                id: "f1".into(),
                space_id: "a".into(),
                parent_id: None,
                name: "A".into(),
                created_at: "now".into(),
            },
        );
        let editor = user("a", SpaceRole::Editor);
        let op = user("a", SpaceRole::Operator);
        assert_eq!(folder_access(&editor, &t, "f1"), Access::Edit);
        assert_eq!(folder_access(&op, &t, "f1"), Access::View);
        let err = require_folder(&op, &t, "f1", Access::Edit).unwrap_err();
        assert_eq!(err.reason, Some("folder_edit_required"));
        let hidden = require_folder(&user("b", SpaceRole::Admin), &t, "f1", Access::View);
        assert_eq!(hidden.unwrap_err().reason, Some("folder_unknown"));
    }

    #[test]
    fn pairing_is_for_org_and_space_admins() {
        let admin = user("a", SpaceRole::Admin);
        assert!(require_pair(&org(OrgRole::Admin), Some(&[])).is_ok());
        assert!(require_pair(&admin, Some(&["a".into()])).is_ok());
        assert_eq!(
            require_pair(&admin, Some(&[])).unwrap_err().code,
            "space_required"
        );
        assert_eq!(
            require_pair(&admin, Some(&["a".into(), "b".into()]))
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        for p in [org(OrgRole::Editor), user("a", SpaceRole::Editor)] {
            assert_eq!(
                require_pair(&p, None).unwrap_err().status,
                StatusCode::FORBIDDEN
            );
        }
    }

    #[test]
    fn keys_are_capped_by_their_creator() {
        let editor = user("a", SpaceRole::Editor);
        let both = ["a".to_string(), "b".to_string()];
        assert_eq!(
            spaces_not_held(&editor, SpaceRole::Editor, &both[..1]),
            None
        );
        assert_eq!(
            spaces_not_held(&editor, SpaceRole::Admin, &both[..1]),
            Some(&both[0])
        );
        assert_eq!(
            spaces_not_held(&editor, SpaceRole::Operator, &both),
            Some(&both[1])
        );
    }

    #[test]
    fn admin_and_monitor_decisions() {
        assert!(require_admin(&org(OrgRole::Admin)).is_ok());
        assert_eq!(
            require_admin(&org(OrgRole::Editor)).unwrap_err().reason,
            Some("admin_required")
        );
        let mut monitor = user("a", SpaceRole::Operator);
        monitor.monitor = true;
        assert!(require_monitor(&monitor).is_ok());
        assert!(require_monitor(&user("a", SpaceRole::Admin)).is_err());
    }
}
