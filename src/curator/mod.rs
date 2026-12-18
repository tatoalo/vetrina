mod catalogue;
mod classify;
pub(crate) mod history;
mod llm;
pub(crate) mod shelves;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt::Display;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

use crate::config::BaseUrl;
use crate::job::JobSpec;
use crate::schedule::Schedule;

#[derive(Debug, Clone, Deserialize)]
#[serde(remote = "Self", default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub classify_enabled: bool,
    pub classify_schedule: Schedule,
    pub shelves_enabled: bool,
    pub shelves_schedule: Schedule,
    pub base_url: Option<BaseUrl>,
    pub model: Option<String>,
    pub image_model: Option<String>,
    pub image_api: ImageApi,
    pub image_base_url: Option<BaseUrl>,
    pub image_timeout_secs: Option<u64>,
    pub timeout_secs: u64,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub max_requests: u32,
    pub classify_batch_size: usize,
    pub shelf_count: usize,
    pub shelf_min_titles: usize,
    pub shelf_max_titles: usize,
    pub shelf_prefix: String,
    pub shelf_language: String,
    pub shelf_catalogue_limit: usize,
    pub headers: Headers,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageApi {
    #[default]
    Openrouter,
    Openai,
}

const MAX_HEADERS: usize = 16;
const RESERVED_HEADERS: [&str; 14] = [
    "authorization",
    "content-type",
    "user-agent",
    "content-length",
    "host",
    "transfer-encoding",
    "connection",
    "te",
    "upgrade",
    "keep-alive",
    "expect",
    "trailer",
    "proxy-authorization",
    "proxy-connection",
];

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(try_from = "BTreeMap<String, String>")]
pub struct Headers(HeaderMap);

impl Headers {
    pub fn map(&self) -> &HeaderMap {
        &self.0
    }
}

impl TryFrom<BTreeMap<String, String>> for Headers {
    type Error = String;

    fn try_from(table: BTreeMap<String, String>) -> Result<Self, String> {
        if table.len() > MAX_HEADERS {
            return Err(format!(
                "`curator.headers` lists {} headers, expected at most {MAX_HEADERS}",
                table.len()
            ));
        }
        let mut headers = HeaderMap::new();
        for (name, value) in table {
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| format!("`curator.headers.{name}` is not a valid HTTP header name"))?;
            if RESERVED_HEADERS.contains(&parsed.as_str()) {
                return Err(format!(
                    "`curator.headers.{name}` is not allowed: vetrina and its HTTP client manage this header"
                ));
            }
            let value = HeaderValue::from_str(&value).map_err(|_| {
                format!("`curator.headers.{name}` is not a valid HTTP header value")
            })?;
            if headers.insert(parsed, value).is_some() {
                return Err(format!("`curator.headers.{name}` is listed twice"));
            }
        }
        Ok(Self(headers))
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            classify_enabled: true,
            classify_schedule: Schedule::parse("0 3 * * *").expect("default classify schedule"),
            shelves_enabled: true,
            shelves_schedule: Schedule::parse("30 5 * * 1").expect("default shelves schedule"),
            base_url: None,
            model: None,
            image_model: None,
            image_api: ImageApi::default(),
            image_base_url: None,
            image_timeout_secs: None,
            timeout_secs: 120,
            max_tokens: None,
            temperature: None,
            max_requests: 20,
            classify_batch_size: 25,
            shelf_count: 4,
            shelf_min_titles: 6,
            shelf_max_titles: 20,
            shelf_prefix: String::new(),
            shelf_language: "English".into(),
            shelf_catalogue_limit: 600,
            headers: Headers::default(),
        }
    }
}

impl<'de> Deserialize<'de> for Config {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let config = Self::deserialize(deserializer)?;
        config.validate().map_err(D::Error::custom)?;
        Ok(config)
    }
}

impl Config {
    fn validate(&self) -> Result<(), String> {
        within("timeout_secs", self.timeout_secs, 1, 3600)?;
        if let Some(secs) = self.image_timeout_secs {
            within("image_timeout_secs", secs, 1, 3600)?;
        }
        if let Some(tokens) = self.max_tokens {
            within("max_tokens", tokens, 16, 1_000_000)?;
        }
        if let Some(temperature) = self.temperature {
            within("temperature", temperature, 0.0, 2.0)?;
        }
        within("max_requests", self.max_requests, 1, 1000)?;
        within("classify_batch_size", self.classify_batch_size, 1, 200)?;
        within("shelf_count", self.shelf_count, 1, 12)?;
        within("shelf_min_titles", self.shelf_min_titles, 1, 100)?;
        within(
            "shelf_max_titles",
            self.shelf_max_titles,
            self.shelf_min_titles,
            100,
        )?;
        within(
            "shelf_catalogue_limit",
            self.shelf_catalogue_limit,
            self.shelf_max_titles.max(20),
            5000,
        )?;
        if self.shelf_prefix.chars().count() > 40 || self.shelf_prefix.chars().any(char::is_control)
        {
            return Err("`curator.shelf_prefix` must be at most 40 printable characters".into());
        }
        if self
            .image_model
            .as_ref()
            .is_some_and(|model| model.trim().is_empty())
        {
            return Err("`curator.image_model` must not be empty".into());
        }
        let language = self.shelf_language.trim();
        if language.is_empty() || language.chars().count() > 40 {
            return Err("`curator.shelf_language` must be a language name such as English".into());
        }
        if self
            .model
            .as_deref()
            .is_some_and(|model| model.trim().is_empty())
        {
            return Err("`curator.model` must not be empty".into());
        }
        Ok(())
    }
}

fn within<T: PartialOrd + Display>(key: &str, value: T, min: T, max: T) -> Result<(), String> {
    if value < min || value > max {
        Err(format!(
            "`curator.{key}` is {value}, expected {min} to {max}"
        ))
    } else {
        Ok(())
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    let classify = if config.classify_enabled {
        JobSpec::new("curator.classify", &config.classify_schedule, classify::run)
    } else {
        JobSpec::manual("curator.classify", classify::run)
    };
    let shelves = if config.shelves_enabled {
        JobSpec::new("curator.shelves", &config.shelves_schedule, shelves::run)
    } else {
        JobSpec::manual("curator.shelves", shelves::run)
    };
    vec![classify, shelves]
}
