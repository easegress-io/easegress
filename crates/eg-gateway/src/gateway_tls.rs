// Copyright The Easegress Authors
// SPDX-License-Identifier: Apache-2.0

use anyhow::{Context, Result};
use eg_core::{GatewayCertificate, UpstreamSan, UpstreamTls};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme,
    client::{danger::*, verify_server_cert_signed_by_trust_anchor, verify_server_name},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime},
    server::ParsedCertificate,
};
use std::{io::Cursor, sync::Arc, time::Duration};
use x509_parser::{extensions::GeneralName, prelude::parse_x509_certificate};

pub(crate) fn ca_store(pem: &[String], system: bool) -> Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    if system {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    for bundle in pem {
        let certs =
            rustls_pemfile::certs(&mut Cursor::new(bundle)).collect::<std::io::Result<Vec<_>>>()?;
        ensure!(!certs.is_empty(), "empty CA bundle");
        for cert in certs {
            roots.add(cert)?;
        }
    }
    ensure!(!roots.is_empty(), "no trust anchors");
    Ok(roots)
}

pub(crate) fn load_identity(
    identity: &GatewayCertificate,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
    let certificates = std::fs::read(&identity.certificate)?;
    let key = std::fs::read(&identity.private_key)?;
    let chain = rustls_pemfile::certs(&mut Cursor::new(certificates))
        .collect::<std::io::Result<Vec<_>>>()?;
    let key = rustls_pemfile::private_key(&mut Cursor::new(key))?.context("missing private key")?;
    ensure!(!chain.is_empty(), "missing certificate chain");
    Ok((chain, key))
}

pub(crate) fn client_config(settings: &UpstreamTls) -> Result<ClientConfig> {
    let roots = ca_store(&settings.ca_pem, settings.system_roots)?;
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()?;
    let builder = if settings.sans.is_empty() {
        builder.with_root_certificates(roots)
    } else {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SanVerifier {
                roots,
                sans: settings.sans.clone(),
                algorithms: provider.signature_verification_algorithms,
            }))
    };
    Ok(if let Some(identity) = &settings.identity {
        let (certs, key) = load_identity(identity)?;
        builder.with_client_auth_cert(certs, key)?
    } else {
        builder.with_no_client_auth()
    })
}

pub(crate) fn http_client(settings: &UpstreamTls) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .resolve(&settings.hostname, settings.address)
        .use_preconfigured_tls(client_config(settings)?)
        .build()?)
}

#[derive(Debug)]
struct SanVerifier {
    roots: RootCertStore,
    sans: Vec<UpstreamSan>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for SanVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _sni: &ServerName<'_>,
        _ocsp: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, Error> {
        let cert = ParsedCertificate::try_from(end_entity)?;
        verify_server_cert_signed_by_trust_anchor(
            &cert,
            &self.roots,
            intermediates,
            now,
            self.algorithms.all,
        )?;
        let (_, parsed) = parse_x509_certificate(end_entity.as_ref())
            .map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        let entries = parsed
            .subject_alternative_name()
            .map_err(|_| Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if self.sans.iter().any(|san| match san {
            UpstreamSan::Hostname(name) => ServerName::try_from(name.as_str())
                .is_ok_and(|name| verify_server_name(&cert, &name).is_ok()),
            UpstreamSan::Uri(uri) => entries.as_ref().is_some_and(|extension| {
                extension
                    .value
                    .general_names
                    .iter()
                    .any(|name| matches!(name, GeneralName::URI(value) if *value == uri))
            }),
        }) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls12_signature(message, cert, sig, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        rustls::crypto::verify_tls13_signature(message, cert, sig, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct OptionalClientAuth(Arc<dyn rustls::server::danger::ClientCertVerifier>);

impl rustls::server::danger::ClientCertVerifier for OptionalClientAuth {
    fn client_auth_mandatory(&self) -> bool {
        false
    }

    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> std::result::Result<rustls::server::danger::ClientCertVerified, Error> {
        Ok(self
            .0
            .verify_client_cert(end_entity, intermediates, now)
            .unwrap_or_else(|_| rustls::server::danger::ClientCertVerified::assertion()))
    }

    fn verify_tls12_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls12_signature(msg, cert, sig)
    }

    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, Error> {
        self.0.verify_tls13_signature(msg, cert, sig)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}

pub(crate) fn server_config(
    identity: &GatewayCertificate,
    validation: Option<&eg_core::FrontendValidation>,
) -> Result<rustls::ServerConfig> {
    let (chain, key) = load_identity(identity)?;
    let builder = rustls::ServerConfig::builder();
    let builder = if let Some(validation) = validation {
        let roots = ca_store(&validation.ca_pem, false)?;
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots)).build()?;
        let verifier: Arc<dyn rustls::server::danger::ClientCertVerifier> =
            if validation.allow_insecure_fallback {
                Arc::new(OptionalClientAuth(verifier))
            } else {
                verifier
            };
        builder.with_client_cert_verifier(verifier)
    } else {
        builder.with_no_client_auth()
    };
    let mut config = builder.with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}
