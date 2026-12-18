use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tracing::{info, warn};

const HEARTBEAT_FILE: &str = ".heartbeat";
const STALE_TEMP_AFTER: Duration = Duration::from_secs(600);
const SWEEP_DEPTH: u8 = 4;

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error(
        "invalid state file name `{0}`: use relative paths of letters, digits, `.`, `_` and `-` that do not start with `.`"
    )]
    Name(String),
    #[error("{}: {source}", .path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{}: {source}", .path.display())]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("{}: {reason}", .path.display())]
    Invalid { path: PathBuf, reason: String },
    #[error("{}: {what}", .path.display())]
    Locked { path: PathBuf, what: &'static str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lock {
    Daemon,
    Jobs,
}

impl Lock {
    const fn file(self) -> &'static str {
        match self {
            Self::Daemon => ".daemon.lock",
            Self::Jobs => ".jobs.lock",
        }
    }

    const fn held(self) -> &'static str {
        match self {
            Self::Daemon => "another vetrina daemon is running against this state directory",
            Self::Jobs => "another vetrina job is running against this state directory",
        }
    }
}

#[derive(Debug)]
pub struct StateLock {
    file: File,
}

impl StateLock {
    pub fn claim(&self, holder: &str) {
        if let Err(error) = self
            .file
            .set_len(0)
            .and_then(|()| self.file.write_all_at(holder.as_bytes(), 0))
        {
            warn!(%error, "cannot note who holds the lock");
        }
    }
}

#[derive(Debug, Clone)]
pub struct StateStore {
    dir: Arc<Path>,
}

impl StateStore {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StateError> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir).map_err(|source| io_error(dir, source))?;
        sweep_temp_files(dir, SWEEP_DEPTH);
        Ok(Self {
            dir: Arc::from(dir),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self, name: &str) -> Result<PathBuf, StateError> {
        if valid_name(name) {
            Ok(self.dir.join(name))
        } else {
            Err(StateError::Name(name.to_owned()))
        }
    }

    pub fn load<T: DeserializeOwned + Default>(&self, name: &str) -> Result<T, StateError> {
        Ok(self.load_opt(name)?.unwrap_or_default())
    }

    pub fn load_opt<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, StateError> {
        let path = self.path(name)?;
        let Some(bytes) = read_optional(&path)? else {
            return Ok(None);
        };
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|source| StateError::Json { path, source })
    }

    pub fn save<T: Serialize + ?Sized>(&self, name: &str, value: &T) -> Result<(), StateError> {
        let path = self.path(name)?;
        let bytes = serde_json::to_vec_pretty(value).map_err(|source| StateError::Json {
            path: path.clone(),
            source,
        })?;
        write_atomic(&path, &bytes)
    }

    pub fn load_bytes(&self, name: &str) -> Result<Option<Vec<u8>>, StateError> {
        read_optional(&self.path(name)?)
    }

    pub fn save_bytes(&self, name: &str, bytes: &[u8]) -> Result<(), StateError> {
        write_atomic(&self.path(name)?, bytes)
    }

    pub fn remove(&self, name: &str) -> Result<bool, StateError> {
        let path = self.path(name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(StateError::Io { path, source }),
        }
    }

    pub fn invalid(&self, name: &str, reason: impl Into<String>) -> StateError {
        StateError::Invalid {
            path: self.dir.join(name),
            reason: reason.into(),
        }
    }

    pub fn try_lock(&self, lock: Lock) -> Result<StateLock, StateError> {
        let (path, file) = self.lock_file(lock)?;
        match file.try_lock() {
            Ok(()) => Ok(StateLock { file }),
            Err(TryLockError::WouldBlock) => Err(StateError::Locked {
                path,
                what: lock.held(),
            }),
            Err(TryLockError::Error(source)) => Err(StateError::Io { path, source }),
        }
    }

    pub async fn lock(&self, lock: Lock) -> Result<StateLock, StateError> {
        let (path, file) = self.lock_file(lock)?;
        tokio::task::spawn_blocking(move || file.lock().map(|()| StateLock { file }))
            .await
            .map_err(io::Error::other)
            .and_then(|locked| locked)
            .map_err(|source| StateError::Io { path, source })
    }

    pub fn holder(&self, lock: Lock) -> Option<String> {
        let text = fs::read_to_string(self.dir.join(lock.file())).ok()?;
        let holder = text.trim();
        (!holder.is_empty()).then(|| holder.to_owned())
    }

    pub fn touch_heartbeat(&self) -> Result<(), StateError> {
        let path = self.dir.join(HEARTBEAT_FILE);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(SystemTime::now()))
            .map_err(|source| StateError::Io { path, source })
    }

    pub(crate) fn reserved_path(&self, name: &'static str) -> PathBuf {
        self.dir.join(name)
    }

    fn lock_file(&self, lock: Lock) -> Result<(PathBuf, File), StateError> {
        let path = self.dir.join(lock.file());
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| io_error(&path, source))?;
        Ok((path, file))
    }
}

pub fn heartbeat_age(state_dir: &Path) -> Result<Duration, StateError> {
    let path = state_dir.join(HEARTBEAT_FILE);
    let modified = fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .map_err(|source| io_error(&path, source))?;
    Ok(SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO))
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), StateError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let written = fs::create_dir_all(parent)
        .and_then(|()| File::create(&temp))
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&temp, path))
        .and_then(|()| File::open(parent)?.sync_all());
    written.map_err(|source| {
        let _ = fs::remove_file(&temp);
        io_error(path, source)
    })
}

fn sweep_temp_files(dir: &Path, depth: u8) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            if depth > 0 {
                sweep_temp_files(&path, depth - 1);
            }
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let stale = kind.is_file()
            && name.starts_with('.')
            && name.ends_with(".tmp")
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= STALE_TEMP_AFTER);
        if stale {
            match fs::remove_file(&path) {
                Ok(()) => info!(path = %path.display(), "removed a leftover temporary state file"),
                Err(error) => {
                    warn!(path = %path.display(), %error, "cannot remove a leftover temporary state file")
                }
            }
        }
    }
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, StateError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error(path, source)),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.split('/').all(|segment| {
            !segment.is_empty()
                && !segment.starts_with('.')
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

fn io_error(path: &Path, source: io::Error) -> StateError {
    StateError::Io {
        path: path.to_path_buf(),
        source,
    }
}
