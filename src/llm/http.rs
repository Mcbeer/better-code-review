//! Blocking JSON-over-HTTP client with timeouts, a body size cap and no
//! redirects.
//!
//! Error text holds only the status code, the URL (validated at config time,
//! without credentials or query) and a fixed category. It never holds the
//! response body or transport error text, which could echo credentials,
//! model output or terminal escapes.

use std::time::Duration;

use serde_json::Value;

use super::LlmError;
use super::config::Header;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
/// Largest response body read.
pub const MAX_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

pub struct HttpClient {
    agent: ureq::Agent,
}

impl Default for HttpClient {
    fn default() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .timeout_global(Some(TOTAL_TIMEOUT))
            .http_status_as_error(false)
            .max_redirects(0)
            .build();
        Self {
            agent: config.into(),
        }
    }
}

impl HttpClient {
    /// POST a JSON body and parse a JSON response. Non-2xx statuses are errors.
    /// Errors name only the origin of `url`: a gateway path may hold a token.
    pub fn post_json(
        &self,
        url: &str,
        headers: &[Header],
        body: &Value,
    ) -> Result<Value, LlmError> {
        let at = origin(url);
        let mut request = self
            .agent
            .post(url)
            .header("content-type", "application/json")
            .header("accept", "application/json");
        for h in headers {
            request = request.header(h.name.as_str(), h.value.expose());
        }
        let mut response = request.send(body.to_string()).map_err(|e| {
            LlmError::http(format!(
                "request to {at} failed ({})",
                transport_category(&e)
            ))
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(LlmError::http(format!(
                "HTTP {status} from {at} ({})",
                status_category(status)
            )));
        }
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_string()
            .map_err(|e| {
                LlmError::http(format!(
                    "reading response from {at} failed ({})",
                    transport_category(&e)
                ))
            })?;
        serde_json::from_str(&text)
            .map_err(|_| LlmError::http(format!("response from {at} was not valid JSON")))
    }
}

/// `scheme://host[:port]` of a URL, without path, or a fixed placeholder.
pub fn origin(url: &str) -> String {
    let uri: Option<ureq::http::Uri> = url.parse().ok();
    // Host and port only: the authority could hold `user:password@`.
    match uri
        .as_ref()
        .and_then(|u| Some((u.scheme_str()?, u.host()?, u.port_u16())))
    {
        Some((scheme, host, Some(port))) => format!("{scheme}://{host}:{port}"),
        Some((scheme, host, None)) => format!("{scheme}://{host}"),
        None => "the LLM endpoint".to_string(),
    }
}

/// A fixed description of an HTTP status.
fn status_category(status: u16) -> &'static str {
    match status {
        400 => "bad request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not found",
        408 | 504 => "timeout",
        413 => "request too large",
        429 => "rate limited",
        300..=399 => "redirect not followed",
        500..=599 => "server error",
        _ => "unexpected status",
    }
}

/// A fixed description of a transport error.
fn transport_category(e: &ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "timed out",
        ureq::Error::HostNotFound => "host not found",
        ureq::Error::ConnectionFailed => "connection failed",
        ureq::Error::BodyExceedsLimit(_) => "response larger than 2 MiB",
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => "TLS error",
        ureq::Error::Io(_) => "I/O error",
        ureq::Error::BadUri(_) | ureq::Error::Http(_) => "invalid request",
        _ => "transport error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_has_no_path() {
        assert_eq!(
            origin("https://gw.example.com:8443/secret-path-token/v1/chat"),
            "https://gw.example.com:8443"
        );
        assert_eq!(origin("http://[::1]/x"), "http://[::1]");
        assert_eq!(
            origin("https://user:secret@gw.example:8443/secret/v1"),
            "https://gw.example:8443"
        );
        assert_eq!(origin("https://token@gw.example/v1"), "https://gw.example");
        assert_eq!(origin("not a url"), "the LLM endpoint");
    }

    #[test]
    fn categories_are_fixed_text() {
        assert_eq!(status_category(401), "unauthorized");
        assert_eq!(status_category(503), "server error");
        assert_eq!(status_category(302), "redirect not followed");
        assert_eq!(status_category(418), "unexpected status");
        assert_eq!(
            transport_category(&ureq::Error::BodyExceedsLimit(1)),
            "response larger than 2 MiB"
        );
    }
}
