use crate::identity::{OceanId, WhaleId, WhaleProfile};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Live whale activity driving the pixel-art Ocean Pool UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhaleActivity {
    /// Just jumped into the Ocean pool — triggers pixel splash animation.
    DivingIn,
    /// Cruising calmly near the surface.
    Idle,
    /// DeepSeek reasoning stream active — whale dives deep and emits bubbles.
    DeepThinking,
    /// Editing files or running sandboxed tools near the surface.
    Working,
    /// Blocked awaiting human approval — displays an alert marker above the whale.
    AwaitingApproval,
    /// Serving an inference request for another Whale in the Ocean.
    ServingInference,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceEvent {
    pub ocean_id: OceanId,
    pub profile: WhaleProfile,
    pub activity: WhaleActivity,
    pub status_line: Option<String>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OceanSplashEvent {
    pub ocean_id: OceanId,
    pub whale_id: WhaleId,
    pub display_name: String,
    pub accent_color: String,
    pub joined_at: DateTime<Utc>,
}
