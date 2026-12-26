pub mod access;
pub mod alerts;
pub mod assignments;
pub mod audit;
pub mod auth;
pub mod bonjour;
pub mod canvas;
pub mod config;
pub mod error;
pub mod export;
pub mod hub;
pub mod library;
pub mod limits;
pub mod metrics;
pub mod models;
pub mod ndi;
pub mod notices;
pub mod reach;
pub mod reports;
pub mod routes;
pub mod schedule;
pub mod settings;
pub mod show_dates;
pub mod state;
pub mod storage;
pub mod telemetry;
pub mod tls;
pub mod util;

pub const BRAND_NAME: &str = env!("BRAND_NAME");
pub const BRAND_SLUG: &str = env!("BRAND_SLUG");
/// The name of the editing app (`apple.editor_name` in branding.toml).
pub const BRAND_EDITOR_NAME: &str = env!("BRAND_EDITOR_NAME");
pub const BRAND_BONJOUR_TYPE: &str = env!("BRAND_BONJOUR_TYPE");
pub const BRAND_DEFAULT_PORT: &str = env!("BRAND_DEFAULT_PORT");

pub use routes::claim::claim_page;
pub use routes::router;
pub use state::{build_state, lock_data_dir, AppState};
