use serde::Deserialize;

use crate::job::{Context, JobSpec};
use crate::report::Report;
use crate::schedule::Schedule;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub schedule: Schedule,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            schedule: Schedule::parse("30 4 * * *").expect("default posters schedule"),
        }
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![JobSpec::new("posters", &config.schedule, rotate)]
}

async fn rotate(ctx: &Context) -> anyhow::Result<Report> {
    Ok(ctx.report())
}
