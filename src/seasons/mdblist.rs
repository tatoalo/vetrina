use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use jiff::{SignedDuration, Timestamp};
use reqwest::Url;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tracing::{info, warn};

use crate::http::{Fetched, Http, RetryPolicy, redact};
use crate::job::Context;
use crate::model::{ItemKind, ProviderIds};
use crate::report::{Report, describe};
use crate::state::StateError;

pub const API: &str = "https://api.mdblist.com";
const CACHE_FILE: &str = "seasons/lists.json";
const PAGE_LIMIT: usize = 1000;
const MAX_PAGES: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ListRef(Box<str>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct List {
    pub fetched_at: Timestamp,
    pub imdb: BTreeSet<String>,
    pub tmdb_movies: BTreeSet<u64>,
    pub tmdb_shows: BTreeSet<u64>,
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    movies: Option<Vec<Entry>>,
    #[serde(default)]
    shows: Option<Vec<Entry>>,
    #[serde(default)]
    pagination: Pagination,
}

#[derive(Default, Deserialize)]
struct Pagination {
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct Entry {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    imdb_id: Option<String>,
}

impl ListRef {
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let trimmed = trimmed
            .strip_prefix("https://mdblist.com/lists/")
            .unwrap_or(trimmed)
            .trim_matches('/');
        let segment = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        let valid = match trimmed.split_once('/') {
            None => !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()),
            Some((user, slug)) => segment(user) && segment(slug),
        };
        if valid {
            Ok(Self(trimmed.into()))
        } else {
            Err(format!(
                "invalid MDBList list `{text}`: use the numeric id or `user/slug`"
            ))
        }
    }

    fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}

impl fmt::Display for ListRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Serialize for ListRef {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ListRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefVisitor;

        impl Visitor<'_> for RefVisitor {
            type Value = ListRef;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an MDBList list id or `user/slug`")
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<ListRef, E> {
                ListRef::parse(&value.to_string()).map_err(E::custom)
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<ListRef, E> {
                ListRef::parse(&value.to_string()).map_err(E::custom)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<ListRef, E> {
                ListRef::parse(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(RefVisitor)
    }
}

impl List {
    fn empty(fetched_at: Timestamp) -> Self {
        Self {
            fetched_at,
            imdb: BTreeSet::new(),
            tmdb_movies: BTreeSet::new(),
            tmdb_shows: BTreeSet::new(),
        }
    }

    pub fn matches(&self, kind: ItemKind, ids: &ProviderIds) -> bool {
        ids.imdb
            .as_deref()
            .is_some_and(|imdb| self.imdb.contains(imdb))
            || ids.tmdb.is_some_and(|tmdb| match kind {
                ItemKind::Movie => self.tmdb_movies.contains(&tmdb),
                ItemKind::Series => self.tmdb_shows.contains(&tmdb),
                _ => false,
            })
    }

    fn absorb(&mut self, movies: Option<Vec<Entry>>, shows: Option<Vec<Entry>>) -> usize {
        let mut count = 0;
        for (entries, tmdb) in [
            (movies, &mut self.tmdb_movies),
            (shows, &mut self.tmdb_shows),
        ] {
            for entry in entries.into_iter().flatten() {
                count += 1;
                if let Some(imdb) = entry.imdb_id.map(|id| id.trim().to_ascii_lowercase())
                    && !imdb.is_empty()
                {
                    self.imdb.insert(imdb);
                }
                tmdb.extend(entry.id);
            }
        }
        count
    }
}

pub async fn lists(
    ctx: &Context,
    base: &str,
    wanted: &BTreeSet<&ListRef>,
    configured: &BTreeSet<&ListRef>,
    max_age_hours: u32,
    report: &mut Report,
) -> Result<BTreeMap<ListRef, List>, StateError> {
    let mut cache: BTreeMap<ListRef, List> = ctx.state().load(CACHE_FILE)?;
    let before = cache.len();
    cache.retain(|list, _| configured.contains(list));
    let mut dirty = cache.len() != before;
    let now = ctx.now().timestamp();
    let max_age = SignedDuration::from_hours(i64::from(max_age_hours));
    for &list in wanted {
        if ctx.cancelled() {
            break;
        }
        let cached = cache.get(list);
        let age = cached.map(|cached| now.duration_since(cached.fetched_at));
        if age.is_some_and(|age| age >= SignedDuration::ZERO && age < max_age) {
            continue;
        }
        match fetch(ctx, base, list).await {
            Ok((fetched, items)) => {
                info!(list = %list, items, "fetched MDBList list");
                cache.insert(list.clone(), fetched);
                dirty = true;
            }
            Err(error) => match cached {
                Some(cached) => report.error(format_args!(
                    "MDBList list {list}: {error}; using the copy fetched at {}",
                    cached.fetched_at
                )),
                None => report.error(format_args!("MDBList list {list}: {error}")),
            },
        }
    }
    if dirty {
        ctx.state().save(CACHE_FILE, &cache)?;
    }
    Ok(cache)
}

async fn fetch(ctx: &Context, base: &str, list: &ListRef) -> Result<(List, usize), String> {
    let key = ctx.secrets().mdblist_api_key().map_err(|e| e.to_string())?;
    pages(ctx, base, list, key.expose())
        .await
        .map_err(|error| error.replace(key.expose(), "<redacted>"))
}

async fn pages(
    ctx: &Context,
    base: &str,
    list: &ListRef,
    key: &str,
) -> Result<(List, usize), String> {
    let mut url = Url::parse(base).map_err(|e| format!("invalid MDBList address: {e}"))?;
    url.path_segments_mut()
        .map_err(|()| "invalid MDBList address".to_owned())?
        .pop_if_empty()
        .push("lists")
        .extend(list.segments())
        .push("items");
    let policy = ctx.http().policy();
    let http = ctx.http().clone().with_policy(RetryPolicy {
        retries: 0,
        ..policy
    });
    let mut fetched = List::empty(ctx.now().timestamp());
    let mut items = 0;
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut page_url = url.clone();
        {
            let mut query = page_url.query_pairs_mut();
            query
                .append_pair("apikey", key)
                .append_pair("limit", &PAGE_LIMIT.to_string());
            if let Some(cursor) = &cursor {
                query.append_pair("cursor", cursor);
            }
        }
        let Page {
            movies,
            shows,
            pagination,
        } = get(ctx, &http, policy, page_url).await?;
        items += fetched.absorb(movies, shows);
        let next = match pagination {
            Pagination {
                has_more: true,
                next_cursor: Some(next),
            } if !next.is_empty() => Some(next),
            Pagination { has_more: true, .. } => {
                return Err("the response has more items but no cursor".into());
            }
            _ => None,
        };
        match next {
            Some(next) => cursor = Some(next),
            None => return Ok((fetched, items)),
        }
    }
    Err(format!(
        "the list has more than {} items",
        MAX_PAGES * PAGE_LIMIT
    ))
}

async fn get(ctx: &Context, http: &Http, policy: RetryPolicy, url: Url) -> Result<Page, String> {
    let mut attempt = 0;
    loop {
        if ctx.cancelled() {
            return Err("stopped by a shutdown".into());
        }
        let outcome = http
            .fetch(http.client().get(url.clone()))
            .await
            .map_err(reqwest::Error::without_url);
        let reason = match &outcome {
            Ok(fetched) if matches!(fetched.status.as_u16(), 500 | 502 | 503 | 504) => {
                Some(fetched.status.to_string())
            }
            Err(error) if !(error.is_builder() || error.is_redirect() || error.is_decode()) => {
                Some(describe(error))
            }
            _ => None,
        };
        let Some(reason) = reason.filter(|_| attempt < policy.retries) else {
            return decode(outcome);
        };
        let delay = policy.delay(attempt);
        attempt += 1;
        warn!(
            url = %redact(&url),
            attempt,
            delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            %reason,
            "retrying MDBList request"
        );
        tokio::time::sleep(delay).await;
    }
}

fn decode(outcome: reqwest::Result<Fetched>) -> Result<Page, String> {
    let fetched = outcome.map_err(|error| describe(&error))?;
    if !fetched.status.is_success() {
        #[derive(Deserialize)]
        struct Problem {
            error: Option<String>,
            detail: Option<String>,
        }
        let detail = serde_json::from_slice::<Problem>(&fetched.body)
            .ok()
            .and_then(|problem| problem.error.or(problem.detail))
            .map(|text| format!(": {}", text.chars().take(200).collect::<String>()))
            .unwrap_or_default();
        return Err(format!("HTTP {}{detail}", fetched.status));
    }
    let page: Page = serde_json::from_slice(&fetched.body)
        .map_err(|error| format!("unexpected response: {error}"))?;
    if page.movies.is_none() && page.shows.is_none() {
        return Err("unexpected response without movies or shows".into());
    }
    Ok(page)
}
