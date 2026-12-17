use std::collections::BTreeMap;
use std::sync::Arc;

use jiff::Timestamp;
use serde::{Deserialize, Deserializer};

use crate::model::{ImageType, ItemId, ItemKind, LibraryItem, ProviderIds};

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct SystemInfo {
    #[serde(deserialize_with = "nullable")]
    pub server_name: String,
    #[serde(deserialize_with = "nullable")]
    pub version: String,
    #[serde(deserialize_with = "nullable")]
    pub product_name: String,
    #[serde(deserialize_with = "nullable")]
    pub id: String,
}

impl SystemInfo {
    pub fn major_version(&self) -> Option<u32> {
        self.version.split('.').next()?.trim().parse().ok()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct VirtualFolder {
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(default)]
    pub item_id: Option<ItemId>,
    #[serde(default)]
    pub collection_type: Option<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub locations: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct User {
    pub(crate) id: ItemId,
    #[serde(default)]
    policy: Option<UserPolicy>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct UserPolicy {
    #[serde(default)]
    is_administrator: bool,
}

impl User {
    pub(crate) fn is_administrator(&self) -> bool {
        self.policy
            .as_ref()
            .is_some_and(|policy| policy.is_administrator)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteImage {
    pub url: String,
    pub provider: Option<String>,
    pub thumbnail_url: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub language: Option<String>,
    pub community_rating: Option<f64>,
    pub vote_count: Option<i32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct RawRemoteImage {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    provider_name: Option<String>,
    #[serde(default)]
    thumbnail_url: Option<String>,
    #[serde(default)]
    width: Option<i32>,
    #[serde(default)]
    height: Option<i32>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    community_rating: Option<f64>,
    #[serde(default)]
    vote_count: Option<i32>,
}

impl RawRemoteImage {
    pub(crate) fn into_remote_image(self) -> Option<RemoteImage> {
        Some(RemoteImage {
            url: self.url.filter(|url| !url.is_empty())?,
            provider: self.provider_name,
            thumbnail_url: self.thumbnail_url,
            width: self.width,
            height: self.height,
            language: self.language,
            community_rating: self.community_rating,
            vote_count: self.vote_count,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct RemoteImageResult {
    #[serde(default, deserialize_with = "nullable")]
    pub(crate) images: Vec<RawRemoteImage>,
    #[serde(default)]
    pub(crate) total_record_count: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct QueryResult<T> {
    #[serde(default = "Vec::new")]
    pub(crate) items: Vec<T>,
    #[serde(default)]
    pub(crate) total_record_count: u32,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreatedCollection {
    #[serde(rename = "Id")]
    pub(crate) id: ItemId,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct ItemSummary {
    pub id: ItemId,
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(rename = "Type")]
    pub kind: ItemKind,
    #[serde(default)]
    pub production_year: Option<i32>,
    #[serde(default)]
    pub date_created: Option<Timestamp>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct ImageInfo {
    #[serde(default, deserialize_with = "nullable")]
    pub(crate) image_type: String,
    #[serde(default)]
    pub(crate) image_index: Option<u32>,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct DirectoryEntry {
    #[serde(default, deserialize_with = "nullable")]
    pub(crate) path: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Listed {
    pub(crate) id: ItemId,
    #[serde(default, deserialize_with = "nullable")]
    pub(crate) name: String,
    #[serde(rename = "Type")]
    pub(crate) kind: ItemKind,
    #[serde(default)]
    pub(crate) path: Option<String>,
    #[serde(default)]
    pub(crate) date_created: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Item {
    pub id: ItemId,
    #[serde(default, deserialize_with = "nullable")]
    pub name: String,
    #[serde(rename = "Type")]
    pub kind: ItemKind,
    #[serde(default)]
    pub original_title: Option<String>,
    #[serde(default)]
    pub production_year: Option<i32>,
    #[serde(default, deserialize_with = "nullable")]
    pub genres: Vec<String>,
    #[serde(default, deserialize_with = "nullable")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default, deserialize_with = "provider_ids")]
    pub provider_ids: ProviderIds,
    #[serde(default, deserialize_with = "image_tags")]
    pub image_tags: BTreeMap<ImageType, String>,
    #[serde(default, deserialize_with = "blur_hashes")]
    pub image_blur_hashes: BTreeMap<ImageType, BTreeMap<String, String>>,
    #[serde(default, deserialize_with = "nullable")]
    pub backdrop_image_tags: Vec<String>,
    #[serde(default)]
    pub lock_data: Option<bool>,
    #[serde(default)]
    pub series_id: Option<ItemId>,
    #[serde(default)]
    pub series_name: Option<String>,
    #[serde(default)]
    pub index_number: Option<i32>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub date_created: Option<Timestamp>,
}

impl Item {
    pub fn blur_hash(&self, kind: ImageType) -> Option<&str> {
        let tag = self.image_tags.get(&kind)?;
        self.image_blur_hashes
            .get(&kind)?
            .get(tag)
            .map(String::as_str)
    }

    pub fn into_library_item(self, library: Arc<str>) -> LibraryItem {
        let blur_hashes = self
            .image_tags
            .keys()
            .filter_map(|&kind| Some((kind, self.blur_hash(kind)?.to_owned())))
            .collect();
        LibraryItem {
            id: self.id,
            kind: self.kind,
            name: self.name,
            original_title: self.original_title,
            year: self.production_year,
            genres: self.genres,
            tags: self.tags,
            overview: self.overview,
            provider_ids: self.provider_ids,
            image_tags: self.image_tags,
            blur_hashes,
            backdrop_tags: self.backdrop_image_tags,
            locked: self.lock_data.unwrap_or(false),
            library,
            series_id: self.series_id,
            series_name: self.series_name,
            index_number: self.index_number,
        }
    }
}

fn nullable<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

fn string_map<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<impl Iterator<Item = (String, String)>, D::Error> {
    let map: Option<BTreeMap<String, Option<String>>> = Option::deserialize(deserializer)?;
    Ok(map
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, value)| Some((key, value.filter(|v| !v.trim().is_empty())?))))
}

fn image_tags<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<ImageType, String>, D::Error> {
    Ok(string_map(deserializer)?
        .filter_map(|(key, tag)| Some((ImageType::from_name(&key)?, tag)))
        .collect())
}

fn blur_hashes<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<ImageType, BTreeMap<String, String>>, D::Error> {
    type Hashes = BTreeMap<String, Option<String>>;
    let map: Option<BTreeMap<String, Option<Hashes>>> = Option::deserialize(deserializer)?;
    Ok(map
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(key, hashes)| {
            let hashes = hashes
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(tag, hash)| Some((tag, hash?)))
                .collect();
            Some((ImageType::from_name(&key)?, hashes))
        })
        .collect())
}

fn provider_ids<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ProviderIds, D::Error> {
    let mut ids = ProviderIds::default();
    for (key, value) in string_map(deserializer)? {
        match key.to_ascii_lowercase().as_str() {
            "imdb" => ids.imdb = Some(value.trim().to_owned()),
            "tmdb" => ids.tmdb = value.trim().parse().ok(),
            "tvdb" => ids.tvdb = value.trim().parse().ok(),
            _ => {}
        }
    }
    Ok(ids)
}
