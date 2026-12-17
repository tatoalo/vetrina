use std::collections::{BTreeSet, HashSet};

use tracing::debug;

use crate::jellyfin::ItemField;
use crate::job::Context;
use crate::model::{CollectionId, ItemKind, LibraryItem};

pub(super) const COLUMNS: &str = "index | title | original title | year | kind | genres | overview";

const FIELDS: &[ItemField] = &[
    ItemField::Genres,
    ItemField::Overview,
    ItemField::OriginalTitle,
];

pub(super) async fn scan(ctx: &Context) -> anyhow::Result<Option<Vec<LibraryItem>>> {
    let jellyfin = ctx.jellyfin();
    let mut scan = jellyfin
        .scan(&[ItemKind::Movie, ItemKind::Series])
        .fields(FIELDS);
    let mut seen = HashSet::new();
    let mut groups = BTreeSet::new();
    let mut items = Vec::new();
    while let Some(page) = scan.next_page().await? {
        if ctx.cancelled() {
            return Ok(None);
        }
        for item in page {
            match item.kind {
                ItemKind::Movie | ItemKind::Series if seen.insert(item.id) => items.push(item),
                ItemKind::BoxSet => {
                    groups.insert(CollectionId::new(item.id));
                }
                _ => {}
            }
        }
    }
    let mut grouped = Vec::new();
    for group in groups {
        if ctx.cancelled() {
            return Ok(None);
        }
        grouped.extend(
            jellyfin
                .collection_members(group)
                .await?
                .into_iter()
                .filter(|member| matches!(member.kind, ItemKind::Movie | ItemKind::Series))
                .filter(|member| seen.insert(member.id))
                .map(|member| member.id),
        );
    }
    if !grouped.is_empty() {
        debug!(
            titles = grouped.len(),
            "Jellyfin grouped titles into collections; listing them one by one"
        );
        items.extend(jellyfin.library_items(&grouped).await?);
    }
    Ok(Some(items))
}

pub(super) fn line(item: &LibraryItem, overview_chars: usize) -> String {
    let title = clean(&item.name);
    let original = item
        .original_title
        .as_deref()
        .map(clean)
        .filter(|original| !original.is_empty() && !original.eq_ignore_ascii_case(&title))
        .unwrap_or_default();
    let year = item.year.map(|year| year.to_string()).unwrap_or_default();
    let kind = match item.kind {
        ItemKind::Series => "series",
        _ => "movie",
    };
    let genres = item
        .genres
        .iter()
        .map(|genre| clean(genre))
        .filter(|genre| !genre.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let overview = item
        .overview
        .as_deref()
        .map(|overview| shorten(&clean(overview), overview_chars))
        .unwrap_or_default();
    format!("{title} | {original} | {year} | {kind} | {genres} | {overview}")
}

pub(super) fn numbered<'i>(lines: impl IntoIterator<Item = &'i str>) -> String {
    let mut text = String::new();
    for (position, line) in lines.into_iter().enumerate() {
        text.push_str(&(position + 1).to_string());
        text.push_str(" | ");
        text.push_str(line);
        text.push('\n');
    }
    text
}

pub(super) fn clean(text: &str) -> String {
    text.split(|c: char| c.is_whitespace() || c.is_control() || c == '|')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn shorten(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max_chars).collect();
    let cut = match cut.rfind(' ') {
        Some(space) if space > cut.len() / 2 => &cut[..space],
        _ => cut.as_str(),
    };
    format!("{}…", cut.trim_end_matches([' ', ',', '.', ';', ':']))
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Fnv(u64);

impl Fnv {
    pub const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    pub fn bytes(mut self, bytes: &[u8]) -> Self {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self
    }

    pub fn text(self, text: &str) -> Self {
        self.bytes(text.as_bytes()).bytes(&[0xff])
    }

    pub const fn finish(self) -> u64 {
        self.0
    }
}
