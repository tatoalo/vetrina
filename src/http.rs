use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use reqwest::header::{CONTENT_TYPE, HeaderMap, RETRY_AFTER};
use reqwest::{RequestBuilder, StatusCode, Url};
use tracing::warn;

use crate::config::HttpConfig;
use crate::secret::Secret;

const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);
const IMAGE_BODY_LIMIT: usize = 64 << 20;
const BODY_LIMIT: usize = 8 << 20;
const REDACTED: &[u8] = b"[redacted]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    pub fn delay(&self, attempt: u32) -> Duration {
        let ceiling = self
            .base_delay
            .saturating_mul(1u32 << attempt.min(16))
            .min(self.max_delay);
        let half = ceiling / 2;
        let jitter_ms = fastrand::u64(0..=u64::try_from(half.as_millis()).unwrap_or(u64::MAX));
        half + Duration::from_millis(jitter_ms)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    Idempotent,
    UnlessSent,
}

#[derive(Debug, Clone)]
pub struct Fetched {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

#[derive(Debug, Clone)]
pub struct Http {
    client: reqwest::Client,
    policy: RetryPolicy,
    timeout: Duration,
    secrets: Arc<[Secret]>,
}

impl Http {
    pub fn new(config: &HttpConfig) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            .tls_backend_preconfigured(tls_config()?)
            .user_agent(format!("vetrina/{}", crate::VERSION))
            .timeout(Duration::from_secs(config.timeout_secs))
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(4)
            .build()?;
        Ok(Self {
            client,
            policy: RetryPolicy {
                retries: config.retries,
                base_delay: Duration::from_millis(500),
                max_delay: Duration::from_secs(10),
            },
            timeout: Duration::from_secs(config.timeout_secs),
            secrets: Arc::new([]),
        })
    }

    pub fn with_secrets<'a>(mut self, secrets: impl IntoIterator<Item = &'a Secret>) -> Self {
        let mut known = self.secrets.to_vec();
        for secret in secrets {
            if !secret.expose().is_empty() && !known.contains(secret) {
                known.push(secret.clone());
            }
        }
        self.secrets = known.into();
        self
    }

    pub fn with_policy(mut self, policy: RetryPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn longest_exchange(&self) -> Duration {
        let waits = self.policy.max_delay.max(MAX_RETRY_AFTER);
        self.timeout
            .saturating_mul(self.policy.retries.saturating_add(1))
            .saturating_add(waits.saturating_mul(self.policy.retries))
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn redact_text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.scrub(Bytes::copy_from_slice(text.as_bytes()))).into_owned()
    }

    pub async fn fetch(&self, request: RequestBuilder) -> reqwest::Result<Fetched> {
        self.fetch_with(request, Retry::Idempotent).await
    }

    pub async fn fetch_with(
        &self,
        request: RequestBuilder,
        retry: Retry,
    ) -> reqwest::Result<Fetched> {
        let request = request.build().map_err(reqwest::Error::without_url)?;
        let mut attempt = 0;
        loop {
            let replay = request.try_clone();
            let url = request.url().clone();
            let outcome = match replay {
                Some(replay) => self.attempt(replay).await,
                None => return self.attempt(request).await,
            };
            let backoff = match &outcome {
                _ if attempt >= self.policy.retries => None,
                Ok(fetched) if retryable_status(fetched.status, retry) => Some((
                    self.policy
                        .delay(attempt)
                        .max(retry_after(&fetched.headers)),
                    fetched.status.to_string(),
                )),
                Err(error) if retryable_error(error, retry) => {
                    Some((self.policy.delay(attempt), error.to_string()))
                }
                _ => None,
            };
            let Some((delay, reason)) = backoff else {
                return outcome;
            };
            attempt += 1;
            warn!(
                url = %redact(&url),
                attempt,
                delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                %reason,
                "retrying request"
            );
            tokio::time::sleep(delay).await;
        }
    }

    async fn attempt(&self, request: reqwest::Request) -> reqwest::Result<Fetched> {
        let url = request.url().clone();
        let mut response = self
            .client
            .execute(request)
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        let headers = response.headers().clone();
        let limit = body_limit(&headers);
        let declared = response.content_length().unwrap_or(0);
        if usize::try_from(declared).map_or(true, |declared| declared > limit) {
            return Ok(oversized(&url, limit));
        }
        let mut body = BytesMut::with_capacity(usize::try_from(declared).unwrap_or(0));
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            if body.len() + chunk.len() > limit {
                return Ok(oversized(&url, limit));
            }
            body.extend_from_slice(&chunk);
        }
        let body = if status.is_success() {
            body.freeze()
        } else {
            self.scrub(body.freeze())
        };
        Ok(Fetched {
            status,
            headers,
            body,
        })
    }

    fn scrub(&self, body: Bytes) -> Bytes {
        let mut body = body;
        for secret in self.secrets.iter() {
            let secret = secret.expose().as_bytes();
            if body.windows(secret.len()).any(|window| window == secret) {
                let mut clean = Vec::with_capacity(body.len());
                let mut rest = &body[..];
                while let Some(at) = rest
                    .windows(secret.len())
                    .position(|window| window == secret)
                {
                    clean.extend_from_slice(&rest[..at]);
                    clean.extend_from_slice(REDACTED);
                    rest = &rest[at + secret.len()..];
                }
                clean.extend_from_slice(rest);
                body = clean.into();
            }
        }
        body
    }
}

fn body_limit(headers: &HeaderMap) -> usize {
    let image = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("image/")
        });
    if image { IMAGE_BODY_LIMIT } else { BODY_LIMIT }
}

fn oversized(url: &Url, limit: usize) -> Fetched {
    let message = format!(
        "vetrina discarded a response larger than {} MiB",
        limit >> 20
    );
    warn!(url = %redact(url), limit_mib = limit >> 20, "{message}");
    Fetched {
        status: StatusCode::INSUFFICIENT_STORAGE,
        headers: HeaderMap::new(),
        body: Bytes::from(message),
    }
}

#[allow(deprecated)]
pub(crate) fn tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(rustls::RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        })
        .with_no_client_auth())
}

pub fn redact(url: &Url) -> String {
    let mut shown = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if let Some(port) = url.port() {
        shown.push_str(&format!(":{port}"));
    }
    shown.push_str(url.path());
    shown
}

fn retryable_status(status: StatusCode, retry: Retry) -> bool {
    match retry {
        Retry::Idempotent => matches!(status.as_u16(), 408 | 429 | 500 | 502 | 503 | 504),
        Retry::UnlessSent => matches!(status.as_u16(), 429 | 503),
    }
}

fn retryable_error(error: &reqwest::Error, retry: Retry) -> bool {
    match retry {
        Retry::Idempotent => !(error.is_builder() || error.is_redirect() || error.is_decode()),
        Retry::UnlessSent => error.is_connect(),
    }
}

fn retry_after(headers: &HeaderMap) -> Duration {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(Duration::ZERO, |secs| {
            Duration::from_secs(secs).min(MAX_RETRY_AFTER)
        })
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};
    use std::sync::Mutex;

    use super::*;
    use crate::report::describe;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("log buffer").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn failed_requests_never_reveal_the_query_string() {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("free port")
            .port();
        let http = Http::new(&HttpConfig::default())
            .expect("http client")
            .with_policy(RetryPolicy {
                retries: 1,
                base_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(1),
            });
        let request = http
            .client()
            .get(format!("http://127.0.0.1:{port}/lists?apikey=SECRET"));
        let error = http
            .fetch(request)
            .await
            .expect_err("nothing listens on the port");
        let logs =
            String::from_utf8(captured.0.lock().expect("log buffer").clone()).expect("utf-8");
        assert!(logs.contains("retrying request"), "{logs}");
        let text = format!("{error} {error:?} {}", describe(&error));
        assert!(!text.contains("SECRET"), "{text}");
        assert!(!logs.contains("SECRET"), "{logs}");
    }

    #[tokio::test]
    async fn bodies_are_capped_and_never_echo_a_secret() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut head = [0u8; 2048];
                    let read = stream.read(&mut head).await.unwrap_or(0);
                    let head = String::from_utf8_lossy(&head[..read]).into_owned();
                    let reply: Vec<u8> = if head.starts_with("GET /secret ") {
                        let body = r#"{"detail":"key s3cr3t-k3y was refused, s3cr3t-k3y"}"#;
                        format!(
                            "HTTP/1.1 401 No\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .into_bytes()
                    } else if head.starts_with("GET /declared ") {
                        b"HTTP/1.1 200 OK\r\ncontent-length: 999999999\r\nconnection: close\r\n\r\n"
                            .to_vec()
                    } else {
                        let mut reply =
                            b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n"
                                .to_vec();
                        reply.resize(reply.len() + BODY_LIMIT + 1, b' ');
                        reply
                    };
                    let _ = stream.write_all(&reply).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        let secret = Secret::new("s3cr3t-k3y");
        let http = Http::new(&HttpConfig::default())
            .expect("http client")
            .with_secrets([&secret]);
        let fetch = |path: &str| http.fetch(http.client().get(format!("{base}{path}")));

        let refused = fetch("/secret").await.expect("refused");
        let text = String::from_utf8_lossy(&refused.body);
        assert_eq!(
            text,
            r#"{"detail":"key [redacted] was refused, [redacted]"}"#
        );
        for path in ["/declared", "/streamed"] {
            let fetched = fetch(path).await.expect("oversized");
            assert_eq!(fetched.status, StatusCode::INSUFFICIENT_STORAGE, "{path}");
        }
    }
}
