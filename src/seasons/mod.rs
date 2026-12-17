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
            schedule: Schedule::parse("0 5 * * *").expect("default seasons schedule"),
        }
    }
}

pub fn jobs(config: &Config) -> Vec<JobSpec> {
    vec![JobSpec::new("seasons", &config.schedule, sync)]
}

async fn sync(ctx: &Context) -> anyhow::Result<Report> {
    Ok(ctx.report())
}
