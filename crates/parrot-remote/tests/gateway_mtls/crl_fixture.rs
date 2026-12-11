// SPDX-License-Identifier: AGPL-3.0-only
use super::pki::Pki;

pub(super) fn crl(pki: &Pki, number: u64, serials: &[u64]) -> Vec<u8> {
    dated_crl(pki, number, serials, 2020, 2099)
}

pub(super) fn dated_crl(pki: &Pki, number: u64, serials: &[u64], start: i32, end: i32) -> Vec<u8> {
    use rcgen::{date_time_ymd, CertificateRevocationListParams, KeyIdMethod, RevokedCertParams};
    let issued = date_time_ymd(start, 1, 1);
    CertificateRevocationListParams {
        this_update: issued,
        next_update: date_time_ymd(end, 1, 1),
        crl_number: number.into(),
        issuing_distribution_point: None,
        key_identifier_method: KeyIdMethod::Sha256,
        revoked_certs: serials
            .iter()
            .map(|&serial| RevokedCertParams {
                serial_number: serial.into(),
                revocation_time: issued,
                reason_code: None,
                invalidity_date: None,
            })
            .collect(),
    }
    .signed_by(&pki.issuer)
    .unwrap()
    .pem()
    .unwrap()
    .into_bytes()
}
