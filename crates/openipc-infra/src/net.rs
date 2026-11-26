use std::time::Duration;

use async_trait::async_trait;
use openipc_core::traits::ReachabilityProbe;
use tokio::net::TcpStream;

#[derive(Debug, Clone)]
pub struct TcpReachabilityProbe {
    pub timeout: Duration,
}

impl Default for TcpReachabilityProbe {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(1200),
        }
    }
}

#[async_trait]
impl ReachabilityProbe for TcpReachabilityProbe {
    async fn is_reachable(&self, host: &str, port: u16) -> bool {
        let addr = format!("{host}:{port}");
        matches!(
            tokio::time::timeout(self.timeout, TcpStream::connect(addr)).await,
            Ok(Ok(_))
        )
    }
}
