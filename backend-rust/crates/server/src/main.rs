use std::net::SocketAddr;
use std::path::PathBuf;

use core_domain::AppConfig;
use nimiqshop_server::routes::build_router;
use nimiqshop_server::state::AppState;
use storage::Storage;
use tokio::net::TcpListener;
use tracing::info;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "nimiqshop_server=info,warn".into()),
        )
        .init();

    let config = AppConfig::from_env().unwrap_or_else(|e| {
        eprintln!("FATAL: invalid configuration: {e}");
        std::process::exit(1);
    });

    let storage = if config.sqlite_path == ":memory:" {
        Storage::open_in_memory().expect("open in-memory sqlite")
    } else {
        Storage::open(&config.sqlite_path, config.sqlite_pool_size)
            .expect("open sqlite storage")
    };

    let catalog_dir = std::env::var("CATALOG_DATA_DIR")
        .ok()
        .map(PathBuf::from);
    let state = AppState::new(config.clone(), storage, catalog_dir.as_deref());

    // Enforce strict loopback bind when CLOUDFLARE_TUNNEL_ONLY=true
    if let Err(e) = state.cloudflare_tunnel.validate_listen_addr(&config.listen_addr) {
        eprintln!("FATAL: Cloudflare Tunnel loopback policy violation: {e}");
        std::process::exit(1);
    }

    let app = build_router(state);

    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .expect("bind TCP listener");
    info!(addr = %config.listen_addr, "nimiqshop Rust backend listening");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown signal received, draining connections");
}
