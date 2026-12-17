use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ItemId(u128);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid item id `{0}`: expected a 32 digit hexadecimal GUID")]
pub struct InvalidItemId(String);

impl ItemId {
    pub fn parse(text: &str) -> Result<Self, InvalidItemId> {
        let invalid = || InvalidItemId(text.to_owned());
        let mut value: u128 = 0;
        let mut digits = 0;
        for c in text.chars().filter(|c| *c != '-') {
            let digit = c.to_digit(16).ok_or_else(invalid)?;
            if digits == 32 {
                return Err(invalid());
            }
            value = (value << 4) | u128::from(digit);
            digits += 1;
        }
        if digits == 32 {
            Ok(Self(value))
        } else {
            Err(invalid())
        }
    }

    pub(crate) const fn placeholder(sequence: u32) -> Self {
        Self(sequence as u128)
    }

    pub fn is_placeholder(self) -> bool {
        self.0 >> 32 == 0
    }
}

impl fmt::Display for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

impl fmt::Debug for ItemId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ItemId({:032x})", self.0)
    }
}

impl FromStr for ItemId {
    type Err = InvalidItemId;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl Serialize for ItemId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ItemId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct IdVisitor;

        impl Visitor<'_> for IdVisitor {
            type Value = ItemId;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Jellyfin item id")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<ItemId, E> {
                ItemId::parse(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(IdVisitor)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CollectionId(ItemId);

impl CollectionId {
    pub const fn new(id: ItemId) -> Self {
        Self(id)
    }

    pub const fn item_id(self) -> ItemId {
        self.0
    }

    pub fn is_placeholder(self) -> bool {
        self.0.is_placeholder()
    }
}

impl fmt::Display for CollectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for CollectionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CollectionId({})", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ItemKind {
    Movie,
    Series,
    Season,
    Episode,
    BoxSet,
    #[serde(other)]
    Other,
}

impl ItemKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Movie => "Movie",
            Self::Series => "Series",
            Self::Season => "Season",
            Self::Episode => "Episode",
            Self::BoxSet => "BoxSet",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for ItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ImageType {
    Primary,
    Art,
    Backdrop,
    Banner,
    Logo,
    Thumb,
    Disc,
    Box,
    Screenshot,
    Menu,
    Chapter,
    BoxRear,
    Profile,
}

impl ImageType {
    const ALL: [Self; 13] = [
        Self::Primary,
        Self::Art,
        Self::Backdrop,
        Self::Banner,
        Self::Logo,
        Self::Thumb,
        Self::Disc,
        Self::Box,
        Self::Screenshot,
        Self::Menu,
        Self::Chapter,
        Self::BoxRear,
        Self::Profile,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::Art => "Art",
            Self::Backdrop => "Backdrop",
            Self::Banner => "Banner",
            Self::Logo => "Logo",
            Self::Thumb => "Thumb",
            Self::Disc => "Disc",
            Self::Box => "Box",
            Self::Screenshot => "Screenshot",
            Self::Menu => "Menu",
            Self::Chapter => "Chapter",
            Self::BoxRear => "BoxRear",
            Self::Profile => "Profile",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == name)
    }
}

impl fmt::Display for ImageType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProviderIds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imdb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmdb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tvdb: Option<u64>,
}

impl ProviderIds {
    pub fn is_empty(&self) -> bool {
        self.imdb.is_none() && self.tmdb.is_none() && self.tvdb.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LibraryItem {
    pub id: ItemId,
    pub kind: ItemKind,
    pub name: String,
    pub original_title: Option<String>,
    pub year: Option<i32>,
    pub genres: Vec<String>,
    pub tags: Vec<String>,
    pub overview: Option<String>,
    pub provider_ids: ProviderIds,
    pub image_tags: BTreeMap<ImageType, String>,
    pub blur_hashes: BTreeMap<ImageType, String>,
    pub backdrop_tags: Vec<String>,
    pub locked: bool,
    pub library: Arc<str>,
    pub series_id: Option<ItemId>,
    pub series_name: Option<String>,
    pub index_number: Option<i32>,
}

impl LibraryItem {
    pub fn label(&self) -> String {
        match (self.kind, &self.series_name, self.year) {
            (ItemKind::Season | ItemKind::Episode, Some(series), _) => {
                format!("{series} / {}", self.name)
            }
            (_, _, Some(year)) if !self.name.trim_end().ends_with(&format!("({year})")) => {
                format!("{} ({year})", self.name)
            }
            _ => self.name.clone(),
        }
    }

    pub fn image_tag(&self, kind: ImageType) -> Option<&str> {
        self.image_tags.get(&kind).map(String::as_str)
    }

    pub fn blur_hash(&self, kind: ImageType) -> Option<&str> {
        self.blur_hashes.get(&kind).map(String::as_str)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeasonKey(Box<str>);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid season key `{0}`: use 1 to 48 lowercase letters, digits and inner dashes, such as `christmas`"
)]
pub struct InvalidSeasonKey(String);

impl SeasonKey {
    pub const MAX_LEN: usize = 48;

    pub fn parse(text: &str) -> Result<Self, InvalidSeasonKey> {
        let valid = !text.is_empty()
            && text.len() <= Self::MAX_LEN
            && !text.starts_with('-')
            && !text.ends_with('-')
            && text
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if valid {
            Ok(Self(text.into()))
        } else {
            Err(InvalidSeasonKey(text.to_owned()))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SeasonKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for SeasonKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SeasonKey({})", self.0)
    }
}

impl FromStr for SeasonKey {
    type Err = InvalidSeasonKey;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse(text)
    }
}

impl Serialize for SeasonKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for SeasonKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(de::Error::custom)
    }
}
