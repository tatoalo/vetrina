use std::time::Duration;

use anyhow::anyhow;
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::http::{Http, Retry};
use crate::job::Context;
use crate::report::describe;
use crate::secret::LLM_API_KEY;

const DETAIL_CHARS: usize = 300;
const JSON_CANDIDATES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Schema,
    Object,
    Prompt,
}

impl Format {
    fn fallback(self) -> Option<Self> {
        match self {
            Self::Schema => Some(Self::Object),
            Self::Object => Some(Self::Prompt),
            Self::Prompt => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Schema => "json_schema",
            Self::Object => "json_object",
            Self::Prompt => "none",
        }
    }
}

#[derive(Debug)]
pub(super) struct Task {
    pub name: &'static str,
    pub system: String,
    pub user: String,
    pub schema: Value,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum LlmError {
    #[error("the limit of {0} model requests per run is reached")]
    Budget(u32),
    #[error("the model request failed: {0}")]
    Transport(String),
    #[error("the model endpoint answered HTTP {status}{detail}")]
    Status { status: StatusCode, detail: String },
    #[error("the model endpoint sent an unreadable response: {0}")]
    Envelope(String),
    #[error("the model answer was unusable: {0}")]
    Invalid(String),
}

impl LlmError {
    pub fn ends_run(&self) -> bool {
        !matches!(self, Self::Invalid(_))
    }
}

struct Answer {
    content: String,
    truncated: bool,
    refusal: Option<String>,
}

#[derive(Debug)]
pub(super) struct Llm<'a> {
    http: &'a Http,
    url: String,
    auth: Option<HeaderValue>,
    headers: &'a HeaderMap,
    model: &'a str,
    timeout: Duration,
    max_tokens: Option<u32>,
    temperature: Option<f64>,
    format: Format,
    limit: u32,
    sent: u32,
    prompt_tokens: u64,
    completion_tokens: u64,
}

impl<'a> Llm<'a> {
    pub fn new(ctx: &'a Context) -> anyhow::Result<Self> {
        let config = &ctx.config().curator;
        let base = config.base_url.as_ref().ok_or_else(|| {
            anyhow!(
                "`curator.base_url` is not set: point it at an OpenAI compatible API such as https://openrouter.ai/api/v1"
            )
        })?;
        let model = config
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| anyhow!("`curator.model` is not set: name the model to ask"))?;
        let auth = match ctx.secrets().llm_api_key() {
            Some(key) => {
                let mut value = HeaderValue::from_str(&format!("Bearer {}", key.expose()))
                    .map_err(|_| anyhow!("{LLM_API_KEY} cannot be sent in a header"))?;
                value.set_sensitive(true);
                Some(value)
            }
            None => None,
        };
        Ok(Self {
            http: ctx.http(),
            url: base.join("/chat/completions"),
            auth,
            headers: config.headers.map(),
            model,
            timeout: Duration::from_secs(config.timeout_secs),
            max_tokens: config.max_tokens,
            temperature: config.temperature,
            format: Format::Schema,
            limit: config.max_requests,
            sent: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
        })
    }

    pub fn model(&self) -> &str {
        self.model
    }

    pub fn sent(&self) -> u32 {
        self.sent
    }

    pub fn exhausted(&self) -> bool {
        self.sent >= self.limit
    }

    pub fn log_totals(&self, job: &str) {
        if self.sent > 0 {
            info!(
                job,
                model = self.model,
                requests = self.sent,
                prompt_tokens = self.prompt_tokens,
                completion_tokens = self.completion_tokens,
                "model usage for this run"
            );
        }
    }

    pub async fn ask<T>(
        &mut self,
        task: &Task,
        mut check: impl FnMut(&Value) -> Result<T, String>,
    ) -> Result<T, LlmError> {
        let mut messages = vec![
            json!({ "role": "system", "content": task.system }),
            json!({ "role": "user", "content": task.user }),
        ];
        let mut repaired = false;
        loop {
            let answer = self.complete(task, &messages).await?;
            let mut problem = match extract_json(&answer.content) {
                Some(value) => match check(&value) {
                    Ok(result) => return Ok(result),
                    Err(problem) => problem,
                },
                None => match &answer.refusal {
                    Some(refusal) => format!("the model refused: {}", clip(refusal)),
                    None if answer.content.trim().is_empty() => "the answer was empty".into(),
                    None => "the answer contains no JSON object".into(),
                },
            };
            if answer.truncated {
                problem.push_str("; the answer was cut off by the length limit, keep it shorter");
            }
            debug!(task = task.name, answer = %clip(&answer.content), "unusable model answer");
            if repaired {
                return Err(LlmError::Invalid(problem));
            }
            repaired = true;
            warn!(task = task.name, %problem, "the model answer is unusable; asking once for a correction");
            if !answer.content.trim().is_empty() {
                messages.push(json!({ "role": "assistant", "content": answer.content }));
            }
            messages.push(json!({
                "role": "user",
                "content": format!(
                    "That answer cannot be used: {problem}. Reply again with only the corrected JSON object."
                ),
            }));
        }
    }

    async fn complete(&mut self, task: &Task, messages: &[Value]) -> Result<Answer, LlmError> {
        let initial = self.format;
        loop {
            if self.exhausted() {
                return Err(LlmError::Budget(self.limit));
            }
            self.sent += 1;
            let body = self.body(task, messages);
            debug!(
                task = task.name,
                format = self.format.as_str(),
                bytes = body.to_string().len(),
                "model request"
            );
            let mut request = self
                .http
                .client()
                .post(&self.url)
                .headers(self.headers.clone())
                .timeout(self.timeout)
                .json(&body);
            if let Some(auth) = &self.auth {
                request = request.header(AUTHORIZATION, auth.clone());
            }
            let fetched = self
                .http
                .fetch_with(request, Retry::UnlessSent)
                .await
                .map_err(|error| LlmError::Transport(describe(&error)))?;
            if fetched.status.is_success() {
                return self.read(&fetched.body);
            }
            let refused = matches!(fetched.status.as_u16(), 400 | 404 | 415 | 422 | 501);
            match self.format.fallback() {
                Some(next) if refused => {
                    info!(
                        status = fetched.status.as_u16(),
                        "the model endpoint refused response_format {}; trying {}",
                        self.format.as_str(),
                        next.as_str()
                    );
                    self.format = next;
                }
                _ => {
                    self.format = initial;
                    return Err(LlmError::Status {
                        status: fetched.status,
                        detail: error_detail(&fetched.body),
                    });
                }
            }
        }
    }

    fn body(&self, task: &Task, messages: &[Value]) -> Value {
        let mut body = json!({ "model": self.model, "messages": messages });
        if let Some(tokens) = self.max_tokens {
            body["max_tokens"] = json!(tokens);
        }
        if let Some(temperature) = self.temperature {
            body["temperature"] = json!(temperature);
        }
        match self.format {
            Format::Schema => {
                body["response_format"] = json!({
                    "type": "json_schema",
                    "json_schema": { "name": task.name, "strict": true, "schema": task.schema },
                });
            }
            Format::Object => body["response_format"] = json!({ "type": "json_object" }),
            Format::Prompt => {}
        }
        body
    }

    fn read(&mut self, body: &[u8]) -> Result<Answer, LlmError> {
        let completion: Completion = serde_json::from_slice(body)
            .map_err(|error| LlmError::Envelope(format!("{error}: {}", text_detail(body))))?;
        if let Some(usage) = &completion.usage {
            let prompt = usage.prompt_tokens.unwrap_or(0);
            let generated = usage.completion_tokens.unwrap_or(0);
            self.prompt_tokens += prompt;
            self.completion_tokens += generated;
            info!(
                model = self.model,
                prompt_tokens = prompt,
                completion_tokens = generated,
                "model usage"
            );
        }
        let Some(choice) = completion.choices.into_iter().next() else {
            return Err(LlmError::Envelope(
                completion
                    .error
                    .as_ref()
                    .and_then(message_of)
                    .unwrap_or_else(|| "no choices in the response".into()),
            ));
        };
        let message = choice.message.unwrap_or_default();
        let content = match message.content {
            Some(Value::String(text)) => text,
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => String::new(),
        };
        Ok(Answer {
            content,
            truncated: choice.finish_reason.as_deref() == Some("length"),
            refusal: message.refusal.filter(|refusal| !refusal.trim().is_empty()),
        })
    }
}

#[derive(Deserialize)]
struct Completion {
    #[serde(default)]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<Usage>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Default, Deserialize)]
struct Message {
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    refusal: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
}

fn message_of(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(clip(text)),
        Value::Object(map) => ["message", "detail", "error"]
            .iter()
            .find_map(|key| map.get(*key).and_then(message_of)),
        _ => None,
    }
}

fn error_detail(body: &[u8]) -> String {
    let text = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| message_of(&value))
        .unwrap_or_else(|| text_detail(body));
    if text.is_empty() {
        String::new()
    } else {
        format!(": {text}")
    }
}

fn text_detail(body: &[u8]) -> String {
    clip(String::from_utf8_lossy(body).trim())
}

fn clip(text: &str) -> String {
    let mut chars = text.chars();
    let mut clipped: String = chars.by_ref().take(DETAIL_CHARS).collect();
    if chars.next().is_some() {
        clipped.push('…');
    }
    clipped
}

pub(super) fn extract_json(text: &str) -> Option<Value> {
    let text = text
        .rsplit_once("</think>")
        .map_or(text, |(_, answer)| answer)
        .trim();
    if let Ok(value) = serde_json::from_str::<Value>(text)
        && (value.is_object() || value.is_array())
    {
        return Some(value);
    }
    for open in ['{', '['] {
        for (start, _) in text.match_indices(open).take(JSON_CANDIDATES) {
            let mut values =
                serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
            if let Some(Ok(value)) = values.next() {
                return Some(value);
            }
        }
    }
    None
}

pub(super) fn entries<'v>(value: &'v Value, key: &str) -> Option<&'v [Value]> {
    value
        .get(key)
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .map(Vec::as_slice)
}

pub(super) fn index(value: &Value) -> Option<usize> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|float| float.fract() == 0.0 && *float >= 0.0 && *float <= 1e9)
                .map(|float| float as u64)
        }),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .and_then(|index| usize::try_from(index).ok())
}

pub(super) fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
    .filter(|number| number.is_finite())
}
