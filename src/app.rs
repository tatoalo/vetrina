use std::sync::Arc;
use std::time::Instant;

use jiff::Timestamp;

use crate::config::Config;
use crate::http::Http;
use crate::jellyfin::{self, Client, Mode, Settings};
use crate::job::{Cancel, Context, Job, registry};
use crate::journal::{self, Run, Trigger};
use crate::report::{Report, describe};
use crate::secret::{Secret, Secrets};
use crate::state::StateStore;

#[derive(Debug)]
pub struct App {
    config: Arc<Config>,
    http: Http,
    jellyfin_api_key: Secret,
    secrets: Arc<Secrets>,
    state: StateStore,
    jobs: Vec<Job>,
}

impl App {
    pub fn new(config: Config, jellyfin_api_key: Secret, secrets: Secrets) -> anyhow::Result<Self> {
        let http = with_known_secrets(Http::new(&config.http)?, &jellyfin_api_key, &secrets);
        let state = StateStore::open(&config.state_dir)?;
        let jobs = registry(&config)?;
        Ok(Self {
            config: Arc::new(config),
            http,
            jellyfin_api_key,
            secrets: Arc::new(secrets),
            state,
            jobs,
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn state(&self) -> &StateStore {
        &self.state
    }

    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }

    pub fn job(&self, name: &str) -> Option<&Job> {
        self.jobs.iter().find(|job| job.spec.name() == name)
    }

    pub(crate) fn shared_config(&self) -> Arc<Config> {
        Arc::clone(&self.config)
    }

    pub(crate) fn redacting(&self, http: Http) -> Http {
        with_known_secrets(http, &self.jellyfin_api_key, &self.secrets)
    }

    pub(crate) fn settings(&self) -> Settings {
        Settings::new(&self.config.jellyfin, self.jellyfin_api_key.clone())
    }

    pub fn record(&self, report: &Report, started: Timestamp, trigger: Trigger) {
        let run = Run::new(report, started, trigger, |text| self.http.redact_text(text));
        journal::record(&self.state, run);
    }

    pub async fn connect(&self, mode: Mode) -> Result<Client, jellyfin::Error> {
        Client::connect(self.http.clone(), self.settings(), mode, &self.state).await
    }

    pub async fn context(
        &self,
        job: &'static str,
        dry_run: bool,
        cancel: Cancel,
    ) -> Result<Context, jellyfin::Error> {
        let dry_run = dry_run || self.config.dry_run;
        let mode = if dry_run { Mode::DryRun } else { Mode::Live };
        let module = job.split('.').next().unwrap_or(job);
        let jellyfin = self.connect(mode).await?.scoped(module);
        Ok(Context {
            job,
            trigger: Trigger::Manual,
            dry_run,
            config: Arc::clone(&self.config),
            jellyfin,
            state: self.state.clone(),
            http: self.http.clone(),
            secrets: Arc::clone(&self.secrets),
            now: self.config.timezone.now(),
            cancel,
        })
    }

    pub async fn execute(&self, job: &Job, dry_run: bool, cancel: &Cancel) -> Report {
        self.execute_from(job, dry_run, cancel, Trigger::Manual)
            .await
    }

    pub(crate) async fn execute_from(
        &self,
        job: &Job,
        dry_run: bool,
        cancel: &Cancel,
        trigger: Trigger,
    ) -> Report {
        let started = Instant::now();
        let name = job.spec.name();
        let dry_run = dry_run || self.config.dry_run;
        let mut report = match self.context(name, dry_run, cancel.clone()).await {
            Ok(mut ctx) => {
                ctx.trigger = trigger;
                match job.spec.run(&ctx).await {
                    Ok(report) => report,
                    Err(error) => {
                        let mut report = ctx.report();
                        report.error(describe(error.as_ref()));
                        report
                    }
                }
            }
            Err(error) => {
                let mut report = Report::new(name, dry_run);
                match error {
                    jellyfin::Error::State(error) => report.error(format_args!(
                        "cannot read vetrina's state: {}",
                        describe(&error)
                    )),
                    error => {
                        report.error(format_args!("cannot reach Jellyfin: {}", describe(&error)))
                    }
                }
                report
            }
        };
        report.job = name;
        report.dry_run = dry_run;
        report.duration = started.elapsed();
        report
    }
}

fn with_known_secrets(http: Http, jellyfin_api_key: &Secret, secrets: &Secrets) -> Http {
    http.with_secrets(
        [
            Some(jellyfin_api_key),
            secrets.mdblist_api_key().ok(),
            secrets.llm_api_key(),
            secrets.image_api_key(),
        ]
        .into_iter()
        .flatten(),
    )
}
