//! Provider tests against a local mock HTTP server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread::{self, JoinHandle};

use serde_json::Value;

use super::config::{LlmOptions, Secret};
use super::*;
use crate::diff::parse;
use crate::score::Scorer;

const ANSWER: &str = r#"{"overview": "Changes a.", "changes": [{"area": "core", "summary": "b() now runs", "files": ["src/a.rs"], "lines": ["src/a.rs:L1"]}], "review_focus": ["check b"]}"#;

/// One received request.
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Value,
}

impl Captured {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Serve one request with `status` and `body`. Returns the base URL and
/// the captured request.
fn serve(status: u16, body: String) -> (String, JoinHandle<Captured>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request_line = String::new();
        reader.read_line(&mut request_line).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            let (n, v) = line.split_once(':').unwrap();
            headers.push((n.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
        let len: usize = headers
            .iter()
            .find(|(n, _)| n == "content-length")
            .map(|(_, v)| v.parse().unwrap())
            .expect("content-length");
        let mut raw = vec![0; len];
        reader.read_exact(&mut raw).unwrap();
        let mut stream = stream;
        let _ = write!(
            stream,
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        Captured {
            request_line: request_line.trim_end().to_string(),
            headers,
            body: serde_json::from_slice(&raw).unwrap(),
        }
    });
    (base, handle)
}

fn report() -> Report {
    let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1 +1 @@\n-a()\n+b()\n";
    Scorer::new(vec![]).score(&parse(diff).unwrap())
}

/// Summarize without a repository.
fn summarize(report: &Report, config: &LlmConfig) -> Result<LlmSummary, LlmError> {
    super::summarize(report, config, None)
}

fn config(provider: &str, endpoint: &str, auth: Option<&str>) -> LlmConfig {
    let opts = LlmOptions {
        provider: Some(provider.into()),
        model: Some("model-1".into()),
        endpoint: Some(endpoint.into()),
        api_key: Some(Secret::new("sk-test-secret")),
        auth: auth.map(str::to_string),
        headers: vec![Secret::new("X-Team: review")],
        allow_insecure_http: false,
    };
    LlmConfig::from_options(opts, |_| None).unwrap().unwrap()
}

fn check_summary(s: &LlmSummary, provider: &str) {
    assert_eq!(s.provider, provider);
    assert_eq!(s.model, "model-1");
    assert_eq!(s.overview, "Changes a.");
    assert_eq!(s.changes[0].files, vec!["src/a.rs"]);
    assert_eq!(s.review_focus, vec!["check b"]);
}

#[test]
fn openai_chat_completions() {
    let response =
        serde_json::json!({"choices": [{"message": {"role": "assistant", "content": ANSWER}}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("openai", &format!("{base}/openai/v1"), None);
    let s = summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(
        req.request_line,
        "POST /openai/v1/chat/completions HTTP/1.1"
    );
    assert_eq!(req.header("authorization"), Some("Bearer sk-test-secret"));
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.header("x-team"), Some("review"));
    assert_eq!(req.body["model"], "model-1");
    assert!(req.body.get("temperature").is_none(), "{}", req.body);
    assert_eq!(req.body["messages"][0]["role"], "system");
    assert_eq!(req.body["messages"][0]["content"], prompt::SYSTEM_PROMPT);
    assert_eq!(req.body["messages"][1]["role"], "user");
    assert!(
        req.body["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Change risk report")
    );
    check_summary(&s, "openai");
}

#[test]
fn openai_responses() {
    let response = serde_json::json!({"output": [{"type": "message", "content": [{"type": "output_text", "text": format!("```json\n{ANSWER}\n```")}]}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("openai-responses", &format!("{base}/v1/"), None);
    let s = summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(req.request_line, "POST /v1/responses HTTP/1.1");
    assert_eq!(req.header("authorization"), Some("Bearer sk-test-secret"));
    assert_eq!(req.body["model"], "model-1");
    assert_eq!(req.body["instructions"], prompt::SYSTEM_PROMPT);
    assert!(req.body["input"].as_str().unwrap().contains("- Files: 1."));
    check_summary(&s, "openai-responses");
}

#[test]
fn anthropic_custom_gateway_uses_bearer() {
    let response = serde_json::json!({"content": [{"type": "text", "text": ANSWER}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("anthropic", &format!("{base}/anthropic"), None);
    let s = summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(req.request_line, "POST /anthropic/v1/messages HTTP/1.1");
    assert_eq!(req.header("authorization"), Some("Bearer sk-test-secret"));
    assert_eq!(req.header("x-api-key"), None);
    assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(req.body["model"], "model-1");
    assert_eq!(req.body["max_tokens"], 4096);
    assert_eq!(req.body["system"], prompt::SYSTEM_PROMPT);
    assert_eq!(req.body["messages"][0]["role"], "user");
    check_summary(&s, "anthropic");
}

#[test]
fn anthropic_x_api_key_when_asked() {
    let response = serde_json::json!({"content": [{"type": "text", "text": ANSWER}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("anthropic", &format!("{base}/v1"), Some("x-api-key"));
    summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(req.request_line, "POST /v1/messages HTTP/1.1");
    assert_eq!(req.header("x-api-key"), Some("sk-test-secret"));
    assert_eq!(req.header("authorization"), None);
}

#[test]
fn gemini_generate_content() {
    let response = serde_json::json!({"candidates": [{"content": {"parts": [{"text": ANSWER}]}}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("gemini", &base, None);
    let s = summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(
        req.request_line,
        "POST /v1beta/models/model-1:generateContent HTTP/1.1"
    );
    assert_eq!(req.header("x-goog-api-key"), Some("sk-test-secret"));
    assert_eq!(req.header("authorization"), None);
    assert_eq!(
        req.body["systemInstruction"]["parts"][0]["text"],
        prompt::SYSTEM_PROMPT
    );
    assert_eq!(req.body["contents"][0]["role"], "user");
    assert_eq!(req.body["generationConfig"]["temperature"], 0);
    assert_eq!(req.body["generationConfig"]["maxOutputTokens"], 4096);
    check_summary(&s, "gemini");
}

#[test]
fn http_errors_never_show_the_key() {
    let (base, server) = serve(401, "{\"error\": \"bad key sk-test-secret\"}".into());
    let cfg = config("openai", &base, None);
    let e = summarize(&report(), &cfg).unwrap_err().to_string();
    server.join().unwrap();
    assert!(e.starts_with("HTTP 401 from http://127.0.0.1:"), "{e}");
    assert!(e.ends_with("(unauthorized)"), "{e}");
    assert!(!e.contains("/chat/completions"), "{e}");
    assert!(
        !e.contains("sk-test-secret") && !e.contains("bad key"),
        "{e}"
    );
}

#[test]
fn errors_never_show_the_endpoint_path() {
    let token = "secret-path-token";
    let run = |status: u16, body: String| {
        let (base, server) = serve(status, body);
        let cfg = config("openai", &format!("{base}/{token}/v1"), None);
        let e = summarize(&report(), &cfg).unwrap_err().to_string();
        server.join().unwrap();
        e
    };
    let http = run(500, "{}".into());
    let not_json = run(200, "<html>".into());
    let empty = run(200, serde_json::json!({"choices": []}).to_string());
    // Transport error: nothing listens on the port after the listener closes.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = config(
        "openai",
        &format!("http://127.0.0.1:{port}/{token}/v1"),
        None,
    );
    let transport = summarize(&report(), &cfg).unwrap_err().to_string();
    for (what, e) in [
        ("http", &http),
        ("not json", &not_json),
        ("empty", &empty),
        ("transport", &transport),
    ] {
        assert!(e.contains("http://127.0.0.1:"), "{what}: {e}");
        assert!(!e.contains(token) && !e.contains("/v1"), "{what}: {e}");
    }
    assert!(
        empty.starts_with("no answer text in response from"),
        "{empty}"
    );
}

/// Error text never holds response text: not short keys, not keys split
/// across a truncation boundary, not terminal escapes.
#[test]
fn errors_never_echo_response_text() {
    let short = "k9";
    let long_key = "sk-boundary-secret-0123456789";
    let bodies = [
        (500, format!("{{\"error\": \"key {short} rejected\"}}")),
        (400, format!("{}{long_key}", "x".repeat(290))),
        (403, "\u{1b}[2J\u{1b}]0;pwned\u{7}evil text".to_string()),
        (200, format!("not json {long_key} \u{1b}[31m")),
    ];
    for (status, body) in bodies {
        let (base, server) = serve(status, body.clone());
        let opts = LlmOptions {
            provider: Some("openai".into()),
            model: Some("model-1".into()),
            endpoint: Some(base),
            api_key: Some(Secret::new(short)),
            ..LlmOptions::default()
        };
        let cfg = LlmConfig::from_options(opts, |_| None).unwrap().unwrap();
        let e = summarize(&report(), &cfg).unwrap_err().to_string();
        server.join().unwrap();
        for leak in [
            short,
            "sk-boundary",
            "secret",
            "evil",
            "not json",
            "rejected",
        ] {
            assert!(!e.contains(leak), "{leak} leaked: {e:?}");
        }
        assert!(!e.chars().any(char::is_control), "control char: {e:?}");
    }
}

#[test]
fn response_body_is_capped() {
    let huge = format!("{{\"x\": \"{}\"}}", "a".repeat(3 * 1024 * 1024));
    let (base, server) = serve(200, huge);
    let cfg = config("openai", &base, None);
    let e = summarize(&report(), &cfg).unwrap_err().to_string();
    server.join().unwrap();
    assert!(e.contains("reading response"), "{e}");
}

#[test]
fn malformed_answer_is_a_clean_error() {
    let response = serde_json::json!({"choices": [{"message": {"content": "Sure! Here is a summary \u{1b}[31m sk-test-secret"}}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("openai", &base, None);
    let e = summarize(&report(), &cfg).unwrap_err().to_string();
    server.join().unwrap();
    assert!(e.starts_with("LLM answer is not the expected JSON"), "{e}");
    assert!(
        !e.contains("Sure") && !e.contains("sk-test") && !e.contains('\u{1b}'),
        "{e}"
    );
}

#[test]
fn responses_falls_back_from_empty_output_text_and_does_not_store() {
    let response = serde_json::json!({"output_text": "", "output": [{"type": "message", "content": [{"type": "output_text", "text": ANSWER}]}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("openai-responses", &base, None);
    let s = summarize(&report(), &cfg).unwrap();
    let req = server.join().unwrap();
    assert_eq!(req.body["store"], false);
    check_summary(&s, "openai-responses");
}

#[test]
fn gemini_skips_thought_parts() {
    let response = serde_json::json!({"candidates": [{"content": {"parts": [
        {"text": "I should list the changes {not json", "thought": true},
        {"text": ANSWER}
    ]}}]});
    let (base, server) = serve(200, response.to_string());
    let cfg = config("gemini", &base, None);
    let s = summarize(&report(), &cfg).unwrap();
    server.join().unwrap();
    check_summary(&s, "gemini");
}

#[test]
fn anthropic_skips_thinking_blocks() {
    let response = serde_json::json!({
        "stop_reason": "end_turn",
        "content": [
            {"type": "thinking", "thinking": "Analyzing the diff {not json"},
            {"type": "text", "text": ANSWER}
        ]
    });
    let (base, server) = serve(200, response.to_string());
    let cfg = config("anthropic", &format!("{base}/anthropic"), None);
    let s = summarize(&report(), &cfg).unwrap();
    server.join().unwrap();
    check_summary(&s, "anthropic");
}

#[test]
fn anthropic_thinking_only_max_tokens_reports_truncation_without_leaks() {
    let token = "secret-path-token";
    let response = serde_json::json!({
        "stop_reason": "max_tokens",
        "content": [
            {"type": "thinking", "thinking": "private reasoning sk-test-secret \u{1b}[31m"}
        ]
    });
    let (base, server) = serve(200, response.to_string());
    let cfg = config("anthropic", &format!("{base}/{token}/anthropic"), None);
    let e = summarize(&report(), &cfg).unwrap_err().to_string();
    server.join().unwrap();
    assert!(e.starts_with("response from http://127.0.0.1:"), "{e}");
    assert!(
        e.ends_with("was truncated at max_tokens before emitting answer text"),
        "{e}"
    );
    for leak in [token, "/anthropic", "private reasoning", "sk-test-secret"] {
        assert!(!e.contains(leak), "{leak} leaked: {e:?}");
    }
    assert!(!e.chars().any(char::is_control), "control char: {e:?}");
}

#[test]
fn provider_truncation_stop_reasons_return_clear_error() {
    let cases = [
        (
            "openai",
            serde_json::json!({"choices": [{"finish_reason": "length", "message": {"role": "assistant", "content": ""}}]}),
            "was truncated at max_tokens before emitting answer text",
        ),
        (
            "openai-responses",
            serde_json::json!({"status": "incomplete", "output": []}),
            "was truncated at max_tokens before emitting answer text",
        ),
        (
            "gemini",
            serde_json::json!({"candidates": [{"finishReason": "MAX_TOKENS", "content": {"parts": [{"text": "reasoning", "thought": true}]}}]}),
            "was truncated at max_tokens before emitting answer text",
        ),
        (
            "anthropic",
            serde_json::json!({"stop_reason": "max_tokens", "content": [{"type": "text", "text": "{\"overview\": \"cut"}]}),
            "was truncated at max_tokens",
        ),
    ];
    for (provider, body, suffix) in cases {
        let (base, server) = serve(200, body.to_string());
        let cfg = config(provider, &format!("{base}/secret-path"), None);
        let e = summarize(&report(), &cfg).unwrap_err().to_string();
        server.join().unwrap();
        assert!(
            e.starts_with("response from http://127.0.0.1:"),
            "{provider}: {e}"
        );
        assert!(e.ends_with(suffix), "{provider}: {e}");
        assert!(
            !e.contains("secret-path") && !e.contains("reasoning") && !e.contains("cut"),
            "{provider}: {e}"
        );
    }
}
