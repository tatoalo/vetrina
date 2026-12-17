use reqwest::{Method, StatusCode};

use crate::model::{ImageType, ItemId, ItemKind};
use crate::state::StateError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{method} {path}: {source}")]
    Transport {
        method: Method,
        path: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{method} {path}: HTTP {status}{detail}")]
    Status {
        method: Method,
        path: String,
        status: StatusCode,
        detail: String,
    },
    #[error("{path}: unexpected response: {source}")]
    Decode {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("refused: {0}")]
    Refused(#[from] Refusal),
    #[error("allow-listed libraries not found on the server: {}", .0.join(", "))]
    MissingLibraries(Vec<String>),
    #[error("library `{0}` is not allow-listed")]
    UnknownLibrary(String),
    #[error(
        "Jellyfin put \"{name}\" into the existing collection {id} instead of creating a new one; vetrina did not take it over, check that collection by hand"
    )]
    Collided { id: ItemId, name: String },
    #[error(
        "Jellyfin removed the collection {id} but its folder {path} stayed on disk, so the next library scan would bring the collection back; remove that folder by hand"
    )]
    Lingering { id: ItemId, path: String },
    #[error(
        "Jellyfin returned {received} bytes for the {kind} image of {id}, which is stored as {stored} bytes, so the stored file could not be read unchanged"
    )]
    Altered {
        id: ItemId,
        kind: ImageType,
        stored: u64,
        received: usize,
    },
    #[error("unsupported request: {0}")]
    Unsupported(&'static str),
    #[error(transparent)]
    State(#[from] StateError),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    #[error("{id} is a {kind}, only collections (BoxSet) can be deleted")]
    NotACollection { id: ItemId, kind: ItemKind },
    #[error("collection \"{name}\" ({id}) was not created by vetrina")]
    NotOwned { id: ItemId, name: String },
    #[error("collection {id} does not exist")]
    Missing { id: ItemId },
    #[error("{id} is not inside an allow-listed library")]
    OutOfScope { id: ItemId },
    #[error("a collection named \"{name}\" already exists")]
    NameTaken { name: String },
}

impl Error {
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.status() == Some(StatusCode::NOT_FOUND)
    }

    pub fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            _ => None,
        }
    }
}
