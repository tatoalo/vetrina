use std::collections::HashSet;
use std::time::Duration;

use bytes::BytesMut;
use reqwest::StatusCode;
use tracing::warn;

use super::Title;
use super::config::AmpConfig;
use crate::jellyfin::RemoteImage;
use crate::remote;

pub(crate) const PROVIDER: &str = "AlternativeMoviePosters";
pub(crate) const KEY: &str = "alternativemovieposters";
const SITE: &str = "https://alternativemovieposters.com/";
const LANGUAGE: &str = "en";
const PAGE_LIMIT: usize = 2 << 20;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("cannot fetch the search page: {0}")]
    Fetch(reqwest::Error),
    #[error("the search page answered {0}")]
    Status(StatusCode),
    #[error("the search page is larger than {} MiB", PAGE_LIMIT >> 20)]
    TooLarge,
    #[error("the search address is invalid")]
    Address,
}

pub(crate) struct Source {
    client: reqwest::Client,
    base: String,
    max_pages: usize,
}

impl Source {
    pub(crate) fn new(config: &AmpConfig) -> Option<Self> {
        if !config.enabled {
            return None;
        }
        let client = remote::client()
            .inspect_err(|error| warn!(%error, "cannot search AlternativeMoviePosters"))
            .ok()?;
        Some(Self {
            client,
            base: SITE.to_owned(),
            max_pages: usize::try_from(config.max_search_pages).unwrap_or(3),
        })
    }

    #[cfg(test)]
    pub(crate) fn at(client: reqwest::Client, base: &str, max_pages: usize) -> Self {
        Self {
            client,
            base: base.to_owned(),
            max_pages,
        }
    }

    pub(crate) async fn candidates(
        &self,
        title: &Title,
        wanted: usize,
    ) -> Result<Vec<RemoteImage>, Error> {
        let mut names = Vec::with_capacity(2);
        for name in [Some(title.name.as_str()), title.original_title.as_deref()]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            if !names
                .iter()
                .any(|known: &String| known.eq_ignore_ascii_case(name))
            {
                names.push(name.to_owned());
            }
        }
        for name in names {
            let found = self.search(&name, wanted).await?;
            if !found.is_empty() {
                return Ok(found);
            }
        }
        Ok(Vec::new())
    }

    async fn search(&self, name: &str, wanted: usize) -> Result<Vec<RemoteImage>, Error> {
        let mut found = Vec::new();
        let mut seen = HashSet::new();
        let first = self.page(name, 1).await?;
        let total_pages = first.total_pages.max(1);
        collect(first.results, name, &mut seen, &mut found);
        let limit = total_pages.min(u32::try_from(self.max_pages).unwrap_or(u32::MAX));
        let mut page = 2;
        while page <= limit && found.len() < wanted {
            let next = self.page(name, page).await?;
            if next.results.is_empty() {
                break;
            }
            collect(next.results, name, &mut seen, &mut found);
            page += 1;
        }
        Ok(found)
    }

    async fn page(&self, name: &str, page: u32) -> Result<Page, Error> {
        let mut url = reqwest::Url::parse(&self.base).map_err(|_| Error::Address)?;
        {
            let mut query = url.query_pairs_mut();
            query.append_pair("s", name);
            if page > 1 {
                query.append_pair("paged", &page.to_string());
            }
        }
        let result = self.fetch_page(&url, page).await;
        let retry = match &result {
            Err(Error::Fetch(error)) => error.is_timeout() || error.is_connect() || error.is_body(),
            Err(Error::Status(status)) => matches!(status.as_u16(), 408 | 500 | 502..=504),
            _ => false,
        };
        if retry {
            tokio::time::sleep(Duration::from_secs(1)).await;
            return self.fetch_page(&url, page).await;
        }
        result
    }

    async fn fetch_page(&self, url: &reqwest::Url, page: u32) -> Result<Page, Error> {
        let failed = |error: reqwest::Error| Error::Fetch(error.without_url());
        let mut response = self
            .client
            .get(url.clone())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(failed)?;
        let status = response.status();
        if status == StatusCode::NOT_FOUND && page > 1 {
            return Ok(Page::default());
        }
        if !status.is_success() {
            return Err(Error::Status(status));
        }
        if response.content_length().is_some_and(|length| {
            usize::try_from(length).map_or(true, |length| length > PAGE_LIMIT)
        }) {
            return Err(Error::TooLarge);
        }
        let mut body = BytesMut::new();
        while let Some(chunk) = response.chunk().await.map_err(failed)? {
            if body.len() + chunk.len() > PAGE_LIMIT {
                return Err(Error::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(parse_page(&String::from_utf8_lossy(&body)))
    }
}

#[derive(Debug, Default)]
struct Page {
    total_pages: u32,
    results: Vec<PageResult>,
}

#[derive(Debug)]
struct PageResult {
    title: String,
    image: Option<PageImage>,
}

#[derive(Debug)]
struct PageImage {
    url: String,
    thumbnail: Option<String>,
    width: i32,
    height: i32,
}

fn collect(
    entries: Vec<PageResult>,
    target: &str,
    seen: &mut HashSet<String>,
    found: &mut Vec<RemoteImage>,
) {
    for entry in entries {
        if !matches_title(&entry.title, target) {
            continue;
        }
        let Some(image) = entry.image else {
            continue;
        };
        if !seen.insert(image.url.clone()) {
            continue;
        }
        found.push(RemoteImage {
            url: image.url,
            provider: Some(PROVIDER.into()),
            thumbnail_url: image.thumbnail,
            width: Some(image.width),
            height: Some(image.height),
            language: Some(LANGUAGE.into()),
            community_rating: None,
            vote_count: None,
        });
    }
}

fn parse_page(html: &str) -> Page {
    let Some(id) = html.find("id=\"posts-container\"") else {
        return Page {
            total_pages: 1,
            results: Vec::new(),
        };
    };
    let open = html[..id].rfind("<div").unwrap_or(id);
    let Some(close) = html[id..].find('>').map(|at| id + at) else {
        return Page {
            total_pages: 1,
            results: Vec::new(),
        };
    };
    let opening = &html[open..=close];
    let total_pages = attr(opening, "data-pages")
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(1)
        .max(1);
    let body = &html[close + 1..];
    let mut results = Vec::new();
    let mut at = 0;
    while let Some(relative) = body[at..].find("<div id=\"post-") {
        let start = at + relative;
        let end = body[start + 1..]
            .find("<div id=\"post-")
            .map(|next| start + 1 + next)
            .unwrap_or(body.len());
        let block = &body[start..end];
        if let Some(title) = entry_title(block) {
            results.push(PageResult {
                title,
                image: poster_image(block),
            });
        }
        at = end.max(start + 1);
    }
    Page {
        total_pages,
        results,
    }
}

fn entry_title(block: &str) -> Option<String> {
    let at = block.find("entry-title")?;
    let after = &block[at..];
    let anchor = after.find("<a")?;
    let after = &after[anchor..];
    let open_end = after.find('>')? + 1;
    let text = &after[open_end..];
    let close = text.find("</a>")?;
    let title = decode_entities(text[..close].trim());
    (!title.is_empty()).then_some(title)
}

fn poster_image(block: &str) -> Option<PageImage> {
    let mut at = 0;
    while let Some(relative) = block[at..].find("<img") {
        let start = at + relative;
        let end = block[start..].find('>')? + start + 1;
        let tag = &block[start..end];
        let poster = attr(tag, "class")
            .is_some_and(|class| class.split_whitespace().any(|name| name == "wp-post-image"));
        if poster {
            return parse_image(tag);
        }
        at = end;
    }
    None
}

fn parse_image(tag: &str) -> Option<PageImage> {
    let url = image_url(attr(tag, "src")?)?;
    let width = attr(tag, "width")?.trim().parse().ok()?;
    let height = attr(tag, "height")?.trim().parse().ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }
    let thumbnail = thumbnail_url(attr(tag, "srcset"));
    Some(PageImage {
        url,
        thumbnail,
        width,
        height,
    })
}

fn thumbnail_url(srcset: Option<&str>) -> Option<String> {
    let entries: Vec<(Option<u32>, String)> = srcset?
        .split(',')
        .filter_map(|entry| {
            let mut parts = entry.split_whitespace();
            let url = image_url(parts.next()?)?;
            let width = parts
                .next()
                .and_then(|descriptor| descriptor.strip_suffix('w'))
                .and_then(|width| width.parse().ok());
            Some((width, url))
        })
        .collect();
    let small = entries
        .iter()
        .filter(|(width, _)| width.is_some_and(|width| width <= 450))
        .max_by_key(|(width, _)| *width);
    small
        .or_else(|| {
            entries
                .iter()
                .min_by_key(|(width, _)| width.unwrap_or(u32::MAX))
        })
        .map(|(_, url)| url.clone())
}

fn image_url(raw: &str) -> Option<String> {
    let decoded = decode_entities(raw.trim());
    let normalized = if decoded.starts_with("//") {
        format!("https:{decoded}")
    } else {
        decoded
    };
    let url = reqwest::Url::parse(&normalized).ok()?;
    (url.scheme() == "https").then(|| url.into())
}

fn attr<'a>(tag: &'a str, wanted: &str) -> Option<&'a str> {
    let bytes = tag.as_bytes();
    let mut at = 0;
    while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
        at += 1;
    }
    while at < bytes.len() {
        while at < bytes.len() && (bytes[at].is_ascii_whitespace() || bytes[at] == b'/') {
            at += 1;
        }
        if at >= bytes.len() || bytes[at] == b'>' {
            break;
        }
        let key_start = at;
        while at < bytes.len()
            && !bytes[at].is_ascii_whitespace()
            && bytes[at] != b'='
            && bytes[at] != b'>'
            && bytes[at] != b'/'
        {
            at += 1;
        }
        let key = &tag[key_start..at];
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        let value = if at < bytes.len() && bytes[at] == b'=' {
            at += 1;
            while at < bytes.len() && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            if at < bytes.len() && (bytes[at] == b'"' || bytes[at] == b'\'') {
                let quote = bytes[at];
                at += 1;
                let value_start = at;
                while at < bytes.len() && bytes[at] != quote {
                    at += 1;
                }
                let value = &tag[value_start..at];
                if at < bytes.len() {
                    at += 1;
                }
                Some(value)
            } else {
                let value_start = at;
                while at < bytes.len() && !bytes[at].is_ascii_whitespace() && bytes[at] != b'>' {
                    at += 1;
                }
                Some(&tag[value_start..at])
            }
        } else {
            None
        };
        if key.eq_ignore_ascii_case(wanted) {
            return value;
        }
    }
    None
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(end) = tail[1..].find(';').map(|at| at + 1)
            && let Some(ch) = entity_char(&tail[1..end])
        {
            out.push(ch);
            rest = &tail[end + 1..];
            continue;
        }
        out.push('&');
        rest = &tail[1..];
    }
    out.push_str(rest);
    out
}

fn entity_char(entity: &str) -> Option<char> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(decimal) = entity.strip_prefix('#') {
        return decimal.parse::<u32>().ok().and_then(char::from_u32);
    }
    Some(match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "rsquo" => '’',
        "lsquo" => '‘',
        "ldquo" => '“',
        "rdquo" => '”',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        _ => return None,
    })
}

fn matches_title(post_title: &str, target: &str) -> bool {
    let wanted = tokens(target);
    !wanted.is_empty() && tokens(movie_title(post_title)) == wanted
}

fn movie_title(title: &str) -> &str {
    let lower = title.to_ascii_lowercase();
    let mut split = None;
    let mut search = 0;
    while let Some(at) = lower[search..].find(" by ") {
        let at = search + at;
        split = Some(at);
        search = at + 4;
    }
    strip_variants(split.map_or(title, |at| &title[..at]))
}

fn strip_variants(mut title: &str) -> &str {
    title = title.trim();
    while let Some(rest) = title.strip_suffix(')') {
        let Some(open) = rest.rfind('(') else {
            break;
        };
        title = title[..open].trim_end();
    }
    title
}

fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut Vec<String>| {
        if !word.is_empty() {
            out.push(std::mem::take(word));
        }
    };
    for ch in text.chars() {
        if ch == '&' {
            flush(&mut word, &mut out);
            out.push("and".into());
        } else if matches!(ch, '\'' | '’' | '‘' | '`') {
            continue;
        } else if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                word.push(fold(lower));
            }
        } else {
            flush(&mut word, &mut out);
        }
    }
    flush(&mut word, &mut out);
    out
}

fn fold(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'č' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ŕ' | 'ř' => 'r',
        'ś' | 'š' | 'ş' => 's',
        'ť' | 'ţ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' => 'u',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::{PROVIDER, Page, Source, Title, decode_entities, matches_title, parse_page};
    use crate::model::ItemId;
    use crate::remote;
    use crate::testkit::{MockServer, Reply};

    const SEARCH: &str = r#"
        <div id="posts-container" class="grid" data-pages="2">
            <div id="post-1" class="fusion-post-grid portfolio_tags-misery">
                <div class="fusion-image-wrapper"><a href="https://alternativemovieposters.com/amp/misery-by-sam-holland/">
                    <img width="700" height="990" src="https://alternativemovieposters.com/wp-content/uploads/SamHolland_Misery.jpg" class="attachment-full size-full wp-post-image" srcset="https://alternativemovieposters.com/wp-content/uploads/SamHolland_Misery.jpg 700w, https://alternativemovieposters.com/wp-content/uploads/SamHolland_Misery-250x354.jpg 250w" />
                </a></div>
                <div class="fusion-post-content-wrapper"><div class="fusion-post-content post-content">
                    <h2 class="entry-title"><a href="https://alternativemovieposters.com/amp/misery-by-sam-holland/">Misery by Sam Holland</a></h2>
                </div></div>
            </div>
            <div id="post-2" class="fusion-post-grid portfolio_tags-misery">
                <h2 class="entry-title"><a href="https://alternativemovieposters.com/amp/misery-by-alan-gillett/">Misery by Alan Gillett</a></h2>
            </div>
        </div>
    "#;

    fn title(name: &str) -> Title {
        Title {
            id: ItemId::parse("20000000000000000000000000000001").expect("id"),
            label: name.into(),
            name: name.into(),
            original_title: None,
            tag: None,
            blur: None,
            held: false,
        }
    }

    #[test]
    fn parses_results_and_prefers_a_small_thumbnail_from_srcset() {
        let page: Page = parse_page(SEARCH);
        assert_eq!(page.total_pages, 2);
        assert_eq!(page.results.len(), 2);
        assert_eq!(page.results[0].title, "Misery by Sam Holland");
        let image = page.results[0].image.as_ref().expect("image");
        assert_eq!(
            image.url,
            "https://alternativemovieposters.com/wp-content/uploads/SamHolland_Misery.jpg"
        );
        assert_eq!(
            image.thumbnail.as_deref(),
            Some(
                "https://alternativemovieposters.com/wp-content/uploads/SamHolland_Misery-250x354.jpg"
            )
        );
        assert_eq!((image.width, image.height), (700, 990));
        assert!(page.results[1].image.is_none());
        assert_eq!(parse_page("<html>no results</html>").results.len(), 0);
    }

    #[test]
    fn matches_titles_across_punctuation_entities_and_variants() {
        assert!(matches_title("Misery by Sam Holland", "Misery"));
        assert!(matches_title(
            "Misery (30&#215;30 1989-90) by Gianluca Mattia",
            "Misery"
        ));
        assert!(matches_title(
            &decode_entities("Schindler&#8217;s List by John Dunn"),
            "Schindlers List"
        ));
        assert!(matches_title("Amélie by Anne Benjamin", "Amelie"));
        assert!(matches_title(
            "Spider-Man: No Way Home by Ben Robinson",
            "Spider-Man: No Way Home"
        ));
        assert!(!matches_title("Alien: Romulus by Travis English", "Alien"));
        assert!(!matches_title("Aliens by Ian Pestridge", "Alien"));
        assert!(!matches_title(
            "Blade Runner 2049 by Alyssa Rubbo",
            "Blade Runner"
        ));
    }

    #[tokio::test]
    async fn searches_only_the_pages_needed_and_falls_back_to_original_titles() {
        let server = MockServer::start(|request| {
            let page: u32 = request
                .param("paged")
                .and_then(|value| value.parse().ok())
                .unwrap_or(1);
            let body = if request.param("s").as_deref() == Some("Das Boot") {
                page_html(
                    1,
                    &[("Das Boot by Someone", "https://art.invalid/boot.jpg")],
                )
            } else {
                page_html(
                    4,
                    &match page {
                        1 => vec![("Alpha by One", "https://art.invalid/alpha-1.jpg")],
                        2 => vec![("Alpha by Two", "https://art.invalid/alpha-2.jpg")],
                        _ => vec![("Alpha by More", "https://art.invalid/alpha-3.jpg")],
                    },
                )
            };
            Reply::html(&body)
        })
        .await;
        let source = Source::at(remote::client().expect("client"), server.url(), 2);
        let mut movie = title("Alpha");
        movie.original_title = Some("Das Boot".into());
        let found = source.candidates(&movie, 2).await.expect("search");
        assert_eq!(found.len(), 2);
        assert!(
            found
                .iter()
                .all(|image| image.provider.as_deref() == Some(PROVIDER))
        );
        assert!(
            found
                .iter()
                .all(|image| image.language.as_deref() == Some("en"))
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].param("s").as_deref(), Some("Alpha"));
        assert_eq!(requests[1].param("paged").as_deref(), Some("2"));
        assert!(requests.iter().all(|request| request.path == "/"));

        let fallback = source
            .candidates(&title("No Match"), 2)
            .await
            .expect("none");
        assert!(fallback.is_empty());

        let mut original = title("No Match");
        original.original_title = Some("Das Boot".into());
        let fallback = source
            .candidates(&original, 2)
            .await
            .expect("original title");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].url, "https://art.invalid/boot.jpg");
    }

    #[tokio::test]
    async fn retries_transient_search_failures_only_once() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let first = AtomicBool::new(true);
        let server = MockServer::start(move |_| {
            if first.swap(false, Ordering::Relaxed) {
                Reply::status(503)
            } else {
                Reply::html("")
            }
        })
        .await;
        let source = Source::at(remote::client().expect("client"), server.url(), 2);
        source.page("Alpha", 1).await.expect("retry succeeds");
        assert_eq!(server.requests().len(), 2);

        for (status, attempts) in [(504, 2), (403, 1)] {
            let server = MockServer::start(move |_| Reply::status(status)).await;
            let source = Source::at(remote::client().expect("client"), server.url(), 2);
            assert!(source.page("Alpha", 1).await.is_err());
            assert_eq!(server.requests().len(), attempts);
        }
    }

    fn page_html(total_pages: u32, results: &[(&str, &str)]) -> String {
        let posts: String = results
            .iter()
            .enumerate()
            .map(|(at, (title, image))| {
                format!(
                    r#"<div id="post-{at}" class="fusion-post-grid">
                        <img width="700" height="1000" src="{image}" class="wp-post-image" />
                        <h2 class="entry-title"><a href="https://alternativemovieposters.com/amp/{at}/">{title}</a></h2>
                    </div>"#
                )
            })
            .collect();
        format!(r#"<div id="posts-container" data-pages="{total_pages}">{posts}</div>"#)
    }
}
