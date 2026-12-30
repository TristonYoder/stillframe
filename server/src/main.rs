use std::os::unix::fs::{FileTypeExt, PermissionsExt};

use screen_server::{
    bonjour, build_state, config::Config, lock_data_dir, metrics, router, telemetry, tls,
    BRAND_SLUG,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env()?;
    let errors = telemetry::Errors::default();
    tracing_subscriber::registry()
        .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with(tracing_subscriber::fmt::layer())
        .with(cfg.telemetry.then(|| errors.clone()))
        .init();
    if cfg.telemetry {
        errors.catch_panics();
    }

    let mut args = std::env::args_os().skip(1);
    let import = match args.next() {
        Some(a) if a == "import" => Some(
            args.next()
                .map(std::path::PathBuf::from)
                .ok_or_else(|| anyhow::anyhow!("usage: {BRAND_SLUG}-server import <folder>"))?,
        ),
        Some(a) => anyhow::bail!("unknown command {a:?}; the only one is `import <folder>`"),
        None => None,
    };

    // Held until exit.
    let _lock = lock_data_dir(&cfg.data_dir)?;
    let state = build_state(cfg.clone()).await?;
    tracing::info!("data dir {}", cfg.data_dir.display());
    if let Some(folder) = import {
        let done = screen_server::export::import(&state, &folder).await?;
        println!(
            "Imported {} spaces, {} files, {} playlists, {} screens and {} schedules. \
             {} people get their spaces back when they sign in.",
            done.spaces, done.files, done.playlists, done.screens, done.schedules, done.invited
        );
        if !done.missing.is_empty() {
            println!(
                "These files could not be loaded:\n{}",
                done.missing.join("\n")
            );
        }
        state.db.close().await;
        return Ok(());
    }
    screen_server::auth::warn_unknown_creators(&state).await;
    tokio::spawn(screen_server::schedule::run(state.clone()));
    tokio::spawn(screen_server::routes::sweep_uploads(state.clone()));
    tokio::spawn(screen_server::limits::run(state.clone()));
    tokio::spawn(screen_server::alerts::run(state.clone()));
    tokio::spawn(screen_server::export::run(state.clone()));
    tokio::spawn(screen_server::import::run(state.clone()));
    tokio::spawn(screen_server::updates::run(state.clone()));
    if cfg.telemetry {
        tokio::spawn(telemetry::run(state.clone(), errors));
    }
    if let Some(listen) = cfg.metrics_listen.clone() {
        let app = metrics::router(state.clone());
        tokio::spawn(async move {
            if let Err(e) = metrics::serve(listen, app).await {
                tracing::error!("metrics listener: {e}");
            }
        });
    }

    let shutdown_tx = state.shutdown.clone();
    let shutdown = async move {
        shutdown_signal().await;
        tracing::info!("shutting down");
        let _ = shutdown_tx.send(true);
    };
    let version = env!("CARGO_PKG_VERSION");

    if let Some(path) = cfg.listen.as_deref().and_then(|l| l.strip_prefix("unix:")) {
        prepare_unix_socket(path)?;
        let listener = tokio::net::UnixListener::bind(path)?;
        // A reverse proxy running as another user needs socket write permission.
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(cfg.listen_mode))?;
        tracing::info!("{BRAND_SLUG} server {version} listening on unix:{path}");
        if cfg.bonjour {
            tracing::info!("bonjour is not advertised on a unix socket");
        }
        axum::serve(listener, router(state))
            .with_graceful_shutdown(shutdown)
            .await?;
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(path);
        }
        return Ok(());
    }

    let listener = tokio::net::TcpListener::bind((cfg.bind.as_str(), cfg.port)).await?;
    let port = listener.local_addr()?.port();
    tracing::info!(
        "{BRAND_SLUG} server {version} listening on {}:{port}",
        cfg.bind
    );
    let daemon = if cfg.bonjour {
        let pin = state.tls.as_ref().map(|t| t.pin.as_str());
        bonjour::advertise(port, &state.server_id, pin)
    } else {
        None
    };
    tls::serve_tcp(
        listener,
        state.tls.as_ref(),
        router(state.clone()),
        shutdown,
    )
    .await?;
    if let Some(d) = daemon {
        let _ = d.shutdown();
    }
    Ok(())
}

fn prepare_unix_socket(path: &str) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            std::fs::remove_file(path)?;
            tracing::info!("removed stale socket {path}");
        }
        Ok(_) => anyhow::bail!("{path} exists and is not a socket"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
