//! LLM configuration from CLI flags and environment variables.
//!
//! The LLM runs only when a provider is set. Credentials are [`Secret`]s and
//! never appear in `Debug`, `Display` or error text.

use std::fmt;

use super::LlmError;

/// A credential. `Debug` and `Display` print `[REDACTED]`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The raw value, for the HTTP request only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Wire protocol of the LLM API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// OpenAI Chat Completions.
    OpenAi,
    /// OpenAI Responses API.
    OpenAiResponses,
    /// Anthropic Messages API.
    Anthropic,
    /// Google Gemini `generateContent`.
    Gemini,
}

impl ProviderKind {
    fn parse(s: &str) -> Result<Self, LlmError> {
        Ok(match s.trim() {
            "openai" => Self::OpenAi,
            "openai-responses" => Self::OpenAiResponses,
            "anthropic" => Self::Anthropic,
            "gemini" => Self::Gemini,
            _ => {
                return Err(LlmError::config(
                    "unknown LLM provider: expected openai, openai-responses, anthropic or gemini",
                ));
            }
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::OpenAiResponses => "openai-responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
        }
    }

    fn default_base(self) -> &'static str {
        match self {
            Self::OpenAi | Self::OpenAiResponses => "https://api.openai.com/v1",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }

    fn key_env(self) -> &'static str {
        match self {
            Self::OpenAi | Self::OpenAiResponses => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
        }
    }
}

/// How the API key is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMode {
    /// The provider's usual header. Anthropic behind a custom endpoint uses Bearer.
    Auto,
    Bearer,
    XApiKey,
    GoogApiKey,
}

impl AuthMode {
    fn parse(s: &str) -> Result<Self, LlmError> {
        Ok(match s.trim() {
            "auto" => Self::Auto,
            "bearer" => Self::Bearer,
            "x-api-key" => Self::XApiKey,
            "goog-api-key" => Self::GoogApiKey,
            _ => {
                return Err(LlmError::config(
                    "unknown LLM auth: expected auto, bearer, x-api-key or goog-api-key",
                ));
            }
        })
    }
}

/// One HTTP header. Values may hold credentials, so they are secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: Secret,
}

/// Raw LLM settings from CLI flags. Unset flags fall back to environment variables.
#[derive(Debug, Clone, Default)]
pub struct LlmOptions {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub endpoint: Option<String>,
    pub api_key: Option<Secret>,
    pub auth: Option<String>,
    /// `Name: Value` pairs.
    pub headers: Vec<Secret>,
    pub allow_insecure_http: bool,
}

/// Validated LLM settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmConfig {
    pub provider: ProviderKind,
    pub model: String,
    /// Base URL without trailing `/`.
    pub base_url: String,
    /// Authentication headers and custom headers, in send order.
    pub headers: Vec<Header>,
}

impl LlmConfig {
    /// Build the config. `env` reads environment variables. Returns `None`
    /// when no provider is set, so the LLM is off.
    pub fn from_options(
        opts: LlmOptions,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>, LlmError> {
        let pick = |flag: Option<String>, var: &str| {
            flag.or_else(|| env(var))
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let Some(provider) = pick(opts.provider, "BCR_LLM_PROVIDER") else {
            return Ok(None);
        };
        let provider = ProviderKind::parse(&provider)?;
        let model = pick(opts.model, "BCR_LLM_MODEL").ok_or_else(|| {
            LlmError::config("--llm-model (or BCR_LLM_MODEL) is required with an LLM provider")
        })?;
        validate_model(provider, &model)?;
        let endpoint = pick(opts.endpoint, "BCR_LLM_ENDPOINT");
        let custom_endpoint = endpoint.is_some();
        let base_url = match endpoint {
            Some(url) => validate_endpoint(&url, opts.allow_insecure_http)?,
            None => provider.default_base().to_string(),
        };
        let auth = match pick(opts.auth, "BCR_LLM_AUTH") {
            Some(a) => AuthMode::parse(&a)?,
            None => AuthMode::Auto,
        };
        // A custom endpoint gets only keys meant for it, never the native
        // provider key, so that key cannot leak to a gateway by accident.
        let native_key = || {
            if custom_endpoint {
                None
            } else {
                pick(None, provider.key_env()).map(Secret::new)
            }
        };
        let api_key = opts
            .api_key
            .filter(|k| !k.expose().trim().is_empty())
            .or_else(|| pick(None, "BCR_LLM_API_KEY").map(Secret::new))
            .or_else(native_key);
        let custom = opts
            .headers
            .iter()
            .map(parse_header)
            .collect::<Result<Vec<_>, _>>()?;
        if api_key.is_none() && !custom_endpoint {
            return Err(LlmError::config(format!(
                "no LLM API key: set --llm-api-key, BCR_LLM_API_KEY or {}",
                provider.key_env()
            )));
        }
        let mut headers = auth_headers(provider, auth, custom_endpoint, api_key)?;
        headers.extend(custom);
        Ok(Some(Self {
            provider,
            model,
            base_url,
            headers,
        }))
    }
}

/// Model names go into JSON bodies and, for Gemini, into the URL path.
fn validate_model(provider: ProviderKind, model: &str) -> Result<(), LlmError> {
    let path_safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
    let ok = match provider {
        ProviderKind::Gemini => model.chars().all(path_safe),
        _ => !model.chars().any(char::is_control),
    };
    if ok {
        Ok(())
    } else {
        Err(LlmError::config(format!(
            "invalid LLM model name `{}`",
            model.escape_debug()
        )))
    }
}

/// Headers that carry the API key, plus `anthropic-version` for Anthropic.
fn auth_headers(
    provider: ProviderKind,
    auth: AuthMode,
    custom_endpoint: bool,
    key: Option<Secret>,
) -> Result<Vec<Header>, LlmError> {
    let mut out = Vec::new();
    if provider == ProviderKind::Anthropic {
        out.push(Header {
            name: "anthropic-version".into(),
            value: Secret::new("2023-06-01"),
        });
    }
    let Some(key) = key else {
        return Ok(out);
    };
    if key.expose().contains(['\r', '\n', '\0']) {
        return Err(LlmError::config("LLM API key contains a line break"));
    }
    let mode = match (auth, provider) {
        (AuthMode::Auto, ProviderKind::OpenAi | ProviderKind::OpenAiResponses) => AuthMode::Bearer,
        (AuthMode::Auto, ProviderKind::Anthropic) if custom_endpoint => AuthMode::Bearer,
        (AuthMode::Auto, ProviderKind::Anthropic) => AuthMode::XApiKey,
        (AuthMode::Auto, ProviderKind::Gemini) => AuthMode::GoogApiKey,
        (mode, _) => mode,
    };
    let (name, value) = match mode {
        AuthMode::Bearer | AuthMode::Auto => (
            "authorization",
            Secret::new(format!("Bearer {}", key.expose())),
        ),
        AuthMode::XApiKey => ("x-api-key", key),
        AuthMode::GoogApiKey => ("x-goog-api-key", key),
    };
    out.push(Header {
        name: name.into(),
        value,
    });
    Ok(out)
}

/// `Name: Value`. The name must be an HTTP token; no CR, LF or NUL anywhere.
fn parse_header(raw: &Secret) -> Result<Header, LlmError> {
    let raw = raw.expose();
    if raw.contains(['\r', '\n', '\0']) {
        return Err(LlmError::config(
            "--llm-header must not contain line breaks",
        ));
    }
    let Some((name, value)) = raw.split_once(':') else {
        return Err(LlmError::config(
            "--llm-header must look like `Name: Value`",
        ));
    };
    let name = name.trim();
    let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
    if name.is_empty() || !name.chars().all(token) {
        return Err(LlmError::config(format!(
            "invalid --llm-header name `{}`",
            name.escape_debug()
        )));
    }
    Ok(Header {
        name: name.to_ascii_lowercase(),
        value: Secret::new(value.trim()),
    })
}

/// Allow `https://`, and `http://` only for loopback hosts or when insecure
/// HTTP is allowed. No credentials, query or fragment in the URL.
fn validate_endpoint(url: &str, allow_insecure_http: bool) -> Result<String, LlmError> {
    let bad = |why: &str| LlmError::config(format!("invalid --llm-endpoint: {why}"));
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(bad("contains spaces or control characters"));
    }
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(bad("must start with https:// (or http:// for loopback)"));
    };
    if rest.contains(['?', '#']) {
        return Err(bad("must not have a query or fragment"));
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.contains('@') {
        return Err(bad("must not contain credentials"));
    }
    let uri: ureq::http::Uri = url.parse().map_err(|_| bad("not a valid URL"))?;
    let (Some(authority), Some(host)) = (uri.authority(), uri.host()) else {
        return Err(bad("missing host"));
    };
    if host.is_empty() || host == "[]" {
        return Err(bad("missing host"));
    }
    let port = &authority.as_str()[host.len()..];
    if !port.is_empty() {
        let valid = port
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .is_some_and(|p| p >= 1);
        if !valid {
            return Err(bad("port must be a number from 1 to 65535"));
        }
    }
    let host = host.to_ascii_lowercase();
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]");
    if !https && !loopback && !allow_insecure_http {
        return Err(bad(
            "http:// is allowed only for 127.0.0.1, localhost or [::1] (or pass --llm-allow-insecure-http)",
        ));
    }
    Ok(url.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn opts(provider: &str) -> LlmOptions {
        LlmOptions {
            provider: Some(provider.into()),
            model: Some("m-1".into()),
            api_key: Some(Secret::new("sk-secret")),
            ..LlmOptions::default()
        }
    }

    fn header<'a>(c: &'a LlmConfig, name: &str) -> Option<&'a str> {
        c.headers
            .iter()
            .find(|h| h.name == name)
            .map(|h| h.value.expose())
    }

    #[test]
    fn off_without_provider() {
        assert_eq!(
            LlmConfig::from_options(LlmOptions::default(), no_env).unwrap(),
            None
        );
    }

    #[test]
    fn secrets_are_redacted() {
        let s = Secret::new("sk-secret");
        assert_eq!(format!("{s:?} {s}"), "[REDACTED] [REDACTED]");
        let c = LlmConfig::from_options(opts("openai"), no_env)
            .unwrap()
            .unwrap();
        let debug = format!("{c:?}");
        assert!(!debug.contains("sk-secret"), "{debug}");
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn auth_headers_per_provider() {
        let c = LlmConfig::from_options(opts("openai"), no_env)
            .unwrap()
            .unwrap();
        assert_eq!(header(&c, "authorization"), Some("Bearer sk-secret"));
        assert_eq!(c.base_url, "https://api.openai.com/v1");

        let c = LlmConfig::from_options(opts("anthropic"), no_env)
            .unwrap()
            .unwrap();
        assert_eq!(header(&c, "x-api-key"), Some("sk-secret"));
        assert_eq!(header(&c, "anthropic-version"), Some("2023-06-01"));
        assert_eq!(header(&c, "authorization"), None);

        // A custom gateway takes Bearer auth for Anthropic.
        let mut o = opts("anthropic");
        o.endpoint = Some("https://api.genai.thelegogroup.com/anthropic/".into());
        let c = LlmConfig::from_options(o, no_env).unwrap().unwrap();
        assert_eq!(header(&c, "authorization"), Some("Bearer sk-secret"));
        assert_eq!(header(&c, "x-api-key"), None);
        assert_eq!(c.base_url, "https://api.genai.thelegogroup.com/anthropic");

        let c = LlmConfig::from_options(opts("gemini"), no_env)
            .unwrap()
            .unwrap();
        assert_eq!(header(&c, "x-goog-api-key"), Some("sk-secret"));
        let mut o = opts("gemini");
        o.auth = Some("bearer".into());
        let c = LlmConfig::from_options(o, no_env).unwrap().unwrap();
        assert_eq!(header(&c, "authorization"), Some("Bearer sk-secret"));
    }

    #[test]
    fn env_fallbacks() {
        let env = |k: &str| match k {
            "BCR_LLM_PROVIDER" => Some("anthropic".to_string()),
            "BCR_LLM_MODEL" => Some("claude-x".to_string()),
            "ANTHROPIC_API_KEY" => Some("from-env".to_string()),
            _ => None,
        };
        let c = LlmConfig::from_options(LlmOptions::default(), env)
            .unwrap()
            .unwrap();
        assert_eq!(c.provider, ProviderKind::Anthropic);
        assert_eq!(c.model, "claude-x");
        assert_eq!(header(&c, "x-api-key"), Some("from-env"));
        // BCR_LLM_API_KEY wins over the provider variable.
        let env2 = |k: &str| match k {
            "BCR_LLM_API_KEY" => Some("bcr".to_string()),
            other => env(other),
        };
        let c = LlmConfig::from_options(LlmOptions::default(), env2)
            .unwrap()
            .unwrap();
        assert_eq!(header(&c, "x-api-key"), Some("bcr"));
    }

    #[test]
    fn config_errors() {
        let err = |o: LlmOptions| LlmConfig::from_options(o, no_env).unwrap_err().to_string();
        let mut o = opts("openai");
        o.model = None;
        assert!(err(o).contains("--llm-model"));
        assert!(err(opts("mistral")).contains("unknown LLM provider: expected openai"));
        let mut o = opts("openai");
        o.api_key = None;
        assert!(err(o).contains("OPENAI_API_KEY"));
        let mut o = opts("gemini");
        o.model = Some("../evil".into());
        assert!(err(o).contains("invalid LLM model name"));
        let mut o = opts("openai");
        o.auth = Some("basic".into());
        assert!(err(o).contains("unknown LLM auth"));
    }

    #[test]
    fn invalid_provider_and_auth_are_not_echoed() {
        let mut o = opts("\u{1b}[31mopenai\u{7}");
        let e = LlmConfig::from_options(o.clone(), no_env)
            .unwrap_err()
            .to_string();
        assert_eq!(
            e,
            "unknown LLM provider: expected openai, openai-responses, anthropic or gemini"
        );
        o.provider = Some("openai".into());
        o.auth = Some("bearer\u{1b}]0;x\u{7}".into());
        let e = LlmConfig::from_options(o, no_env).unwrap_err().to_string();
        assert_eq!(
            e,
            "unknown LLM auth: expected auto, bearer, x-api-key or goog-api-key"
        );
        assert!(!e.chars().any(char::is_control));
    }

    #[test]
    fn headers_reject_crlf_and_bad_names() {
        for (raw, msg) in [
            ("X-Ok: a\r\nInjected: b", "line breaks"),
            ("X-Ok: a\nb", "line breaks"),
            ("Bad Name: v", "invalid --llm-header name"),
            ("novalue", "Name: Value"),
        ] {
            let mut o = opts("openai");
            o.headers = vec![Secret::new(raw)];
            let e = LlmConfig::from_options(o, no_env).unwrap_err().to_string();
            assert!(e.contains(msg), "{raw:?}: {e}");
            assert!(!e.contains("sk-secret"));
        }
        let mut o = opts("openai");
        o.headers = vec![Secret::new("X-Team: platform")];
        let c = LlmConfig::from_options(o, no_env).unwrap().unwrap();
        assert_eq!(header(&c, "x-team"), Some("platform"));
        let mut o = opts("openai");
        o.api_key = Some(Secret::new("a\r\nb"));
        assert!(LlmConfig::from_options(o, no_env).is_err());
    }

    #[test]
    fn endpoint_scheme_rules() {
        for ok in [
            "https://gw.example.com/openai/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost/v1",
            "http://[::1]:9/v1",
        ] {
            assert!(validate_endpoint(ok, false).is_ok(), "{ok}");
        }
        for bad in [
            "http://gw.example.com/v1",
            "http://127.0.0.1.evil.com/v1",
            "http://localhost.evil.com/",
            "ftp://x",
            "https://user:pw@gw.example.com",
            "https://gw.example.com/v1?key=x",
            "https://gw.example.com/ v1",
            "https:///v1",
        ] {
            assert!(validate_endpoint(bad, false).is_err(), "{bad}");
        }
        assert!(validate_endpoint("http://gw.example.com/v1", true).is_ok());
        for bad in [
            "http://localhost:not-a-port/v1",
            "http://127.0.0.1:0/v1",
            "http://127.0.0.1:70000/v1",
            "https://gw.example.com:/v1",
            "https://gw.exa mple.com/v1",
        ] {
            assert!(validate_endpoint(bad, false).is_err(), "{bad}");
        }
        assert!(validate_endpoint("https://gw.example.com:8443/v1", false).is_ok());
    }

    #[test]
    fn custom_endpoint_never_gets_native_provider_keys() {
        let env = |k: &str| match k {
            "OPENAI_API_KEY" => Some("native-openai".to_string()),
            "ANTHROPIC_API_KEY" => Some("native-anthropic".to_string()),
            _ => None,
        };
        for provider in ["openai", "anthropic"] {
            let o = LlmOptions {
                provider: Some(provider.into()),
                model: Some("m".into()),
                endpoint: Some("https://gw.example.com/x".into()),
                ..LlmOptions::default()
            };
            let c = LlmConfig::from_options(o, env).unwrap().unwrap();
            let debug: Vec<&str> = c.headers.iter().map(|h| h.value.expose()).collect();
            assert!(
                debug.iter().all(|v| !v.contains("native")),
                "{provider}: {debug:?}"
            );
        }
        // BCR_LLM_API_KEY is meant for any endpoint.
        let env2 = |k: &str| match k {
            "BCR_LLM_API_KEY" => Some("bcr".to_string()),
            other => env(other),
        };
        let o = LlmOptions {
            provider: Some("openai".into()),
            model: Some("m".into()),
            endpoint: Some("https://gw.example.com/x".into()),
            ..LlmOptions::default()
        };
        let c = LlmConfig::from_options(o, env2).unwrap().unwrap();
        assert_eq!(header(&c, "authorization"), Some("Bearer bcr"));
        // Without a custom endpoint the native key is still the fallback.
        let c = LlmConfig::from_options(opts_without_key("openai"), env)
            .unwrap()
            .unwrap();
        assert_eq!(header(&c, "authorization"), Some("Bearer native-openai"));
    }

    fn opts_without_key(provider: &str) -> LlmOptions {
        LlmOptions {
            api_key: None,
            ..opts(provider)
        }
    }
}
