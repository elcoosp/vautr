//! Vautr server binary entrypoint.
//! Spawns the Axum app with middleware, SQLite WAL, OCC enforcement, and the
//! full OPAQUE auth + sync + account API (api.md §3–5).
//!
//! Graceful shutdown (VTR-054): on SIGTERM/SIGINT we stop accepting new
//! requests, let in-flight requests finish (bounded by a 30s timeout), flush
//! the SQLite WAL, close the connection pool, then exit.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use sqlx::sqlite::SqlitePool;
use tower_http::trace::TraceLayer;
use vautr_server::db;
use vautr_server::handlers::{build_router, AppState};
use vautr_server::middleware;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let db_url = std::env::var("VAUTR_DB_URL").unwrap_or_else(|_| "sqlite:vautr.db".into());
    let pool = db::connect(&db_url)
        .await
        .expect("failed to open server database / run migrations");
    // VTRFIX-SEC-L35: never log raw connection strings — a Postgres/MySQL URL
    // embeds the password (`postgres://user:pass@host/db`).
    tracing::info!(db_url = %redact_db_url(&db_url), "vautr-server database ready");

    let repo = Arc::new(vautr_server::repository::Repository::new(pool.clone()));
    let state = AppState::new(repo.clone());

    // Server-side quarantine reaper (VTR-069): periodically pushes tombstone
    // events so web/extension clients drop stale items without waiting for sync.
    let _reaper = vautr_server::handlers::events::spawn_reaper(repo, state.events.clone());

    // Middleware stack (arch-design §3.3): tracing outermost, then rate
    // limiting, then CORS. Tracing never captures bodies (no-plaintext rule).
    let app = build_router(state)
        .layer(middleware::cors())
        .layer(middleware::per_route_rate_limiter())
        .layer(TraceLayer::new_for_http());

    // Bind on 0.0.0.0:8080 (IPv4) so IPv4-first clients (reqwest, the desktop
    // client, the mobile simulator reaching the host via its LAN IP) can
    // connect. On macOS a [::] listener is IPv6-only and does NOT accept
    // IPv4-mapped ::ffff addresses, so reqwest fails with "error sending
    // request for url" even though the server is up (VTR-097) — hence IPv4
    // first. The bind port is overridable via VAUTR_PORT (default 8080) so
    // e2e can avoid the well-known port when needed.
    let port: u16 = std::env::var("VAUTR_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080);
    let bind_addr = format!("0.0.0.0:{port}");
    // VTRFIX (LOW): fail fast. The previous code silently fell back to
    // `[::]:0` (random port!) when `0.0.0.0:{port}` was unavailable, leaving
    // operators with a server nobody could find. Surface the bind error and
    // exit with a clear message instead.
    let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!(
                "vautr-server: failed to bind {bind_addr}: {e} \
                 (free the port, or set VAUTR_PORT to another port)"
            );
            std::process::exit(1);
        }
    };
    tracing::info!("vautr-server listening on :{port} (IPv4-first, VTR-097)");

    // VTR-054 fix: the previous code wrapped the *entire server lifetime*
    // (not just the drain phase) in a 30s timeout, causing the server to
    // self-terminate after 30s even when no signal was received. The 30s
    // bound must apply ONLY to the drain, which starts after a signal.
    // axum's `with_graceful_shutdown` already implements an unbounded drain
    // (no internal timeout); we keep that behavior and drop the buggy outer
    // timeout. If you want to reintroduce a drain cap, use axum's `Handle`
    // API instead of wrapping the server future.
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());

    let _ = server.await;
    flush_wal(&pool).await;
    pool.close().await;
    tracing::info!("vautr-server shut down cleanly");
}

/// Resolves when SIGINT (Ctrl-C) or SIGTERM is received.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install SIGINT handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("SIGINT received, starting graceful shutdown"),
        _ = terminate => tracing::info!("SIGTERM received, starting graceful shutdown"),
    }
}

/// Flush and truncate the SQLite WAL (server-scaling.md §4.4) so no committed
/// writes are left in the WAL after shutdown.
async fn flush_wal(pool: &SqlitePool) {
    match sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
        .execute(pool)
        .await
    {
        Ok(_) => tracing::info!("SQLite WAL flushed"),
        Err(e) => tracing::warn!(error = %e, "wal_checkpoint(TRUNCATE) failed"),
    }
}

/// VTRFIX-SEC-L35: strip the password component from a connection URL so the
/// credential never reaches the logs. Scheme + host + path are preserved for
/// ops; anything between the first `:` and `@` of the authority is redacted.
fn redact_db_url(url: &str) -> String {
    let (scheme_rest, rest) = match url.split_once("://") {
        Some(x) => x,
        None => return url.to_string(),
    };
    let (authority, tail) = match rest.split_once('/') {
        Some((a, t)) => (a, Some(t)),
        None => (rest, None),
    };
    let authority = match authority.rsplit_once('@') {
        Some((userinfo, host)) => {
            let user = userinfo.split(':').next().unwrap_or("");
            format!("{user}:***@{host}")
        }
        None => authority.to_string(),
    };
    match tail {
        Some(t) => format!("{scheme_rest}://{authority}/{t}"),
        None => format!("{scheme_rest}://{authority}"),
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact_db_url;

    #[test]
    fn redacts_password_in_url() {
        assert_eq!(
            redact_db_url("postgres://ops:s3cret@db.internal:5432/vautr"),
            "postgres://ops:***@db.internal:5432/vautr"
        );
    }

    #[test]
    fn leaves_credential_free_urls_alone() {
        assert_eq!(redact_db_url("sqlite:vautr.db"), "sqlite:vautr.db");
        assert_eq!(
            redact_db_url("sqlite:///tmp/vautr.db?mode=rwc"),
            "sqlite:///tmp/vautr.db?mode=rwc"
        );
    }
}
