use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use url::Url;
use uuid::Uuid;

/// Stable 32-byte Ed25519 public key identifying a Whale daemon, hex-encoded.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WhaleId(pub String);

impl WhaleId {
    pub fn from_public_key_bytes(bytes: &[u8; 32]) -> Self {
        Self(hex::encode(bytes))
    }

    pub fn as_bytes_32(&self) -> Result<[u8; 32], hex::FromHexError> {
        let raw = hex::decode(&self.0)?;
        let arr: [u8; 32] = raw
            .try_into()
            .map_err(|_| hex::FromHexError::InvalidStringLength)?;
        Ok(arr)
    }

    pub fn short(&self) -> &str {
        if self.0.len() >= 10 {
            &self.0[..10]
        } else {
            &self.0
        }
    }
}

impl fmt::Display for WhaleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Unique identifier for an Ocean (E2E-encrypted collaborative mesh network).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OceanId(pub Uuid);

impl OceanId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    /// Deterministic 32-byte topic identifier for gossip networks.
    pub fn gossip_topic_bytes(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        let uuid_bytes = self.0.as_bytes();
        out[..16].copy_from_slice(uuid_bytes);
        out[16..].copy_from_slice(b"dive-ocean-v1!!!");
        out
    }
}

impl Default for OceanId {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for OceanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A user-managed Island relay node that forwards encrypted traffic across NATs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IslandEndpoint {
    pub name: String,
    pub url: Url,
    pub region: Option<String>,
}

/// Public profile broadcast by a Whale inside an Ocean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WhaleProfile {
    pub whale_id: WhaleId,
    pub display_name: String,
    pub accent_color: String,
    pub offers_inference: bool,
    pub models: Vec<String>,
}

/// Signed invite token allowing another Whale to join an Ocean via bootstrap peers & Islands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OceanInvite {
    pub ocean_id: OceanId,
    pub ocean_name: String,
    pub issuer: WhaleId,
    pub bootstrap_peers: Vec<WhaleId>,
    pub islands: Vec<IslandEndpoint>,
    pub issued_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    /// Hex-encoded Ed25519 signature over the canonical payload.
    pub signature_hex: String,
}

impl OceanInvite {
    pub fn canonical_signing_bytes(&self) -> Vec<u8> {
        let payload = serde_json::json!({
            "ocean_id": self.ocean_id,
            "ocean_name": self.ocean_name,
            "issuer": self.issuer,
            "bootstrap_peers": self.bootstrap_peers,
            "islands": self.islands,
            "issued_at": self.issued_at,
            "expires_at": self.expires_at,
        });
        serde_json::to_vec(&payload).expect("canonical invite serialization cannot fail")
    }
}
