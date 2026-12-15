use crate::identity::WhaleId;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use uuid::Uuid;

/// Zero-trust capability scopes. Joining an Ocean NEVER implies execution privileges.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Observe Ocean roster, whale animations, and public status.
    Presence,
    /// Call shared model inference endpoints exposed by this Whale.
    Inference,
    /// Read and contribute prompts to explicitly shared Threads.
    Collaborate,
    /// Request scoped execution inside an isolated worktree & sandbox (subject to host approval).
    Delegate,
}

/// Convenient presets for granting peer roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolePreset {
    Spectator,
    InferenceOnly,
    Collaborator,
    TrustedDelegate,
}

impl RolePreset {
    pub fn capabilities(self) -> BTreeSet<Capability> {
        let mut set = BTreeSet::new();
        set.insert(Capability::Presence);
        match self {
            RolePreset::Spectator => {}
            RolePreset::InferenceOnly => {
                set.insert(Capability::Inference);
            }
            RolePreset::Collaborator => {
                set.insert(Capability::Inference);
                set.insert(Capability::Collaborate);
            }
            RolePreset::TrustedDelegate => {
                set.insert(Capability::Inference);
                set.insert(Capability::Collaborate);
                set.insert(Capability::Delegate);
            }
        }
        set
    }
}

/// Explicit per-peer capability grant stored on the host Whale.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityGrant {
    pub peer: WhaleId,
    pub capabilities: BTreeSet<Capability>,
    pub allowed_repos: Vec<String>,
    pub require_host_approval_for_tools: bool,
    pub updated_at: DateTime<Utc>,
}

/// Pending host approval for a high-risk local or delegated action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub id: Uuid,
    pub requester: WhaleId,
    pub action: String,
    pub summary: String,
    pub worktree: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Pending,
    Approved,
    Denied,
}
