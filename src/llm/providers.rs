//! LLM wire adapters behind one [`LlmProvider`] trait.

use serde_json::{Value, json};

use super::LlmError;
use super::config::{Header, LlmConfig, ProviderKind};
use super::http::HttpClient;

/// Largest answer the model may write, where the API needs a limit.
const MAX_OUTPUT_TOKENS: u32 = 1024;

/// A chat model that answers one system + user prompt with text.
pub trait LlmProvider {
    fn complete(&self, system: &str, user: &str) -> Result<String, LlmError>;
}

/// Request and response shape of one API.
trait Wire {
    /// Full request URL from the base URL and model.
    fn url(&self, base: &str, model: &str) -> String;
    fn body(&self, model: &str, system: &str, user: &str) -> Value;
    /// Answer text, or `None` if the response has no text.
    fn text(&self, response: &Value) -> Option<String>;
}

/// OpenAI Chat Completions: `POST <base>/chat/completions`.
struct OpenAiChat;

impl Wire for OpenAiChat {
    fn url(&self, base: &str, _: &str) -> String {
        format!("{base}/chat/completions")
    }

    fn body(&self, model: &str, system: &str, user: &str) -> Value {
        // No `temperature`: reasoning models reject a fixed value.
        json!({
            "model": model,
            "messages": [
                {"role": "system", "content": system},
                {"role": "user", "content": user},
            ],
        })
    }

    fn text(&self, r: &Value) -> Option<String> {
        r["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_string)
    }
}

/// OpenAI Responses: `POST <base>/responses`.
struct OpenAiResponses;

impl Wire for OpenAiResponses {
    fn url(&self, base: &str, _: &str) -> String {
        format!("{base}/responses")
    }

    fn body(&self, model: &str, system: &str, user: &str) -> Value {
        // `store: false`: the provider does not keep the code excerpts.
        json!({"model": model, "instructions": system, "input": user, "store": false})
    }

    fn text(&self, r: &Value) -> Option<String> {
        if let Some(t) = r["output_text"].as_str().filter(|t| !t.trim().is_empty()) {
            return Some(t.to_string());
        }
        join_texts(
            r["output"]
                .as_array()?
                .iter()
                .filter_map(|o| o["content"].as_array())
                .flatten()
                .filter_map(|c| c["text"].as_str()),
        )
    }
}

/// Anthropic Messages: `POST <base>/v1/messages`. A base that already ends
/// in `/v1` or `/v1/messages` is accepted.
struct AnthropicMessages;

impl Wire for AnthropicMessages {
    fn url(&self, base: &str, _: &str) -> String {
        let base = base.strip_suffix("/v1/messages").unwrap_or(base);
        let base = base.strip_suffix("/v1").unwrap_or(base);
        format!("{base}/v1/messages")
    }

    fn body(&self, model: &str, system: &str, user: &str) -> Value {
        json!({
            "model": model,
            "max_tokens": MAX_OUTPUT_TOKENS,
            "system": system,
            "messages": [{"role": "user", "content": user}],
        })
    }

    fn text(&self, r: &Value) -> Option<String> {
        join_texts(
            r["content"]
                .as_array()?
                .iter()
                .filter_map(|c| c["text"].as_str()),
        )
    }
}

/// Gemini: `POST <base>/v1beta/models/<model>:generateContent`.
struct GeminiGenerate;

impl Wire for GeminiGenerate {
    fn url(&self, base: &str, model: &str) -> String {
        let base = base.strip_suffix("/v1beta").unwrap_or(base);
        format!("{base}/v1beta/models/{model}:generateContent")
    }

    fn body(&self, _: &str, system: &str, user: &str) -> Value {
        json!({
            "systemInstruction": {"parts": [{"text": system}]},
            "contents": [{"role": "user", "parts": [{"text": user}]}],
            "generationConfig": {
                "temperature": 0,
                "maxOutputTokens": MAX_OUTPUT_TOKENS,
                "responseMimeType": "application/json",
            },
        })
    }

    fn text(&self, r: &Value) -> Option<String> {
        // Thought parts are reasoning, not the answer.
        join_texts(
            r["candidates"][0]["content"]["parts"]
                .as_array()?
                .iter()
                .filter(|p| p["thought"].as_bool() != Some(true))
                .filter_map(|p| p["text"].as_str()),
        )
    }
}

fn join_texts<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let text: String = parts.collect();
    (!text.trim().is_empty()).then_some(text)
}

/// A provider that speaks one wire format over HTTP.
pub struct HttpProvider {
    wire: Box<dyn Wire>,
    url: String,
    model: String,
    headers: Vec<Header>,
    client: HttpClient,
}

impl HttpProvider {
    pub fn new(config: &LlmConfig) -> Self {
        let wire: Box<dyn Wire> = match config.provider {
            ProviderKind::OpenAi => Box::new(OpenAiChat),
            ProviderKind::OpenAiResponses => Box::new(OpenAiResponses),
            ProviderKind::Anthropic => Box::new(AnthropicMessages),
            ProviderKind::Gemini => Box::new(GeminiGenerate),
        };
        Self {
            url: wire.url(&config.base_url, &config.model),
            wire,
            model: config.model.clone(),
            headers: config.headers.clone(),
            client: HttpClient::default(),
        }
    }
}

impl LlmProvider for HttpProvider {
    fn complete(&self, system: &str, user: &str) -> Result<String, LlmError> {
        let body = self.wire.body(&self.model, system, user);
        let response = self.client.post_json(&self.url, &self.headers, &body)?;
        self.wire.text(&response).ok_or_else(|| {
            LlmError::response(format!(
                "no answer text in response from {}",
                super::http::origin(&self.url)
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(
            OpenAiChat.url("https://gw/openai/v1", "m"),
            "https://gw/openai/v1/chat/completions"
        );
        assert_eq!(
            OpenAiResponses.url("https://x/v1", "m"),
            "https://x/v1/responses"
        );
        for base in [
            "https://api.genai.thelegogroup.com/anthropic",
            "https://api.genai.thelegogroup.com/anthropic/v1",
            "https://api.genai.thelegogroup.com/anthropic/v1/messages",
        ] {
            assert_eq!(
                AnthropicMessages.url(base, "m"),
                "https://api.genai.thelegogroup.com/anthropic/v1/messages"
            );
        }
        assert_eq!(
            GeminiGenerate.url("https://g.com/v1beta", "gemini-2.0-flash"),
            "https://g.com/v1beta/models/gemini-2.0-flash:generateContent"
        );
    }

    #[test]
    fn parses_texts() {
        let r = json!({"output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "content": [{"type": "output_text", "text": "{\"a\":"}, {"type": "output_text", "text": "1}"}]}
        ]});
        assert_eq!(OpenAiResponses.text(&r).as_deref(), Some("{\"a\":1}"));
        assert_eq!(
            OpenAiResponses
                .text(&json!({"output_text": "x"}))
                .as_deref(),
            Some("x")
        );
        assert_eq!(
            AnthropicMessages
                .text(&json!({"content": [{"type": "text", "text": "hi"}]}))
                .as_deref(),
            Some("hi")
        );
        assert_eq!(OpenAiChat.text(&json!({"choices": []})), None);
        assert_eq!(GeminiGenerate.text(&json!({"candidates": []})), None);
    }

    #[test]
    fn wire_shape_details() {
        let chat = OpenAiChat.body("o3", "s", "u");
        assert!(chat.get("temperature").is_none(), "{chat}");
        let anthropic = AnthropicMessages.body("claude", "s", "u");
        assert!(anthropic.get("temperature").is_none(), "{anthropic}");
        assert_eq!(OpenAiResponses.body("m", "s", "u")["store"], false);
        // Empty `output_text` falls back to the output parts.
        let r = json!({"output_text": "  ", "output": [{"content": [{"text": "{}"}]}]});
        assert_eq!(OpenAiResponses.text(&r).as_deref(), Some("{}"));
        // Gemini thought parts are skipped.
        let r = json!({"candidates": [{"content": {"parts": [
            {"text": "Let me think...", "thought": true},
            {"text": "{\"a\":1}"}
        ]}}]});
        assert_eq!(GeminiGenerate.text(&r).as_deref(), Some("{\"a\":1}"));
        let only_thought =
            json!({"candidates": [{"content": {"parts": [{"text": "x", "thought": true}]}}]});
        assert_eq!(GeminiGenerate.text(&only_thought), None);
    }
}
