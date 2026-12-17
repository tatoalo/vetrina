#![forbid(unsafe_code)]

pub mod app;
pub mod cli;
pub mod config;
pub mod curator;
pub mod http;
pub mod jellyfin;
pub mod job;
mod logging;
pub mod model;
pub mod posters;
pub mod report;
pub mod schedule;
pub mod scheduler;
pub mod seasons;
pub mod secret;
pub mod state;
#[cfg(test)]
mod testkit;
pub mod verdicts;

pub const VERSION: &str = match option_env!("VETRINA_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => "dev",
};
