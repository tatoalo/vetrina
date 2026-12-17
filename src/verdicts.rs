use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::{ItemId, SeasonKey};
use crate::state::{StateError, StateStore};

pub const VERDICTS_FILE: &str = "verdicts.json";
pub const VERDICTS_SCHEMA: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdicts {
    pub schema: u32,
    pub model: String,
    pub generated_at: Timestamp,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub meta: BTreeMap<String, String>,
    pub seasons: BTreeMap<SeasonKey, Vec<Verdict>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub item: ItemId,
    pub confidence: f32,
}

impl Verdicts {
    pub fn new(model: impl Into<String>, generated_at: Timestamp) -> Self {
        Self {
            schema: VERDICTS_SCHEMA,
            model: model.into(),
            generated_at,
            meta: BTreeMap::new(),
            seasons: BTreeMap::new(),
        }
    }

    pub fn load(state: &StateStore) -> Result<Option<Self>, StateError> {
        let Some(verdicts) = state.load_opt::<Self>(VERDICTS_FILE)? else {
            return Ok(None);
        };
        verdicts
            .validate()
            .map_err(|reason| state.invalid(VERDICTS_FILE, reason))?;
        Ok(Some(verdicts))
    }

    pub fn save(&self, state: &StateStore) -> Result<(), StateError> {
        self.validate()
            .map_err(|reason| state.invalid(VERDICTS_FILE, reason))?;
        state.save(VERDICTS_FILE, self)
    }

    pub fn season(&self, key: &SeasonKey) -> &[Verdict] {
        self.seasons.get(key).map_or(&[], Vec::as_slice)
    }

    pub fn confident(
        &self,
        key: &SeasonKey,
        min_confidence: f32,
    ) -> impl Iterator<Item = ItemId> + '_ {
        self.season(key)
            .iter()
            .filter(move |verdict| verdict.confidence >= min_confidence)
            .map(|verdict| verdict.item)
    }

    fn validate(&self) -> Result<(), String> {
        if self.schema != VERDICTS_SCHEMA {
            return Err(format!(
                "unsupported verdicts schema {} (expected {VERDICTS_SCHEMA})",
                self.schema
            ));
        }
        for (season, verdicts) in &self.seasons {
            if let Some(bad) = verdicts
                .iter()
                .find(|v| !(0.0..=1.0).contains(&v.confidence))
            {
                return Err(format!(
                    "season `{season}`: confidence {} for {} is outside 0..=1",
                    bad.confidence, bad.item
                ));
            }
        }
        Ok(())
    }
}
