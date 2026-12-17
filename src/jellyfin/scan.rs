use std::vec;

use super::{Client, Error, ItemField, Library};
use crate::model::{ItemKind, LibraryItem};

#[derive(Debug)]
pub struct Scan<'c> {
    client: &'c Client,
    kinds: Vec<ItemKind>,
    fields: Vec<ItemField>,
    only: Option<String>,
    library: usize,
    start: u32,
    buffer: vec::IntoIter<LibraryItem>,
}

impl Client {
    pub fn scan(&self, kinds: &[ItemKind]) -> Scan<'_> {
        Scan {
            client: self,
            kinds: kinds.to_vec(),
            fields: ItemField::ALL.to_vec(),
            only: None,
            library: 0,
            start: 0,
            buffer: Vec::new().into_iter(),
        }
    }
}

impl Scan<'_> {
    pub fn fields(mut self, fields: &[ItemField]) -> Self {
        self.fields = fields.to_vec();
        self
    }

    pub fn library(mut self, name: &str) -> Self {
        self.only = Some(name.to_owned());
        self
    }

    pub async fn next(&mut self) -> Result<Option<LibraryItem>, Error> {
        if let Some(item) = self.buffer.next() {
            return Ok(Some(item));
        }
        Ok(self.fetch().await?.and_then(|page| {
            self.buffer = page.into_iter();
            self.buffer.next()
        }))
    }

    pub async fn next_page(&mut self) -> Result<Option<Vec<LibraryItem>>, Error> {
        let buffered: Vec<LibraryItem> = self.buffer.by_ref().collect();
        if !buffered.is_empty() {
            return Ok(Some(buffered));
        }
        self.fetch().await
    }

    async fn fetch(&mut self) -> Result<Option<Vec<LibraryItem>>, Error> {
        loop {
            let Some(library) = self.current_library()? else {
                return Ok(None);
            };
            let page = self
                .client
                .items_page(library, &self.kinds, &self.fields, self.start)
                .await?;
            match page.next_start {
                Some(next) => self.start = next,
                None => {
                    self.library += 1;
                    self.start = 0;
                }
            }
            if !page.items.is_empty() {
                return Ok(Some(page.items));
            }
        }
    }

    fn current_library(&self) -> Result<Option<&Library>, Error> {
        let libraries = self.client.libraries();
        match &self.only {
            None => Ok(libraries.get(self.library)),
            Some(_) if self.library > 0 => Ok(None),
            Some(name) => self
                .client
                .library(name)
                .map(Some)
                .ok_or_else(|| Error::UnknownLibrary(name.clone())),
        }
    }
}
