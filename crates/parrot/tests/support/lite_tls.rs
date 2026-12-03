// SPDX-License-Identifier: AGPL-3.0-only
pub(super) fn tls_test_nodes(names: &[(&str, &str)]) -> Vec<parrot_remote::tls::TlsConfig> {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
    let mut ca = CertificateParams::default();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let key = KeyPair::generate().unwrap();
    let ca_pem = ca.self_signed(&key).unwrap().pem().into_bytes();
    let issuer = Issuer::new(ca, key);
    names
        .iter()
        .map(|&(cn, san)| {
            let mut leaf = CertificateParams::new(vec![san.to_owned()]).unwrap();
            leaf.distinguished_name.push(DnType::CommonName, cn);
            let key = KeyPair::generate().unwrap();
            parrot_remote::tls::TlsConfig {
                ca_pem: ca_pem.clone(),
                cert_pem: leaf.signed_by(&key, &issuer).unwrap().pem().into_bytes(),
                key_pem: key.serialize_pem().into_bytes(),
            }
        })
        .collect()
}
