use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use std::net::SocketAddr;
use thiserror::Error;
use tracing::info;

#[derive(Debug, Error)]
pub enum IslandError {
    #[error("failed to bind tcp listener on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        source: std::io::Error,
    },
    #[error("failed to spawn island relay: {0}")]
    Spawn(String),
    #[error("island shutdown error: {0}")]
    Shutdown(String),
}

#[derive(Debug, Clone)]
pub struct IslandConfig {
    pub bind_addr: SocketAddr,
}

impl Default for IslandConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], 3340)),
        }
    }
}

/// Standalone zero-knowledge "Island" relay node.
/// Forwards E2E-encrypted QUIC/TLS frames between Whales behind NATs without
/// ever seeing code, prompts, or API keys.
pub struct IslandServer {
    inner: Server,
    bound_addr: SocketAddr,
}

impl IslandServer {
    pub async fn spawn(config: IslandConfig) -> Result<Self, IslandError> {
        let listener =
            std::net::TcpListener::bind(config.bind_addr).map_err(|source| IslandError::Bind {
                addr: config.bind_addr,
                source,
            })?;
        let bound_addr = listener.local_addr().map_err(|source| IslandError::Bind {
            addr: config.bind_addr,
            source,
        })?;

        let relay_cfg =
            RelayConfig::from_http_listener(listener).map_err(|source| IslandError::Bind {
                addr: config.bind_addr,
                source,
            })?;

        let mut server_cfg = ServerConfig::default();
        server_cfg.relay = Some(relay_cfg);

        let inner = Server::spawn(server_cfg)
            .await
            .map_err(|e| IslandError::Spawn(e.to_string()))?;

        info!(%bound_addr, "dive island relay listening (zero-knowledge encrypted forwarding)");
        Ok(Self { inner, bound_addr })
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub async fn shutdown(self) -> Result<(), IslandError> {
        self.inner
            .shutdown()
            .await
            .map_err(|e| IslandError::Shutdown(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn island_binds_ephemeral_port_and_shuts_down() {
        let island = IslandServer::spawn(IslandConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        })
        .await
        .unwrap();
        assert_ne!(island.bound_addr().port(), 0);
        island.shutdown().await.unwrap();
    }
}
