use crate::identity::{IslandEndpoint, WhaleId};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// Canonical environment ID for the local `dive-server` daemon.
pub const LOCAL_ENVIRONMENT_ID: &str = "local";

/// Default TCP port used by `dive up --remote` / `--listen`.
pub const DEFAULT_REMOTE_PORT: u16 = 7420;

/// URI scheme for one-click shareable environment pairing bundles.
pub const ENVIRONMENT_PAIRING_SCHEME: &str = "dive-env://";

fn default_true() -> bool {
    true
}

fn default_remote_port() -> u16 {
    DEFAULT_REMOTE_PORT
}

/// Transport route type capable of reaching a `dive-server` environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteKind {
    /// Local Unix domain socket (default for the local desktop daemon).
    LocalSocket { path: String },
    /// Direct TCP control-plane endpoint (`host:port`, e.g. LAN, Tailscale, WireGuard, or WAN).
    Tcp { address: String },
    /// On-demand SSH local port-forward tunnel (`ssh -N -L 127.0.0.1:<local>:127.0.0.1:<remote_port> <target>`).
    SshTunnel {
        target: String,
        #[serde(default = "default_remote_port")]
        remote_port: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        identity_file: Option<String>,
    },
    /// Dive-native Ocean P2P E2E-encrypted Iroh QUIC + Island relay route (dialed via local daemon).
    OceanP2p {
        whale_id: WhaleId,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        islands: Vec<IslandEndpoint>,
    },
}

impl RouteKind {
    pub fn badge_label(&self) -> &'static str {
        match self {
            RouteKind::LocalSocket { .. } => "Local",
            RouteKind::Tcp { .. } => "TCP",
            RouteKind::SshTunnel { .. } => "SSH",
            RouteKind::OceanP2p { .. } => "Ocean P2P",
        }
    }

    pub fn endpoint_summary(&self) -> String {
        match self {
            RouteKind::LocalSocket { path } => path.clone(),
            RouteKind::Tcp { address } => address.clone(),
            RouteKind::SshTunnel {
                target,
                remote_port,
                ..
            } => format!("{target} → :{remote_port}"),
            RouteKind::OceanP2p { whale_id, islands } => {
                if islands.is_empty() {
                    format!("whale:{}…", whale_id.short())
                } else {
                    format!(
                        "whale:{}… ({} island{})",
                        whale_id.short(),
                        islands.len(),
                        if islands.len() == 1 { "" } else { "s" }
                    )
                }
            }
        }
    }
}

/// A single prioritized connection route belonging to an Environment (T3-style multi-route).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentRoute {
    pub id: String,
    pub label: String,
    pub kind: RouteKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Lower number = higher priority when auto-selecting routes.
    #[serde(default)]
    pub priority: u32,
}

impl EnvironmentRoute {
    pub fn local_socket(path: impl Into<String>) -> Self {
        Self {
            id: "local-socket".into(),
            label: "Local Socket".into(),
            kind: RouteKind::LocalSocket { path: path.into() },
            enabled: true,
            priority: 0,
        }
    }

    pub fn tcp(
        id: impl Into<String>,
        label: impl Into<String>,
        address: impl Into<String>,
        priority: u32,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: RouteKind::Tcp {
                address: address.into(),
            },
            enabled: true,
            priority,
        }
    }

    pub fn ssh_tunnel(
        id: impl Into<String>,
        label: impl Into<String>,
        target: impl Into<String>,
        remote_port: u16,
        identity_file: Option<String>,
        priority: u32,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: RouteKind::SshTunnel {
                target: target.into(),
                remote_port,
                identity_file,
            },
            enabled: true,
            priority,
        }
    }

    pub fn ocean_p2p(
        id: impl Into<String>,
        label: impl Into<String>,
        whale_id: WhaleId,
        islands: Vec<IslandEndpoint>,
        priority: u32,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: RouteKind::OceanP2p { whale_id, islands },
            enabled: true,
            priority,
        }
    }
}

/// Persisted configuration for a Dive Server environment (local or remote) with multiple routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whale_id: Option<WhaleId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default)]
    pub routes: Vec<EnvironmentRoute>,
    /// When `Some(route_id)`, prefer this pinned route first; when `None`, auto-select by priority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_route_id: Option<String>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
}

impl EnvironmentConfig {
    pub fn local_default(socket_path: impl Into<String>) -> Self {
        Self {
            id: LOCAL_ENVIRONMENT_ID.into(),
            name: "Local".into(),
            is_local: true,
            whale_id: None,
            auth_token: None,
            routes: vec![EnvironmentRoute::local_socket(socket_path)],
            preferred_route_id: None,
            auto_connect: true,
        }
    }

    /// Returns enabled routes in failover attempt order:
    /// 1. `preferred_route_id` (if pinned & enabled),
    /// 2. `active_hint` (last known good route, if enabled & not already first),
    /// 3. remaining enabled routes sorted by ascending `priority`.
    pub fn candidate_routes<'a>(&'a self, active_hint: Option<&str>) -> Vec<&'a EnvironmentRoute> {
        let mut enabled: Vec<(usize, &'a EnvironmentRoute)> = self
            .routes
            .iter()
            .enumerate()
            .filter(|(_, r)| r.enabled)
            .collect();
        enabled.sort_by_key(|(idx, r)| (r.priority, *idx));

        let mut ordered: Vec<&'a EnvironmentRoute> = Vec::with_capacity(enabled.len());
        if let Some(pinned) = self.preferred_route_id.as_deref()
            && let Some((_, route)) = enabled.iter().find(|(_, r)| r.id == pinned)
        {
            ordered.push(*route);
        }
        if let Some(hint) = active_hint
            && !ordered.iter().any(|r| r.id == hint)
            && let Some((_, route)) = enabled.iter().find(|(_, r)| r.id == hint)
        {
            ordered.push(*route);
        }
        for (_, route) in enabled {
            if !ordered.iter().any(|r| r.id == route.id) {
                ordered.push(route);
            }
        }
        ordered
    }
}

/// Shareable pairing bundle emitted by a remote `dive-server` (`dive up --listen ...` / `dive remote info`)
/// and imported into `dive-ui` in one click.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentPairingBundle {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whale_id: Option<WhaleId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_token: Option<String>,
    #[serde(default)]
    pub routes: Vec<EnvironmentRoute>,
}

impl EnvironmentPairingBundle {
    pub fn encode_uri(&self) -> Result<String, serde_json::Error> {
        let json = serde_json::to_vec(self)?;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        Ok(format!("{ENVIRONMENT_PAIRING_SCHEME}{encoded}"))
    }

    /// Decode a `dive-env://...` pairing URI, raw JSON bundle, or convenience `host:port` address.
    pub fn decode_uri(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("pairing string cannot be empty".into());
        }
        if let Some(payload) = trimmed.strip_prefix(ENVIRONMENT_PAIRING_SCHEME) {
            let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(payload.trim())
                .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload.trim()))
                .or_else(|_| base64::engine::general_purpose::STANDARD.decode(payload.trim()))
                .map_err(|e| format!("invalid pairing URI encoding: {e}"))?;
            return serde_json::from_slice::<Self>(&bytes)
                .map_err(|e| format!("invalid pairing bundle payload: {e}"));
        }
        if trimmed.starts_with('{') {
            return serde_json::from_str::<Self>(trimmed)
                .map_err(|e| format!("invalid pairing JSON: {e}"));
        }
        if let Some(rest) = trimmed.strip_prefix("ssh://") {
            let target = rest.trim().trim_end_matches('/');
            if target.is_empty() {
                return Err("empty SSH target".into());
            }
            let name = target
                .rsplit('@')
                .next()
                .unwrap_or(target)
                .split(':')
                .next()
                .unwrap_or("Remote SSH")
                .to_string();
            return Ok(Self {
                name,
                whale_id: None,
                auth_token: None,
                routes: vec![EnvironmentRoute::ssh_tunnel(
                    "ssh-1",
                    "SSH Tunnel",
                    target,
                    DEFAULT_REMOTE_PORT,
                    None,
                    0,
                )],
            });
        }
        // Convenience: accept bare `tcp://host:port` or `host:port` (or `host` with default port).
        let addr_raw = trimmed
            .strip_prefix("tcp://")
            .or_else(|| trimmed.strip_prefix("dive://"))
            .unwrap_or(trimmed)
            .trim_end_matches('/');
        if addr_raw.contains(char::is_whitespace) {
            return Err("invalid server address or pairing URI".into());
        }
        let normalized = normalize_tcp_address(addr_raw);
        let host = normalized
            .rsplit_once(':')
            .map(|(h, _)| h.trim_matches(['[', ']']))
            .unwrap_or(addr_raw);
        let name = if host.is_empty() {
            "Remote Server".to_string()
        } else {
            host.to_string()
        };
        Ok(Self {
            name,
            whale_id: None,
            auth_token: None,
            routes: vec![EnvironmentRoute::tcp("tcp-1", "Direct", normalized, 0)],
        })
    }
}

/// Ensure a TCP route address includes a port (defaulting to [`DEFAULT_REMOTE_PORT`]).
pub fn normalize_tcp_address(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .strip_prefix("tcp://")
        .or_else(|| raw.trim().strip_prefix("dive://"))
        .unwrap_or(raw.trim())
        .trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('[') {
        if trimmed.contains("]:") {
            trimmed.to_string()
        } else {
            format!("{trimmed}:{DEFAULT_REMOTE_PORT}")
        }
    } else if trimmed.matches(':').count() == 1 {
        trimmed.to_string()
    } else if trimmed.contains(':') {
        // Bare IPv6 without brackets
        format!("[{trimmed}]:{DEFAULT_REMOTE_PORT}")
    } else {
        format!("{trimmed}:{DEFAULT_REMOTE_PORT}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_bundle_roundtrips_uri_and_candidate_order() {
        let bundle = EnvironmentPairingBundle {
            name: "GPU Box".into(),
            whale_id: Some(WhaleId::from_public_key_bytes(&[9u8; 32])),
            auth_token: Some("secret-token-123".into()),
            routes: vec![
                EnvironmentRoute::tcp("lan", "LAN", "192.168.1.50:7420", 0),
                EnvironmentRoute::tcp("ts", "Tailscale", "100.88.1.5:7420", 1),
                EnvironmentRoute::ssh_tunnel("ssh", "SSH Tunnel", "ubuntu@gpu.local", 7420, None, 2),
            ],
        };
        let uri = bundle.encode_uri().unwrap();
        assert!(uri.starts_with("dive-env://"));
        let decoded = EnvironmentPairingBundle::decode_uri(&uri).unwrap();
        assert_eq!(decoded, bundle);

        let mut env = EnvironmentConfig {
            id: "gpu-box".into(),
            name: bundle.name,
            is_local: false,
            whale_id: bundle.whale_id,
            auth_token: bundle.auth_token,
            routes: bundle.routes,
            preferred_route_id: Some("ssh".into()),
            auto_connect: true,
        };
        let order: Vec<&str> = env
            .candidate_routes(Some("ts"))
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(order, vec!["ssh", "ts", "lan"]);

        env.preferred_route_id = None;
        let auto_order: Vec<&str> = env
            .candidate_routes(Some("ts"))
            .into_iter()
            .map(|r| r.id.as_str())
            .collect();
        assert_eq!(auto_order, vec!["ts", "lan", "ssh"]);
    }

    #[test]
    fn decodes_convenience_addresses() {
        let b = EnvironmentPairingBundle::decode_uri("100.64.0.10").unwrap();
        assert_eq!(b.name, "100.64.0.10");
        assert_eq!(
            b.routes[0].kind,
            RouteKind::Tcp {
                address: "100.64.0.10:7420".into()
            }
        );

        let ssh = EnvironmentPairingBundle::decode_uri("ssh://alice@devbox.internal").unwrap();
        assert_eq!(ssh.name, "devbox.internal");
        assert!(matches!(ssh.routes[0].kind, RouteKind::SshTunnel { .. }));
    }
}
