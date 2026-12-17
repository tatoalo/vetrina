use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::prelude::*;

pub const LOG_ENV: &str = "VETRINA_LOG";

pub fn init() {
    let configured = std::env::var(LOG_ENV).ok();
    let parsed = configured.as_deref().map(str::parse::<Targets>);
    let filter = match &parsed {
        Some(Ok(targets)) => targets.clone(),
        _ => Targets::new().with_default(Level::INFO),
    };
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .compact()
                .with_writer(std::io::stderr),
        )
        .with(filter)
        .init();
    if let Some(Err(error)) = parsed {
        tracing::warn!(%error, "ignoring invalid {LOG_ENV}; using info");
    }
}
