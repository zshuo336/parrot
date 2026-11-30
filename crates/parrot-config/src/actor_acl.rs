// SPDX-License-Identifier: AGPL-3.0-only
use std::collections::{BTreeMap, BTreeSet};

use crate::{endpoint::validate_node_id, ConfigError};

/// An explicit map is closed by default. Keys are exact local actor addresses.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct ActorAcl(pub BTreeMap<String, BTreeSet<String>>);

pub fn validate_relays(nodes: &BTreeSet<String>) -> Result<(), ConfigError> {
    let invalid = |reason| ConfigError::Invalid {
        key: "remote.security.actor_relays".into(),
        reason,
    };
    if nodes.len() > 4096 {
        return Err(invalid("too many actor relay grants".into()));
    }
    for node in nodes {
        validate_node_id(node).map_err(&invalid)?;
    }
    Ok(())
}

pub fn canonical_actor_path(path: &str) -> bool {
    path.len() <= 4096
        && path.starts_with('/')
        && !path.chars().any(|c| c.is_control() || c == '?' || c == '#')
        && (path == "/"
            || path[1..]
                .split('/')
                .all(|s| !s.is_empty() && s != "." && s != ".."))
}

impl ActorAcl {
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |reason| ConfigError::Invalid {
            key: "remote.security.actor_acl".into(),
            reason,
        };
        for (path, nodes) in &self.0 {
            let local = path.strip_prefix("actix:/").unwrap_or(path);
            if local == "/" || path.len() > 4096 || !canonical_actor_path(local) {
                return Err(invalid(format!("invalid local actor address {path:?}")));
            }
            for node in nodes {
                validate_node_id(node).map_err(&invalid)?;
            }
        }
        Ok(())
    }

    pub fn permits(&self, path: &str, node: &str) -> bool {
        self.0.get(path).is_some_and(|nodes| nodes.contains(node))
    }
}
