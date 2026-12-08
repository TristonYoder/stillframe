//! Access checks for spaces, screens, groups, playlists, and media.
//! A hidden resource returns 404. A visible one with too little access returns 403.

use crate::{
    auth::{Kind, Principal, SpaceRole},
    error::{ApiError, ApiResult},
    library::{Access, Tree},
    reach::{World, ALL_GROUP},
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

/// Requires at least `min` role in the space.
/// Returns 404 when the caller has no role there, or 403 when the role is too low.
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

/// Returns the caller's highest role across the screen's spaces.
/// Organization admins can administer every screen.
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

/// Visible screens; guest links see only their scoped screen.
pub fn can_see_screen(p: &Principal, w: &World, screen: &str) -> bool {
    if p.kind == Kind::Guest {
        return p.guest_screen_id.as_deref().is_some_and(|g| g == screen);
    }
    screen_role(p, w, screen).is_some()
}

/// Requires at least `min` role on the screen.
/// Operators can change playback. Editors can change schedules, backgrounds, and names.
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

/// Returns the caller's highest role across the group's spaces.
/// The `all` group is visible to organization roles. Group roles do not cascade.
pub fn group_role(p: &Principal, w: &World, group: &str) -> Option<SpaceRole> {
    let g = w.groups.get(group)?;
    if p.is_org_admin() {
        return Some(SpaceRole::Admin);
    }
    if group == ALL_GROUP {
        return p.org_role.map(|_| SpaceRole::Editor);
    }
    g.spaces.iter().filter_map(|s| p.role_in(s)).max()
}

/// Requires at least `min` role on the group.
/// Returns 404 when the caller has no role there, or 403 when the role is too low.
pub fn require_group(p: &Principal, w: &World, group: &str, min: SpaceRole) -> ApiResult<()> {
    match group_role(p, w, group) {
        None => Err(ApiError::not_found()
            .because("group_not_visible")
            .with("group", group)),
        Some(r) if r >= min => Ok(()),
        Some(_) => Err(ApiError::forbidden()
            .because(match min {
                SpaceRole::Operator => "group_operator_required",
                SpaceRole::Editor => "group_editor_required",
                SpaceRole::Admin => "group_admin_required",
            })
            .with("group", group)
            .with("role", min)),
    }
}

/// Whether the caller can rename, edit members, change spaces, or delete the group.
/// Organization admins can manage groups. A space admin must manage every group space. Automatic groups cannot be managed.
pub fn can_manage_group<'a>(
    p: &Principal,
    automatic: bool,
    spaces: impl IntoIterator<Item = &'a String>,
) -> bool {
    if automatic {
        return false;
    }
    let mut spaces = spaces.into_iter().peekable();
    p.is_org_admin()
        || (spaces.peek().is_some() && spaces.all(|s| p.role_in(s) == Some(SpaceRole::Admin)))
}

/// Whether the caller can add a screen to a group.
/// Organization admins can add any existing screen. Space admins can add screens they administer.
/// A group limited to Everyone spaces can only receive screens through a shared Everyone space.
pub fn may_group_screen<'a>(
    p: &Principal,
    w: &World,
    group_spaces: impl IntoIterator<Item = &'a String>,
    screen: &str,
) -> bool {
    if p.is_org_admin() {
        return w.screen_spaces.contains_key(screen);
    }
    let everyone = |s: &str| w.spaces.get(s).is_some_and(|i| i.everyone);
    let shared = group_spaces.into_iter().all(|s| everyone(s));
    w.screen_spaces.get(screen).is_some_and(|spaces| {
        spaces
            .iter()
            .any(|s| p.role_in(s) == Some(SpaceRole::Admin) && (shared || !everyone(s)))
    })
}

/// Whether a playlist can be used on a group.
/// This is true when the playlist's space is one of the group's spaces.
pub fn playlist_on_group(w: &World, playlist: &str, group: &str) -> bool {
    match (w.playlist_space.get(playlist), w.groups.get(group)) {
        (Some(space), Some(g)) => g.spaces.contains(space),
        _ => false,
    }
}

/// Denial for a playlist that cannot be used on this group.
pub fn playlist_not_on_group(w: &World, playlist: &str, group: &str) -> ApiError {
    let mut spaces: Vec<&String> = w.groups.get(group).iter().flat_map(|g| &g.spaces).collect();
    spaces.sort();
    ApiError::unprocessable(
        "playlist_unavailable",
        "playlist is not available on this group",
    )
    .because("not_on_group")
    .with("playlist", playlist)
    .with("group", group)
    .with("group_space_ids", spaces)
}

/// Whether the caller can see a schedule entry.
/// An entry is visible when the caller can see any named screen, any named group, or a screen in a named group.
pub fn can_see_entry(p: &Principal, w: &World, screens: &[String], groups: &[String]) -> bool {
    p.is_org_admin()
        || screens.iter().any(|s| can_see_screen(p, w, s))
        || groups.iter().any(|g| {
            group_role(p, w, g).is_some()
                || w.groups
                    .get(g)
                    .is_some_and(|g| g.screens.iter().any(|s| can_see_screen(p, w, s)))
        })
}

/// Whether the caller can edit or delete a schedule entry.
/// Editing requires an editor role on every screen and group the entry names.
pub fn can_edit_entry(p: &Principal, w: &World, screens: &[String], groups: &[String]) -> bool {
    let editor = |r: Option<SpaceRole>| r.is_some_and(|r| r >= SpaceRole::Editor);
    p.is_org_admin()
        || ((!screens.is_empty() || !groups.is_empty())
            && screens.iter().all(|s| editor(screen_role(p, w, s)))
            && groups.iter().all(|g| editor(group_role(p, w, g))))
}

/// Requires permission to edit a schedule entry.
/// Returns 404 when the caller cannot see the entry. Returns 403 when the caller can see it but cannot edit every target.
pub fn require_edit_entry(
    p: &Principal,
    w: &World,
    screens: &[String],
    groups: &[String],
) -> ApiResult<()> {
    if can_edit_entry(p, w, screens, groups) {
        return Ok(());
    }
    if !can_see_entry(p, w, screens, groups) {
        return Err(ApiError::not_found());
    }

    let lacks_editor_role = |role: Option<SpaceRole>| role.is_none_or(|r| r < SpaceRole::Editor);
    let mut error = ApiError::forbidden()
        .because("screen_editor_required")
        .with("role", SpaceRole::Editor);
    if let Some(screen) = screens
        .iter()
        .find(|screen| lacks_editor_role(screen_role(p, w, screen)) && can_see_screen(p, w, screen))
    {
        error = error.with("screen", screen);
    } else if let Some(group) = groups
        .iter()
        .find(|group| lacks_editor_role(group_role(p, w, group)))
    {
        error = error.because("group_editor_required").with("group", group);
    }
    Err(error)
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

/// Requires permission to change a playlist in `space`.
/// Returns 404 without a role there, or 403 when the role is below editor.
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

/// Returns the access level for playlists and playlist folders in a space.
pub fn content_access(p: &Principal, space: &str) -> Access {
    match p.role_in(space) {
        None => Access::None,
        Some(SpaceRole::Operator) => Access::View,
        Some(_) => Access::Edit,
    }
}

/// Returns the access level for media in a space.
/// A deleted file can only be viewed.
pub fn media_access(p: &Principal, space: &str, missing: bool) -> Option<&'static str> {
    match content_access(p, space) {
        Access::None => None,
        Access::Edit if !missing => Some("edit"),
        _ => Some("view"),
    }
}

/// Whether media can be used by a playlist.
/// Media must belong to the same space, unless the playlist already uses it.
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

/// Returns the access level for a media folder. Access comes from the folder's space.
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

/// Requires permission to pair a device.
/// Organization admins may pair into any space. Space admins may pair only into spaces they administer.
/// When `spaces` is `None`, the check only confirms the caller is some kind of admin.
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

/// Requires permission to manage a device.
/// Organization admins can manage any device. Otherwise the caller must administer every screen space.
/// A device with no screen spaces is limited to organization admins.
pub fn require_device_admin(p: &Principal, spaces: &[String]) -> ApiResult<()> {
    if p.is_org_admin() {
        return Ok(());
    }
    if spaces.is_empty()
        || spaces
            .iter()
            .any(|sp| p.role_in(sp).is_none_or(|r| r < SpaceRole::Admin))
    {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    Ok(())
}

/// Finds a space where the caller does not hold at least `role`.
/// This is used to keep an API key within its creator's access.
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
            guest_screen_id: None,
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
        assert!(can_see_entry(&editor, &w, &mixed, &[]));
        assert!(!can_edit_entry(&editor, &w, &mixed, &[]));
        assert_eq!(
            require_edit_entry(&editor, &w, &mixed, &[])
                .unwrap_err()
                .status,
            StatusCode::FORBIDDEN
        );
        assert!(require_edit_entry(&editor, &w, &["sa".into(), "both".into()], &[]).is_ok());
        assert_eq!(
            require_edit_entry(&editor, &w, &["sb".into()], &[])
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert!(!can_edit_entry(&editor, &w, &[], &[]));
    }

    #[test]
    fn groups_give_a_role_on_the_group_only() {
        let mut w = world();
        w.add_automatic_groups();
        w.groups.insert(
            "g".into(),
            crate::reach::GroupInfo {
                spaces: ["a".to_string()].into(),
                screens: ["sb".to_string()].into(),
                ..Default::default()
            },
        );
        let editor = user("a", SpaceRole::Editor);
        assert!(require_group(&editor, &w, "g", SpaceRole::Editor).is_ok());
        assert!(!can_see_screen(&editor, &w, "sb"));
        assert!(playlist_on_group(&w, "pa", "g"));
        assert!(!playlist_on_group(&w, "pb", "g"));
        assert_eq!(playlist_not_on_group(&w, "pb", "g").params["group"], "g");
        let op = user("a", SpaceRole::Operator);
        assert_eq!(
            require_group(&op, &w, "g", SpaceRole::Editor)
                .unwrap_err()
                .reason,
            Some("group_editor_required")
        );
        let other = user("b", SpaceRole::Admin);
        assert_eq!(
            require_group(&other, &w, "g", SpaceRole::Operator)
                .unwrap_err()
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(group_role(&editor, &w, "all"), None);
        assert_eq!(
            group_role(&org(OrgRole::Editor), &w, "all"),
            Some(SpaceRole::Editor)
        );
        assert_eq!(group_role(&editor, &w, "space:a"), Some(SpaceRole::Editor));
        let admin = user("a", SpaceRole::Admin);
        let spaces = ["a".to_string()];
        assert!(can_manage_group(&admin, false, &spaces));
        assert!(!can_manage_group(&admin, true, &spaces));
        assert!(!can_manage_group(&admin, false, &["a".into(), "b".into()]));
        assert!(!can_manage_group(&editor, false, &spaces));
        assert!(!can_manage_group(&admin, false, &[]));
        assert!(may_group_screen(&admin, &w, &spaces, "sa"));
        assert!(!may_group_screen(&admin, &w, &spaces, "sb"));
        // Being admin of an Everyone space doesn't make every screen theirs to group with other content.
        w.spaces.get_mut("b").unwrap().everyone = true;
        w.add_screen("sa", ["a"]);
        assert!(!may_group_screen(&other, &w, &["a".into()], "sa"));
        assert!(may_group_screen(&other, &w, &["b".into()], "sa"));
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
