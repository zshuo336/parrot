// SPDX-License-Identifier: AGPL-3.0-only
//! Member gossip selection for the standard node and embedded runtimes.

pub const DEFAULT_PROBE_INTERVAL_MS: u64 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GossipMode {
    /// Select full or digest gossip according to the current member count.
    #[default]
    Auto,
    Full,
    Digest,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SwimSection {
    pub mode: Option<GossipMode>,
    pub probe_interval_ms: Option<u64>,
}
