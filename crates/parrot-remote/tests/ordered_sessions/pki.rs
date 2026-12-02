// SPDX-License-Identifier: AGPL-3.0-only
pub(crate) struct Pki {
    hubs: Vec<&'static str>,
    pub(crate) issuer: rcgen::Issuer<'static, rcgen::KeyPair>,
    ca: Vec<u8>,
}
impl Pki {
    pub(crate) fn new() -> Self {
        let mut params = rcgen::CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let key = rcgen::KeyPair::generate().unwrap();
        let ca = params.self_signed(&key).unwrap().pem().into_bytes();
        Self {
            hubs: Vec::new(),
            issuer: rcgen::Issuer::new(params, key),
            ca,
        }
    }
    pub(crate) fn with_hub(mut self, name: &'static str) -> Self {
        self.hubs.push(name);
        self
    }
    pub(crate) fn node(&self, name: &str) -> parrot_remote::tls::TlsConfig {
        self.node_with_grant(name, self.hubs.contains(&name).then_some("parrot-role:hub"))
    }
    pub(crate) fn node_with_grant(
        &self,
        name: &str,
        grant: Option<&str>,
    ) -> parrot_remote::tls::TlsConfig {
        self.node_with_san(name, name, grant)
    }
    pub(crate) fn node_with_san(
        &self,
        name: &str,
        dns: &str,
        grant: Option<&str>,
    ) -> parrot_remote::tls::TlsConfig {
        self.issue(name, dns, grant, None)
    }

    pub(crate) fn issue(
        &self,
        name: &str,
        dns: &str,
        grant: Option<&str>,
        serial: Option<u64>,
    ) -> parrot_remote::tls::TlsConfig {
        let mut params = rcgen::CertificateParams::new(vec![dns.into()]).unwrap();
        params.serial_number = serial.map(Into::into);
        if let Some(grant) = grant {
            params
                .distinguished_name
                .push(rcgen::DnType::OrganizationalUnitName, grant);
        }
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        parrot_remote::tls::TlsConfig {
            cert_pem: cert.pem().into_bytes(),
            key_pem: key.serialize_pem().into_bytes(),
            ca_pem: self.ca.clone(),
        }
    }
}
