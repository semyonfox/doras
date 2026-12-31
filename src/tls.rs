use std::sync::Arc;

use anyhow::{Context, Result};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error, ServerConfig, SignatureScheme,
    client::{
        Resumption,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{CryptoProvider, aws_lc_rs, verify_tls13_signature_with_raw_key},
    pki_types::{
        CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
    },
    server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage},
    sign::CertifiedKey,
    version::TLS13,
};

use crate::{config::fingerprint, wire::ALPN};

pub const EXPORTER: &[u8] = b"EXPORTER-Channel-Binding";

fn provider() -> CryptoProvider {
    CryptoProvider {
        kx_groups: vec![aws_lc_rs::kx_group::X25519MLKEM768],
        ..aws_lc_rs::default_provider()
    }
}

pub fn server(key: Vec<u8>) -> Result<(ServerConfig, String)> {
    let crypto = provider();
    let signer = crypto
        .key_provider
        .load_private_key(PrivatePkcs8KeyDer::from(key).into())?;
    let public = signer
        .public_key()
        .context("missing host public key")?
        .to_vec();
    let pin = fingerprint(&public);
    let cert = CertifiedKey::new(vec![CertificateDer::from(public)], signer);
    let mut tls = ServerConfig::builder_with_provider(crypto.into())
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(Arc::new(
            cert,
        ))));
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.max_early_data_size = 0;
    tls.send_tls13_tickets = 0;
    tls.session_storage = Arc::new(NoServerSessionStorage {});
    Ok((tls, pin))
}

pub fn client(pin: &str) -> Result<ClientConfig> {
    let mut tls = ClientConfig::builder_with_provider(provider().into())
        .with_protocol_versions(&[&TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(pin.into())))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    tls.resumption = Resumption::disabled();
    tls.enable_early_data = false;
    Ok(tls)
}

pub const CHANGED: &str = "host identity changed";

// a pin comes only from the user's pairing address or an already trusted migration
#[derive(Debug)]
struct Pinned(String);

impl ServerCertVerifier for Pinned {
    fn requires_raw_public_keys(&self) -> bool {
        true
    }

    fn verify_server_cert(
        &self,
        key: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let presented = fingerprint(key);
        if !chain.is_empty() || presented != self.0 {
            return Err(Error::General(format!(
                "{CHANGED} (trusted {}, received {}). Verify the new pairing address on the host",
                self.0, presented
            )));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::General("TLS 1.3 required".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        key: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(key.as_ref()),
            signature,
            &aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::aws_lc_rs::{rand::SystemRandom, signature::Ed25519KeyPair};

    #[test]
    fn refuses_a_classical_only_client() -> Result<()> {
        let key = Ed25519KeyPair::generate_pkcs8v1(&SystemRandom::new()).unwrap();
        let (server, pin) = server(key.as_ref().to_vec())?;
        let mut crypto = provider();
        crypto.kx_groups = vec![aws_lc_rs::kx_group::X25519];
        let mut tls = ClientConfig::builder_with_provider(crypto.into())
            .with_protocol_versions(&[&TLS13])?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(pin)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let mut client = rustls::ClientConnection::new(tls.into(), "doras".try_into()?)?;
        let mut server = rustls::ServerConnection::new(server.into())?;
        let mut hello = Vec::new();
        client.write_tls(&mut hello)?;
        server.read_tls(&mut hello.as_slice())?;
        let err = server
            .process_new_packets()
            .expect_err("accepted classical-only handshake");
        assert!(
            matches!(
                err,
                Error::PeerIncompatible(rustls::PeerIncompatible::NoKxGroupsInCommon)
            ),
            "{err}"
        );
        Ok(())
    }
}
