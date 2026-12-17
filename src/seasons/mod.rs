use serde::Deserialize;

use crate::job::{Context, JobSpec};
use crate::model::SeasonKey;
use crate::report::Report;
use crate::schedule::Schedule;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub schedule: Schedule,
    pub season: Vec<Season>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Season {
    pub key: SeasonKey,
    pub name: String,
    pub hint: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: Schedule::parse("0 5 * * *").expect("default seasons schedule"),
            season: Vec::new(),
        }
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![JobSpec::new("seasons", &config.schedule, sync)]
}

async fn sync(ctx: &Context) -> anyhow::Result<Report> {
    Ok(ctx.report())
}
