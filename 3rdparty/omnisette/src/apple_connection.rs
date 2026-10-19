//! One HTTP/1.1 connection to Apple, opened ahead of time.
//!
//! `midStartProvisioning` and `midFinishProvisioning` are answered inside the
//! anisette server's provisioning session, which gives each round trip only a
//! few seconds. A fresh connection per request spent part of that on the TCP
//! and TLS handshake. Here the connection is opened while the session is still
//! being set up, and both requests ride it -- two requests, which is exactly
//! what Apple's GrandSlam edge accepts on one connection.
//!
//! `reqwest` cannot open a connection without sending a request on it, so this
//! drives `hyper` directly.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use reqwest::{StatusCode, Url};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::AnisetteError;

fn failed(what: String) -> AnisetteError {
    AnisetteError::ProvisioningFailed(what)
}

/// Accepts any certificate, as the `reqwest` client next to it does
/// (`danger_accept_invalid_certs`): GrandSlam is served under Apple's own root,
/// which is not in the usual stores. Signatures are still checked.
#[derive(Debug)]
struct AcceptAnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn tls_config() -> Result<Arc<ClientConfig>, AnisetteError> {
    static CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| failed(format!("TLS setup failed: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate(provider)))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(CONFIG.get_or_init(|| Arc::new(config)).clone())
}

pub(crate) struct AppleConnection {
    host: String,
    sender: SendRequest<Full<Bytes>>,
}

impl AppleConnection {
    /// Opens a connection to the host `url` names: TCP, then TLS, then the
    /// HTTP/1.1 handshake. Nothing is sent yet. Never through a proxy.
    pub(crate) async fn open(url: &str, timeout: Duration) -> Result<Self, AnisetteError> {
        tokio::time::timeout(timeout, Self::connect(url))
            .await
            .map_err(|_| failed(format!("connecting to {url} took over {timeout:?}")))?
    }

    async fn connect(url: &str) -> Result<Self, AnisetteError> {
        let parsed = Url::parse(url).map_err(|e| failed(format!("bad Apple URL {url}: {e}")))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| failed(format!("Apple URL has no host: {url}")))?
            .to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);

        let tcp = TcpStream::connect((host.as_str(), port)).await?;
        tcp.set_nodelay(true)?;

        let server_name = ServerName::try_from(host.clone())
            .map_err(|e| failed(format!("bad Apple host {host}: {e}")))?;
        let tls = TlsConnector::from(tls_config()?)
            .connect(server_name, tcp)
            .await?;

        let (sender, connection) = hyper::client::conn::http1::Builder::new()
            .title_case_headers(true)
            .handshake(TokioIo::new(tls))
            .await
            .map_err(|e| failed(format!("HTTP handshake with {host} failed: {e}")))?;

        // Drives the connection; ends by itself once `sender` is dropped.
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                log::debug!("connection to Apple ended: {e}");
            }
        });

        Ok(AppleConnection { host, sender })
    }

    /// Whether this connection can serve `url`: same host, still open.
    pub(crate) fn serves(&self, url: &str) -> bool {
        !self.sender.is_closed()
            && Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h == self.host))
                .unwrap_or(false)
    }

    /// POSTs `body` to `url` with `headers`, returning the status and body.
    pub(crate) async fn post(
        &mut self,
        url: &str,
        headers: &[(&'static str, String)],
        body: String,
        timeout: Duration,
    ) -> Result<(StatusCode, String), AnisetteError> {
        let parsed = Url::parse(url).map_err(|e| failed(format!("bad Apple URL {url}: {e}")))?;
        let path = match parsed.query() {
            Some(query) => format!("{}?{query}", parsed.path()),
            None => parsed.path().to_string(),
        };

        let mut request = hyper::Request::post(path).header("Host", self.host.as_str());
        for (name, value) in headers {
            request = request.header(*name, value.as_str());
        }
        let request = request
            .body(Full::new(Bytes::from(body)))
            .map_err(|e| failed(format!("could not build the request to {url}: {e}")))?;

        let exchange = async {
            self.sender
                .ready()
                .await
                .map_err(|e| failed(format!("connection to {} closed: {e}", self.host)))?;
            let response = self
                .sender
                .send_request(request)
                .await
                .map_err(|e| failed(format!("request to {url} failed: {e}")))?;
            let status = response.status();
            let bytes = response
                .into_body()
                .collect()
                .await
                .map_err(|e| failed(format!("reading Apple's reply from {url} failed: {e}")))?
                .to_bytes();
            Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
        };

        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| failed(format!("Apple did not answer {url} within {timeout:?}")))?
    }
}
