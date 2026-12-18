use bytes::Bytes;
use reqwest::header::CONTENT_TYPE;

use super::types::{ImageInfo, RemoteImageResult};
use super::{Client, Error, Mutation, Query, RemoteImage, Upload};
use crate::model::{ImageType, ItemId};

const REMOTE_PAGE: u32 = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub content_type: String,
    pub bytes: Bytes,
}

impl Client {
    pub async fn remote_images(
        &self,
        id: ItemId,
        kind: ImageType,
    ) -> Result<Vec<RemoteImage>, Error> {
        let path = format!("/Items/{id}/RemoteImages");
        let mut images = Vec::new();
        let mut start = 0u32;
        loop {
            let query = Query::new()
                .with("type", kind)
                .with("includeAllLanguages", true)
                .with("startIndex", start)
                .with("limit", REMOTE_PAGE);
            let page: RemoteImageResult = self.get_json(&path, query).await?;
            let received = u32::try_from(page.images.len()).unwrap_or(u32::MAX);
            images.extend(
                page.images
                    .into_iter()
                    .filter_map(|image| image.into_remote_image()),
            );
            start = start.saturating_add(received);
            if received == 0 || start >= page.total_record_count {
                return Ok(images);
            }
        }
    }

    pub async fn download_remote_image(
        &self,
        id: ItemId,
        kind: ImageType,
        url: &str,
    ) -> Result<(), Error> {
        self.ensure_writable(&[id]).await?;
        self.touch(id);
        let query = Query::new().with("type", kind).with("imageUrl", url);
        self.mutate(
            format!("set the {kind} image of {id} from {url}"),
            Mutation::post(format!("/Items/{id}/RemoteImages/Download"), query),
        )
        .await?;
        Ok(())
    }

    pub async fn image(&self, id: ItemId, kind: ImageType) -> Result<Option<Image>, Error> {
        let stored: Vec<ImageInfo> = match self
            .get_json(&format!("/Items/{id}/Images"), Query::new())
            .await
        {
            Ok(stored) => stored,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some(info) = stored
            .into_iter()
            .find(|info| info.image_type == kind.as_str() && info.image_index.unwrap_or(0) == 0)
        else {
            return Ok(None);
        };
        let query = match info.path.as_deref().and_then(stored_format) {
            Some(format) => Query::new().with("format", format),
            None => Query::new(),
        };
        let fetched = match self
            .get_bytes(&format!("/Items/{id}/Images/{kind}"), query)
            .await
        {
            Ok(fetched) => fetched,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        if let Some(size) = info
            .size
            .filter(|size| u64::try_from(fetched.body.len()).ok() != Some(*size))
        {
            return Err(Error::Altered {
                id,
                kind,
                stored: size,
                received: fetched.body.len(),
            });
        }
        Ok(Some(Image {
            content_type: fetched
                .headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("image/jpeg")
                .to_owned(),
            bytes: fetched.body,
        }))
    }

    pub async fn resized_image(
        &self,
        id: ItemId,
        kind: ImageType,
        max_width: u32,
    ) -> Result<Option<Image>, Error> {
        let query = Query::new().with("maxWidth", max_width).with("quality", 90);
        let fetched = match self
            .get_bytes(&format!("/Items/{id}/Images/{kind}"), query)
            .await
        {
            Ok(fetched) => fetched,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(Some(Image {
            content_type: fetched
                .headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned(),
            bytes: fetched.body,
        }))
    }

    pub async fn upload_image(
        &self,
        id: ItemId,
        kind: ImageType,
        image: &Image,
    ) -> Result<(), Error> {
        if !image.content_type.starts_with("image/") {
            return Err(Error::Unsupported("uploads need an image/* content type"));
        }
        self.ensure_writable(&[id]).await?;
        self.touch(id);
        self.send_image(id, kind, image).await
    }

    pub(super) async fn send_image(
        &self,
        id: ItemId,
        kind: ImageType,
        image: &Image,
    ) -> Result<(), Error> {
        let upload = Upload {
            content_type: image.content_type.clone(),
            bytes: Bytes::from(base64(&image.bytes)),
        };
        self.mutate(
            format!(
                "upload a {kind} image of {} bytes to {id}",
                image.bytes.len()
            ),
            Mutation::post(format!("/Items/{id}/Images/{kind}"), Query::new()).body(upload),
        )
        .await?;
        Ok(())
    }
}

fn stored_format(path: &str) -> Option<&'static str> {
    let (_, extension) = path.rsplit_once('.')?;
    match extension.to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some("Jpg"),
        "png" => Some("Png"),
        "gif" => Some("Gif"),
        "webp" => Some("Webp"),
        "bmp" => Some("Bmp"),
        "svg" => Some("Svg"),
        _ => None,
    }
}

fn base64(input: &[u8]) -> Vec<u8> {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = Vec::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        let triple = (u32::from(chunk[0]) << 16) | (u32::from(second) << 8) | u32::from(third);
        let sextet = |shift: u32| ALPHABET[((triple >> shift) & 63) as usize];
        output.push(sextet(18));
        output.push(sextet(12));
        output.push(if chunk.len() > 1 { sextet(6) } else { b'=' });
        output.push(if chunk.len() > 2 { sextet(0) } else { b'=' });
    }
    output
}
