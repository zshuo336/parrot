// SPDX-License-Identifier: AGPL-3.0-only
use super::{flags, frame_type, Frame};

impl Frame {
    fn ordinary_application(&self, key: &str) -> bool {
        matches!(self.header.frame_type, frame_type::ASK | frame_type::TELL)
            && self.header.flags & flags::MIRROR_SHADOW == 0
            && !key.is_empty()
            && !matches!(
                key,
                crate::ordered::CONTROL_KEY
                    | crate::ordered::DATA_KEY
                    | crate::ordered::ADMIT_KEY
                    | crate::durable::DURABLE_KEY
                    | crate::roles::directory::client::READ_KEY
                    | crate::roles::directory::client::CLIENT_KEY
                    | crate::roles::directory::ownership::KEY
                    | crate::roles::directory::membership::KEY
                    | crate::roles::directory::network::RAFT_KEY
            )
    }

    /// Only the flagged wire representation has a source prefix. Node IDs exclude '#'.
    pub(crate) fn actor_origin(&self) -> Option<(&str, &str)> {
        if self.header.flags & flags::ACTOR_ORIGIN == 0 || self.header.hop_count == 0 {
            return None;
        }
        let (node, key) = self.type_key.strip_prefix('#')?.split_once('#')?;
        parrot_config::endpoint::validate_node_id(node).ok()?;
        self.ordinary_application(key).then_some((node, key))
    }

    pub(crate) fn application_key(&self) -> &str {
        self.actor_origin().map_or(&self.type_key, |(_, key)| key)
    }

    /// Leave trace, ASK reply-to and business bytes intact across relays.
    pub(crate) fn forward_actor_origin(&mut self, source: Option<&str>) {
        if let Some((node, key)) = self.actor_origin() {
            if source == Some(node) {
                return;
            }
            let offset = self.type_key.len() - key.len();
            self.type_key.drain(..offset);
            self.header.flags &= !flags::ACTOR_ORIGIN;
        }
        if let Some(node) = source {
            if self.ordinary_application(&self.type_key) {
                // The leading separator keeps the outer key distinct from all control keys.
                self.type_key = format!("#{node}#{}", self.type_key);
                self.header.flags |= flags::ACTOR_ORIGIN;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    #[test]
    fn origin_metadata_preserves_opaque_bytes_and_excludes_control_protocols() {
        let mut frame = Frame::ask(
            12,
            "/target",
            "app#message#v1",
            Bytes::from_static(b"data"),
            Some("/reply"),
        );
        frame.header.hop_count = 1;
        let original = frame.clone();
        frame.forward_actor_origin(Some("source"));
        assert_eq!(frame.application_key(), original.type_key);
        assert_eq!(frame.actor_origin(), Some(("source", "app#message#v1")));
        assert_eq!(frame.payload, original.payload);
        assert!(frame.validate_payload_flags().is_ok());
        frame.forward_actor_origin(None);
        assert_eq!(frame, original);
        for key in [
            crate::ordered::CONTROL_KEY,
            crate::durable::DURABLE_KEY,
            crate::roles::directory::client::CLIENT_KEY,
        ] {
            frame.type_key = key.into();
            frame.forward_actor_origin(Some("source"));
            assert_eq!(frame.header.flags & flags::ACTOR_ORIGIN, 0);
        }
    }
}
