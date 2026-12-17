#![forbid(unsafe_code)]

pub mod model;
pub mod report;
pub mod schedule;
pub mod secret;
pub mod state;
pub mod verdicts;

pub const VERSION: &str = match option_env!("VETRINA_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => "dev",
};
