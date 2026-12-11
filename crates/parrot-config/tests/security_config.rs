use parrot_config::{ParrotConfig, RemoteSecurityResolved, RemoteSecuritySection};
fn parse(text: &str) -> Result<parrot_config::Resolved, String> {
    toml::from_str::<ParrotConfig>(text)
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())
}
#[test]
fn security_defaults_to_local_and_rejects_ignored_credentials() {
    assert!(matches!(
        parse("").unwrap().remote.security,
        RemoteSecurityResolved::Local
    ));
    for text in [
        "[remote.security]\nmode='typo'",
        "[remote.security]\nmode='local'\nadmin_nodes=['admin']",
        "[remote.security]\nmode='local'\nrequire_crl=true",
        "[remote.security]\nmode='insecure-development'\nca_path='ca.pem'",
        "[remote.security]\nmode='mtls'\ncert_path='cert.pem'\nkey_path='key.pem'",
        "[remote.security]\nmode='mtls'\ncert_path=''\nkey_path='key.pem'\nca_path='ca.pem'",
        "[remote.security]\nmode='mtls'\ncert_path='cert.pem'\nkey_path='key.pem'\nca_path='ca.pem'\nadmin_nodes=['bad/name']",
        "[remote.security]\nmode='mtls'\ncert='misspelled'",
    ] { assert!(parse(text).is_err(), "accepted {text}"); }
}
#[test]
fn actor_grants_validate_exact_addresses_and_require_mtls() {
    let security = "[remote.security]\nmode='mtls'\ncert_path='cert'\nkey_path='key'\nca_path='ca'";
    for path in [
        "/",
        "/a//b",
        "/a/../b",
        "actix://",
        "actix:///a",
        "parrot://host/target",
        "/a?b",
        "/a#b",
    ] {
        assert!(
            parse(&format!("{security}\nactor_acl={{'{path}'=['client']}}")).is_err(),
            "{path}"
        );
    }
    assert!(parse(&format!("{security}\nactor_acl={{'/actor'=['bad/node']}}")).is_err());
    for mode in ["local", "insecure-development"] {
        assert!(parse(&format!("[remote.security]\nmode='{mode}'\nactor_acl={{}}")).is_err());
        assert!(parse(&format!(
            "[remote.security]\nmode='{mode}'\nactor_relays=[]"
        ))
        .is_err());
    }
    assert!(parse(&format!("{security}\nactor_relays=['bad/node']")).is_err());
    let cfg = parse(&format!(
        "{security}\nactor_acl={{'actix://Echo/instance'=['client']}}"
    ))
    .unwrap();
    let RemoteSecurityResolved::MutualTls {
        actor_acl: Some(acl),
        ..
    } = cfg.remote.security
    else {
        panic!("missing policy")
    };
    assert!(acl.permits("actix://Echo/instance", "client"));
    assert!(!acl.permits("/Echo/instance", "client"));
    assert!(!acl.permits("actix://Echo/instance", "Client"));
}

#[test]
fn security_layers_keep_credentials_and_explicit_empty_admin_allowlist() {
    let mut lower = ParrotConfig::default();
    lower.remote.security = RemoteSecuritySection {
        mode: Some("mtls".into()),
        cert_path: Some("cert.pem".into()),
        key_path: Some("key.pem".into()),
        ca_path: Some("ca.pem".into()),
        require_crl: Some(true),
        admin_nodes: Some(vec!["operator".into()]),
        actor_relays: Some(["hub".into()].into()),
        actor_acl: Some(parrot_config::actor_acl::ActorAcl(
            [("/user/echo".into(), ["operator".into()].into())].into(),
        )),
    };
    let mut higher = ParrotConfig::default();
    higher.remote.security.admin_nodes = Some(Vec::new());
    higher.remote.security.actor_acl = Some(Default::default());
    higher.remote.security.actor_relays = Some(Default::default());
    let result = higher.with_fallback(lower.clone()).build().unwrap();
    let RemoteSecurityResolved::MutualTls {
        cert_path,
        key_path,
        ca_path,
        require_crl,
        admin_nodes,
        actor_acl,
        actor_relays,
    } = result.remote.security
    else {
        panic!("lost security mode")
    };
    assert_eq!(
        (cert_path.as_str(), key_path.as_str(), ca_path.as_str()),
        ("cert.pem", "key.pem", "ca.pem")
    );
    assert!(require_crl, "lost inherited CRL requirement");
    assert!(actor_relays.is_empty());
    assert!(
        actor_acl.unwrap().0.is_empty(),
        "empty policy must revoke inherited actor grants"
    );
    assert!(
        admin_nodes.is_empty(),
        "empty allowlist must revoke lower-layer authorization"
    );
    let mut incompatible = ParrotConfig::default();
    incompatible.remote.security.mode = Some("insecure-development".into());
    assert!(
        incompatible.with_fallback(lower).build().is_err(),
        "mode change silently ignored inherited credentials"
    );
}
