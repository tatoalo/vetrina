use std::pin::pin;
use std::time::Duration;

use jiff::Timestamp;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

use crate::app::App;
use crate::jellyfin::Mode;
use crate::job::{Cancel, Job};
use crate::journal::Trigger;
use crate::report::{Report, describe};
use crate::state::Lock;
use crate::web;

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);
pub const HEARTBEAT_STALE_AFTER: Duration = Duration::from_secs(180);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(8);
const IDLE_WAKE: Duration = Duration::from_secs(3600);

pub struct Shutdown {
    terminate: Signal,
    interrupt: Signal,
}

impl Shutdown {
    pub fn install() -> std::io::Result<Self> {
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    pub async fn recv(&mut self) {
        tokio::select! {
            _ = self.terminate.recv() => {}
            _ = self.interrupt.recv() => {}
        }
    }
}

pub async fn run(app: &App, dry_run: bool) -> anyhow::Result<()> {
    let _daemon = app.state().try_lock(Lock::Daemon)?;
    let _dashboard = if app.config().web.enabled {
        Some(web::start(app, dry_run).await?)
    } else {
        None
    };
    let mut shutdown = Shutdown::install()?;
    app.state().touch_heartbeat()?;
    let mut last_beat = Instant::now();
    probe(app).await;

    let tz = app.config().timezone.clone();
    let mut queue: Vec<(Timestamp, &Job)> = Vec::new();
    for job in app.jobs().iter().filter(|job| job.enabled) {
        let Some(schedule) = job.spec.schedule() else {
            continue;
        };
        match job.spec.next_run(tz.tz(), Timestamp::now()) {
            Some(next) => {
                info!(job = job.spec.name(), %schedule, next = %next, "scheduled");
                queue.push((next.timestamp(), job));
            }
            None => warn!(job = job.spec.name(), "schedule never fires; job ignored"),
        }
    }
    if queue.is_empty() {
        warn!("no jobs are enabled; idling");
    }

    loop {
        let now = Timestamp::now();
        let due = queue
            .iter()
            .enumerate()
            .filter(|(_, (at, _))| *at <= now)
            .min_by_key(|(_, (at, _))| *at)
            .map(|(index, _)| index);
        if let Some(index) = due {
            let job = queue[index].1;
            let finished = run_job(app, job, dry_run, &mut shutdown).await;
            last_beat = beat(app);
            match job.spec.next_run(tz.tz(), Timestamp::now()) {
                Some(next) => {
                    debug!(job = job.spec.name(), next = %next, "rescheduled");
                    queue[index].0 = next.timestamp();
                }
                None => {
                    queue.remove(index);
                }
            }
            if !finished {
                info!("shut down");
                return Ok(());
            }
            continue;
        }

        if last_beat.elapsed() >= HEARTBEAT_INTERVAL {
            last_beat = beat(app);
        }
        let until_job = queue
            .iter()
            .map(|(at, _)| Duration::try_from(now.duration_until(*at)).unwrap_or(Duration::ZERO))
            .min()
            .unwrap_or(IDLE_WAKE);
        let until_beat = HEARTBEAT_INTERVAL.saturating_sub(last_beat.elapsed());
        tokio::select! {
            () = shutdown.recv() => {
                info!("shut down");
                return Ok(());
            }
            () = sleep(until_job.min(until_beat)) => {}
        }
    }
}

async fn run_job(app: &App, job: &Job, dry_run: bool, shutdown: &mut Shutdown) -> bool {
    let name = job.spec.name();
    let mut locking = pin!(app.state().lock(Lock::Jobs));
    let _lock = loop {
        tokio::select! {
            lock = &mut locking => match lock {
                Ok(lock) => {
                    lock.claim(name);
                    break lock;
                }
                Err(error) => {
                    warn!(job = name, %error, "cannot take the job lock; skipping this run");
                    return true;
                }
            },
            () = sleep(HEARTBEAT_INTERVAL) => {
                beat(app);
                info!(job = name, "still waiting for another vetrina run to finish");
            }
            () = shutdown.recv() => return false,
        }
    };
    info!(job = name, "job started");
    let started = Timestamp::now();
    let cancel = Cancel::default();
    let mut execution = pin!(app.execute_from(job, dry_run, &cancel, Trigger::Scheduled));
    let mut deadline: Option<Instant> = None;
    loop {
        let grace = sleep_until(deadline.unwrap_or_else(|| Instant::now() + IDLE_WAKE));
        tokio::select! {
            report = &mut execution => {
                log_report(&report);
                app.record(&report, started, Trigger::Scheduled);
                return deadline.is_none();
            }
            () = sleep(HEARTBEAT_INTERVAL) => {
                beat(app);
            }
            () = shutdown.recv(), if deadline.is_none() => {
                warn!(job = name, "shutdown requested; letting the job stop");
                cancel.cancel();
                deadline = Some(Instant::now() + SHUTDOWN_GRACE);
            }
            () = grace, if deadline.is_some() => {
                warn!(job = name, "job did not stop in time; abandoned");
                return false;
            }
        }
    }
}

fn log_report(report: &Report) {
    for change in &report.changes {
        debug!(
            job = report.job,
            action = change.action,
            subject = %change.subject,
            item = ?change.item,
            detail = change.detail.as_deref().unwrap_or(""),
            "change"
        );
    }
    for error in &report.errors {
        warn!(job = report.job, %error, "job error");
    }
    info!("{}", report.summary());
}

fn beat(app: &App) -> Instant {
    if let Err(error) = app.state().touch_heartbeat() {
        warn!(%error, "cannot touch the heartbeat file");
    }
    Instant::now()
}

async fn probe(app: &App) {
    match app.connect(Mode::DryRun).await {
        Ok(client) => {
            let libraries: Vec<&str> = client.libraries().iter().map(|lib| lib.name()).collect();
            info!(
                server = %client.server().server_name,
                version = %client.server().version,
                libraries = ?libraries,
                "connected to Jellyfin"
            );
        }
        Err(error) => warn!(
            error = %describe(&error),
            "Jellyfin is not reachable yet; jobs will retry when they run"
        ),
    }
}
