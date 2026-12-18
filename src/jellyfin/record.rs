use bytes::Bytes;
use serde_json::{Map, Value};

use super::types::QueryResult;
use super::{Client, Error, Image, Item, Mutation, Query, Upload};
use crate::model::{CollectionId, ImageType, ItemId};

#[derive(Debug, Clone, PartialEq)]
pub struct Record(Map<String, Value>);

impl Record {
    pub fn new(fields: Map<String, Value>) -> Self {
        Self(fields)
    }

    pub fn locked(&self) -> bool {
        self.0
            .get("LockData")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    pub fn overview(&self) -> &str {
        self.0
            .get("Overview")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.0
            .get("ProviderIds")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(provider, id)| {
                let id = id.as_str()?.trim();
                (!id.is_empty()).then(|| format!("{provider} {id}"))
            })
            .collect()
    }

    pub fn image_tag(&self, kind: ImageType) -> Option<&str> {
        self.0
            .get("ImageTags")?
            .get(kind.as_str())?
            .as_str()
            .filter(|tag| !tag.is_empty())
    }

    pub fn images(&self) -> Vec<ImageType> {
        let mut kinds: Vec<ImageType> = self
            .0
            .get("ImageTags")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(kind, _)| ImageType::from_name(kind))
            .collect();
        let backdrops = self
            .0
            .get("BackdropImageTags")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        kinds.extend(std::iter::repeat_n(ImageType::Backdrop, backdrops));
        kinds
    }

    pub fn lock(&mut self) {
        self.0.insert("LockData".into(), Value::Bool(true));
    }

    pub fn clear_provider_ids(&mut self) {
        self.0
            .insert("ProviderIds".into(), Value::Object(Map::new()));
    }

    pub fn set_overview(&mut self, text: &str) {
        self.0.insert("Overview".into(), Value::String(text.into()));
    }
}

impl Client {
    pub async fn record(&self, id: CollectionId) -> Result<Option<Record>, Error> {
        if id.is_placeholder() {
            return Ok(None);
        }
        let user = self.user().await?;
        match self
            .get_json(&format!("/Users/{user}/Items/{id}"), Query::new())
            .await
        {
            Ok(fields) => Ok(Some(Record(fields))),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub async fn update_collection(&self, id: CollectionId, record: &Record) -> Result<(), Error> {
        self.ready(id).await?;
        let body = serde_json::to_vec(&record.0)
            .map_err(|_| Error::Unsupported("the collection cannot be written as JSON"))?;
        let upload = Upload {
            content_type: "application/json".into(),
            bytes: Bytes::from(body),
        };
        self.mutate(
            format!("update the collection {id}"),
            Mutation::post(format!("/Items/{id}"), Query::new()).body(upload),
        )
        .await?;
        Ok(())
    }

    pub async fn delete_collection_image(
        &self,
        id: CollectionId,
        kind: ImageType,
    ) -> Result<(), Error> {
        self.ready(id).await?;
        self.mutate(
            format!("delete the {kind} image of the collection {id}"),
            Mutation::delete(format!("/Items/{id}/Images/{kind}"), Query::new()),
        )
        .await?;
        Ok(())
    }

    pub async fn set_collection_image(
        &self,
        id: CollectionId,
        kind: ImageType,
        image: &Image,
    ) -> Result<(), Error> {
        self.ready(id).await?;
        self.send_image(id.item_id(), kind, image).await
    }

    pub async fn collection_posters(
        &self,
        id: CollectionId,
    ) -> Result<Vec<(ItemId, Option<String>)>, Error> {
        if id.is_placeholder() {
            return Ok(Vec::new());
        }
        let user = self.user().await?;
        let limit = self.page_size();
        let mut posters = Vec::new();
        loop {
            let query = Query::new()
                .with("parentId", id)
                .with("userId", user)
                .with("startIndex", posters.len())
                .with("limit", limit)
                .with("enableTotalRecordCount", false)
                .with("enableUserData", false)
                .with("enableImageTypes", ImageType::Primary)
                .with("imageTypeLimit", 1);
            let page: QueryResult<Item> = self.get_json("/Items", query).await?;
            let received = page.items.len();
            posters.extend(page.items.into_iter().map(|item| {
                let tag = item.image_tags.get(&ImageType::Primary).cloned();
                (item.id, tag)
            }));
            if u32::try_from(received).unwrap_or(u32::MAX) < limit {
                return Ok(posters);
            }
        }
    }

    pub async fn poster(
        &self,
        id: ItemId,
        width: usize,
        height: usize,
    ) -> Result<Option<Image>, Error> {
        let query = Query::new()
            .with("fillWidth", width)
            .with("fillHeight", height)
            .with("quality", 90)
            .with("format", "Jpg");
        match self
            .get_bytes(&format!("/Items/{id}/Images/Primary"), query)
            .await
        {
            Ok(fetched) => Ok(Some(Image {
                content_type: "image/jpeg".into(),
                bytes: fetched.body,
            })),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn ready(&self, id: CollectionId) -> Result<(), Error> {
        if let Some(item) = self.owned_item(id).await? {
            self.settle(item.id, item.date_created).await;
        }
        Ok(())
    }
}
