use serde::Deserialize;

use crate::job::{Context, JobSpec};
use crate::report::Report;
use crate::schedule::Schedule;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub classify_schedule: Schedule,
    pub shelves_schedule: Schedule,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            classify_schedule: Schedule::parse("0 3 * * *").expect("default classify schedule"),
            shelves_schedule: Schedule::parse("30 5 * * 1").expect("default shelves schedule"),
        }
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![
        JobSpec::new("curator.classify", &config.classify_schedule, classify),
        JobSpec::new("curator.shelves", &config.shelves_schedule, shelves),
    ]
}

async fn classify(ctx: &Context) -> anyhow::Result<Report> {
    Ok(ctx.report())
}

async fn shelves(ctx: &Context) -> anyhow::Result<Report> {
    Ok(ctx.report())
}
