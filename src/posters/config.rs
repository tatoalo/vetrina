use serde::Deserialize;
use serde::de::{self, Deserializer};

use crate::schedule::Schedule;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub schedule: Schedule,
    pub added_schedule: Schedule,
    #[serde(deserialize_with = "within::<_, 1, 3650>")]
    pub cooldown_days: u32,
    #[serde(deserialize_with = "within::<_, 1, 1000>")]
    pub max_per_run: u32,
    #[serde(deserialize_with = "within::<_, 2, 50>")]
    pub pool_size: u32,
    #[serde(deserialize_with = "within::<_, 1, 3650>")]
    pub pool_refresh_days: u32,
    #[serde(deserialize_with = "languages")]
    pub languages: Vec<String>,
    #[serde(deserialize_with = "priority")]
    pub provider_priority: Vec<String>,
    #[serde(deserialize_with = "within::<_, 0, 10000>")]
    pub min_width: u32,
    #[serde(deserialize_with = "skip_tag")]
    pub skip_tag: String,
    #[serde(default)]
    pub alternativemovieposters: AmpConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AmpConfig {
    pub enabled: bool,
    #[serde(deserialize_with = "within::<_, 1, 10>")]
    pub max_search_pages: u32,
}

impl Default for AmpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_search_pages: 3,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: Schedule::parse("30 4 * * *").expect("default posters schedule"),
            added_schedule: Schedule::parse("*/10 * * * *").expect("default added schedule"),
            cooldown_days: 7,
            max_per_run: 25,
            pool_size: 8,
            pool_refresh_days: 30,
            languages: vec!["en".into(), String::new()],
            provider_priority: vec!["Fanart".into()],
            min_width: 600,
            skip_tag: "vetrina-skip".into(),
            alternativemovieposters: AmpConfig::default(),
        }
    }
}

fn within<'de, D: Deserializer<'de>, const MIN: u32, const MAX: u32>(
    deserializer: D,
) -> Result<u32, D::Error> {
    let value = u32::deserialize(deserializer)?;
    if (MIN..=MAX).contains(&value) {
        Ok(value)
    } else {
        Err(de::Error::custom(format!(
            "is {value}, expected {MIN} to {MAX}"
        )))
    }
}

fn priority<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let mut names: Vec<String> = Vec::new();
    for provider in Vec::<String>::deserialize(deserializer)? {
        let name = provider.trim();
        if name.is_empty()
            || name.chars().any(char::is_control)
            || names.iter().any(|known| known.eq_ignore_ascii_case(name))
        {
            return Err(de::Error::custom(
                "expected distinct, non-empty provider names",
            ));
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

fn languages<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let mut languages: Vec<String> = Vec::new();
    for language in Vec::<String>::deserialize(deserializer)? {
        let language = language.trim().to_ascii_lowercase();
        let valid = language.is_empty()
            || ((2..=3).contains(&language.len())
                && language.bytes().all(|b| b.is_ascii_lowercase()));
        if !valid {
            return Err(de::Error::custom(format!(
                "`{language}` is not a two or three letter language code or \"\" for textless posters"
            )));
        }
        if languages.contains(&language) {
            return Err(de::Error::custom(format!("lists `{language}` twice")));
        }
        languages.push(language);
    }
    if languages.is_empty() {
        return Err(de::Error::custom("must list at least one language"));
    }
    Ok(languages)
}

fn skip_tag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(String::deserialize(deserializer)?.trim().to_owned())
}
