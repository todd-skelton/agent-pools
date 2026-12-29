//! The network behind [`Transport`]: every provider request goes through one [`reqwest::Client`].
//!
//! Nothing here logs, and no error text holds a URL, a header value or a body.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use http::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
use http::HeaderValue;
use reqwest::{Client, ClientBuilder, Request, Response, Url};
use rustls::client::{
    ClientHelloAlpnProtocols, ClientHelloCipherSuites, ClientHelloContext, ClientHelloCustomizer,
    ClientHelloExtensionOrder, ClientHelloKeySharePlan, ClientHelloPaddingPlan, ClientHelloPlan,
    ClientHelloSupportedGroups, ClientHelloSupportedVersions,
};
use rustls::{ClientConfig, RootCertStore};

use crate::service::{Transport, TransportError, UpstreamBody, UpstreamRequest, UpstreamResponse};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Connecting may be tried again: nothing of the request was sent.
const CONNECT_ATTEMPTS: u32 = 3;
const CONNECT_PAUSE: Duration = Duration::from_millis(150);

/// Sends provider requests with `reqwest`. Clones share the client's connections.
#[derive(Clone)]
pub struct ReqwestTransport {
    client: Client,
    claude_client: Client,
}

impl ReqwestTransport {
    /// Build `client` from [`ReqwestTransport::client_builder`]. `reqwest` fixes redirects,
    /// retries and the read timeout when a client is built, so they cannot be corrected here: a
    /// client that follows redirects has already sent the credential on when [`Transport::send`]
    /// refuses the answer.
    pub fn new(client: Client) -> ReqwestTransport {
        let claude_client = claude_client_builder()
            .build()
            .unwrap_or_else(|_| client.clone());
        ReqwestTransport {
            client,
            claude_client,
        }
    }

    /// A client as [`Transport`] requires it: no redirects, no retries, no decompression, no
    /// proxy from the environment, and a time limit on connecting only.
    ///
    /// The connection pool may still move a request to a new connection when an idle one turns
    /// out closed before any of the request was written. The provider never sees that one twice.
    pub fn client_builder() -> ClientBuilder {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            // Claude Code's Anthropic transport deliberately negotiates HTTP/1.1. Keeping the
            // pool transport on that protocol avoids presenting a different h2 client profile.
            .http1_only()
            .connect_timeout(CONNECT_TIMEOUT)
    }
}

/// Claude Code's Anthropic transport uses a stable Node/OpenSSL-shaped ClientHello. The profile is
/// limited to Claude requests; Codex keeps reqwest's ordinary Rustls client so its provider-side
/// transport remains independent.
#[derive(Debug)]
struct ClaudeHello;

impl ClientHelloCustomizer for ClaudeHello {
    fn build_client_hello_plan(
        &self,
        _: ClientHelloContext<'_>,
    ) -> Result<Option<ClientHelloPlan>, rustls::Error> {
        let suites = ClientHelloCipherSuites::try_from(vec![
            rustls::CipherSuite::TLS13_AES_128_GCM_SHA256,
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384,
            rustls::CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
            rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
            rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
            rustls::CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
            rustls::CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
            rustls::CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        ])?;
        let order = ClientHelloExtensionOrder::try_from(vec![
            0, 23, 65281, 10, 11, 35, 16, 5, 13, 18, 51, 45, 43, 21,
        ])?;
        let groups = ClientHelloSupportedGroups::try_from(vec![
            rustls::NamedGroup::X25519,
            rustls::NamedGroup::secp256r1,
            rustls::NamedGroup::secp384r1,
        ])?;
        let versions = ClientHelloSupportedVersions::try_from(vec![
            rustls::ProtocolVersion::TLSv1_3,
            rustls::ProtocolVersion::TLSv1_2,
        ])?;
        let alpn = ClientHelloAlpnProtocols::try_from(vec![b"http/1.1".to_vec()])?;
        let key_share = ClientHelloKeySharePlan::try_from(vec![rustls::NamedGroup::X25519])?;
        let padding = ClientHelloPaddingPlan::boringssl(0)?;
        Ok(Some(
            ClientHelloPlan::new()
                .with_cipher_suites(suites)
                .with_extension_order(order)
                .with_supported_groups(groups)
                .with_supported_versions(versions)
                .with_alpn_protocols(alpn)
                .with_key_share_plan(key_share)
                .with_padding(padding),
        ))
    }
}

fn claude_client_builder() -> ClientBuilder {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = rustls::crypto::ring::default_provider();
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .expect("Claude TLS protocol versions are supported")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.client_hello_customizer = Some(Arc::new(ClaudeHello));
    ReqwestTransport::client_builder().use_preconfigured_tls(config)
}

impl Transport for ReqwestTransport {
    type Body = ReqwestBody;

    async fn send(
        &self,
        request: UpstreamRequest,
    ) -> Result<UpstreamResponse<ReqwestBody>, TransportError> {
        let mut url = Url::parse(&request.url)
            .map_err(|error| TransportError(format!("invalid upstream URL: {error}")))?;
        // Never sent, and it would make the comparison below fail.
        url.set_fragment(None);

        let mut outgoing = Request::new(request.method, url.clone());
        *outgoing.headers_mut() = request.headers;
        outgoing
            .headers_mut()
            .insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
        *outgoing.body_mut() = Some(request.body.into());
        // Replaces a total timeout set on the client, which would cut long streams.
        *outgoing.timeout_mut() = Some(Duration::MAX);

        let client = if url.scheme() == "https"
            && (outgoing.headers().contains_key("anthropic-version")
                || outgoing.headers().contains_key("x-api-key"))
        {
            &self.claude_client
        } else {
            &self.client
        };
        let mut attempt = 1;
        let mut response = loop {
            let again = (attempt < CONNECT_ATTEMPTS)
                .then(|| outgoing.try_clone())
                .flatten();
            let error = match client.execute(outgoing).await {
                Ok(response) => break response,
                Err(error) => error,
            };
            match again {
                Some(request) if error.is_connect() => outgoing = request,
                _ => return Err(transport_error(error)),
            }
            attempt += 1;
            tokio::time::sleep(CONNECT_PAUSE).await;
        };
        if *response.url() != url {
            return Err(TransportError("the HTTP client followed a redirect".into()));
        }
        let status = response.status();
        let headers = std::mem::take(response.headers_mut());
        let encoded = headers.get_all(CONTENT_ENCODING).iter().any(|value| {
            !value
                .as_bytes()
                .trim_ascii()
                .eq_ignore_ascii_case(b"identity")
        });
        Ok(UpstreamResponse {
            status,
            headers,
            body: ReqwestBody { response, encoded },
        })
    }
}

/// An answer's body as it arrives. Dropping it cancels the request.
pub struct ReqwestBody {
    response: Response,
    /// The provider encoded the body although it was asked for `identity`.
    encoded: bool,
}

impl UpstreamBody for ReqwestBody {
    async fn chunk(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        // Fails here rather than in `send`, so that the status and headers still count.
        if self.encoded {
            return Err(TransportError(
                "the answer has a content encoding that was not asked for".into(),
            ));
        }
        Ok(self
            .response
            .chunk()
            .await
            .map_err(transport_error)?
            .map(Vec::from))
    }
}

/// The error and its causes; `reqwest` shows only the outermost one. Without the URL, which can
/// hold credentials.
fn transport_error(error: reqwest::Error) -> TransportError {
    let error = error.without_url();
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        message.push_str(&format!(": {error}"));
        cause = error.source();
    }
    TransportError(message)
}
