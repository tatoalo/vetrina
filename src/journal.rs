use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::curator::history::History;
use crate::model::ItemId;
use crate::report::{Report, Swap};
use crate::state::StateStore;

pub const JOURNAL_FILE: &str = "journal.json";
pub const MAX_RUNS: usize = 500;
pub const MAX_CHANGES: usize = 250;
pub const MAX_KEPT_CHANGES: usize = 10_000;
const MAX_KEPT_HISTORY: usize = 10_000;
pub const MAX_ERRORS: usize = 20;
const MAX_TEXT: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    Scheduled,
    Manual,
    Dashboard,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Journal {
    #[serde(default)]
    pub runs: Vec<Run>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    #[serde(default, skip_serializing_if = "History::empty")]
    pub(crate) history: History,
    pub job: String,
    pub started: Timestamp,
    pub millis: u64,
    #[serde(default)]
    pub dry_run: bool,
    pub trigger: Trigger,
    #[serde(default)]
    pub changed: usize,
    #[serde(default)]
    pub skipped: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub aside: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<Entry>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub cut: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub errors_cut: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub action: String,
    pub subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<ItemId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swap: Option<Swap>,
}

impl Run {
    pub fn new(
        report: &Report,
        started: Timestamp,
        trigger: Trigger,
        clean: impl Fn(&str) -> String,
    ) -> Self {
        let text = |value: &str| -> String { clean(value).chars().take(MAX_TEXT).collect() };
        Self {
            job: report.job.to_owned(),
            history: report.history.bounded(text),
            started,
            millis: u64::try_from(report.duration.as_millis()).unwrap_or(u64::MAX),
            dry_run: report.dry_run,
            trigger,
            changed: report.changes.len(),
            skipped: report.skipped,
            aside: report.aside,
            changes: report
                .changes
                .iter()
                .take(MAX_CHANGES)
                .map(|change| Entry {
                    action: change.action.to_owned(),
                    subject: text(&change.subject),
                    item: change.item,
                    detail: change.detail.as_deref().map(text),
                    swap: change.swap.clone(),
                })
                .collect(),
            cut: report.changes.len().saturating_sub(MAX_CHANGES),
            errors: report
                .errors
                .iter()
                .take(MAX_ERRORS)
                .map(|error| text(error))
                .collect(),
            errors_cut: report.errors.len().saturating_sub(MAX_ERRORS),
        }
    }
}

impl Journal {
    pub fn push(&mut self, run: Run) {
        self.runs.push(run);
        let excess = self.runs.len().saturating_sub(MAX_RUNS);
        self.runs.drain(..excess);
        let mut kept: usize = self.runs.iter().map(|run| run.changes.len()).sum();
        let mut oldest = 0;
        while kept > MAX_KEPT_CHANGES && oldest + 1 < self.runs.len() {
            kept -= self.runs.get(oldest).map_or(0, |run| run.changes.len());
            oldest += 1;
        }
        self.runs.drain(..oldest);

        // Trim older curator details independently. Keep each run's activity and
        // errors, and leave an explicit count when its detail has expired.
        let mut remaining = MAX_KEPT_HISTORY;
        for run in self.runs.iter_mut().rev() {
            let count = run.history.len();
            if count > remaining {
                run.history = History {
                    cut: run.history.cut + count,
                    ..History::default()
                };
            }
            remaining = remaining.saturating_sub(count);
        }
    }
}

pub fn record(state: &StateStore, run: Run) {
    let mut journal = state.load::<Journal>(JOURNAL_FILE).unwrap_or_else(|error| {
        warn!(%error, "the run journal is unreadable; starting a new one");
        Journal::default()
    });
    journal.push(run);
    let saved = serde_json::to_vec(&journal)
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            state
                .save_bytes(JOURNAL_FILE, &bytes)
                .map_err(|error| error.to_string())
        });
    if let Err(error) = saved {
        warn!(%error, "cannot write the run journal");
    }
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use jiff::Timestamp;

    use super::{
        JOURNAL_FILE, Journal, MAX_CHANGES, MAX_ERRORS, MAX_KEPT_CHANGES, MAX_RUNS, Run, Trigger,
        record,
    };
    use crate::report::{Change, Report};
    use crate::state::StateStore;
    use crate::testkit::TempDir;

    #[test]
    fn heavy_reviews_expire_details_without_evicting_activity() {
        use crate::curator::history::{Review, Score};
        use crate::model::ItemId;

        let mut report = Report::new("curator.classify", false);
        report.change(Change::new("classify", "winter"));
        report.history.review = Some(Review {
            revision: Timestamp::UNIX_EPOCH,
            model: "local".into(),
            evaluated: 250,
            pending: 0,
            scores: vec![
                Score {
                    item: ItemId::parse(crate::testkit::MOVIE_A).expect("id"),
                    name: "Alpha".into(),
                    key: "winter".parse().expect("season"),
                    before: None,
                    after: Some(0.9),
                };
                MAX_CHANGES
            ],
        });
        let run = Run::new(
            &report,
            Timestamp::UNIX_EPOCH,
            Trigger::Scheduled,
            str::to_owned,
        );
        let mut journal = Journal::default();
        let limit = super::MAX_KEPT_HISTORY / MAX_CHANGES;
        for _ in 0..limit + 2 {
            journal.push(run.clone());
        }
        assert_eq!(journal.runs.len(), limit + 2);
        assert!(journal.runs.iter().all(|run| run.changes.len() == 1));
        assert_eq!(journal.runs[2].history.len(), MAX_CHANGES);
        let old: Run =
            serde_json::from_slice(&serde_json::to_vec(&journal.runs[0]).expect("encode"))
                .expect("decode");
        assert_eq!(old.history.cut, MAX_CHANGES);
        assert!(old.history.review.is_none());
    }

    #[test]
    fn the_journal_stays_bounded() {
        let dir = TempDir::new();
        let state = StateStore::open(dir.path()).expect("state");
        let mut report = Report::new("posters", false);
        report.duration = Duration::from_millis(1500);
        for at in 0..MAX_CHANGES + 7 {
            report.change(Change::new("rotate", format!("title {at}")).swap(None, "https://a/b"));
        }
        for at in 0..MAX_ERRORS + 3 {
            report.error(format_args!("error {at} with secret-value inside"));
        }
        let started: Timestamp = "2026-12-18T03:30:00Z".parse().expect("timestamp");
        let run = Run::new(&report, started, Trigger::Manual, |text| {
            text.replace("secret-value", "[redacted]")
        });
        assert_eq!((run.changes.len(), run.cut), (MAX_CHANGES, 7));
        assert_eq!((run.errors.len(), run.errors_cut), (MAX_ERRORS, 3));
        assert!(run.errors.iter().all(|error| !error.contains("secret")));

        record(&state, run.clone());
        let mut journal: Journal = state.load(JOURNAL_FILE).expect("journal");
        assert_eq!(journal.runs.len(), 1);
        for _ in 0..MAX_RUNS + 10 {
            journal.push(run.clone());
        }
        assert!(journal.runs.len() * MAX_CHANGES <= MAX_KEPT_CHANGES);
        let mut quiet = run.clone();
        quiet.changes.clear();
        for _ in 0..MAX_RUNS + 10 {
            journal.push(quiet.clone());
        }
        assert_eq!(journal.runs.len(), MAX_RUNS);
    }
}
