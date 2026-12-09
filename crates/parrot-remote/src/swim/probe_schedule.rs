// SPDX-License-Identifier: AGPL-3.0-only
use super::{Member, MemberStatus, Membership, SwimConfig};
use crate::transport::{ConnectionIdentity, FrameSender};
use std::time::Duration;
use tokio::time::Instant;

// Each indirect observation costs the relay both a forwarded Ping and a receipt.
// Share a target of 32 observations/s among the live remote members visible to a spoke.
const RELAY_OBSERVATIONS_PER_SECOND: u32 = 32;

#[derive(Default)]
pub(super) struct ProbeSchedule {
    uplink: Option<ConnectionIdentity>,
    last_direct: Option<Instant>,
    last_indirect: Option<Instant>,
}

impl ProbeSchedule {
    pub(super) fn next<'a>(
        &mut self,
        membership: &'a Membership,
        observer: &str,
        cursor: &mut String,
        uplink: Option<&FrameSender>,
        config: &SwimConfig,
        now: Instant,
    ) -> Option<&'a Member> {
        let paced = uplink.and_then(|link| {
            let hub = membership.members.get(link.node_id())?;
            if hub.status != MemberStatus::Alive {
                return None;
            }
            let mut remote_peers = 0u32;
            for member in membership.members.values() {
                if member.status == MemberStatus::Suspect {
                    return None;
                }
                if member.status == MemberStatus::Alive
                    && member.node_id != observer
                    && member.node_id != hub.node_id
                {
                    remote_peers = remote_peers.saturating_add(1);
                }
            }
            let gap =
                Duration::from_secs(1).saturating_mul(remote_peers) / RELAY_OBSERVATIONS_PER_SECOND;
            let gap = gap.min(config.suspect_timeout.saturating_mul(2));
            // Two independent checks must fit before pacing can reduce traffic.
            (gap > config
                .probe_interval
                .max(Duration::from_millis(1))
                .saturating_mul(2))
            .then_some((link, hub, gap))
        });
        let mut skip = None;
        if let Some((link, hub, gap)) = paced {
            if self.uplink.as_ref().map(ConnectionIdentity::key) != Some(link.dispatch_key()) {
                self.uplink = Some(link.retain_identity());
                self.last_direct = None;
                self.last_indirect = None;
            }
            let direct_due = self
                .last_direct
                .is_none_or(|last| now.duration_since(last) >= gap);
            let indirect_due = self
                .last_indirect
                .is_none_or(|last| now.duration_since(last) >= gap);
            // If a busy driver missed both deadlines, service the older lane.
            if direct_due && (!indirect_due || self.last_direct <= self.last_indirect) {
                self.last_direct = Some(now);
                return Some(hub);
            }
            if !indirect_due {
                return None;
            }
            self.last_indirect = Some(now);
            skip = Some(hub.node_id.as_str());
        } else {
            self.uplink = None;
        }
        // Advance only after selecting an actual target. Skipped ticks and
        // separate uplink checks must not repeatedly skip the same members.
        let target = membership
            .members
            .values()
            .filter(|m| {
                m.status != MemberStatus::Dead
                    && m.node_id != observer
                    && Some(m.node_id.as_str()) != skip
            })
            .min_by_key(|m| (m.node_id.as_str() <= cursor.as_str(), m.node_id.as_str()))?;
        cursor.clone_from(&target.node_id);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swim::NodeAddrWire;
    use tokio::sync::mpsc;

    fn table() -> Membership {
        let mut m = Membership::new(0);
        for node in (0..64)
            .map(|n| format!("peer-{n:02}"))
            .chain(["hub".into(), "observer".into()])
        {
            m.members.insert(
                node.clone(),
                Member {
                    node_id: node.clone(),
                    addr: NodeAddrWire {
                        node_id: node,
                        scheme: "tcp".into(),
                        host: "127.0.0.1".into(),
                        port: 8080,
                    },
                    status: MemberStatus::Alive,
                    incarnation: 1,
                    status_until_ms: 0,
                    metadata: Default::default(),
                },
            );
        }
        m
    }

    #[test]
    fn one_uplink_has_independent_deadlines_and_keeps_its_remote_sweep() {
        let (tx, _rx) = mpsc::channel(1);
        let link = FrameSender::new(tx, "hub");
        let m = table();
        let start = Instant::now();
        let mut schedule = ProbeSchedule::default();
        let mut cursor = "observer".to_owned();
        let mut tick = |millis| {
            schedule
                .next(
                    &m,
                    "observer",
                    &mut cursor,
                    Some(&link),
                    &SwimConfig::default(),
                    start + Duration::from_millis(millis),
                )
                .map(|m| m.node_id.as_str())
        };
        assert_eq!(tick(0), Some("hub"));
        assert_eq!(tick(500), Some("peer-00"));
        assert_eq!(tick(1000), None);
        assert_eq!(tick(1500), None);
        assert_eq!(tick(2000), Some("hub"));
        assert_eq!(tick(2500), Some("peer-01"));
        assert_eq!(tick(6000), Some("hub"));
        assert_eq!(tick(10000), Some("peer-02"));
    }

    #[test]
    fn topology_change_suspicion_and_replacement_do_not_wait_for_a_stale_deadline() {
        let m = &mut table();
        let mut schedule = ProbeSchedule::default();
        let mut cursor = "observer".to_owned();
        let start = Instant::now();
        let (tx, _rx) = mpsc::channel(1);
        let first = FrameSender::new(tx, "hub");
        let (tx, _rx2) = mpsc::channel(1);
        let replacement = FrameSender::new(tx, "hub");
        let mut next = |m: &Membership, link| {
            schedule
                .next(
                    m,
                    "observer",
                    &mut cursor,
                    link,
                    &SwimConfig::default(),
                    start,
                )
                .map(|m| m.node_id.clone())
        };
        assert_eq!(next(m, Some(&first)).as_deref(), Some("hub"));
        assert_eq!(next(m, Some(&first)).as_deref(), Some("peer-00"));
        assert_eq!(next(m, Some(&first)), None);
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("hub"));
        assert_eq!(next(m, None).as_deref(), Some("peer-01"));
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("hub"));
        m.members.get_mut("peer-09").unwrap().status = MemberStatus::Suspect;
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("peer-02"));
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("peer-03"));
        // Retained tombstones must not slow down a now-small live group.
        for i in 10..64 {
            m.members.get_mut(&format!("peer-{i:02}")).unwrap().status = MemberStatus::Dead;
        }
        m.members.get_mut("peer-09").unwrap().status = MemberStatus::Alive;
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("peer-04"));
        assert_eq!(next(m, Some(&replacement)).as_deref(), Some("peer-05"));
    }
}
