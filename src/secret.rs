use std::fmt;

pub const JELLYFIN_API_KEY: &str = "VETRINA_JELLYFIN_API_KEY";
pub const MDBLIST_API_KEY: &str = "VETRINA_MDBLIST_API_KEY";
pub const LLM_API_KEY: &str = "VETRINA_LLM_API_KEY";
pub const IMAGE_API_KEY: &str = "VETRINA_IMAGE_API_KEY";

#[derive(Clone, PartialEq, Eq)]
pub struct Secret(Box<str>);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().into_boxed_str())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn from_env(var: &'static str) -> Option<Self> {
        std::env::var(var)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(Self::new)
    }

    pub fn require_env(var: &'static str) -> Result<Self, MissingSecret> {
        Self::from_env(var).ok_or(MissingSecret(var))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the environment variable {0} is not set")]
pub struct MissingSecret(pub &'static str);

#[derive(Debug, Clone, Default)]
pub struct Secrets {
    mdblist_api_key: Option<Secret>,
    llm_api_key: Option<Secret>,
    image_api_key: Option<Secret>,
}

impl Secrets {
    pub fn new(mdblist_api_key: Option<Secret>, llm_api_key: Option<Secret>) -> Self {
        Self {
            mdblist_api_key,
            llm_api_key,
            image_api_key: None,
        }
    }

    pub fn with_image_api_key(mut self, image_api_key: Option<Secret>) -> Self {
        self.image_api_key = image_api_key;
        self
    }

    pub fn from_env() -> Self {
        Self::new(
            Secret::from_env(MDBLIST_API_KEY),
            Secret::from_env(LLM_API_KEY),
        )
        .with_image_api_key(Secret::from_env(IMAGE_API_KEY))
    }

    pub fn mdblist_api_key(&self) -> Result<&Secret, MissingSecret> {
        self.mdblist_api_key
            .as_ref()
            .ok_or(MissingSecret(MDBLIST_API_KEY))
    }

    pub fn llm_api_key(&self) -> Option<&Secret> {
        self.llm_api_key.as_ref()
    }

    pub fn image_api_key(&self) -> Option<&Secret> {
        self.image_api_key.as_ref()
    }
}
