use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::model::ItemId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub action: &'static str,
    pub subject: String,
    pub item: Option<ItemId>,
    pub detail: Option<String>,
    pub swap: Option<Swap>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Swap {
    pub from: Option<String>,
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_thumb: Option<String>,
}

impl Change {
    pub fn new(action: &'static str, subject: impl Into<String>) -> Self {
        Self {
            action,
            subject: subject.into(),
            item: None,
            detail: None,
            swap: None,
        }
    }

    pub fn item(mut self, id: ItemId) -> Self {
        self.item = Some(id);
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    pub fn swap(mut self, from: Option<String>, to: impl Into<String>) -> Self {
        self.swap = Some(Swap {
            from,
            to: to.into(),
            from_thumb: None,
            to_thumb: None,
        });
        self
    }

    pub fn thumbs(mut self, from: Option<String>, to: Option<String>) -> Self {
        if let Some(swap) = &mut self.swap {
            swap.from_thumb = from;
            swap.to_thumb = to;
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    pub(crate) history: crate::curator::history::History,
    pub job: &'static str,
    pub dry_run: bool,
    pub changes: Vec<Change>,
    pub skipped: u64,
    pub aside: usize,
    pub errors: Vec<String>,
    pub duration: Duration,
}

impl Report {
    pub fn new(job: &'static str, dry_run: bool) -> Self {
        Self {
            job,
            history: Default::default(),
            dry_run,
            changes: Vec::new(),
            skipped: 0,
            aside: 0,
            errors: Vec::new(),
            duration: Duration::ZERO,
        }
    }

    pub fn change(&mut self, change: Change) {
        self.changes.push(change);
    }

    pub fn skip(&mut self) {
        self.skipped += 1;
    }

    pub fn skip_many(&mut self, count: u64) {
        self.skipped += count;
    }

    pub fn error(&mut self, error: impl fmt::Display) {
        self.errors.push(error.to_string());
    }

    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }

    pub fn summary(&self) -> String {
        let aside = if self.aside > 0 {
            format!(", {} set aside", self.aside)
        } else {
            String::new()
        };
        format!(
            "{}{}: {} {}, {} skipped{aside}, {} {} in {:.1}s",
            self.job,
            if self.dry_run { " (dry run)" } else { "" },
            self.changes.len(),
            plural(self.changes.len(), "change", "changes"),
            self.skipped,
            self.errors.len(),
            plural(self.errors.len(), "error", "errors"),
            self.duration.as_secs_f64(),
        )
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{}", self.summary())?;
        let width = self
            .changes
            .iter()
            .map(|change| change.action.len())
            .max()
            .unwrap_or(0);
        for change in &self.changes {
            write!(f, "  {:width$}  {}", change.action, change.subject)?;
            if let Some(id) = change.item {
                write!(f, "  [{id}]")?;
            }
            if let Some(detail) = &change.detail {
                write!(f, "  {detail}")?;
            }
            writeln!(f)?;
        }
        for error in &self.errors {
            writeln!(f, "  error: {error}")?;
        }
        Ok(())
    }
}

pub fn describe(error: &(dyn std::error::Error + 'static)) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(next) = cause {
        let message = next.to_string();
        if !text.contains(&message) {
            text.push_str(": ");
            text.push_str(&message);
        }
        cause = next.source();
    }
    text
}

fn plural(count: usize, one: &'static str, many: &'static str) -> &'static str {
    if count == 1 { one } else { many }
}
