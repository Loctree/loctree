//! HTTP transport surface for loctree-mcp.
//!
//! Hosts `rmcp::transport::streamable_http_server::StreamableHttpService`
//! at `/mcp` on the configured bind address, plus the paginated
//! `/context_pack` endpoint. Both sit behind an axum router carrying the
//! bearer-auth layer from [`auth`].
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

pub mod auth;
pub mod context_pack;
pub(crate) mod ws;

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use axum::response::IntoResponse;
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::LoctreeServer;
use auth::{AuthSettings, HttpAuth};

static HTTP_READY: AtomicBool = AtomicBool::new(false);
static ORIGIN_ALLOWLIST: OnceLock<Vec<String>> = OnceLock::new();

/// Record the origins accepted in addition to loopback. The first call wins.
pub(crate) fn install_origin_allowlist(items: Vec<String>) {
    let _ = ORIGIN_ALLOWLIST.set(items);
}

fn mark_http_ready() {
    HTTP_READY.store(true, Ordering::Relaxed);
}

/// 503 while the listener is still coming up. `Retry-After` is one second.
pub(crate) fn unready_response() -> axum::response::Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32000,
            "message": "loctree-mcp is starting; retry initialize"
        }
    });
    (
        axum::http::StatusCode::SERVICE_UNAVAILABLE,
        [
            (axum::http::header::RETRY_AFTER, "1"),
            (axum::http::header::CONTENT_TYPE, "application/json"),
        ],
        serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
    )
        .into_response()
}

fn session_missing_response() -> axum::response::Response {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32001,
            "message": "Unknown or expired Mcp-Session-Id. Send a new initialize request; do not reuse this session."
        }
    });
    (
        axum::http::StatusCode::NOT_FOUND,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string()),
    )
        .into_response()
}

async fn origin_guard(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // A present header that is not valid text must not pass as "absent".
    let origin = request
        .headers()
        .get(axum::http::header::ORIGIN)
        .map(|value| value.to_str().unwrap_or(""));
    let allowlist = ORIGIN_ALLOWLIST.get().map(Vec::as_slice).unwrap_or(&[]);
    if !auth::origin_is_allowed(origin, allowlist) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32003, "message": "Origin is not allowed" }
            })
            .to_string(),
        )
            .into_response();
    }
    next.run(request).await
}

/// Refuse traffic until the bind announcement, and turn an expired session
/// into HTTP 404 JSON-RPC guidance. The status stays 404. It is never 422
/// or 500.
async fn session_recovery_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if !HTTP_READY.load(Ordering::Relaxed) {
        return unready_response();
    }
    let response = next.run(request).await;
    rewrite_missing_session(response).await
}

async fn rewrite_missing_session(response: axum::response::Response) -> axum::response::Response {
    if response.status() != axum::http::StatusCode::NOT_FOUND {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, 64 * 1024).await else {
        return session_missing_response();
    };
    if !bytes
        .windows(b"Session not found".len())
        .any(|window| window == b"Session not found")
    {
        return axum::response::Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let payload = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "error": {
            "code": -32001,
            "message": "Unknown or expired Mcp-Session-Id. Send a new initialize request; do not reuse this session."
        }
    });
    let encoded = serde_json::to_vec(&payload).unwrap_or_default();
    let mut builder = axum::response::Response::builder().status(axum::http::StatusCode::NOT_FOUND);
    for (name, value) in parts.headers.iter() {
        if name == axum::http::header::CONTENT_TYPE || name == axum::http::header::CONTENT_LENGTH {
            continue;
        }
        builder = builder.header(name, value.clone());
    }
    builder
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(encoded))
        .unwrap_or_else(|_| session_missing_response())
}

async fn activity_touch_middleware(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let _in_flight = crate::InFlightRequestGuard::enter();
    next.run(request).await
}

/// Build and run the streamable-http axum server.
///
/// The service factory builds a [`LoctreeServer`] per session sharing one
/// bounded [`crate::SnapshotCache`]; sessions are managed by
/// `LocalSessionManager` (in-memory, default). On Ctrl-C the
/// `CancellationToken` returns from the watch loop and `axum::serve` shuts
/// down gracefully.
///
/// The auth posture is resolved *here*, before the listener is bound, rather
/// than being handed in by the caller. That keeps the fail-safe property
/// structural: there is no way to reach the router — and no way to open a
/// socket — without having gone through [`auth::resolve`], which refuses a
/// non-loopback bind that has neither configured tokens nor an explicit
/// `--allow-unauthenticated`.
pub async fn serve_http(
    bind: &str,
    snapshot_cache_capacity: usize,
    auth_settings: &AuthSettings,
) -> Result<()> {
    use rmcp::transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    };

    // Security gate first: refuse before any socket exists.
    let posture = auth::resolve(bind, auth_settings).await?;

    let cancel = CancellationToken::new();
    let config = StreamableHttpServerConfig::default().with_cancellation_token(cancel.clone());

    let shared_cache = std::sync::Arc::new(tokio::sync::RwLock::new(crate::SnapshotCache::new(
        snapshot_cache_capacity,
    )));
    let service: StreamableHttpService<LoctreeServer, LocalSessionManager> =
        StreamableHttpService::new(
            {
                let shared_cache = std::sync::Arc::clone(&shared_cache);
                move || {
                    Ok(LoctreeServer::with_shared_cache(std::sync::Arc::clone(
                        &shared_cache,
                    )))
                }
            },
            std::sync::Arc::new(LocalSessionManager::default()),
            config,
        );

    let router = axum::Router::new()
        .route(
            "/context_pack",
            axum::routing::get(context_pack::context_pack_handler),
        )
        .nest_service("/mcp", service)
        .layer(axum::middleware::from_fn(activity_touch_middleware));

    // `Router::layer` wraps every route registered so far, so this single call
    // covers both `/mcp` and `/context_pack`. `/context_pack` matters just as
    // much: it takes a project directory off the query string and reads it.
    let router = match &posture {
        HttpAuth::Enforced(manager) => router.layer(axum::middleware::from_fn_with_state(
            manager.clone(),
            auth::bearer_guard,
        )),
        HttpAuth::LoopbackOpen | HttpAuth::ExplicitlyUnauthenticated => router,
    };
    // Outermost: readiness and the expired-session rewrite, then Origin.
    // Bearer stays inside Origin so a forbidden browser never reaches the
    // token store. `/mcp/ws` is not mounted: axum's `ws` feature is absent
    // from the workspace manifest, which this band must not edit.
    let router = router
        .layer(axum::middleware::from_fn(origin_guard))
        .layer(axum::middleware::from_fn(session_recovery_middleware));

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| format!("could not bind streamable-http server on {bind}"))?;
    let local = listener.local_addr().ok();
    if let Some(addr) = local {
        mark_http_ready();
        // Announce the bound address on stdout so orchestrators and integration
        // tests can target an ephemeral (`:0`) bind without pre-reserving a port
        // and then racing the OS into handing that same port to a second
        // process. The HTTP transport leaves stdout free — the MCP protocol
        // rides the TCP socket at `/mcp`; only the stdio transport reserves
        // stdout for JSON-RPC. Flush explicitly: a piped stdout is
        // block-buffered, so a reader blocking on this line would otherwise
        // deadlock until process exit.
        use std::io::Write as _;
        let mut stdout = std::io::stdout();
        let _ = writeln!(stdout, "loctree-mcp http listening on {addr}");
        let _ = stdout.flush();
    }
    info!(
        "Server ready. Streamable-http MCP at http://{}/mcp — {}",
        local
            .map(|a| a.to_string())
            .unwrap_or_else(|| bind.to_string()),
        posture.describe()
    );

    // Graceful shutdown on Ctrl-C / SIGTERM. `axum::serve` honors the
    // cancellation token via `with_graceful_shutdown`.
    let shutdown = {
        let cancel = cancel.clone();
        async move {
            let _ = tokio::signal::ctrl_c().await;
            cancel.cancel();
        }
    };

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await
        .with_context(|| "axum::serve exited with error")?;

    Ok(())
}
