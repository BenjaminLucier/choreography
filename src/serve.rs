//! `choreography serve`: the HTTP server.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::app::AppState;
use crate::clock::Clock;
use crate::config::Config;
#[cfg(feature = "web")]
use crate::web;
use crate::{auth, db, mcp, registry, retention};

/// Serves until Ctrl-C, then finishes the requests in flight.
pub(crate) async fn run(config: &Config) -> Result<()> {
    // Opens (and creates, and migrates) the database first, so a bad path or a newer file fails
    // here and not on the first request.
    let pool = db::open(&config.db).await?;
    let listener = TcpListener::bind(config.addr)
        .await
        .with_context(|| format!("listening on {}", config.addr))?;
    let addr = listener
        .local_addr()
        .context("reading the listening address")?;
    // Held until the server stops: it is how `mcp` knows this board and its database.
    let published = registry::publish(addr, &config.db).await;
    if let Err(error) = &published {
        tracing::warn!(error = %format!("{error:#}"), "`choreography mcp` can't find this board");
    }
    tracing::info!(%addr, "listening");
    let app = Arc::new(AppState::new(pool.clone(), Clock::System, config));
    let streams = CancellationToken::new();
    // Removes what has aged out; none with `forever`. Stopped by the same signal as the streams.
    let retention = retention::start(
        pool.clone(),
        Clock::System,
        config.retention,
        streams.clone(),
    );
    let router = router(&app, &streams, addr);
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        // If the signal can't be watched, run until killed rather than stop at once.
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
        tracing::info!("shutting down");
        // An agent listening on an open stream would otherwise keep the shutdown waiting.
        streams.cancel();
    })
    .await
    .context("serving")?;
    // A pass in the middle of a batch finishes it before the database closes.
    if let Some(retention) = retention {
        retention.await.context("stopping the retention task")?;
    }
    pool.close().await;
    Ok(())
}

/// The routes. The operator console is only part of them when the server is bound to a loopback
/// address (`addr`, see [`web::serves`]); elsewhere it is absent, not merely refused. Without the
/// `web` feature it is never there.
fn router(
    app: &Arc<AppState>,
    streams: &CancellationToken,
    #[cfg_attr(
        not(feature = "web"),
        expect(unused_variables, reason = "only the console needs the address")
    )]
    addr: SocketAddr,
) -> Router {
    let mcp = Router::new()
        .route_service("/mcp", mcp::service(Arc::clone(app), streams.clone()))
        // Only `/mcp` asks for a token: an unknown path is a plain 404, not a 401.
        .route_layer(from_fn_with_state(Arc::clone(app), auth::bearer));
    let router = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(mcp);
    #[cfg(feature = "web")]
    {
        if web::serves(addr.ip()) {
            tracing::info!("operator console at http://{addr}/");
            return router.merge(web::routes(Arc::clone(app), streams.clone()));
        }
        tracing::info!("not bound to a loopback address: only /mcp is served, with no console");
    }
    router
}
