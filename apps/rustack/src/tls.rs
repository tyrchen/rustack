//! Native `rustls` (`aws-lc-rs`) TLS acceptor builder for the gateway listener.
//!
//! Supports explicit PEM certificate + key paths (`RUSTACK_TLS_CERT` /
//! `RUSTACK_TLS_KEY`) or an ephemeral self-signed certificate covering
//! `localhost`, `127.0.0.1`, `*.s3.localhost`, and `*.s3.localhost.localstack.cloud`
//! (`--tls-self-signed` / `RUSTACK_TLS_SELF_SIGNED=true`).

use std::{
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result};
use rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer},
};
use tokio_rustls::TlsAcceptor;

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = base64_encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str("-----END ");
    out.push_str(label);
    out.push_str("-----\n");
    out
}

/// Generate and persist a reusable local self-signed TLS certificate + private
/// key pair under `dir` (`cert.pem`, `key.pem`) covering `localhost`,
/// `127.0.0.1`, `*.s3.localhost`, and `*.s3.localhost.localstack.cloud`.
pub(crate) async fn generate_local_cert_files(dir: &Path) -> Result<(PathBuf, PathBuf)> {
    tokio::fs::create_dir_all(dir)
        .await
        .with_context(|| format!("create TLS directory {}", dir.display()))?;
    let subject_alt_names = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "*.s3.localhost".to_owned(),
        "*.s3.localhost.localstack.cloud".to_owned(),
    ];
    let certified = rcgen::generate_simple_self_signed(subject_alt_names)
        .context("generate self-signed local TLS certificate")?;
    let cert_path = dir.join("cert.pem");
    let key_path = dir.join("key.pem");
    let cert_pem = encode_pem("CERTIFICATE", certified.cert.der().as_ref());
    let key_pem = encode_pem("PRIVATE KEY", &certified.signing_key.serialize_der());
    tokio::fs::write(&cert_path, cert_pem)
        .await
        .with_context(|| format!("write {}", cert_path.display()))?;
    tokio::fs::write(&key_path, key_pem)
        .await
        .with_context(|| format!("write {}", key_path.display()))?;
    Ok((cert_path, key_path))
}

/// Build a [`TlsAcceptor`] from PEM certificate and private key files.
pub(crate) async fn acceptor_from_pem_files(
    cert_path: &Path,
    key_path: &Path,
) -> Result<TlsAcceptor> {
    let cert_bytes = tokio::fs::read(cert_path)
        .await
        .with_context(|| format!("read TLS certificate {}", cert_path.display()))?;
    let key_bytes = tokio::fs::read(key_path)
        .await
        .with_context(|| format!("read TLS private key {}", key_path.display()))?;

    let mut cert_reader = BufReader::new(cert_bytes.as_slice());
    let certs: Vec<CertificateDer<'static>> =
        rustls::pki_types::pem::PemObject::pem_reader_iter(&mut cert_reader)
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("parse PEM certificates")?;
    anyhow::ensure!(!certs.is_empty(), "TLS certificate file contains no certs");

    let key: PrivateKeyDer<'static> = rustls::pki_types::pem::PemObject::from_pem_slice(&key_bytes)
        .context("parse PEM private key")?;

    build_acceptor(certs, key)
}

/// Build an ephemeral self-signed [`TlsAcceptor`] for local HTTPS/SNI testing.
pub(crate) fn self_signed_acceptor() -> Result<TlsAcceptor> {
    let subject_alt_names = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "*.s3.localhost".to_owned(),
        "*.s3.localhost.localstack.cloud".to_owned(),
    ];
    let certified = rcgen::generate_simple_self_signed(subject_alt_names)
        .context("generate self-signed local TLS certificate")?;
    let cert_der = certified.cert.der().clone();
    let key_der = PrivateKeyDer::try_from(certified.signing_key.serialize_der())
        .map_err(|err| anyhow::anyhow!("encode self-signed private key: {err}"))?;
    build_acceptor(vec![cert_der], key_der)
}

fn build_acceptor(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
) -> Result<TlsAcceptor> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("select TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("configure server TLS certificate")?;
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_should_build_self_signed_tls_acceptor() {
        assert!(self_signed_acceptor().is_ok());
    }
}
