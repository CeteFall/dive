use crate::ipc_client::RouteProbeResult;
use dive_proto::{
    ApprovalDecision, ApprovalRequest, CapabilityGrant, EnvironmentConfig,
    EnvironmentPairingBundle, EnvironmentRoute, IslandEndpoint, LOCAL_ENVIRONMENT_ID,
    PresenceEvent, RuntimeSettingsSnapshot, ThreadSummary, WhaleProfile,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteHealth {
    Unknown,
    Probing,
    Reachable { latency_ms: u64 },
    Unreachable { error: String },
}

impl From<RouteProbeResult> for RouteHealth {
    fn from(res: RouteProbeResult) -> Self {
        match res {
            RouteProbeResult::Reachable { latency_ms } => Self::Reachable { latency_ms },
            RouteProbeResult::Unreachable { error } => Self::Unreachable { error },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EnvConnectionStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Error(String),
}

impl EnvConnectionStatus {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected)
    }
}

/// Live in-memory snapshot for any configured environment (Local or Remote).
#[derive(Debug, Clone, Default)]
pub struct EnvironmentLiveState {
    pub status: EnvConnectionStatus,
    pub active_route_id: Option<String>,
    pub active_route_rtt_ms: Option<u64>,
    pub route_health: HashMap<String, RouteHealth>,
    pub profile: Option<WhaleProfile>,
    pub islands: Vec<IslandEndpoint>,
    pub direct_addrs: Vec<String>,
    pub remote_listen_addr: Option<String>,
    pub pairing_uri: Option<String>,
    pub runtime_settings: Option<RuntimeSettingsSnapshot>,
    pub peers: Vec<CapabilityGrant>,
    pub approvals: Vec<(ApprovalRequest, ApprovalDecision)>,
    pub presence: Vec<PresenceEvent>,
    pub threads: Vec<ThreadSummary>,
    pub last_synced_at: Option<Instant>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedEnvironments {
    #[serde(default)]
    environments: Vec<EnvironmentConfig>,
    #[serde(default = "default_local_id")]
    active_env_id: String,
}

fn default_local_id() -> String {
    LOCAL_ENVIRONMENT_ID.to_string()
}

/// Persisted registry of Local + Remote Dive Server environments and their multi-route definitions.
#[derive(Debug, Clone)]
pub struct EnvironmentStore {
    path: PathBuf,
    local_socket_path: String,
    pub environments: Vec<EnvironmentConfig>,
    pub active_env_id: String,
}

impl EnvironmentStore {
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("environments.json");
        let local_socket_path = data_dir.join("dive.sock").to_string_lossy().into_owned();
        let mut store = if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<PersistedEnvironments>(&raw)
        {
            Self {
                path,
                local_socket_path: local_socket_path.clone(),
                environments: parsed.environments,
                active_env_id: parsed.active_env_id,
            }
        } else {
            Self {
                path,
                local_socket_path: local_socket_path.clone(),
                environments: Vec::new(),
                active_env_id: LOCAL_ENVIRONMENT_ID.to_string(),
            }
        };
        store.ensure_local_entry();
        if !store.environments.iter().any(|e| e.id == store.active_env_id) {
            store.active_env_id = LOCAL_ENVIRONMENT_ID.to_string();
        }
        store
    }

    fn ensure_local_entry(&mut self) {
        if let Some(pos) = self
            .environments
            .iter()
            .position(|e| e.id == LOCAL_ENVIRONMENT_ID)
        {
            let mut local = self.environments.remove(pos);
            local.is_local = true;
            if local.routes.is_empty() {
                local.routes.push(EnvironmentRoute::local_socket(
                    self.local_socket_path.clone(),
                ));
            } else if let Some(first) = local.routes.first_mut() {
                first.kind = dive_proto::RouteKind::LocalSocket {
                    path: self.local_socket_path.clone(),
                };
            }
            self.environments.insert(0, local);
        } else {
            self.environments.insert(
                0,
                EnvironmentConfig::local_default(self.local_socket_path.clone()),
            );
        }
    }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let payload = PersistedEnvironments {
            environments: self.environments.clone(),
            active_env_id: self.active_env_id.clone(),
        };
        if let Ok(json) = serde_json::to_string_pretty(&payload) {
            let _ = std::fs::write(&self.path, format!("{json}\n"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&EnvironmentConfig> {
        self.environments.iter().find(|e| e.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut EnvironmentConfig> {
        self.environments.iter_mut().find(|e| e.id == id)
    }

    pub fn active(&self) -> &EnvironmentConfig {
        self.get(&self.active_env_id)
            .or_else(|| self.environments.first())
            .expect("local environment always exists")
    }

    pub fn set_active(&mut self, id: &str) -> bool {
        if !self.environments.iter().any(|e| e.id == id) {
            return false;
        }
        self.active_env_id = id.to_string();
        self.save();
        true
    }

    /// Add or update a remote environment; returns its stable ID.
    pub fn upsert_remote(&mut self, mut env: EnvironmentConfig) -> String {
        env.is_local = false;
        let existing_ids: Vec<String> = self.environments.iter().map(|e| e.id.clone()).collect();
        if env.id.trim().is_empty() || env.id == LOCAL_ENVIRONMENT_ID {
            env.id = slugify_unique(&env.name, &existing_ids, "server");
        }
        normalize_route_priorities(&mut env.routes);
        let id = env.id.clone();
        if let Some(slot) = self.environments.iter_mut().find(|e| e.id == id) {
            *slot = env;
        } else {
            self.environments.push(env);
        }
        self.save();
        id
    }

    /// Import a `EnvironmentPairingBundle` (`dive-env://...`), merging routes if a matching
    /// `whale_id` already exists or creating a new remote environment.
    pub fn import_pairing_bundle(&mut self, bundle: EnvironmentPairingBundle) -> String {
        if let Some(ref wid) = bundle.whale_id
            && let Some(existing) = self
                .environments
                .iter_mut()
                .find(|e| !e.is_local && e.whale_id.as_ref() == Some(wid))
        {
            if !bundle.name.trim().is_empty() {
                existing.name = bundle.name.trim().to_string();
            }
            if let Some(tok) = bundle.auth_token.filter(|t| !t.trim().is_empty()) {
                existing.auth_token = Some(tok);
            }
            for incoming in bundle.routes {
                if !existing.routes.iter().any(|r| r.kind == incoming.kind) {
                    let existing_rids: Vec<String> =
                        existing.routes.iter().map(|r| r.id.clone()).collect();
                    let mut route = incoming;
                    route.id = slugify_unique(&route.label, &existing_rids, "route");
                    route.priority = existing.routes.len() as u32;
                    existing.routes.push(route);
                }
            }
            normalize_route_priorities(&mut existing.routes);
            let id = existing.id.clone();
            self.save();
            return id;
        }

        let name = if bundle.name.trim().is_empty() {
            "Remote Server".to_string()
        } else {
            bundle.name.trim().to_string()
        };
        let mut routes = bundle.routes;
        normalize_route_priorities(&mut routes);
        self.upsert_remote(EnvironmentConfig {
            id: String::new(),
            name,
            is_local: false,
            whale_id: bundle.whale_id,
            auth_token: bundle.auth_token.filter(|t| !t.trim().is_empty()),
            routes,
            preferred_route_id: None,
            auto_connect: true,
        })
    }

    /// Import the result of SSH Auto-Setup. Strictly registers ONLY the explicit SSH route the
    /// user connected with (matching T3 Code's explicit route model — never auto-injecting
    /// unrequested LAN IPs or Ocean P2P routes).
    pub fn import_ssh_setup(
        &mut self,
        bundle: EnvironmentPairingBundle,
        ssh_route: EnvironmentRoute,
    ) -> String {
        // If an environment already matches by whale_id or SSH target, update credentials and
        // ensure only this explicit SSH route is present (without injecting extra routes).
        if let Some(existing) = self.environments.iter_mut().find(|e| {
            !e.is_local
                && ((bundle.whale_id.is_some() && e.whale_id == bundle.whale_id)
                    || e.routes.iter().any(|r| r.kind == ssh_route.kind))
        }) {
            if !bundle.name.trim().is_empty() {
                existing.name = bundle.name.trim().to_string();
            }
            if bundle.whale_id.is_some() {
                existing.whale_id = bundle.whale_id.clone();
            }
            if let Some(tok) = bundle.auth_token.filter(|t| !t.trim().is_empty()) {
                existing.auth_token = Some(tok);
            }
            if !existing.routes.iter().any(|r| r.kind == ssh_route.kind) {
                let existing_rids: Vec<String> =
                    existing.routes.iter().map(|r| r.id.clone()).collect();
                let mut route = ssh_route;
                route.id = slugify_unique(&route.label, &existing_rids, "route");
                route.priority = existing.routes.len() as u32;
                existing.routes.push(route);
            }
            normalize_route_priorities(&mut existing.routes);
            existing.auto_connect = true;
            let id = existing.id.clone();
            self.save();
            return id;
        }

        let name = if bundle.name.trim().is_empty() {
            "Remote Server".to_string()
        } else {
            bundle.name.trim().to_string()
        };
        self.upsert_remote(EnvironmentConfig {
            id: String::new(),
            name,
            is_local: false,
            whale_id: bundle.whale_id,
            auth_token: bundle.auth_token.filter(|t| !t.trim().is_empty()),
            routes: vec![ssh_route],
            preferred_route_id: None,
            auto_connect: true,
        })
    }

    pub fn remove_remote(&mut self, id: &str) -> bool {
        if id == LOCAL_ENVIRONMENT_ID {
            return false;
        }
        let prev = self.environments.len();
        self.environments.retain(|e| e.id != id);
        if self.environments.len() == prev {
            return false;
        }
        if self.active_env_id == id {
            self.active_env_id = LOCAL_ENVIRONMENT_ID.to_string();
        }
        self.save();
        true
    }

    pub fn add_route(&mut self, env_id: &str, mut route: EnvironmentRoute) -> Option<String> {
        let env = self.get_mut(env_id)?;
        if env.is_local {
            return None;
        }
        let existing_ids: Vec<String> = env.routes.iter().map(|r| r.id.clone()).collect();
        if route.id.trim().is_empty() || existing_ids.iter().any(|id| id == &route.id) {
            route.id = slugify_unique(&route.label, &existing_ids, "route");
        }
        route.priority = env.routes.len() as u32;
        let rid = route.id.clone();
        env.routes.push(route);
        normalize_route_priorities(&mut env.routes);
        self.save();
        Some(rid)
    }

    pub fn remove_route(&mut self, env_id: &str, route_id: &str) -> bool {
        let Some(env) = self.get_mut(env_id) else {
            return false;
        };
        if env.is_local {
            return false;
        }
        let prev = env.routes.len();
        env.routes.retain(|r| r.id != route_id);
        if env.routes.len() == prev {
            return false;
        }
        if env.preferred_route_id.as_deref() == Some(route_id) {
            env.preferred_route_id = None;
        }
        normalize_route_priorities(&mut env.routes);
        self.save();
        true
    }

    pub fn move_route(&mut self, env_id: &str, route_id: &str, delta: isize) -> bool {
        let Some(env) = self.get_mut(env_id) else {
            return false;
        };
        if env.is_local || env.routes.len() < 2 {
            return false;
        }
        env.routes.sort_by_key(|r| r.priority);
        let Some(pos) = env.routes.iter().position(|r| r.id == route_id) else {
            return false;
        };
        let target = (pos as isize + delta).clamp(0, (env.routes.len() - 1) as isize) as usize;
        if target == pos {
            return false;
        }
        env.routes.swap(pos, target);
        normalize_route_priorities(&mut env.routes);
        self.save();
        true
    }

    pub fn set_preferred_route(&mut self, env_id: &str, route_id: Option<String>) -> bool {
        let Some(env) = self.get_mut(env_id) else {
            return false;
        };
        if let Some(ref rid) = route_id
            && !env.routes.iter().any(|r| &r.id == rid && r.enabled)
        {
            return false;
        }
        env.preferred_route_id = route_id;
        self.save();
        true
    }

    pub fn update_remote_meta(
        &mut self,
        env_id: &str,
        name: String,
        auth_token: Option<String>,
        auto_connect: bool,
    ) -> bool {
        let Some(env) = self.get_mut(env_id) else {
            return false;
        };
        if env.is_local {
            return false;
        }
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            env.name = trimmed.to_string();
        }
        if let Some(tok) = auth_token {
            let t = tok.trim().to_string();
            if !t.is_empty() {
                env.auth_token = Some(t);
            }
        }
        env.auto_connect = auto_connect;
        self.save();
        true
    }
}

fn normalize_route_priorities(routes: &mut [EnvironmentRoute]) {
    for (idx, r) in routes.iter_mut().enumerate() {
        r.priority = idx as u32;
    }
}

fn slugify_unique(raw: &str, existing: &[String], fallback: &str) -> String {
    let mut base = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !base.is_empty() {
            base.push('-');
            prev_dash = true;
        }
    }
    let trimmed = base.trim_matches('-');
    let base = if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    };
    if !existing.iter().any(|id| id == &base) {
        return base;
    }
    for i in 2..=999 {
        let cand = format!("{base}-{i}");
        if !existing.iter().any(|id| id == &cand) {
            return cand;
        }
    }
    format!("{base}-{}", uuid::Uuid::new_v4().simple())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dive_proto::RouteKind;

    #[test]
    fn environment_store_persists_multi_routes_and_reorders() {
        let dir = std::env::temp_dir().join(format!("dive-env-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut store = EnvironmentStore::load(&dir);
        assert_eq!(store.environments.len(), 1);
        assert_eq!(store.environments[0].id, LOCAL_ENVIRONMENT_ID);

        let bundle = EnvironmentPairingBundle {
            name: "GPU Box".into(),
            whale_id: None,
            auth_token: Some("tok-123".into()),
            routes: vec![
                EnvironmentRoute::tcp("lan", "LAN", "192.168.1.50:7420", 0),
                EnvironmentRoute::tcp("ts", "Tailscale", "100.88.1.5:7420", 1),
            ],
        };
        let env_id = store.import_pairing_bundle(bundle);
        assert_eq!(env_id, "gpu-box");
        let ssh_id = store
            .add_route(
                &env_id,
                EnvironmentRoute::ssh_tunnel("ssh", "SSH", "ubuntu@gpu.local", 7420, None, 2),
            )
            .unwrap();
        assert!(store.move_route(&env_id, &ssh_id, -1));
        assert!(store.set_preferred_route(&env_id, Some(ssh_id.clone())));

        let reloaded = EnvironmentStore::load(&dir);
        let env = reloaded.get(&env_id).unwrap();
        assert_eq!(env.routes.len(), 3);
        assert_eq!(env.preferred_route_id.as_deref(), Some(ssh_id.as_str()));
        assert!(matches!(env.routes[1].kind, RouteKind::SshTunnel { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_ssh_setup_registers_only_explicit_ssh_route() {
        let dir = std::env::temp_dir().join(format!("dive-ssh-only-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = EnvironmentStore::load(&dir);

        let bundle = EnvironmentPairingBundle {
            name: "dev-cpu".into(),
            whale_id: None,
            auth_token: Some("tok-secret".into()),
            routes: vec![
                EnvironmentRoute::tcp("lan", "LAN", "10.219.64.157:7420", 0),
                EnvironmentRoute::ocean_p2p(
                    "p2p",
                    "Ocean P2P",
                    dive_proto::WhaleId("a".repeat(64)),
                    vec![],
                    1,
                ),
            ],
        };
        let ssh_route = EnvironmentRoute::ssh_tunnel("ssh-tunnel", "SSH", "dev-cpu", 7420, None, 0);
        let id = store.import_ssh_setup(bundle, ssh_route);
        let env = store.get(&id).unwrap();
        assert_eq!(env.routes.len(), 1);
        assert!(matches!(env.routes[0].kind, RouteKind::SshTunnel { .. }));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
