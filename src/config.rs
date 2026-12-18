use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::{self, Deserializer};

use crate::schedule::Timezone;

pub const DEFAULT_CONFIG_PATH: &str = "/config/vetrina.toml";
pub const CONFIG_ENV: &str = "VETRINA_CONFIG";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub timezone: Timezone,
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default)]
    pub dry_run: bool,
    pub jellyfin: JellyfinConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub posters: crate::posters::Config,
    #[serde(default)]
    pub seasons: crate::seasons::Config,
    #[serde(default)]
    pub curator: crate::curator::Config,
    #[serde(default)]
    pub covers: crate::covers::Config,
    #[serde(default)]
    pub web: crate::web::Config,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JellyfinConfig {
    pub url: BaseUrl,
    pub libraries: Vec<String>,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
    #[serde(default = "default_page_size")]
    pub page_size: u32,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpConfig {
    pub timeout_secs: u64,
    pub connect_timeout_secs: u64,
    pub retries: u32,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 30,
            connect_timeout_secs: 10,
            retries: 3,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct BaseUrl(String);

impl BaseUrl {
    pub fn parse(text: &str) -> Result<Self, String> {
        let url = reqwest::Url::parse(text.trim()).map_err(|error| format!("`{text}`: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(format!("`{text}` must use http or https"));
        }
        if url.host_str().is_none()
            || url.query().is_some()
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(
                "must be a plain server address such as http://jellyfin:8096, without credentials or a query"
                    .to_owned(),
            );
        }
        Ok(Self(url.as_str().trim_end_matches('/').to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn join(&self, path: &str) -> String {
        format!("{}{path}", self.0)
    }
}

impl fmt::Display for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BaseUrl({})", self.0)
    }
}

impl<'de> Deserialize<'de> for BaseUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(de::Error::custom)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config {}: {source}", .path.display())]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("config {}: {source}", .path.display())]
    Parse {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("config {}: `{key}` {problem}", .path.display())]
    Invalid {
        path: PathBuf,
        key: &'static str,
        problem: String,
    },
}

impl Config {
    pub fn path_from_env(flag: Option<PathBuf>) -> PathBuf {
        flag.or_else(|| std::env::var_os(CONFIG_ENV).map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH))
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&text, path)
    }

    pub fn from_toml(text: &str, origin: &Path) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: origin.to_path_buf(),
            source: Box::new(source),
        })?;
        config
            .validate()
            .map_err(|(key, problem)| ConfigError::Invalid {
                path: origin.to_path_buf(),
                key,
                problem,
            })?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), (&'static str, String)> {
        let libraries = &self.jellyfin.libraries;
        if libraries.is_empty() {
            return Err((
                "jellyfin.libraries",
                "must name at least one library".into(),
            ));
        }
        let mut seen = HashSet::new();
        for name in libraries {
            if name.trim().is_empty() {
                return Err(("jellyfin.libraries", "contains an empty name".into()));
            }
            if !seen.insert(name.as_str()) {
                return Err(("jellyfin.libraries", format!("lists `{name}` twice")));
            }
        }
        check_range("jellyfin.concurrency", self.jellyfin.concurrency, 1, 16)?;
        check_range("jellyfin.page_size", self.jellyfin.page_size, 1, 1000)?;
        check_range("http.timeout_secs", self.http.timeout_secs, 1, 3600)?;
        check_range(
            "http.connect_timeout_secs",
            self.http.connect_timeout_secs,
            1,
            300,
        )?;
        check_range("http.retries", self.http.retries, 0, 10)?;
        if self.state_dir.as_os_str().is_empty() {
            return Err(("state_dir", "must not be empty".into()));
        }
        let mut keys = HashSet::new();
        for season in &self.seasons.season {
            if season.name.trim().is_empty() {
                return Err((
                    "seasons.season",
                    format!("gives the key `{}` an empty name", season.key.as_str()),
                ));
            }
            if !keys.insert(season.key.as_str()) {
                return Err((
                    "seasons.season",
                    format!("lists the key `{}` twice", season.key.as_str()),
                ));
            }
        }
        Ok(())
    }
}

fn check_range<T: PartialOrd + fmt::Display>(
    key: &'static str,
    value: T,
    min: T,
    max: T,
) -> Result<(), (&'static str, String)> {
    if value < min || value > max {
        Err((key, format!("is {value}, expected {min} to {max}")))
    } else {
        Ok(())
    }
}

fn default_state_dir() -> PathBuf {
    PathBuf::from("/state")
}

fn default_concurrency() -> usize {
    4
}

fn default_page_size() -> u32 {
    200
}
