use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{RequestBuilder, StatusCode, Url};
use tracing::warn;

use crate::config::HttpConfig;

const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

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
        })
    }

    pub fn with_policy(mut self, policy: RetryPolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub fn policy(&self) -> RetryPolicy {
        self.policy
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
        let response = self
            .client
            .execute(request)
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(reqwest::Error::without_url)?;
        Ok(Fetched {
            status,
            headers,
            body,
        })
    }
}

#[allow(deprecated)]
fn tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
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
}
