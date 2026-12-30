mod alerts;
mod api_keys;
mod assignments;
pub(crate) mod blobs;
mod brand;
pub(crate) use brand::{check_values as check_brand, Brand};
pub mod claim;
mod device;
pub(crate) mod device_auth;
mod exports;
mod floor_plans;
mod folders;
mod getting_started;
pub(crate) mod guest_links;
mod imports;
mod media;
mod media_folders;
mod moves;
pub mod nodes;
mod notices;
mod org;
mod pairing;
mod playlists;
pub mod quality_profiles;
mod schedule;
mod screen_groups;
pub(crate) mod screens;
mod soundtracks;
mod spaces;
mod system;
mod templates;
mod trash;
mod updates;
mod users;
mod ws;

pub use guest_links::end_dead_guest_overrides;
pub use media::{sweep_uploads, sweep_uploads_once};
pub use org::{DEFAULT_THEME, THEMES};

use axum::{
    extract::DefaultBodyLimit,
    http::{header, Request},
    response::Response,
    routing::{get, patch, post, put},
    Router,
};
use serde::Deserialize;
use tower_http::trace::TraceLayer;

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};

/// Query for list routes that can filter by space.
#[derive(Deserialize)]
pub struct ListQuery {
    space_id: Option<String>,
}

/// Body of the playlist and soundtrack copy routes.
#[derive(Deserialize)]
pub struct CopyInput {
    pub(super) space_id: String,
    pub(super) folder_id: Option<String>,
    /// Copy name. Source name is used when left out.
    pub(super) name: Option<String>,
}

/// A playlist's or soundtrack's folder is one of its space's folders.
async fn check_item_folder(s: &AppState, space_id: &str, folder: Option<&str>) -> ApiResult<()> {
    let Some(f) = folder else { return Ok(()) };
    let found: Option<String> =
        sqlx::query_scalar("SELECT space_id FROM media_folders WHERE id = ?")
            .bind(f)
            .fetch_optional(&s.db)
            .await?;
    match found {
        Some(space) if space == space_id => Ok(()),
        _ => Err(ApiError::unprocessable(
            "invalid_folder",
            "That folder isn't in this space. Refresh and pick another.",
        )
        .because("folder_unknown")),
    }
}

/// Marks a response carrying a secret as uncacheable.
fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r.headers_mut()
        .insert(header::PRAGMA, "no-cache".parse().unwrap());
    r
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(system::healthz))
        .route("/v1/metrics", get(system::metrics))
        .route("/v1/info", get(system::info))
        .route("/v1/info/logo/{variant}", get(system::logo))
        .route("/v1/auth/config", get(system::auth_config))
        .route(
            "/v1/me",
            get(system::me)
                .patch(system::patch_me)
                .delete(org::hosted_only),
        )
        .route("/v1/me/organizations", get(org::mine))
        .route("/v1/organizations", post(org::create))
        .route("/v1/invites/{id}/accept", post(org::accept_invite))
        .route("/v1/joinable/{id}/join", post(org::accept_invite))
        .route(
            "/v1/organization/domain-join",
            get(org::hosted_only).put(org::hosted_only),
        )
        .route("/v1/organization/members", get(org::hosted_only))
        .route(
            "/v1/organization/members/{id}",
            axum::routing::put(org::hosted_only).delete(org::hosted_only),
        )
        .route("/v1/organization/invites", get(org::hosted_only).post(org::hosted_only))
        .route("/v1/organization/invites/{id}", axum::routing::delete(org::hosted_only))
        .route("/v1/organization/membership", axum::routing::delete(org::hosted_only))
        .route("/v1/organization", axum::routing::delete(org::hosted_only))
        .route("/v1/organization/billing", get(org::hosted_only))
        .route("/v1/organization/billing/checkout", post(org::hosted_only))
        .route("/v1/organization/billing/portal", post(org::hosted_only))
        .route("/v1/organization/billing/invoices", get(org::hosted_only))
        .route("/v1/organization/audit-log", get(org::hosted_only))
        .route(
            "/v1/organization/storage",
            get(org::hosted_only)
                .put(org::hosted_only)
                .delete(org::hosted_only),
        )
        .route("/v1/settings", get(org::get_settings).patch(org::patch_settings))
        .route("/v1/getting-started", get(getting_started::get).put(getting_started::put))
        .route(
            "/v1/quality-profiles",
            get(quality_profiles::list).post(quality_profiles::create),
        )
        .route(
            "/v1/quality-profiles/{id}",
            patch(quality_profiles::patch).delete(quality_profiles::delete),
        )
        .route("/v1/imported/people", get(moves::people))
        .route("/v1/imported/screens", get(moves::screens))
        .route("/v1/device-moves", get(moves::list).post(moves::offer))
        .route("/v1/device-moves/{nodeId}", axum::routing::delete(moves::cancel))
        .route("/v1/device/move", get(moves::device_get).post(moves::device_report))
        .route("/v1/players/adopt", post(moves::adopt))
        .route("/v1/spaces", get(spaces::list).post(spaces::create))
        .route("/v1/spaces/{id}", get(spaces::get).patch(spaces::patch).delete(spaces::delete))
        .route("/v1/spaces/{id}/members", get(spaces::members))
        .route("/v1/spaces/{id}/members/{subject}", put(spaces::put_member).delete(spaces::delete_member))
        .route("/v1/spaces/{id}/invites", get(spaces::invites).post(spaces::create_invite))
        .route("/v1/spaces/{id}/invites/{inviteId}", axum::routing::delete(spaces::delete_invite))
        .route("/v1/blobs/uploads", post(blobs::upload))
        .route(
            "/v1/blobs/{sha}",
            get(blobs::get).head(blobs::get),
        )
        .route("/v1/media-folders", get(media_folders::list).post(media_folders::create))
        .route(
            "/v1/media-folders/{id}",
            get(media_folders::get).patch(media_folders::patch).delete(media_folders::delete),
        )
        .route("/v1/media-folders/{id}/usage", get(media_folders::usage))
        .route("/v1/media", get(media::list).post(media::create))
        .route("/v1/media/uploads", get(media::list_uploads).post(media::upload))
        .route("/v1/media/uploads/{id}", axum::routing::delete(media::abort_upload))
        .route("/v1/media/uploads/{id}/parts", post(media::upload_parts))
        .route("/v1/media/uploads/{id}/complete", post(media::complete_upload))
        .route("/v1/media/{id}", get(media::get).patch(media::patch).delete(media::delete))
        .route("/v1/media/{id}/usage", get(media::usage))
        .route("/v1/media/{id}/replace", post(media::replace))
        .route("/v1/media/{id}/copy", post(media::copy))
        .route(
            "/v1/playlists",
            get(playlists::list)
                .post(playlists::create)
                .layer(DefaultBodyLimit::max(crate::canvas::MAX_PLAYLIST_BODY)),
        )
        .route(
            "/v1/playlists/{id}",
            get(playlists::get)
                .put(playlists::update)
                .patch(playlists::patch)
                .delete(playlists::delete)
                .layer(DefaultBodyLimit::max(crate::canvas::MAX_PLAYLIST_BODY)),
        )
        .route("/v1/playlists/{id}/copy", post(playlists::copy))
        .route("/v1/templates", get(templates::list).post(templates::create))
        .route(
            "/v1/templates/{id}",
            get(templates::get).put(templates::update).delete(templates::delete),
        )
        .route("/v1/brand", get(brand::get).put(brand::put))
        .route("/v1/brand/logos", post(brand::upload_logo))
        .route("/v1/brand/logos/{sha256}", get(brand::logo))
        .route("/v1/soundtracks", get(soundtracks::list).post(soundtracks::create))
        .route(
            "/v1/soundtracks/{id}",
            get(soundtracks::get)
                .put(soundtracks::update)
                .patch(soundtracks::patch)
                .delete(soundtracks::delete),
        )
        .route("/v1/soundtracks/{id}/copy", post(soundtracks::copy))
        .route("/v1/imports", get(imports::list).post(imports::create))
        .route("/v1/imports/{id}", get(imports::get).delete(imports::delete))
        .route("/v1/imports/{id}/parts/{number}", axum::routing::put(imports::part))
        .route("/v1/imports/{id}/start", post(imports::start))
        .route("/v1/exports", get(exports::list).post(exports::create))
        .route("/v1/exports/{id}", axum::routing::delete(exports::delete))
        .route("/v1/exports/{id}/download", get(exports::download))
        .route("/v1/trash", get(trash::list))
        .route("/v1/trash/{id}", axum::routing::delete(trash::delete))
        .route("/v1/trash/{id}/restore", post(trash::restore))
        .route("/v1/folders", get(folders::list).post(folders::create))
        .route("/v1/folders/{id}", patch(folders::patch).delete(folders::delete))
        .route("/v1/playlist-folders", get(folders::list).post(folders::create))
        .route("/v1/playlist-folders/{id}", patch(folders::patch).delete(folders::delete))
        .route("/v1/nodes", get(nodes::list))
        .route("/v1/nodes/{id}", get(nodes::get).patch(nodes::patch).delete(nodes::delete))
        .route("/v1/nodes/{id}/outputs", get(nodes::list_outputs))
        .route("/v1/nodes/{id}/outputs/{output_key}/assign", post(nodes::assign_output))
        .route("/v1/nodes/{id}/assignments", get(assignments::node_get).put(assignments::node_put))
        .route("/v1/nodes/{id}/reset-counters", post(assignments::node_reset_counters))
        .route("/v1/nodes/{id}/ndi-outputs", post(assignments::node_add_ndi))
        .route("/v1/nodes/{id}/ndi-outputs/{output_key}", axum::routing::delete(assignments::node_remove_ndi))
        .route("/v1/screens/{id}/move", post(assignments::move_screen))
        .route("/v1/screen-groups", get(screen_groups::list).post(screen_groups::create))
        .route(
            "/v1/screen-groups/{id}",
            get(screen_groups::get).patch(screen_groups::patch).delete(screen_groups::delete),
        )
        .route("/v1/screens", get(screens::list))
        .route("/v1/screens/overrides", post(screens::bulk_override))
        .route("/v1/screens/commands", post(screens::bulk_command))
        .route("/v1/screens/{id}/spaces", put(screens::put_spaces))
        .route("/v1/screens/{id}/events", get(screens::events))
        .route("/v1/screens/{id}/report", get(screens::report))
        .route("/v1/screens/{id}", get(screens::get).patch(screens::patch).delete(screens::delete))
        .route("/v1/screens/{id}/guest-links", get(guest_links::list_for_screen))
        .route("/v1/screens/{id}/guest-links/{link_id}", axum::routing::delete(guest_links::revoke_for_screen))
        .route("/v1/guest-link/extend", post(guest_links::extend_self))
        .route(
            "/v1/guest-link",
            get(guest_links::get_self).delete(guest_links::revoke_self),
        )
        .route("/v1/screens/{id}/command", post(screens::command))
        .route("/v1/screens/{id}/override", put(screens::set_override).delete(screens::clear_override))
        .route("/v1/schedule", get(schedule::list).post(schedule::create))
        .route("/v1/schedule/timeline", get(schedule::timeline))
        .route("/v1/schedule/preview", post(schedule::preview))
        .route("/v1/screen-alerts", get(alerts::get).patch(alerts::patch))
        .route("/v1/screen-alerts/outbox", get(alerts::outbox))
        .route("/v1/screen-alerts/outbox/{id}", post(alerts::sent))
        .route("/v1/screens/{id}/alert-mute", put(alerts::mute).delete(alerts::unmute))
        .route("/v1/notices", get(notices::list))
        .route("/v1/notices/{id}/dismiss", post(notices::dismiss))
        .route("/v1/schedule/{id}", put(schedule::update).patch(schedule::patch).delete(schedule::delete))
        .route("/v1/floor-plans", get(floor_plans::list).post(floor_plans::create))
        .route("/v1/floor-plans/{id}", put(floor_plans::update).delete(floor_plans::delete))
        .route("/v1/api-keys", get(api_keys::list).post(api_keys::create))
        .route("/v1/api-keys/claim", post(api_keys::claim))
        .route("/v1/api-keys/claim/preview", get(api_keys::claim_preview))
        .route("/v1/api-keys/{id}/renew", post(api_keys::renew))
        .route("/v1/audit-log", get(api_keys::audit_log))
        .route("/v1/users/{subject}/access", put(users::put_access))
        .route("/v1/auth/device_authorization", post(device_auth::authorize))
        .route("/v1/auth/token", post(device_auth::token))
        .route("/v1/api-keys/{id}", axum::routing::delete(api_keys::delete))
        .route("/claim", get(claim::page_for))
        .route("/v1/pairing", post(pairing::start))
        .route("/v1/pairing/claim", post(pairing::claim))
        .route("/v1/pairing/preview", get(pairing::preview))
        .route("/v1/pairing/{id}", get(pairing::poll).post(pairing::poll_post))
        .route("/v1/app-updates", get(updates::get).post(updates::request))
        .route("/v1/app-updates/{nodeId}", axum::routing::delete(updates::cancel))
        .route("/v1/device/app", get(updates::device_get).put(updates::device_put))
        .route("/v1/device/update", post(updates::device_report))
        .route("/v1/device", axum::routing::delete(nodes::device_disconnect))
        .route("/v1/device/manifest", get(device::manifest))
        .route("/v1/device/playlists", get(device::playlists))
        .route("/v1/device/playlists/{playlist_id}/preview", get(device::playlist_preview))
        .route("/v1/device/playlist", put(device::select_playlist))
        .route("/v1/device/node", get(device::node))
        .route("/v1/device/outputs", put(device::put_outputs))
        .route("/v1/device/capabilities", put(device::put_capabilities))
        .route("/v1/device/screens", post(device::create_screen))
        .route("/v1/device/screens/{id}/guest-link", post(guest_links::create_for_device_screen))
        .route("/v1/device/assignments", get(assignments::device_get).put(assignments::device_put))
        .route("/v1/device/mode", put(assignments::device_mode))
        .route("/v1/device/ndi-outputs", post(assignments::device_add_ndi))
        .route("/v1/device/ndi-outputs/{output_key}", axum::routing::delete(assignments::device_remove_ndi))
        .route("/v1/device/screens/{id}/command", post(assignments::device_command))
        .route("/v1/device/screens/{id}/status", get(assignments::device_screen_status))
        .route("/v1/ws", get(ws::upgrade))
        .fallback(|| async { ApiError::missing(crate::error::missing::ADDRESS) })
        .layer(axum::middleware::from_fn(crate::client_support::filter))
        .layer(axum::middleware::from_fn_with_state(state.clone(), system::count_requests))
        .layer(TraceLayer::new_for_http().make_span_with(|req: &Request<_>| {
            tracing::info_span!("http", method = %req.method(), path = %req.uri().path())
        }))
        .with_state(state)
}
