// SPDX-License-Identifier: AGPL-3.0-only
use super::*;
use parrot_remote::handshake::TopologyRole;

async fn topology_grants(scheme: &str) {
    let ca = Pki::new();
    let state = victim();
    let server = system(
        config(scheme, "server.test").with_mtls(ca.node("server.test"), ["operator.test".into()]),
        &state,
    );
    let executor = Arc::new(Executor(AtomicUsize::new(0)));
    server.set_component_executor(Some(executor.clone()));
    server.start().await.unwrap();
    for (role, grant, previous_grant) in [
        (TopologyRole::Hub, "parrot-role:hub", None),
        (
            TopologyRole::Border,
            "parrot-role:border",
            Some("parrot-role:hub"),
        ),
        (
            TopologyRole::Directory,
            "parrot-role:directory",
            Some("parrot-role:Directory"),
        ),
    ] {
        let client = system(
            config(scheme, "operator.test")
                .with_role(role)
                .with_mtls(ca.issue_with_ou("operator.test", None, previous_grant), []),
            &state,
        );
        client.start().await.unwrap();
        let endpoint = address(&server, scheme, "server.test");
        assert!(client.connect(&endpoint).await.is_err());
        // Reverse the dial so the same role also has to be checked in the ACK.
        let reverse = address(&client, scheme, "operator.test");
        let err = server.connect(&reverse).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("leaf certificate lacks topology grant"),
            "{err}"
        );
        let granted = ca.issue_with_ou("operator.test", None, Some(grant));
        client.reload_mtls(&granted).await.unwrap();
        client.connect(&endpoint).await.unwrap();
        let link = client
            .links_snapshot()
            .await
            .into_iter()
            .find(|(_, peer, _)| !peer.is_closed())
            .unwrap()
            .1;
        assert!(client.reload_mtls(&ca.node("operator.test")).await.is_err());
        assert!(!link.is_closed());
        client.stop_component("server.test", "/user").await.unwrap();
        server.connect(&reverse).await.unwrap();
        // Exercise ingress with the real negotiated connection identity. A
        // hint about the already connected peer requires no additional dial.
        let peer = server
            .links_snapshot()
            .await
            .into_iter()
            .rev()
            .find(|(_, peer, _)| !peer.is_closed())
            .unwrap()
            .1;
        server.ingress.learned.lock().unwrap().clear();
        let hint =
            parrot_remote::frame::Frame::try_route_hint("operator.test", &reverse.addr.to_string())
                .unwrap();
        server.ingress.dispatch(hint, &peer, peer.node_id()).await;
        assert_eq!(
            server
                .ingress
                .learned
                .lock()
                .unwrap()
                .contains_key("operator.test"),
            matches!(role, TopologyRole::Hub | TopologyRole::Border)
        );
        let hint =
            parrot_remote::frame::Frame::try_route_hint("server.test", &endpoint.addr.to_string())
                .unwrap();
        client.ingress.dispatch(hint, &link, link.node_id()).await;
        assert!(client.ingress.learned.lock().unwrap().is_empty());
        assert!(!link.is_closed());
        client.shutdown().await.unwrap();
    }
    assert_eq!(executor.0.load(Ordering::SeqCst), 3);
    server.shutdown().await.unwrap();
}

#[tokio::test]
async fn tcp_requires_the_role_on_the_authenticated_leaf_in_both_directions() {
    topology_grants("tcp").await;
}

#[tokio::test]
async fn quic_requires_the_role_on_the_authenticated_leaf_in_both_directions() {
    topology_grants("quic").await;
}
