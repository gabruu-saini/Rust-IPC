use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use tokio::net::TcpListener;

use crate::api::build_router;
use crate::state::AppState;

#[derive(Debug, Clone)]
pub struct WebServerOptions {
    pub port: u16,
    pub bind_lan: bool,
}

impl Default for WebServerOptions {
    fn default() -> Self {
        Self {
            port: 8787,
            bind_lan: false,
        }
    }
}

impl WebServerOptions {
    pub fn bind_addr(&self) -> SocketAddr {
        let ip = if self.bind_lan {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        SocketAddr::new(ip, self.port)
    }
}

pub async fn run_web_server(
    state: AppState,
    options: WebServerOptions,
    shutdown: tokio_util::sync::CancellationToken,
) -> std::io::Result<()> {
    let addr = options.bind_addr();
    let listener = TcpListener::bind(addr).await?;
    tracing::info!(
        "Rust-IPC web console listening on http://{addr} ({})",
        if options.bind_lan {
            "LAN"
        } else {
            "localhost only"
        }
    );
    if options.bind_lan {
        tracing::warn!(
            "LAN bind is enabled without TLS; place behind a TLS reverse proxy before exposing beyond your LAN."
        );
    }

    let app = build_router(state).into_make_service_with_connect_info::<SocketAddr>();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await
}
