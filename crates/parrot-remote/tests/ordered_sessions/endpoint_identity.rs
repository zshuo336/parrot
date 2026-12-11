// SPDX-License-Identifier: AGPL-3.0-only
use super::{seen, start, state, strict, Empty, HeldDrop, Pki, Release, State, Target, Work};
use parrot_api::errors::ActorError;
use parrot_api::types::BoxedActorRef;
use parrot_remote::{
    handshake::TopologyRole, transport::RuntimeKnobs, LocalLookup, NodeAddr, RemoteConfig,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

#[derive(Default)]
struct AliasLookup(RwLock<Option<String>>);

#[async_trait::async_trait]
impl LocalLookup for AliasLookup {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        None
    }
    fn forwarding_target(&self, path: &str) -> Option<String> {
        if path == "/alias" {
            self.0.read().unwrap().clone()
        } else {
            None
        }
    }
}

#[tokio::test]
async fn endpoint_lookup_follows_authorized_aliases_and_observes_remapping() {
    let pki = Pki::new().with_hub("resolve-hub");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let source = start(config("resolve-src"), Arc::new(Empty)).await;
    let hub = start(
        config("resolve-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let aliases = Arc::new(AliasLookup::default());
    let host = start(
        config("resolve-host").with_ordered_relays(["resolve-hub".into()]),
        aliases.clone(),
    )
    .await;
    let (first_actor, mut first_messages) = state();
    let first = start(
        config("resolve-first").with_ordered_relays(["resolve-host".into()]),
        Arc::new(Target(first_actor)),
    )
    .await;
    let (second_actor, mut second_messages) = state();
    let second = start(
        config("resolve-second").with_ordered_relays(["resolve-host".into()]),
        Arc::new(Target(second_actor)),
    )
    .await;
    let hub_address = NodeAddr::tcp("resolve-hub", hub.local_addr().unwrap());
    source.connect(&hub_address).await.unwrap();
    host.connect(&hub_address).await.unwrap();
    host.connect(&NodeAddr::tcp("resolve-first", first.local_addr().unwrap()))
        .await
        .unwrap();
    host.connect(&NodeAddr::tcp(
        "resolve-second",
        second.local_addr().unwrap(),
    ))
    .await
    .unwrap();
    let deadline = Duration::from_secs(3);
    let alias = source.remote_ref("parrot://resolve-host/alias").unwrap();
    let mut observations = Vec::new();
    for (node, path) in [
        (&first, "parrot://resolve-first/target"),
        (&second, "parrot://resolve-second/target"),
    ] {
        *aliases.0.write().unwrap() = Some(path.into());
        let through_hub = alias.resolve_ordered_endpoint(deadline).await.unwrap();
        assert_eq!(through_hub.path, path);
        source
            .connect(&NodeAddr::tcp(
                &node.config.node_id,
                node.local_addr().unwrap(),
            ))
            .await
            .unwrap();
        let direct = source.remote_ref(path).unwrap();
        assert_eq!(
            direct.resolve_ordered_endpoint(deadline).await.unwrap(),
            through_hub
        );
        observations.push(through_hub.receiver);
    }
    assert_ne!(observations[0], observations[1]);
    assert!(matches!(
        first_messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        second_messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    *aliases.0.write().unwrap() = Some("parrot://resolve-second/missing".into());
    assert!(matches!(
        alias.resolve_ordered_endpoint(deadline).await,
        Err(ActorError::ActorNotFound(_))
    ));
    second
        .ingress
        .set_ordered_relays(Default::default())
        .unwrap();
    *aliases.0.write().unwrap() = Some("parrot://resolve-second/target".into());
    assert!(matches!(
        alias.resolve_ordered_endpoint(deadline).await,
        Err(ActorError::MessageHandlingError(detail)) if detail.starts_with("not remotable:")
    ));
    for node in [&source, &hub, &host, &first, &second] {
        node.shutdown().await.unwrap();
    }
}

struct Replaceable(RwLock<Target>);

#[tokio::test]
async fn mtls_hub_alias_close_cannot_cancel_a_reopened_direct_session() {
    let pki = Pki::new().with_hub("shared-tls-hub");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let source = start(
        config("shared-tls-src").with_knobs(RuntimeKnobs {
            reorder_stream_capacity: 1,
            ..Default::default()
        }),
        Arc::new(Empty),
    )
    .await;
    let hub = start(
        config("shared-tls-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let host = start(
        config("shared-tls-host").with_ordered_relays(["shared-tls-hub".into()]),
        Arc::new(AliasLookup(RwLock::new(Some(
            "parrot://shared-tls-end/target".into(),
        )))),
    )
    .await;
    let (actor, mut received) = state();
    let end = start(
        config("shared-tls-end")
            .with_ordered_relays(["shared-tls-hub".into(), "shared-tls-host".into()]),
        Arc::new(Target(actor.clone())),
    )
    .await;
    let hub_addr = NodeAddr::tcp("shared-tls-hub", hub.local_addr().unwrap());
    let end_addr = NodeAddr::tcp("shared-tls-end", end.local_addr().unwrap());
    source.connect(&hub_addr).await.unwrap();
    host.connect(&hub_addr).await.unwrap();
    host.connect(&end_addr).await.unwrap();
    end.connect(&hub_addr).await.unwrap();
    let alias = source.remote_ref("parrot://shared-tls-host/alias").unwrap();
    let direct = source.remote_ref("parrot://shared-tls-end/target").unwrap();
    strict(&direct, 40).await;
    seen(&mut received, 40).await;
    strict(&alias, 41).await;
    seen(&mut received, 41).await;
    source.connect(&end_addr).await.unwrap();
    let timeout = Duration::from_secs(3);
    direct.close_ordered_session(timeout).await.unwrap();
    strict(&direct, 701).await;
    tokio::time::timeout(timeout, actor.entered.notified())
        .await
        .unwrap();
    alias.close_ordered_session(timeout).await.unwrap();
    strict(&direct, 42).await;
    actor.resume.notify_one();
    for value in [701, 42] {
        seen(&mut received, value).await;
    }
    direct.close_ordered_session(timeout).await.unwrap();
    for node in [&source, &hub, &host, &end] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remapped_alias_retries_only_after_the_old_receiver_has_retired() {
    let routes = Arc::new(AliasLookup(RwLock::new(Some(
        "parrot://remap-old/target".into(),
    ))));
    let (held, _old_messages) = state();
    let release = Release(held.clone());
    let (next_actor, mut next_messages) = state();
    let source = start(RemoteConfig::mem("remap-src"), Arc::new(Empty)).await;
    let host = start(RemoteConfig::mem("remap-host"), routes.clone()).await;
    let old = start(
        RemoteConfig::mem("remap-old").with_ordered_relays(["remap-host".into()]),
        Arc::new(Target(held.clone())),
    )
    .await;
    let next = start(
        RemoteConfig::mem("remap-next").with_ordered_relays(["remap-host".into()]),
        Arc::new(Target(next_actor)),
    )
    .await;
    source.connect_mem_pair(&host).await.unwrap();
    host.connect_mem_pair(&old).await.unwrap();
    host.connect_mem_pair(&next).await.unwrap();
    let reference = source.remote_ref("parrot://remap-host/alias").unwrap();
    strict(&reference, 700).await;
    let timeout = Duration::from_secs(3);
    tokio::time::timeout(timeout, held.entered.notified())
        .await
        .unwrap();
    *routes.0.write().unwrap() = Some("parrot://remap-next/target".into());
    let send = |value| {
        let reference = reference.clone();
        tokio::spawn(async move {
            reference
                .deliver_ordered(Box::new(Work(value)), Default::default())
                .await
        })
    };
    let interrupted = send(801);
    tokio::time::timeout(timeout, held.dropping.notified())
        .await
        .unwrap();
    interrupted.abort();
    assert!(interrupted.await.unwrap_err().is_cancelled());
    let mut retry = send(802);
    assert!(tokio::time::timeout(Duration::from_millis(80), &mut retry)
        .await
        .is_err());
    assert!(matches!(
        next_messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    release.release();
    retry.await.unwrap().unwrap();
    assert!(held.dropped.load(Ordering::Acquire));
    seen(&mut next_messages, 802).await;
    reference.close_ordered_session(timeout).await.unwrap();
    for node in [&source, &host, &old, &next] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn strict_alias_and_direct_path_share_the_receiving_worker() {
    let routes = Arc::new(AliasLookup(RwLock::new(Some(
        "parrot://shared-end/target".into(),
    ))));
    let (actor, mut received) = state();
    let source = start(RemoteConfig::mem("shared-src"), Arc::new(Empty)).await;
    let host = start(RemoteConfig::mem("shared-host"), routes).await;
    let end = start(
        RemoteConfig::mem("shared-end").with_ordered_relays(["shared-host".into()]),
        Arc::new(Target(actor.clone())),
    )
    .await;
    source.connect_mem_pair(&host).await.unwrap();
    host.connect_mem_pair(&end).await.unwrap();
    let alias = source.remote_ref("parrot://shared-host/alias").unwrap();
    strict(&alias, 701).await;
    tokio::time::timeout(Duration::from_secs(3), actor.entered.notified())
        .await
        .unwrap();
    source.connect_mem_pair(&end).await.unwrap();
    let direct = source.remote_ref("parrot://shared-end/target").unwrap();
    strict(&direct, 702).await;
    strict(&alias, 703).await;
    actor.resume.notify_one();
    for value in [701, 702, 703] {
        seen(&mut received, value).await;
    }
    alias
        .close_ordered_session(Duration::from_secs(3))
        .await
        .unwrap();
    for node in [&source, &host, &end] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn cyclic_alias_lookups_end_at_the_hop_limit_and_leave_the_link_usable() {
    let source = start(
        RemoteConfig::mem("cycle-src").with_knobs(RuntimeKnobs {
            default_hop_limit: 3,
            ..Default::default()
        }),
        Arc::new(Empty),
    )
    .await;
    let left_alias = Arc::new(AliasLookup(RwLock::new(Some(
        "parrot://cycle-right/alias".into(),
    ))));
    let left = start(
        RemoteConfig::mem("cycle-left").with_ordered_relays(["cycle-right".into()]),
        left_alias.clone(),
    )
    .await;
    let right = start(
        RemoteConfig::mem("cycle-right").with_ordered_relays(["cycle-left".into()]),
        Arc::new(AliasLookup(RwLock::new(Some(
            "parrot://cycle-left/alias".into(),
        )))),
    )
    .await;
    source.connect_mem_pair(&left).await.unwrap();
    left.connect_mem_pair(&right).await.unwrap();
    let reference = source.remote_ref("parrot://cycle-left/alias").unwrap();
    let timeout = Duration::from_secs(2);
    let error = reference
        .resolve_ordered_endpoint(timeout)
        .await
        .unwrap_err();
    assert!(
        matches!(error,ActorError::ActorNotFound(ref detail) if detail.contains("hop limit")),
        "{error:?}"
    );
    let (actor, mut messages) = state();
    let target = start(
        RemoteConfig::mem("cycle-end").with_ordered_relays(["cycle-left".into()]),
        Arc::new(Target(actor)),
    )
    .await;
    left.connect_mem_pair(&target).await.unwrap();
    *left_alias.0.write().unwrap() = Some("parrot://cycle-end/target".into());
    assert_eq!(
        reference
            .resolve_ordered_endpoint(timeout)
            .await
            .unwrap()
            .path,
        "parrot://cycle-end/target"
    );
    assert!(matches!(
        messages.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    for node in [&source, &left, &right, &target] {
        node.shutdown().await.unwrap();
    }
}

#[async_trait::async_trait]
impl LocalLookup for Replaceable {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        (path == "/target").then(|| Box::new(self.0.read().unwrap().clone()) as BoxedActorRef)
    }
}

async fn replace_after_admission(routed: bool) {
    let (old, mut old_messages) = state();
    let (new, mut new_messages) = state();
    let lookup = Arc::new(Replaceable(RwLock::new(Target(old.clone()))));
    let label = if routed { "routed" } else { "direct" };
    let endpoint = format!("pin-target-{label}");
    let source = start(
        RemoteConfig::mem(format!("pin-source-{label}")),
        Arc::new(Empty),
    )
    .await;
    let target = start(
        RemoteConfig::mem(&endpoint).with_ordered_relays(["pin-hub".into()]),
        lookup.clone(),
    )
    .await;
    let hub = if routed {
        let hub = start(
            RemoteConfig::mem("pin-hub").with_role(TopologyRole::Hub),
            Arc::new(Empty),
        )
        .await;
        target.connect_mem_pair(&hub).await.unwrap();
        source.connect_mem_pair(&hub).await.unwrap();
        Some(hub)
    } else {
        source.connect_mem_pair(&target).await.unwrap();
        None
    };
    let reference = source
        .remote_ref(&format!("parrot://{endpoint}/target"))
        .unwrap();
    strict(&reference, 701).await;
    tokio::time::timeout(Duration::from_secs(3), old.entered.notified())
        .await
        .unwrap();
    strict(&reference, 702).await;
    *lookup.0.write().unwrap() = Target(new);
    old.resume.notify_one();
    strict(&reference, 703).await;
    seen(&mut old_messages, 701).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), new_messages.recv())
            .await
            .unwrap(),
        Some(703),
        "a new actor received work admitted for its predecessor"
    );
    seen(&mut old_messages, 702).await;
    reference
        .close_ordered_session(Duration::from_secs(3))
        .await
        .unwrap();
    assert!(old_messages.try_recv().is_err() && new_messages.try_recv().is_err());
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
    if let Some(hub) = hub {
        hub.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn direct_admitted_work_stays_with_its_actor() {
    replace_after_admission(false).await;
}

#[tokio::test]
async fn routed_admitted_work_stays_with_its_actor() {
    replace_after_admission(true).await;
}

#[tokio::test]
async fn missing_actor_does_not_consume_the_next_sequence() {
    let (state, mut received) = state();
    let source = start(RemoteConfig::mem("pin-missing-source"), Arc::new(Empty)).await;
    let target = start(
        RemoteConfig::mem("pin-missing-target").with_knobs(RuntimeKnobs {
            reorder_gap_timeout_ms: 20_000,
            ..Default::default()
        }),
        Arc::new(Target(state)),
    )
    .await;
    source.connect_mem_pair(&target).await.unwrap();
    let reference = source
        .remote_ref("parrot://pin-missing-target/target")
        .unwrap();
    let absent = source
        .remote_ref("parrot://pin-missing-target/missing")
        .unwrap();
    strict(&reference, 11).await;
    seen(&mut received, 11).await;
    let rejected = absent
        .deliver_ordered(Box::new(Work(12)), Default::default())
        .await;
    assert!(
        matches!(rejected, Err(ActorError::ActorNotFound(_))),
        "{rejected:?}"
    );
    strict(&reference, 13).await;
    seen(&mut received, 13).await;
    reference
        .close_ordered_session(Duration::from_secs(3))
        .await
        .unwrap();
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
}

struct FallibleRoute {
    actor: Target,
    fail_next: AtomicBool,
}

#[async_trait::async_trait]
impl LocalLookup for FallibleRoute {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        self.actor.lookup(path).await
    }

    fn forwarding_target(&self, _: &str) -> Option<String> {
        assert!(
            !self.fail_next.swap(false, Ordering::AcqRel),
            "injected route lookup failure"
        );
        None
    }
}

#[tokio::test]
async fn failed_route_lookup_preserves_the_next_ordered_delivery() {
    let (actor, mut received) = state();
    let lookup = Arc::new(FallibleRoute {
        actor: Target(actor),
        fail_next: AtomicBool::new(false),
    });
    let source = start(RemoteConfig::mem("route-failure-source"), Arc::new(Empty)).await;
    let target = start(
        RemoteConfig::mem("route-failure-target").with_knobs(RuntimeKnobs {
            reorder_gap_timeout_ms: 20_000,
            ..Default::default()
        }),
        lookup.clone(),
    )
    .await;
    source.connect_mem_pair(&target).await.unwrap();
    let reference = source
        .remote_ref("parrot://route-failure-target/target")
        .unwrap();
    strict(&reference, 21).await;
    seen(&mut received, 21).await;
    lookup.fail_next.store(true, Ordering::Release);
    let error = reference
        .deliver_ordered(Box::new(Work(22)), Default::default())
        .await
        .unwrap_err();
    assert!(
        matches!(error, ActorError::InternalError(ref detail) if detail.contains("protocol violation"))
    );
    strict(&reference, 23).await;
    seen(&mut received, 23).await;
    reference
        .close_ordered_session(Duration::from_secs(3))
        .await
        .unwrap();
    assert!(received.try_recv().is_err());
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
}

#[tokio::test]
async fn alias_delivery_when_only_the_alias_owner_has_the_final_route() {
    let source = start(RemoteConfig::mem("nested-src"), Arc::new(Empty)).await;
    let hub = start(
        RemoteConfig::mem("nested-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let host = start(
        RemoteConfig::mem("nested-host").with_ordered_relays(["nested-hub".into()]),
        Arc::new(AliasLookup(RwLock::new(Some(
            "parrot://nested-end/target".into(),
        )))),
    )
    .await;
    let (actor, mut messages) = state();
    let end = start(
        RemoteConfig::mem("nested-end").with_ordered_relays(["nested-host".into()]),
        Arc::new(Target(actor)),
    )
    .await;
    source.connect_mem_pair(&hub).await.unwrap();
    host.connect_mem_pair(&hub).await.unwrap();
    host.connect_mem_pair(&end).await.unwrap();
    let reference = source.remote_ref("parrot://nested-host/alias").unwrap();
    assert_eq!(
        reference
            .resolve_ordered_endpoint(Duration::from_secs(3))
            .await
            .unwrap()
            .path,
        "parrot://nested-end/target"
    );
    let sent = reference
        .deliver_ordered(Box::new(Work(18)), Default::default())
        .await;
    assert!(
        sent.is_ok(),
        "resolved alias did not admit work over its original route: {sent:?}"
    );
    seen(&mut messages, 18).await;
    reference
        .close_ordered_session(Duration::from_secs(3))
        .await
        .unwrap();
    for node in [&source, &hub, &host, &end] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn two_alias_edges_admit_and_retire_over_mtls_tcp() {
    let pki = Pki::new().with_hub("chain-hub");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let alias = |next: &str| Arc::new(AliasLookup(RwLock::new(Some(next.into()))));
    let source = start(config("chain-source"), Arc::new(Empty)).await;
    let hub = start(
        config("chain-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let left = start(
        config("chain-left").with_ordered_relays(["chain-hub".into()]),
        alias("parrot://chain-right/alias"),
    )
    .await;
    let right = start(
        config("chain-right").with_ordered_relays(["chain-left".into()]),
        alias("parrot://chain-end/target"),
    )
    .await;
    let (actor, mut messages) = state();
    let end = start(
        config("chain-end").with_ordered_relays(["chain-right".into()]),
        Arc::new(Target(actor)),
    )
    .await;
    for (from, to, name) in [
        (&source, &hub, "chain-hub"),
        (&left, &hub, "chain-hub"),
        (&left, &right, "chain-right"),
        (&right, &end, "chain-end"),
    ] {
        from.connect(&NodeAddr::tcp(name, to.local_addr().unwrap()))
            .await
            .unwrap();
    }
    let reference = source.remote_ref("parrot://chain-left/alias").unwrap();
    for value in [31, 32] {
        strict(&reference, value).await;
        seen(&mut messages, value).await;
        if value == 31 {
            right.set_route_acl(Default::default(), "source").unwrap();
            let err = reference
                .close_ordered_session(Duration::from_secs(3))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("forbidden"), "{err:?}");
            right.clear_route_acl().unwrap();
            let links = source.links_snapshot().await;
            let (_, first, _) = links
                .iter()
                .find(|(node, _, _)| node == "chain-hub")
                .unwrap();
            first.close();
            source
                .connect(&NodeAddr::tcp("chain-hub", hub.local_addr().unwrap()))
                .await
                .unwrap();
        }
        reference
            .close_ordered_session(Duration::from_secs(3))
            .await
            .unwrap();
    }
    for node in [&source, &hub, &left, &right, &end] {
        node.shutdown().await.unwrap();
    }
}

struct HeldLookup(Arc<State>);

struct TwoActors(Target, Target);

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restarted_alias_can_retire_only_the_original_receiver_and_actor_path() {
    let pki = Pki::new().with_hub("restart-hub");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let src = start(config("restart-src"), Arc::new(Empty)).await;
    let hub = start(
        config("restart-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let alias_config = || config("restart-alias").with_ordered_relays(["restart-hub".into()]);
    let mapping = Arc::new(AliasLookup(RwLock::new(Some(
        "parrot://restart-end/first".into(),
    ))));
    let alias = start(alias_config(), mapping.clone()).await;
    let (first, mut received) = state();
    let release = Release(first.clone());
    let (second, mut sibling) = state();
    let end = start(
        config("restart-end").with_ordered_relays(["restart-alias".into()]),
        Arc::new(TwoActors(Target(first.clone()), Target(second))),
    )
    .await;
    let hub_addr = NodeAddr::tcp("restart-hub", hub.local_addr().unwrap());
    let end_addr = NodeAddr::tcp("restart-end", end.local_addr().unwrap());
    src.connect(&hub_addr).await.unwrap();
    alias.connect(&hub_addr).await.unwrap();
    alias.connect(&end_addr).await.unwrap();
    let timeout = Duration::from_secs(4);
    let reference = src.remote_ref("parrot://restart-alias/alias").unwrap();
    strict(&reference, 700).await;
    tokio::time::timeout(timeout, first.entered.notified())
        .await
        .unwrap();

    alias.shutdown().await.unwrap();
    drop(alias);
    let alias = start(alias_config(), mapping.clone()).await;
    alias.connect(&end_addr).await.unwrap();
    alias.connect(&hub_addr).await.unwrap();
    *mapping.0.write().unwrap() = Some("parrot://restart-end/second".into());
    let close = || reference.close_ordered_session(timeout);
    assert!(
        close().await.is_err(),
        "a remapped path certified retirement"
    );
    *mapping.0.write().unwrap() = Some("parrot://restart-end/first".into());
    alias.set_route_acl(Default::default(), "source").unwrap();
    assert!(
        close().await.is_err(),
        "retirement ignored current route authorization"
    );
    alias.clear_route_acl().unwrap();

    let closing = close();
    tokio::pin!(closing);
    tokio::select! {
        result = &mut closing => panic!("retirement ended before the original worker dropped: {result:?}"),
        result = tokio::time::timeout(timeout, first.dropping.notified()) => result.expect("original worker never started retirement"),
    }
    release.release();
    closing.await.unwrap();
    strict(&reference, 82).await;
    seen(&mut received, 82).await;
    assert!(sibling.try_recv().is_err());
    close().await.unwrap();
    for node in [&src, &hub, &alias, &end] {
        node.shutdown().await.unwrap();
    }
}

#[async_trait::async_trait]
impl LocalLookup for TwoActors {
    async fn lookup(&self, path: &str) -> Option<BoxedActorRef> {
        let actor = match path {
            "/first" => &self.0,
            "/second" => &self.1,
            _ => return None,
        };
        Some(Box::new(actor.clone()))
    }
}

#[tokio::test]
async fn restarted_alias_and_receiver_require_the_original_persistent_authority() {
    let original = tempfile::tempdir().unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    let end_config = |dir: &std::path::Path| {
        RemoteConfig::mem("proof-end")
            .with_ordered_relays(["proof-alias".into()])
            .with_ordered_receiver_state(parrot_config::OrderedReceiverState {
                directory: dir.into(),
                realm: "alias-proof".into(),
            })
    };
    let new_alias = || {
        start(
            RemoteConfig::mem("proof-alias"),
            Arc::new(AliasLookup(RwLock::new(Some(
                "parrot://proof-end/target".into(),
            )))),
        )
    };
    let src = start(RemoteConfig::mem("proof-src"), Arc::new(Empty)).await;
    let alias = new_alias().await;
    let (first, mut received) = state();
    let end = start(end_config(original.path()), Arc::new(Target(first))).await;
    src.connect_mem_pair(&alias).await.unwrap();
    alias.connect_mem_pair(&end).await.unwrap();
    let reference = src.remote_ref("parrot://proof-alias/alias").unwrap();
    strict(&reference, 63).await;
    seen(&mut received, 63).await;
    alias.shutdown().await.unwrap();
    end.shutdown().await.unwrap();
    drop((alias, end));

    let alias = new_alias().await;
    let (other, mut other_messages) = state();
    let other = start(end_config(unrelated.path()), Arc::new(Target(other))).await;
    src.connect_mem_pair(&alias).await.unwrap();
    alias.connect_mem_pair(&other).await.unwrap();
    let close = || reference.close_ordered_session(Duration::from_secs(3));
    assert!(
        close().await.is_err(),
        "unrelated directory certified the old receiver"
    );
    assert!(other_messages.try_recv().is_err());
    other.shutdown().await.unwrap();
    drop(other);
    let (next, mut next_messages) = state();
    let next = start(end_config(original.path()), Arc::new(Target(next))).await;
    alias.connect_mem_pair(&next).await.unwrap();
    close()
        .await
        .expect("matching persistent owner must prove retirement through the new alias");
    strict(&reference, 64).await;
    seen(&mut next_messages, 64).await;
    close().await.unwrap();
    for node in [&src, &alias, &next] {
        node.shutdown().await.unwrap();
    }
}

async fn check_independent_close(used: bool) {
    let (first, mut received) = state();
    let (second, mut other) = state();
    let suffix = if used { "used" } else { "unused" };
    let destination = format!("actor-end-{suffix}");
    let source = start(
        RemoteConfig::mem(format!("actor-src-{suffix}")),
        Arc::new(Empty),
    )
    .await;
    let end = start(
        RemoteConfig::mem(&destination),
        Arc::new(TwoActors(Target(first.clone()), Target(second))),
    )
    .await;
    source.connect_mem_pair(&end).await.unwrap();
    let busy = source
        .remote_ref(&format!("parrot://{destination}/first"))
        .unwrap();
    let sibling = source
        .remote_ref(&format!("parrot://{destination}/second"))
        .unwrap();
    if used {
        strict(&sibling, 91).await;
        seen(&mut other, 91).await;
    }
    strict(&busy, 701).await;
    let timeout = Duration::from_secs(3);
    tokio::time::timeout(timeout, first.entered.notified())
        .await
        .unwrap();
    strict(&busy, 92).await;
    sibling.close_ordered_session(timeout).await.unwrap();
    first.resume.notify_one();
    seen(&mut received, 701).await;
    seen(&mut received, 92).await;
    strict(&sibling, 93).await;
    seen(&mut other, 93).await;
    busy.close_ordered_session(timeout).await.unwrap();
    sibling.close_ordered_session(timeout).await.unwrap();
    source.shutdown().await.unwrap();
    end.shutdown().await.unwrap();
}

#[tokio::test]
async fn closing_unused_sibling_preserves_admitted_actor_work() {
    check_independent_close(false).await;
}

#[tokio::test]
async fn retiring_active_sibling_preserves_admitted_actor_work() {
    check_independent_close(true).await;
}

#[tokio::test]
async fn closing_a_routed_alias_retires_only_its_final_actor_over_mtls() {
    let pki = Pki::new().with_hub("scope-hub");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let source = start(config("scope-src"), Arc::new(Empty)).await;
    let hub = start(
        config("scope-hub").with_role(TopologyRole::Hub),
        Arc::new(Empty),
    )
    .await;
    let alias = start(
        config("scope-alias").with_ordered_relays(["scope-hub".into()]),
        Arc::new(AliasLookup(RwLock::new(Some(
            "parrot://scope-end/second".into(),
        )))),
    )
    .await;
    let (first, mut received) = state();
    let (second, mut other) = state();
    let end = start(
        config("scope-end").with_ordered_relays(["scope-hub".into(), "scope-alias".into()]),
        Arc::new(TwoActors(Target(first.clone()), Target(second.clone()))),
    )
    .await;
    let hub_addr = NodeAddr::tcp("scope-hub", hub.local_addr().unwrap());
    for node in [&source, &alias, &end] {
        node.connect(&hub_addr).await.unwrap();
    }
    alias
        .connect(&NodeAddr::tcp("scope-end", end.local_addr().unwrap()))
        .await
        .unwrap();
    let busy = source.remote_ref("parrot://scope-end/first").unwrap();
    let sibling = source.remote_ref("parrot://scope-alias/alias").unwrap();
    let timeout = Duration::from_secs(3);
    strict(&busy, 701).await;
    tokio::time::timeout(timeout, first.entered.notified())
        .await
        .unwrap();
    strict(&busy, 81).await;
    strict(&sibling, 701).await;
    tokio::time::timeout(timeout, second.entered.notified())
        .await
        .unwrap();
    sibling.close_ordered_session(timeout).await.unwrap();
    first.resume.notify_one();
    seen(&mut received, 701).await;
    seen(&mut received, 81).await;
    second.resume.notify_one();
    strict(&sibling, 82).await;
    seen(&mut other, 82).await;
    busy.close_ordered_session(timeout).await.unwrap();
    sibling.close_ordered_session(timeout).await.unwrap();
    for node in [&source, &hub, &alias, &end] {
        node.shutdown().await.unwrap();
    }
}

#[async_trait::async_trait]
impl LocalLookup for HeldLookup {
    async fn lookup(&self, _: &str) -> Option<BoxedActorRef> {
        HeldDrop(self.0.clone()).await.unwrap();
        None
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retiring_one_sender_over_a_tls_alias_preserves_the_other_senders_queue() {
    use parrot_api::sender::ActorSender;
    let pki = Pki::new().with_hub("sender-alias");
    let config = |name: &str| {
        RemoteConfig::tcp(name, Some("127.0.0.1:0".parse().unwrap())).with_mtls(pki.node(name), [])
    };
    let source = start(config("sender-src"), Arc::new(Empty)).await;
    let alias = start(
        config("sender-alias").with_role(TopologyRole::Hub),
        Arc::new(AliasLookup(RwLock::new(Some(
            "parrot://sender-end/first".into(),
        )))),
    )
    .await;
    let (first, mut received) = state();
    let (second, _other) = state();
    let end = start(
        config("sender-end").with_ordered_relays(["sender-alias".into()]),
        Arc::new(TwoActors(Target(first.clone()), Target(second))),
    )
    .await;
    let addr = NodeAddr::tcp("sender-alias", alias.local_addr().unwrap());
    for node in [&source, &end] {
        node.connect(&addr).await.unwrap();
    }
    let target = source.remote_ref("parrot://sender-alias/alias").unwrap();
    let a = ActorSender::new("/user/a");
    let b = ActorSender::new("/user/b");
    let timeout = Duration::from_secs(3);
    a.scope(strict(&target, 701)).await;
    tokio::time::timeout(timeout, first.entered.notified())
        .await
        .unwrap();
    a.scope(strict(&target, 92)).await;
    b.scope(strict(&target, 91)).await;
    seen(&mut received, 91).await;
    // Poll outside the handler. The public close captured B at construction.
    b.in_scope(|| target.close_ordered_session(timeout))
        .await
        .unwrap();
    first.resume.notify_one();
    seen(&mut received, 701).await;
    seen(&mut received, 92).await;
    a.in_scope(|| target.close_ordered_session(timeout))
        .await
        .unwrap();
    let owner = parrot_api::sender::ActorSenderOwner::new("/user/retiring");
    let release = Release(first.clone());
    owner.sender().scope(strict(&target, 700)).await;
    tokio::time::timeout(timeout, first.entered.notified())
        .await
        .unwrap();
    end.ingress.set_ordered_relays(Default::default()).unwrap();
    assert!(owner
        .sender()
        .in_scope(|| target.close_ordered_session(timeout))
        .await
        .is_err());
    drop(owner);
    assert!(
        tokio::time::timeout(Duration::from_millis(350), first.dropping.notified())
            .await
            .is_err()
    );
    end.ingress
        .set_ordered_relays(["sender-alias".to_owned()].into_iter().collect())
        .unwrap();
    // No more sends or explicit Close. The source retries using the saved route.
    tokio::time::timeout(timeout, first.dropping.notified())
        .await
        .unwrap();
    release.release();
    for node in [&source, &alias, &end] {
        node.shutdown().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn close_joins_a_cancelled_actor_lookup_destructor() {
    let (held, _received) = state();
    let release = Release(held.clone());
    let source = start(RemoteConfig::mem("pin-close-source"), Arc::new(Empty)).await;
    let target = start(
        RemoteConfig::mem("pin-close-target"),
        Arc::new(HeldLookup(held.clone())),
    )
    .await;
    source.connect_mem_pair(&target).await.unwrap();
    let reference = source
        .remote_ref("parrot://pin-close-target/target")
        .unwrap();
    let sending = reference.clone();
    let send = tokio::spawn(async move {
        sending
            .deliver_ordered(Box::new(Work(14)), Default::default())
            .await
    });
    let deadline = Duration::from_secs(4);
    tokio::time::timeout(deadline, held.entered.notified())
        .await
        .unwrap();
    send.abort();
    assert!(send.await.unwrap_err().is_cancelled());
    let mut close = tokio::spawn(async move { reference.close_ordered_session(deadline).await });
    tokio::time::timeout(deadline, held.dropping.notified())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(80), &mut close)
            .await
            .is_err(),
        "retirement returned while the admitted lookup destructor was blocked"
    );
    release.release();
    close.await.unwrap().unwrap();
    assert!(held.dropped.load(std::sync::atomic::Ordering::SeqCst));
    source.shutdown().await.unwrap();
    target.shutdown().await.unwrap();
}
