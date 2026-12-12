use std::net::IpAddr;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::ServerConfig;
use rustls::pki_types::PrivatePkcs8KeyDer;

/// A per-fixture CA trusted only by the injected test client, with a leaf scoped to loopback.
pub(crate) fn issue_ephemeral_identity(address: IpAddr) -> (Arc<ServerConfig>, Vec<u8>) {
    assert!(address.is_loopback());
    let loopback = address.to_string();
    let mut ca_params = CertificateParams::new(Vec::new()).expect("CA certificate parameters");
    ca_params.distinguished_name.push(DnType::CommonName, "Notora loopback test CA");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca_params.key_usages.push(KeyUsagePurpose::KeyCertSign);
    let ca_key = KeyPair::generate().expect("ephemeral CA key");
    let ca = ca_params.self_signed(&ca_key).expect("ephemeral test CA certificate");
    let issuer = Issuer::new(ca_params, ca_key);

    let mut leaf_params =
        CertificateParams::new(vec![loopback.clone()]).expect("IP subject alt name");
    leaf_params.distinguished_name.push(DnType::CommonName, loopback);
    leaf_params.key_usages.push(KeyUsagePurpose::DigitalSignature);
    leaf_params.extended_key_usages.push(ExtendedKeyUsagePurpose::ServerAuth);
    let leaf_key = KeyPair::generate().expect("ephemeral loopback server key");
    let leaf = leaf_params.signed_by(&leaf_key, &issuer).expect("loopback TLS server certificate");
    let config =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("fixture can negotiate TLS")
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf.der().clone()],
                PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
            )
            .expect("fixture has an ephemeral certificate and private key");
    (Arc::new(config), ca.der().to_vec())
}
