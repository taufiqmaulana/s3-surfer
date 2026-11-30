//! HTTP client for the AWS SDK built on hyper + rustls (ring), so we can
//! (a) skip certificate checks for internal endpoints with self-signed/expired certs,
//! (b) trust the Windows certificate store, or (c) trust a custom CA bundle.

use std::sync::Arc;
use std::time::Duration;

use aws_smithy_runtime_api::client::http::{
    HttpClient, HttpConnector, HttpConnectorFuture, HttpConnectorSettings, SharedHttpConnector,
};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::body::SdkBody;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector as HyperHttpConnector;
use hyper_util::rt::TokioExecutor;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_pki_types::pem::PemObject;

use crate::config::Verify;

#[derive(Clone, Debug)]
pub struct TlsHttpClient {
    client: Client<HttpsConnector<HyperHttpConnector>, SdkBody>,
}

impl TlsHttpClient {
    pub fn new(verify: Verify) -> anyhow::Result<Self> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?;

        let tls = match verify {
            Verify::Off => builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(NoVerify(provider)))
                .with_no_client_auth(),
            Verify::System => builder.with_root_certificates(native_roots()).with_no_client_auth(),
            Verify::CaFile(path) => {
                let mut roots = native_roots();
                for cert in CertificateDer::pem_file_iter(&path)
                    .map_err(|e| anyhow::anyhow!("Cannot read CA file {}: {e}", path.display()))?
                {
                    roots.add(cert?)?;
                }
                builder.with_root_certificates(roots).with_no_client_auth()
            }
        };

        let mut http = HyperHttpConnector::new();
        http.enforce_http(false);
        http.set_connect_timeout(Some(Duration::from_secs(10)));
        http.set_nodelay(true);

        let https = hyper_rustls::HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(http);

        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(16)
            .build(https);
        Ok(Self { client })
    }

    /// Plain GET outside the AWS SDK (used by the updater). Redirects are not followed.
    pub async fn get(&self, url: &str, accept: &str) -> anyhow::Result<http::Response<hyper::body::Incoming>> {
        let req = http::Request::get(url)
            .header(http::header::USER_AGENT, concat!("s3surfer/", env!("CARGO_PKG_VERSION")))
            .header(http::header::ACCEPT, accept)
            .body(SdkBody::empty())?;
        Ok(self.client.request(req).await?)
    }
}

fn native_roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    roots
}

impl HttpConnector for TlsHttpClient {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let client = self.client.clone();
        HttpConnectorFuture::new(async move {
            let mut req = request.try_into_http1x().map_err(|e| ConnectorError::user(e.into()))?;
            ensure_content_length(&mut req);
            let resp = client.request(req).await.map_err(|e| {
                if e.is_connect() { ConnectorError::io(e.into()) } else { ConnectorError::other(e.into(), None) }
            })?;
            HttpResponse::try_from(resp.map(SdkBody::from_body_1_x))
                .map_err(|e| ConnectorError::other(e.into(), None))
        })
    }
}

/// hyper omits `Content-Length` when a body is empty, but NetApp ONTAP S3 (and some other
/// S3-compatible servers) reject body-less PUT/POST requests without it with
/// `411 MissingContentLength` (e.g. CopyObject, which is a PUT with no body).
/// Set it explicitly whenever the body length is known and no framing header is present.
fn ensure_content_length(req: &mut http::Request<SdkBody>) {
    use http_body::Body as _;
    use http::{Method, header};
    let headers = req.headers();
    if headers.contains_key(header::CONTENT_LENGTH) || headers.contains_key(header::TRANSFER_ENCODING) {
        return;
    }
    let Some(len) = req.body().size_hint().exact() else { return };
    let needs_header = len > 0 || matches!(*req.method(), Method::PUT | Method::POST | Method::PATCH);
    if needs_header {
        req.headers_mut().insert(header::CONTENT_LENGTH, header::HeaderValue::from(len));
    }
}

impl HttpClient for TlsHttpClient {
    fn http_connector(&self, _: &HttpConnectorSettings, _: &RuntimeComponents) -> SharedHttpConnector {
        SharedHttpConnector::new(self.clone())
    }
}

/// Accepts any server certificate (still verifies the handshake signature).
#[derive(Debug)]
struct NoVerify(Arc<CryptoProvider>);

impl ServerCertVerifier for NoVerify {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
