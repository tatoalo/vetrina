use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::shelves::Shelf;
use crate::model::{ItemId, SeasonKey};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct History {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<Review>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<Effect>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub shelves: Vec<ShelfEvent>,
    pub cut: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Review {
    pub revision: Timestamp,
    pub model: String,
    pub evaluated: usize,
    pub pending: usize,
    pub scores: Vec<Score>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Score {
    pub item: ItemId,
    pub name: String,
    pub key: SeasonKey,
    pub before: Option<f32>,
    pub after: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Effect {
    pub revision: Timestamp,
    pub item: ItemId,
    pub key: SeasonKey,
    pub threshold: f32,
    pub rules: Rules,
    pub previous: Option<bool>,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Outcome {
    Added,
    Removed,
    AlreadyIn,
    Outside,
    BelowMinimum,
    Unconfirmed,
    Failed,
    Deferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub(crate) struct Rules {
    pub score: bool,
    pub tag: bool,
    pub list: bool,
    pub named: bool,
    pub excluded: bool,
}

impl Rules {
    pub fn qualifies(self) -> bool {
        !self.excluded && (self.score || self.tag || self.list || self.named)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct ShelfEvent {
    pub retired: bool,
    pub shelf: Shelf,
}

impl History {
    pub fn empty(&self) -> bool {
        self.cut == 0 && self.review.is_none() && self.effects.is_empty() && self.shelves.is_empty()
    }

    pub fn len(&self) -> usize {
        self.review.as_ref().map_or(0, |r| r.scores.len()) + self.effects.len() + self.shelves.len()
    }

    pub fn bounded(&self, clean: impl Fn(&str) -> String) -> Self {
        let mut history = self.clone();
        let limit = crate::journal::MAX_CHANGES;
        if let Some(review) = &mut history.review {
            review.model = clean(&review.model);
            review.scores.truncate(limit);
            for score in &mut review.scores {
                score.name = clean(&score.name);
            }
        }
        history.effects.truncate(limit);
        history.shelves.truncate(limit);
        for event in &mut history.shelves {
            let shelf = &mut event.shelf;
            shelf.name = clean(&shelf.name);
            shelf.blurb = shelf.blurb.as_deref().map(&clean);
            shelf.model = shelf.model.as_deref().map(&clean);
            if let Some(items) = &mut shelf.titles {
                history.cut += items.len().saturating_sub(limit);
                items.truncate(limit);
            }
        }
        history.cut += self.len() - history.len();
        history
    }
}

#[cfg(test)]
mod tests {
    use super::{History, Review, Score};
    use crate::journal::MAX_CHANGES;
    use crate::model::{ItemId, SeasonKey};
    use jiff::Timestamp;

    #[test]
    fn journal_retains_bounded_clean_scores_and_reads_old_runs() {
        let score = Score {
            key: "winter".parse::<SeasonKey>().expect("key"),
            item: ItemId::parse(crate::testkit::MOVIE_A).expect("id"),
            name: "private".into(),
            before: Some(0.9),
            after: None,
        };
        let history = History {
            review: Some(Review {
                revision: Timestamp::UNIX_EPOCH,
                model: "private".into(),
                evaluated: 500,
                pending: 4,
                scores: vec![score; MAX_CHANGES + 2],
            }),
            ..Default::default()
        };
        let snapshot = history.bounded(|text| text.replace("private", "redacted"));
        assert_eq!(snapshot.cut, 2);
        assert_eq!(snapshot.len(), MAX_CHANGES);
        assert!(
            !serde_json::to_string(&snapshot)
                .expect("json")
                .contains("private")
        );
        let old: crate::journal::Run = serde_json::from_value(serde_json::json!({
            "job":"seasons","started":"2026-12-01T04:30:00Z","millis":24,"trigger":"manual"
        }))
        .expect("legacy");
        assert!(old.history.empty());
    }
}
