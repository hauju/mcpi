//! Serving a [`Gateway`] over stdio or streamable HTTP.

use std::net::SocketAddr;

use axum::{Json, Router as AxumRouter, extract::State, routing::get};
use rmcp::ServiceExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ErrorData, ListToolsResult, PaginatedRequestParams,
    ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::transport::stdio;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{RoleServer, ServerHandler};
use tokio::sync::watch;

use crate::Gateway;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not start the MCP session: {0}")]
    Session(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Serve on this process's stdin/stdout until the client hangs up.
pub async fn serve_stdio(gateway: Gateway) -> Result<(), Error> {
    let service = gateway
        .serve(stdio())
        .await
        .map_err(|e| Error::Session(e.to_string()))?;
    service
        .waiting()
        .await
        .map_err(|e| Error::Session(e.to_string()))?;
    Ok(())
}

/// Serve streamable HTTP at `/mcp` plus a `/health` JSON endpoint, until Ctrl-C.
pub async fn serve_http(gateway: Gateway, bind: SocketAddr) -> Result<(), Error> {
    let ct = tokio_util::sync::CancellationToken::new();
    let listener = tokio::net::TcpListener::bind(bind).await?;
    let serving = serve_http_on(gateway, listener, ct.clone());
    tokio::pin!(serving);
    tokio::select! {
        result = &mut serving => result,
        _ = tokio::signal::ctrl_c() => {
            ct.cancel();
            serving.await
        }
    }
}

/// Serve on an already-bound listener, with shutdown owned by the caller.
pub async fn serve_http_on(
    gateway: Gateway,
    listener: tokio::net::TcpListener,
    ct: tokio_util::sync::CancellationToken,
) -> Result<(), Error> {
    let (_, current) = watch::channel(gateway);
    serve_http_updates(current, listener, ct).await
}

/// Existing client sessions resolve the current catalog on every request.
pub async fn serve_http_updates(
    current: watch::Receiver<Gateway>,
    listener: tokio::net::TcpListener,
    ct: tokio_util::sync::CancellationToken,
) -> Result<(), Error> {
    let mcp = StreamableHttpService::new(
        {
            let current = current.clone();
            move || Ok(Reloadable(current.clone()))
        },
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default().with_cancellation_token(ct.child_token()),
    );
    let app = AxumRouter::new()
        .route("/health", get(health))
        .with_state(current)
        .nest_service("/mcp", mcp);
    let bind = listener.local_addr()?;
    tracing::info!(addr = %bind, "listening (MCP at /mcp)");
    axum::serve(listener, app)
        .with_graceful_shutdown(ct.cancelled_owned())
        .await?;
    Ok(())
}

#[derive(Clone)]
struct Reloadable(watch::Receiver<Gateway>);

impl ServerHandler for Reloadable {
    fn get_info(&self) -> ServerConfig {
        self.0.borrow().get_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let gateway = self.0.borrow().clone();
        gateway.list_tools(request, ctx).await
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let gateway = self.0.borrow().clone();
        ServerHandler::call_tool(&gateway, request, ctx).await
    }
}

async fn health(State(current): State<watch::Receiver<Gateway>>) -> Json<serde_json::Value> {
    let g = current.borrow();
    let mut servers: Vec<&str> = g.entries().iter().map(|e| e.server.as_str()).collect();
    servers.dedup();
    Json(serde_json::json!({
        "status": "ok",
        "tools": g.entries().len(),
        "upstreams": servers,
    }))
}
