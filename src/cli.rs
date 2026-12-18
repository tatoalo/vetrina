use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::anyhow;
use jiff::Timestamp;
use tracing::warn;

use crate::app::App;
use crate::config::Config;
use crate::jellyfin::{Mode, SUPPORTED_MAJOR_VERSION};
use crate::job::{Cancel, Job, registry};
use crate::journal::Trigger;
use crate::model::ItemKind;
use crate::report::describe;
use crate::scheduler::{self, HEARTBEAT_STALE_AFTER};
use crate::secret::{
    IMAGE_API_KEY, JELLYFIN_API_KEY, LLM_API_KEY, MDBLIST_API_KEY, Secret, Secrets,
};
use crate::state::{self, Lock};

const USAGE: &str = "\
Usage: vetrina [--config <path>] <command>

Commands:
  run [--dry-run]              run the scheduler until SIGTERM or SIGINT
  once <job|all> [--dry-run]   run one job, or every enabled scheduled job, now and print the report
  jobs                         list the jobs, their schedules and next run times
  check                        validate the config and the connection to Jellyfin
  health                       exit 0 when the daemon heartbeat is fresh

Options:
  -c, --config <path>   config file (default: $VETRINA_CONFIG, then /config/vetrina.toml)
      --dry-run         log what would change without changing anything
  -h, --help            show this help
  -V, --version         show the version
";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run { dry_run: bool },
    Once { job: String, dry_run: bool },
    Jobs,
    Check,
    Health,
    Help,
    Version,
}

#[derive(Debug)]
struct Args {
    config: Option<PathBuf>,
    command: Command,
}

pub fn main() -> ExitCode {
    let args = match parse(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("vetrina: {message}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match args.command {
        Command::Help => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Command::Version => {
            println!("vetrina {}", crate::VERSION);
            return ExitCode::SUCCESS;
        }
        Command::Health => return health(args.config),
        _ => {}
    }
    crate::logging::init();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("vetrina: cannot start the runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(dispatch(args));
    runtime.shutdown_background();
    result.unwrap_or_else(|error| {
        eprintln!("vetrina: {}", describe(error.as_ref()));
        ExitCode::FAILURE
    })
}

fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let mut config = None;
    let mut dry_run = false;
    let mut help = false;
    let mut version = false;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        let arg = arg
            .into_string()
            .map_err(|arg| format!("argument {arg:?} is not valid UTF-8"))?;
        match arg.as_str() {
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            "--dry-run" => dry_run = true,
            "-c" | "--config" => {
                let path = args.next().ok_or("--config needs a path")?;
                config = Some(PathBuf::from(path));
            }
            other => match other.strip_prefix("--config=") {
                Some(path) => config = Some(PathBuf::from(path)),
                None if other.starts_with('-') => return Err(format!("unknown option `{other}`")),
                None => positional.push(arg),
            },
        }
    }
    let command = if help {
        Command::Help
    } else if version {
        Command::Version
    } else {
        let words: Vec<&str> = positional.iter().map(String::as_str).collect();
        match words.as_slice() {
            [] => return Err("missing command".into()),
            ["run"] => Command::Run { dry_run },
            ["once", job] => Command::Once {
                job: (*job).to_owned(),
                dry_run,
            },
            ["once"] => return Err("`once` needs a job name or `all`".into()),
            ["jobs"] => Command::Jobs,
            ["check"] => Command::Check,
            ["health"] => Command::Health,
            ["help"] => Command::Help,
            _ => return Err(format!("unexpected arguments `{}`", positional.join(" "))),
        }
    };
    if dry_run && !matches!(command, Command::Run { .. } | Command::Once { .. }) {
        return Err("--dry-run only applies to `run` and `once`".into());
    }
    Ok(Args { config, command })
}

async fn dispatch(args: Args) -> anyhow::Result<ExitCode> {
    let path = Config::path_from_env(args.config);
    let config = Config::load(&path)?;
    match args.command {
        Command::Run { dry_run } => {
            scheduler::run(&build_app(config)?, dry_run).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Once { job, dry_run } => once(&build_app(config)?, &job, dry_run).await,
        Command::Jobs => {
            print_jobs(&config, &registry(&config)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Check => check(&path, config).await,
        Command::Health | Command::Help | Command::Version => Ok(ExitCode::SUCCESS),
    }
}

fn build_app(config: Config) -> anyhow::Result<App> {
    let api_key = Secret::require_env(JELLYFIN_API_KEY)?;
    App::new(config, api_key, Secrets::from_env())
}

async fn once(app: &App, name: &str, dry_run: bool) -> anyhow::Result<ExitCode> {
    let selected: Vec<&Job> = if name == "all" {
        app.jobs()
            .iter()
            .filter(|job| job.enabled && !job.spec.is_manual())
            .collect()
    } else {
        let job = app.job(name).ok_or_else(|| {
            let known: Vec<&str> = app.jobs().iter().map(|job| job.spec.name()).collect();
            anyhow!("unknown job `{name}`; known jobs: {}", known.join(", "))
        })?;
        if !job.enabled {
            warn!(
                job = name,
                "the {} module is disabled; running it because it was named explicitly", job.module
            );
        }
        vec![job]
    };
    if selected.is_empty() {
        println!("no jobs are enabled");
        return Ok(ExitCode::SUCCESS);
    }
    let lock = app.state().try_lock(Lock::Jobs)?;
    let mut ok = true;
    for job in selected {
        lock.claim(job.spec.name());
        let started = Timestamp::now();
        let report = app.execute(job, dry_run, &Cancel::default()).await;
        app.record(&report, started, Trigger::Manual);
        print!("{report}");
        ok &= report.is_ok();
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

async fn check(path: &Path, config: Config) -> anyhow::Result<ExitCode> {
    println!("config     {}", path.display());
    println!("timezone   {}", config.timezone);
    let app = build_app(config)?;
    app.state().save_bytes("check.probe", b"ok")?;
    app.state().remove("check.probe")?;
    println!("state dir  {} (writable)", app.state().dir().display());
    let presence = |var| match Secret::from_env(var) {
        Some(_) => "set",
        None => "not set",
    };
    println!(
        "secrets    {JELLYFIN_API_KEY} set, {MDBLIST_API_KEY} {}, {LLM_API_KEY} {}, {IMAGE_API_KEY} {}",
        presence(MDBLIST_API_KEY),
        presence(LLM_API_KEY),
        presence(IMAGE_API_KEY)
    );
    let client = app.connect(Mode::DryRun).await?;
    let server = client.server();
    println!(
        "jellyfin   {} ({} {}, \"{}\")",
        app.config().jellyfin.url,
        server.product_name,
        server.version,
        server.server_name
    );
    if server.major_version() != Some(SUPPORTED_MAJOR_VERSION) {
        println!("           warning: vetrina targets Jellyfin {SUPPORTED_MAJOR_VERSION}");
    }
    for library in client.libraries() {
        let movies = client.count(library, &[ItemKind::Movie]).await?;
        let series = client.count(library, &[ItemKind::Series]).await?;
        println!(
            "library    {} ({}): {movies} movies, {series} series",
            library.name(),
            library.collection_type().unwrap_or("mixed")
        );
    }
    print_jobs(app.config(), app.jobs());
    Ok(ExitCode::SUCCESS)
}

fn print_jobs(config: &Config, jobs: &[Job]) {
    let tz = config.timezone.tz();
    let now = Timestamp::now();
    let width = jobs
        .iter()
        .map(|job| job.spec.name().len())
        .max()
        .unwrap_or(0);
    for job in jobs {
        let next = match (job.enabled, job.spec.next_run(tz, now)) {
            _ if job.spec.is_manual() => "only when named".to_owned(),
            (false, _) => "-".to_owned(),
            (true, None) => "never".to_owned(),
            (true, Some(next)) => next.strftime("%Y-%m-%d %H:%M %Z").to_string(),
        };
        println!(
            "job        {:width$}  {:8}  {:14}  next {next}",
            job.spec.name(),
            if job.enabled { "enabled" } else { "disabled" },
            job.spec
                .schedule()
                .map_or("manual", |schedule| schedule.as_str()),
        );
    }
}

fn health(config: Option<PathBuf>) -> ExitCode {
    let path = Config::path_from_env(config);
    let state_dir = match Config::load(&path) {
        Ok(config) => config.state_dir,
        Err(error) => {
            println!("unhealthy: {}", describe(&error));
            return ExitCode::FAILURE;
        }
    };
    match state::heartbeat_age(&state_dir) {
        Ok(age) if age <= HEARTBEAT_STALE_AFTER => {
            println!("healthy: heartbeat {}s ago", age.as_secs());
            ExitCode::SUCCESS
        }
        Ok(age) => {
            println!("unhealthy: heartbeat {}s ago", age.as_secs());
            ExitCode::FAILURE
        }
        Err(error) => {
            println!("unhealthy: {error}");
            ExitCode::FAILURE
        }
    }
}
