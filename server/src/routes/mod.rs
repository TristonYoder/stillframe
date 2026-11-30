mod api_keys;
mod blobs;
mod content_groups;
mod device;
mod device_auth;
mod floor_plans;
mod folders;
mod libraries;
mod media;
mod notices;
mod teams;
pub use media::{sweep_uploads, sweep_uploads_once};
mod assignments;
mod media_folders;
pub mod nodes;
mod org;
mod pairing;
mod playlists;
mod schedule;
mod screens;
mod system;
mod ws;

use axum::{
    extract::DefaultBodyLimit,
    http::Request,
    routing::{get, patch, post, put},
    Router,
};
use tower_http::trace::TraceLayer;

use crate::{error::ApiError, state::AppState};

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(system::healthz))
        .route("/v1/metrics", get(system::metrics))
        .route("/v1/info", get(system::info))
        .route("/v1/auth/config", get(system::auth_config))
        .route("/v1/me", get(system::me).patch(system::patch_me))
        .route("/v1/me/organizations", get(org::mine))
        .route("/v1/organizations", post(org::create))
        .route("/v1/invites/{id}/accept", post(org::accept_invite))
        .route("/v1/settings", get(org::get_settings).patch(org::patch_settings))
        .route("/v1/teams", get(teams::list).post(teams::create))
        .route("/v1/teams/reach", get(teams::reach_matrix))
        .route("/v1/teams/{id}", get(teams::get).put(teams::update).delete(teams::delete))
        .route("/v1/teams/{id}/content-groups", put(teams::put_content_groups))
        .route("/v1/content-groups", get(content_groups::list).post(content_groups::create))
        .route("/v1/content-groups/{id}", patch(content_groups::patch).delete(content_groups::delete))
        .route("/v1/content-groups/{id}/usage", get(content_groups::usage))
        .route("/v1/blobs/uploads", post(blobs::upload))
        .route(
            "/v1/blobs/{sha}",
            get(blobs::get).head(blobs::get).put(blobs::put).layer(DefaultBodyLimit::disable()),
        )
        .route("/v1/libraries", get(libraries::list).post(libraries::create))
        .route("/v1/libraries/test", post(libraries::test))
        .route("/v1/libraries/{id}/teams", put(libraries::put_teams))
        .route("/v1/libraries/{id}", get(libraries::get).patch(libraries::patch).delete(libraries::delete))
        .route("/v1/media-folders", get(media_folders::list).post(media_folders::create))
        .route(
            "/v1/media-folders/{id}",
            get(media_folders::get).patch(media_folders::patch).delete(media_folders::delete),
        )
        .route("/v1/media-folders/{id}/usage", get(media_folders::usage))
        .route("/v1/media", get(media::list).post(media::create))
        .route("/v1/media/uploads", post(media::upload))
        .route("/v1/media/uploads/{id}", axum::routing::delete(media::abort_upload))
        .route("/v1/media/uploads/{id}/parts", post(media::upload_parts))
        .route("/v1/media/uploads/{id}/complete", post(media::complete_upload))
        .route("/v1/media/{id}", get(media::get).patch(media::patch).delete(media::delete))
        .route("/v1/media/{id}/usage", get(media::usage))
        .route("/v1/media/{id}/replace", post(media::replace))
        .route("/v1/playlists", get(playlists::list).post(playlists::create))
        .route(
            "/v1/playlists/{id}",
            get(playlists::get).put(playlists::update).patch(playlists::patch).delete(playlists::delete),
        )
        .route("/v1/playlists/{id}/content-groups", put(playlists::put_content_groups))
        .route("/v1/playlists/{id}/teams", put(playlists::put_teams))
        .route("/v1/playlist-folders", get(folders::list).post(folders::create))
        .route("/v1/playlist-folders/{id}", patch(folders::patch).delete(folders::delete))
        .route("/v1/nodes", get(nodes::list))
        .route("/v1/nodes/{id}", get(nodes::get).patch(nodes::patch).delete(nodes::delete))
        .route("/v1/nodes/{id}/assignments", get(assignments::node_get).put(assignments::node_put))
        .route("/v1/screens/{id}/move", post(assignments::move_screen))
        .route("/v1/screens", get(screens::list))
        .route("/v1/screens/overrides", post(screens::bulk_override))
        .route("/v1/screens/commands", post(screens::bulk_command))
        .route("/v1/screens/{id}/content-groups", put(screens::put_content_groups))
        .route("/v1/screens/{id}/events", get(screens::events))
        .route("/v1/screens/{id}", get(screens::get).patch(screens::patch).delete(screens::delete))
        .route("/v1/screens/{id}/command", post(screens::command))
        .route("/v1/screens/{id}/override", put(screens::set_override).delete(screens::clear_override))
        .route("/v1/schedule", get(schedule::list).post(schedule::create))
        .route("/v1/schedule/timeline", get(schedule::timeline))
        .route("/v1/schedule/preview", post(schedule::preview))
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
        .route("/v1/auth/device_authorization", post(device_auth::authorize))
        .route("/v1/auth/token", post(device_auth::token))
        .route("/v1/api-keys/{id}", axum::routing::delete(api_keys::delete))
        .route("/v1/pairing", post(pairing::start))
        .route("/v1/pairing/claim", post(pairing::claim))
        .route("/v1/pairing/{id}", get(pairing::poll))
        .route("/v1/device/manifest", get(device::manifest))
        .route("/v1/device/playlists", get(device::playlists))
        .route("/v1/device/playlist", put(device::select_playlist))
        .route("/v1/device/node", get(device::node))
        .route("/v1/device/outputs", put(device::put_outputs))
        .route("/v1/device/capabilities", put(device::put_capabilities))
        .route("/v1/device/screens", post(device::create_screen))
        .route("/v1/device/assignments", get(assignments::device_get).put(assignments::device_put))
        .route("/v1/device/mode", put(assignments::device_mode))
        .route("/v1/device/screens/{id}/command", post(assignments::device_command))
        .route("/v1/ws", get(ws::upgrade))
        .fallback(|| async { ApiError::not_found() })
        .layer(axum::middleware::from_fn_with_state(state.clone(), system::count_requests))
        .layer(TraceLayer::new_for_http().make_span_with(|req: &Request<_>| {
            tracing::info_span!("http", method = %req.method(), path = %req.uri().path())
        }))
        .with_state(state)
}
