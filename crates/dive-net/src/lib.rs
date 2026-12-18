use bytes::Bytes;
use dive_proto::{
    ALPN_RPC, IslandEndpoint, OceanId, PresenceEvent, RpcError, RpcRequest, RpcResponse, WhaleId,
};
use futures_lite::StreamExt;
use iroh::address_lookup::MemoryLookup;
use iroh::endpoint::{Connection, RelayMode, presets};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayUrl, SecretKey, TransportAddr};
use iroh_gossip::{Event as GossipEvent, Gossip, GossipReceiver, GossipSender, TopicId};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use tracing::{debug, warn};

/// Default timeout applied to remote Whale RPC round-trips.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum NetError {
    #[error("iroh endpoint bind error: {0}")]
    Bind(String),
    #[error("invalid island relay url {url}: {reason}")]
    InvalidIslandUrl { url: String, reason: String },
    #[error("invalid whale id: {0}")]
    InvalidWhaleId(String),
    #[error("gossip error: {0}")]
    Gossip(String),
    #[error("rpc transport error: {0}")]
    Transport(String),
    #[error("rpc timed out after {0:?}")]
    Timeout(Duration),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}

/// Callback invoked by `dive-net` for each authenticated remote Whale RPC request.
/// In `dive-server`, this MUST pass through `dive-auth::PolicyGate` before touching any service.
pub trait RemoteRpcHandler: Send + Sync + std::fmt::Debug + 'static {
    fn handle(
        &self,
        peer: WhaleId,
        request: RpcRequest,
    ) -> Pin<Box<dyn Future<Output = RpcResponse> + Send + '_>>;
}

#[derive(Debug, Clone)]
pub struct NetworkConfig {
    pub secret_key_bytes: [u8; 32],
    /// Custom user-managed Island relays. When non-empty, traffic uses `RelayMode::Custom`.
    pub islands: Vec<IslandEndpoint>,
    /// When `islands` is empty: if true, use Iroh default relays (`presets::N0`); if false, disable relays (local/test).
    pub allow_default_relays: bool,
    /// When true and custom `islands` are configured, forces relay-only paths (useful for testing Island traversal).
    pub force_relay_only: bool,
}

#[derive(Debug, Clone)]
struct DiveRpcProtocol {
    handler: Arc<dyn RemoteRpcHandler>,
}

impl ProtocolHandler for DiveRpcProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let remote_id = connection.remote_id();
        let peer = WhaleId::from_public_key_bytes(remote_id.as_bytes());
        let (mut send, mut recv) = connection.accept_bi().await?;

        let raw = tokio::time::timeout(DEFAULT_RPC_TIMEOUT, recv.read_to_end(4 * 1024 * 1024))
            .await
            .map_err(|_| {
                AcceptError::from_err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "rpc read timed out",
                ))
            })?
            .map_err(AcceptError::from_err)?;
        let resp = match serde_json::from_slice::<RpcRequest>(&raw) {
            Ok(req) => self.handler.handle(peer, req).await,
            Err(e) => RpcResponse::Error(RpcError {
                code: "BAD_REQUEST".into(),
                message: e.to_string(),
            }),
        };

        let encoded = serde_json::to_vec(&resp).map_err(AcceptError::from_err)?;
        send.write_all(&encoded)
            .await
            .map_err(AcceptError::from_err)?;
        send.finish().map_err(AcceptError::from_err)?;
        // Wait briefly for the peer to finish reading the response stream and close cleanly.
        let _ = tokio::time::timeout(Duration::from_secs(5), connection.closed()).await;
        Ok(())
    }
}

/// P2P networking node for a Whale daemon backed by `iroh` + `iroh-gossip`.
pub struct WhaleNetwork {
    endpoint: Endpoint,
    address_lookup: MemoryLookup,
    gossip: Gossip,
    router: Router,
    islands: Vec<IslandEndpoint>,
}

impl WhaleNetwork {
    pub async fn bind(
        config: NetworkConfig,
        rpc_handler: Option<Arc<dyn RemoteRpcHandler>>,
    ) -> Result<Self, NetError> {
        let secret = SecretKey::from_bytes(&config.secret_key_bytes);
        let address_lookup = MemoryLookup::new();

        let mut builder = if !config.islands.is_empty() {
            let mut relay_urls = Vec::with_capacity(config.islands.len());
            for island in &config.islands {
                let parsed: RelayUrl =
                    island
                        .url
                        .as_str()
                        .parse()
                        .map_err(|e| NetError::InvalidIslandUrl {
                            url: island.url.to_string(),
                            reason: format!("{e}"),
                        })?;
                relay_urls.push(parsed);
            }
            let relay_map = RelayMap::from_iter(relay_urls);
            let b = Endpoint::builder(presets::Minimal)
                .secret_key(secret)
                .relay_mode(RelayMode::Custom(relay_map));
            if config.force_relay_only {
                b.clear_ip_transports()
            } else {
                b
            }
        } else if config.allow_default_relays {
            Endpoint::builder(presets::N0).secret_key(secret)
        } else {
            Endpoint::builder(presets::Minimal)
                .secret_key(secret)
                .relay_mode(RelayMode::Disabled)
        };

        let mut alpns = vec![iroh_gossip::ALPN.to_vec()];
        if rpc_handler.is_some() {
            alpns.push(ALPN_RPC.to_vec());
        }
        builder = builder.address_lookup(address_lookup.clone()).alpns(alpns);

        let endpoint = builder
            .bind()
            .await
            .map_err(|e| NetError::Bind(e.to_string()))?;

        let gossip = Gossip::builder().spawn(endpoint.clone());

        let mut router_builder =
            Router::builder(endpoint.clone()).accept(iroh_gossip::ALPN, gossip.clone());

        if let Some(handler) = rpc_handler {
            router_builder = router_builder.accept(ALPN_RPC, DiveRpcProtocol { handler });
        }

        let router = router_builder.spawn();
        debug!(whale_id = %endpoint.id(), "whale network bound");

        Ok(Self {
            endpoint,
            address_lookup,
            gossip,
            router,
            islands: config.islands,
        })
    }

    pub fn whale_id(&self) -> WhaleId {
        WhaleId::from_public_key_bytes(self.endpoint.id().as_bytes())
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn islands(&self) -> &[IslandEndpoint] {
        &self.islands
    }

    pub fn direct_addrs(&self) -> Vec<SocketAddr> {
        self.endpoint.bound_sockets()
    }

    /// Wait until this Whale has established a connection to its home Island relay (when relays are enabled).
    pub async fn wait_online(&self) {
        self.endpoint.online().await;
    }

    /// Register a remote peer's Island relay URLs and/or direct socket addresses in the local lookup table
    /// so both `call_rpc` and `iroh-gossip` can reach it without external DNS.
    pub fn register_peer(
        &self,
        peer: &WhaleId,
        islands: &[IslandEndpoint],
        direct_addrs: &[SocketAddr],
    ) -> Result<EndpointAddr, NetError> {
        let id = whale_id_to_endpoint_id(peer)?;
        let mut addrs = Vec::with_capacity(islands.len() + direct_addrs.len());
        for island in islands {
            let parsed: RelayUrl =
                island
                    .url
                    .as_str()
                    .parse()
                    .map_err(|e| NetError::InvalidIslandUrl {
                        url: island.url.to_string(),
                        reason: format!("{e}"),
                    })?;
            addrs.push(TransportAddr::Relay(parsed));
        }
        for sock in direct_addrs {
            addrs.push(TransportAddr::Ip(*sock));
        }
        let endpoint_addr = EndpointAddr::from_parts(id, addrs);
        self.address_lookup.add_endpoint_info(endpoint_addr.clone());
        Ok(endpoint_addr)
    }

    /// Dial a remote Whale over E2E-encrypted QUIC (`ALPN_RPC`) and execute a single RPC call
    /// using [`DEFAULT_RPC_TIMEOUT`].
    pub async fn call_rpc(
        &self,
        peer: &WhaleId,
        islands: &[IslandEndpoint],
        direct_addrs: &[SocketAddr],
        request: &RpcRequest,
    ) -> Result<RpcResponse, NetError> {
        self.call_rpc_with_timeout(peer, islands, direct_addrs, request, DEFAULT_RPC_TIMEOUT)
            .await
    }

    /// Dial a remote Whale over E2E-encrypted QUIC (`ALPN_RPC`) with an explicit round-trip timeout.
    pub async fn call_rpc_with_timeout(
        &self,
        peer: &WhaleId,
        islands: &[IslandEndpoint],
        direct_addrs: &[SocketAddr],
        request: &RpcRequest,
        timeout: Duration,
    ) -> Result<RpcResponse, NetError> {
        let addr = self.register_peer(peer, islands, direct_addrs)?;
        let payload = serde_json::to_vec(request)?;

        tokio::time::timeout(timeout, async {
            let conn = self
                .endpoint
                .connect(addr, ALPN_RPC)
                .await
                .map_err(|e| NetError::Transport(format!("connect failed: {e}")))?;

            let (mut send, mut recv) = conn
                .open_bi()
                .await
                .map_err(|e| NetError::Transport(format!("open_bi failed: {e}")))?;

            send.write_all(&payload)
                .await
                .map_err(|e| NetError::Transport(format!("write failed: {e}")))?;
            send.finish()
                .map_err(|e| NetError::Transport(format!("finish failed: {e}")))?;

            let raw_resp = recv
                .read_to_end(4 * 1024 * 1024)
                .await
                .map_err(|e| NetError::Transport(format!("read response failed: {e}")))?;
            let resp: RpcResponse = serde_json::from_slice(&raw_resp)?;
            conn.close(0u32.into(), b"done");
            Ok(resp)
        })
        .await
        .map_err(|_| NetError::Timeout(timeout))?
    }

    /// Subscribe to an Ocean's gossip topic for live presence & splash animations.
    pub async fn join_ocean(
        &self,
        ocean_id: &OceanId,
        bootstrap_peers: &[WhaleId],
    ) -> Result<OceanChannel, NetError> {
        let topic = TopicId::from_bytes(ocean_id.gossip_topic_bytes());
        let mut peers = Vec::with_capacity(bootstrap_peers.len());
        for peer in bootstrap_peers {
            peers.push(whale_id_to_endpoint_id(peer)?);
        }

        let handle = self
            .gossip
            .subscribe(topic, peers)
            .await
            .map_err(|e| NetError::Gossip(e.to_string()))?;
        let (sender, receiver) = handle.split();
        Ok(OceanChannel { sender, receiver })
    }

    pub async fn shutdown(self) -> Result<(), NetError> {
        self.router
            .shutdown()
            .await
            .map_err(|e| NetError::Transport(e.to_string()))
    }
}

fn whale_id_to_endpoint_id(peer: &WhaleId) -> Result<EndpointId, NetError> {
    let bytes = peer
        .as_bytes_32()
        .map_err(|e| NetError::InvalidWhaleId(e.to_string()))?;
    EndpointId::from_bytes(&bytes).map_err(|e| NetError::InvalidWhaleId(e.to_string()))
}

pub struct OceanChannel {
    sender: GossipSender,
    receiver: GossipReceiver,
}

impl OceanChannel {
    pub async fn wait_joined(&mut self) -> Result<(), NetError> {
        self.receiver
            .joined()
            .await
            .map_err(|e| NetError::Gossip(e.to_string()))
    }

    pub async fn broadcast_presence(&self, event: &PresenceEvent) -> Result<(), NetError> {
        let bytes = Bytes::from(serde_json::to_vec(event)?);
        self.sender
            .broadcast(bytes)
            .await
            .map_err(|e| NetError::Gossip(e.to_string()))
    }

    pub async fn next_presence(&mut self) -> Option<PresenceEvent> {
        while let Some(item) = self.receiver.next().await {
            match item {
                Ok(GossipEvent::Received(msg)) => {
                    match serde_json::from_slice::<PresenceEvent>(&msg.content) {
                        Ok(ev) => return Some(ev),
                        Err(err) => warn!(%err, "ignoring malformed presence gossip payload"),
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(%err, "gossip stream error");
                    return None;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn binds_local_whale_network_with_deterministic_identity() {
        let secret = [42u8; 32];
        let net = WhaleNetwork::bind(
            NetworkConfig {
                secret_key_bytes: secret,
                islands: vec![],
                allow_default_relays: false,
                force_relay_only: false,
            },
            None,
        )
        .await
        .unwrap();

        let expected =
            WhaleId::from_public_key_bytes(SecretKey::from_bytes(&secret).public().as_bytes());
        assert_eq!(net.whale_id(), expected);
        net.shutdown().await.unwrap();
    }
}
