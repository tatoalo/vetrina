use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};

use crate::config::Config;
use crate::http::Http;
use crate::jellyfin::Client;
use crate::report::Report;
use crate::schedule::Schedule;
use crate::secret::Secrets;
use crate::state::StateStore;

pub type JobFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<Report>> + 'a>>;

type Runner = Box<dyn for<'a> Fn(&'a Context) -> JobFuture<'a>>;

pub struct JobSpec {
    name: &'static str,
    schedule: Option<Schedule>,
    runner: Runner,
}

impl JobSpec {
    pub fn new<F>(name: &'static str, schedule: &Schedule, run: F) -> Self
    where
        F: AsyncFn(&Context) -> anyhow::Result<Report> + 'static,
    {
        Self::build(name, Some(schedule.clone()), run)
    }

    pub fn manual<F>(name: &'static str, run: F) -> Self
    where
        F: AsyncFn(&Context) -> anyhow::Result<Report> + 'static,
    {
        Self::build(name, None, run)
    }

    fn build<F>(name: &'static str, schedule: Option<Schedule>, run: F) -> Self
    where
        F: AsyncFn(&Context) -> anyhow::Result<Report> + 'static,
    {
        let run = Rc::new(run);
        Self {
            name,
            schedule,
            runner: erase(move |ctx| {
                let run = Rc::clone(&run);
                Box::pin(async move { run(ctx).await })
            }),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn schedule(&self) -> Option<&Schedule> {
        self.schedule.as_ref()
    }

    pub fn is_manual(&self) -> bool {
        self.schedule.is_none()
    }

    pub fn run<'a>(&self, ctx: &'a Context) -> JobFuture<'a> {
        (self.runner)(ctx)
    }

    pub fn next_run(&self, tz: &TimeZone, after: Timestamp) -> Option<ZonedDateTime> {
        self.schedule
            .as_ref()?
            .next_after(&after.to_zoned_datetime(tz.clone()))
    }
}

impl fmt::Debug for JobSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobSpec")
            .field("name", &self.name)
            .field("schedule", &self.schedule)
            .finish_non_exhaustive()
    }
}

fn erase<G>(runner: G) -> Runner
where
    G: for<'a> Fn(&'a Context) -> JobFuture<'a> + 'static,
{
    Box::new(runner)
}

#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub struct Context {
    pub(crate) job: &'static str,
    pub(crate) dry_run: bool,
    pub(crate) trigger: crate::journal::Trigger,
    pub(crate) config: Arc<Config>,
    pub(crate) jellyfin: Client,
    pub(crate) state: StateStore,
    pub(crate) http: Http,
    pub(crate) secrets: Arc<Secrets>,
    pub(crate) now: ZonedDateTime,
    pub(crate) cancel: Cancel,
}

impl Context {
    pub fn job(&self) -> &'static str {
        self.job
    }

    pub fn dry_run(&self) -> bool {
        self.dry_run
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn jellyfin(&self) -> &Client {
        &self.jellyfin
    }

    pub fn state(&self) -> &StateStore {
        &self.state
    }

    pub fn http(&self) -> &Http {
        &self.http
    }

    pub fn secrets(&self) -> &Secrets {
        &self.secrets
    }

    pub fn now(&self) -> &ZonedDateTime {
        &self.now
    }

    pub fn timezone(&self) -> &TimeZone {
        self.config.timezone.tz()
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn report(&self) -> Report {
        Report::new(self.job, self.dry_run)
    }
}

#[derive(Debug)]
pub struct Job {
    pub module: &'static str,
    pub enabled: bool,
    pub spec: JobSpec,
}

pub fn registry(config: &Config) -> anyhow::Result<Vec<Job>> {
    let modules = [
        (
            "posters",
            config.posters.enabled,
            crate::posters::jobs(&config.posters),
        ),
        (
            "seasons",
            config.seasons.enabled,
            crate::seasons::jobs(&config.seasons),
        ),
        (
            "curator",
            config.curator.enabled,
            crate::curator::jobs(&config.curator),
        ),
        (
            "covers",
            config.covers.enabled,
            crate::covers::jobs(&config.covers),
        ),
    ];
    let mut jobs: Vec<Job> = Vec::new();
    for (module, enabled, specs) in modules {
        for spec in specs {
            let name = spec.name();
            let valid = !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b));
            if !valid || name == "all" || jobs.iter().any(|job| job.spec.name() == name) {
                anyhow::bail!(
                    "module {module} registers an invalid or duplicate job name `{name}`"
                );
            }
            jobs.push(Job {
                module,
                enabled,
                spec,
            });
        }
    }
    Ok(jobs)
}
