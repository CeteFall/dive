use chrono::{DateTime, Duration, Utc};
use dive_proto::{
    ApprovalDecision, ApprovalRequest, Capability, CapabilityGrant, IslandEndpoint, OceanId,
    OceanInvite, RolePreset, WhaleId,
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::RngCore;
use rand::rngs::OsRng;
use std::collections::HashMap;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("invalid whale public key: {0}")]
    InvalidPublicKey(String),
    #[error("invalid invite signature")]
    InvalidSignature,
    #[error("invite has expired")]
    InviteExpired,
    #[error("peer {peer} lacks required capability {capability:?}")]
    PermissionDenied {
        peer: WhaleId,
        capability: Capability,
    },
    #[error("peer {peer} is not authorized for repository {repo}")]
    RepoDenied { peer: WhaleId, repo: String },
    #[error("approval request {0} not found")]
    ApprovalNotFound(Uuid),
    #[error("key persistence io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("corrupted secret key file")]
    CorruptedKeyFile,
}

/// Ed25519 identity keypair for a Whale daemon.
#[derive(Clone)]
pub struct WhaleKeypair {
    signing_key: SigningKey,
}

impl WhaleKeypair {
    pub fn generate() -> Self {
        let signing_key = SigningKey::generate(&mut OsRng);
        Self { signing_key }
    }

    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&bytes),
        }
    }

    /// Load an existing Ed25519 identity key from `path`, or generate and persist a new one (0600 on Unix).
    pub fn load_or_generate(path: &std::path::Path) -> Result<Self, AuthError> {
        if path.exists() {
            let content = std::fs::read_to_string(path)?;
            let raw = hex::decode(content.trim()).map_err(|_| AuthError::CorruptedKeyFile)?;
            let arr: [u8; 32] = raw.try_into().map_err(|_| AuthError::CorruptedKeyFile)?;
            return Ok(Self::from_secret_bytes(arr));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let kp = Self::generate();
        let encoded = hex::encode(kp.secret_bytes());
        std::fs::write(path, format!("{encoded}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(kp)
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    pub fn whale_id(&self) -> WhaleId {
        WhaleId::from_public_key_bytes(self.signing_key.verifying_key().as_bytes())
    }

    pub fn issue_invite(
        &self,
        ocean_id: OceanId,
        ocean_name: impl Into<String>,
        bootstrap_peers: Vec<WhaleId>,
        islands: Vec<IslandEndpoint>,
        ttl: Option<Duration>,
    ) -> OceanInvite {
        let now = Utc::now();
        let mut invite = OceanInvite {
            ocean_id,
            ocean_name: ocean_name.into(),
            issuer: self.whale_id(),
            bootstrap_peers,
            islands,
            issued_at: now,
            expires_at: ttl.map(|d| now + d),
            signature_hex: String::new(),
        };
        let sig = self.signing_key.sign(&invite.canonical_signing_bytes());
        invite.signature_hex = hex::encode(sig.to_bytes());
        invite
    }
}

/// Verify an OceanInvite's cryptographic signature and expiration timestamp.
pub fn verify_invite(invite: &OceanInvite, now: DateTime<Utc>) -> Result<(), AuthError> {
    if let Some(exp) = invite.expires_at
        && now > exp
    {
        return Err(AuthError::InviteExpired);
    }

    let pk_bytes = invite
        .issuer
        .as_bytes_32()
        .map_err(|e| AuthError::InvalidPublicKey(e.to_string()))?;
    let vk = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| AuthError::InvalidPublicKey(e.to_string()))?;

    let sig_raw = hex::decode(&invite.signature_hex).map_err(|_| AuthError::InvalidSignature)?;
    let sig_bytes: [u8; 64] = sig_raw
        .try_into()
        .map_err(|_| AuthError::InvalidSignature)?;
    let sig = Signature::from_bytes(&sig_bytes);

    vk.verify(&invite.canonical_signing_bytes(), &sig)
        .map_err(|_| AuthError::InvalidSignature)
}

/// Generate a cryptographically random 32-byte (64-hex-char) remote control-plane token.
pub fn generate_remote_token() -> String {
    let mut buf = [0u8; 32];
    OsRng.fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Load a persisted remote control-plane token from `path`, or generate and save a new one (0600 on Unix).
pub fn load_or_generate_remote_token(path: &std::path::Path) -> Result<String, AuthError> {
    if path.exists() {
        let content = std::fs::read_to_string(path)?;
        let trimmed = content.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let token = generate_remote_token();
    std::fs::write(path, format!("{token}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(token)
}

/// Constant-time byte-slice comparison to prevent timing side-channels when validating auth tokens.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Zero-trust capability gate and host approval tracker.
#[derive(Debug, Default)]
pub struct PolicyGate {
    grants: HashMap<WhaleId, CapabilityGrant>,
    approvals: HashMap<Uuid, (ApprovalRequest, ApprovalDecision)>,
}

impl PolicyGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn grant_role(
        &mut self,
        peer: WhaleId,
        preset: RolePreset,
        allowed_repos: Vec<String>,
        require_host_approval_for_tools: bool,
    ) {
        self.grants.insert(
            peer.clone(),
            CapabilityGrant {
                peer,
                capabilities: preset.capabilities(),
                allowed_repos,
                require_host_approval_for_tools,
                updated_at: Utc::now(),
            },
        );
    }

    pub fn revoke(&mut self, peer: &WhaleId) {
        self.grants.remove(peer);
    }

    pub fn list_grants(&self) -> Vec<CapabilityGrant> {
        let mut out: Vec<_> = self.grants.values().cloned().collect();
        out.sort_by(|a, b| a.peer.cmp(&b.peer));
        out
    }

    /// Enforce that `peer` holds `required` capability. Unknown peers only ever get denied
    /// unless explicitly granted (even `Presence` must be admitted via Ocean policy).
    pub fn check(
        &self,
        peer: &WhaleId,
        required: Capability,
    ) -> Result<&CapabilityGrant, AuthError> {
        let grant = self
            .grants
            .get(peer)
            .ok_or_else(|| AuthError::PermissionDenied {
                peer: peer.clone(),
                capability: required,
            })?;
        if !grant.capabilities.contains(&required) {
            return Err(AuthError::PermissionDenied {
                peer: peer.clone(),
                capability: required,
            });
        }
        Ok(grant)
    }

    /// Check both capability and repository scope for Collaborate/Delegate operations.
    pub fn check_repo_access(
        &self,
        peer: &WhaleId,
        required: Capability,
        repo: &str,
    ) -> Result<&CapabilityGrant, AuthError> {
        let grant = self.check(peer, required)?;
        if !grant.allowed_repos.is_empty() && !grant.allowed_repos.iter().any(|r| r == repo) {
            return Err(AuthError::RepoDenied {
                peer: peer.clone(),
                repo: repo.to_string(),
            });
        }
        Ok(grant)
    }

    pub fn request_approval(
        &mut self,
        requester: WhaleId,
        action: impl Into<String>,
        summary: impl Into<String>,
        worktree: Option<String>,
    ) -> ApprovalRequest {
        let req = ApprovalRequest {
            id: Uuid::new_v4(),
            requester,
            action: action.into(),
            summary: summary.into(),
            worktree,
            created_at: Utc::now(),
        };
        self.approvals
            .insert(req.id, (req.clone(), ApprovalDecision::Pending));
        req
    }

    pub fn decide_approval(
        &mut self,
        id: Uuid,
        decision: ApprovalDecision,
    ) -> Result<(), AuthError> {
        let entry = self
            .approvals
            .get_mut(&id)
            .ok_or(AuthError::ApprovalNotFound(id))?;
        entry.1 = decision;
        Ok(())
    }

    pub fn approval_status(&self, id: Uuid) -> Option<ApprovalDecision> {
        self.approvals.get(&id).map(|(_, d)| *d)
    }

    pub fn list_approvals(&self) -> Vec<(ApprovalRequest, ApprovalDecision)> {
        let mut out: Vec<_> = self.approvals.values().cloned().collect();
        out.sort_by_key(|(req, _)| req.created_at);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use url::Url;

    #[test]
    fn invite_sign_and_verify_detects_tampering_and_expiry() {
        let host = WhaleKeypair::generate();
        let ocean_id = OceanId::new();
        let island = IslandEndpoint {
            name: "tokyo-island".into(),
            url: Url::parse("https://island.example.com").unwrap(),
            region: Some("ap-northeast".into()),
        };

        let invite = host.issue_invite(
            ocean_id,
            "deep-lab",
            vec![host.whale_id()],
            vec![island],
            Some(Duration::hours(1)),
        );
        assert!(verify_invite(&invite, Utc::now()).is_ok());

        // Tampering with ocean name must break signature verification.
        let mut tampered = invite.clone();
        tampered.ocean_name = "evil-ocean".into();
        assert!(matches!(
            verify_invite(&tampered, Utc::now()),
            Err(AuthError::InvalidSignature)
        ));

        // Expired invite must fail.
        assert!(matches!(
            verify_invite(&invite, Utc::now() + Duration::hours(2)),
            Err(AuthError::InviteExpired)
        ));
    }

    #[test]
    fn inference_only_peer_cannot_collaborate_or_delegate() {
        let mut gate = PolicyGate::new();
        let peer = WhaleKeypair::generate().whale_id();
        gate.grant_role(peer.clone(), RolePreset::InferenceOnly, vec![], true);

        assert!(gate.check(&peer, Capability::Presence).is_ok());
        assert!(gate.check(&peer, Capability::Inference).is_ok());
        assert!(matches!(
            gate.check(&peer, Capability::Collaborate),
            Err(AuthError::PermissionDenied { .. })
        ));
        assert!(matches!(
            gate.check(&peer, Capability::Delegate),
            Err(AuthError::PermissionDenied { .. })
        ));
    }

    #[test]
    fn repo_scoping_and_approval_state_machine() {
        let mut gate = PolicyGate::new();
        let peer = WhaleKeypair::generate().whale_id();
        gate.grant_role(
            peer.clone(),
            RolePreset::TrustedDelegate,
            vec!["CeteFall/dive".into()],
            true,
        );

        assert!(
            gate.check_repo_access(&peer, Capability::Delegate, "CeteFall/dive")
                .is_ok()
        );
        assert!(matches!(
            gate.check_repo_access(&peer, Capability::Delegate, "other/secret"),
            Err(AuthError::RepoDenied { .. })
        ));

        let req = gate.request_approval(
            peer,
            "shell.exec",
            "cargo test --workspace",
            Some("wt-1".into()),
        );
        assert_eq!(
            gate.approval_status(req.id),
            Some(ApprovalDecision::Pending)
        );
        gate.decide_approval(req.id, ApprovalDecision::Approved)
            .unwrap();
        assert_eq!(
            gate.approval_status(req.id),
            Some(ApprovalDecision::Approved)
        );
    }

    #[test]
    fn remote_token_generation_and_constant_time_eq() {
        let t1 = generate_remote_token();
        let t2 = generate_remote_token();
        assert_eq!(t1.len(), 64);
        assert_ne!(t1, t2);
        assert!(constant_time_eq(t1.as_bytes(), t1.as_bytes()));
        assert!(!constant_time_eq(t1.as_bytes(), t2.as_bytes()));
        assert!(!constant_time_eq(b"short", b"longer"));
    }
}
