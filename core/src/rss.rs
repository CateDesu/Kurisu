use std::sync::{Arc, Weak};

use anyhow::{anyhow, Result};
use quick_xml::events::Event;
use quick_xml::Reader;

use crate::db::Db;
use crate::models::FeedFailure;

const FEEDS_KEY: &str = "rss_feeds";
const DEFAULT_FEEDS: &[&str] = &["https://nyaa.si/?page=rss&c=1_2&f=0"];
static FEED_READS: parking_lot::Mutex<Vec<Weak<FeedRead>>> = parking_lot::Mutex::new(Vec::new());
static HTTP_CLIENT: parking_lot::Mutex<Option<reqwest::Client>> = parking_lot::Mutex::new(None);
#[cfg(feature = "test-support")]
static FIXTURE_HTTP_CLIENT: parking_lot::Mutex<Option<reqwest::Client>> =
    parking_lot::Mutex::new(None);
static FETCH_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

#[cfg(feature = "test-support")]
fn fixture_rss_origin(value: &str) -> Result<reqwest::Url> {
    let url = crate::anilist::fixture_loopback_http_url(value)?;
    let raw_path = value
        .strip_prefix("http://")
        .and_then(|rest| rest.find('/').map(|index| &rest[index..]))
        .unwrap_or("");
    if url.path() != "/" || !matches!(raw_path, "" | "/") {
        return Err(anyhow!("fixture RSS URL must be an origin without a path"));
    }
    Ok(url)
}

#[cfg(feature = "test-support")]
fn configured_fixture_rss_origin() -> Result<Option<reqwest::Url>> {
    fixture_rss_from_env_value(std::env::var("KURISU_FIXTURE_RSS"))
}

#[cfg(feature = "test-support")]
fn fixture_rss_from_env_value(
    value: std::result::Result<String, std::env::VarError>,
) -> Result<Option<reqwest::Url>> {
    match value {
        Ok(value) => fixture_rss_origin(&value)
            .map(Some)
            .map_err(|error| anyhow!("invalid KURISU_FIXTURE_RSS: {error}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(error) => Err(anyhow!("invalid KURISU_FIXTURE_RSS: {error}")),
    }
}

#[derive(Debug, Default, Clone)]
pub struct RawItem {
    pub title: String,
    pub link: String,
    pub guid: String,
    pub info_hash: Option<String>,
    pub size: Option<String>,
    pub seeders: Option<i64>,
    pub leechers: Option<i64>,
    pub category_id: Option<String>,
    pub category: Option<String>,
    pub trusted: Option<bool>,
    pub remake: Option<bool>,
    pub published: Option<i64>,
}

/// Use defaults only when unset. An explicitly empty list stays empty.
pub fn get_feeds(db: &Db) -> Result<Vec<String>> {
    Ok(db
        .get_setting(FEEDS_KEY)?
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_else(|| DEFAULT_FEEDS.iter().map(|s| s.to_string()).collect()))
}

pub(crate) struct FeedRead {
    db: Arc<Db>,
    pub(crate) feeds: Vec<String>,
}

fn discard_feed_reads(reads: &mut Vec<Weak<FeedRead>>, db: &Db) {
    reads.retain(|read| {
        read.upgrade()
            .is_some_and(|read| !std::ptr::eq(Arc::as_ref(&read.db), db))
    });
}

pub(crate) fn read_feeds(db: &Arc<Db>) -> Result<Arc<FeedRead>> {
    let mut reads = FEED_READS.lock();
    let read = Arc::new(FeedRead {
        db: db.clone(),
        feeds: get_feeds(db)?,
    });
    discard_feed_reads(&mut reads, db);
    reads.push(Arc::downgrade(&read));
    Ok(read)
}

fn save_feeds(db: &Db, feeds: &[String]) -> Result<()> {
    db.set_setting(FEEDS_KEY, &serde_json::to_string(feeds)?)
}

pub fn add_feed(db: &Db, url: &str) -> Result<Vec<String>> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| anyhow!("feed URL must be a valid http:// or https:// URL"))?;
    validate_feed_url(&parsed)?;
    let url = parsed.as_str();
    let mut reads = FEED_READS.lock();
    let mut feeds = get_feeds(db)?;
    if !feeds.iter().any(|f| f == url) {
        feeds.push(url.to_string());
        save_feeds(db, &feeds)?;
        discard_feed_reads(&mut reads, db);
    }
    Ok(feeds)
}

fn host_ip(parsed: &reqwest::Url) -> Option<std::net::IpAddr> {
    parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()
}

fn is_loopback_host(parsed: &reqwest::Url) -> bool {
    parsed.host_str() == Some("localhost") || host_ip(parsed).is_some_and(|ip| ip.is_loopback())
}

fn is_non_public_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || octets[0] == 0
                || octets[0] >= 240
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
        }
        std::net::IpAddr::V6(v6) => {
            let segments = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || segments[0..6] == [0; 6]
        }
    }
}

fn is_local_redirect_target(parsed: &reqwest::Url) -> bool {
    let host = parsed.host_str().unwrap_or("").trim_end_matches('.');
    host == "localhost"
        || host.ends_with(".localhost")
        || host_ip(parsed).is_some_and(is_non_public_ip)
}

fn validate_feed_url(parsed: &reqwest::Url) -> Result<()> {
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(anyhow!("feed URL must start with http:// or https://"));
    }
    // Allow plaintext HTTP only for a local feed reader.
    if parsed.scheme() == "http" && !is_loopback_host(parsed) {
        return Err(anyhow!(
            "plain http feeds are only allowed for addresses on this machine, use https"
        ));
    }
    Ok(())
}

fn validate_redirect(previous: &[reqwest::Url], next: &reqwest::Url) -> Result<()> {
    validate_feed_url(next)?;
    if previous.iter().any(|url| url.scheme() == "https") && next.scheme() != "https" {
        return Err(anyhow!("https feed cannot redirect to plain http"));
    }
    if previous.iter().any(|url| !is_local_redirect_target(url)) && is_local_redirect_target(next) {
        return Err(anyhow!("remote feed cannot redirect to a local address"));
    }
    Ok(())
}

pub fn remove_feed(db: &Db, url: &str) -> Result<Vec<String>> {
    let mut reads = FEED_READS.lock();
    let mut feeds = get_feeds(db)?;
    feeds.retain(|f| f != url);
    save_feeds(db, &feeds)?;
    discard_feed_reads(&mut reads, db);
    Ok(feeds)
}

impl FeedRead {
    pub(crate) fn prune_seen(&self, carried: &[String]) -> Result<()> {
        let reads = FEED_READS.lock();
        // An edit or a newer refresh can supersede this snapshot even with the same URLs.
        if reads.iter().any(|read| std::ptr::eq(read.as_ptr(), self))
            && get_feeds(&self.db)? == self.feeds
        {
            self.db.prune_rss_seen_keeping(60, carried)?;
        }
        Ok(())
    }
}

const MAX_FEED_BYTES: u64 = 8 * 1024 * 1024;

pub struct FeedFetch {
    pub items: Vec<RawItem>,
    pub failures: Vec<FeedFailure>,
}

struct FeedTasks(Vec<tokio::task::JoinHandle<(String, Result<String>)>>);

impl Drop for FeedTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

fn http_client() -> Result<reqwest::Client> {
    let mut cached = HTTP_CLIENT.lock();
    if let Some(http) = cached.as_ref() {
        return Ok(http.clone());
    }
    let http = reqwest::Client::builder()
        .user_agent("Kurisu")
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if let Err(error) = validate_redirect(attempt.previous(), attempt.url()) {
                attempt.error(error.to_string())
            } else {
                reqwest::redirect::Policy::limited(3).redirect(attempt)
            }
        }))
        .build()?;
    *cached = Some(http.clone());
    Ok(http)
}

#[cfg(feature = "test-support")]
fn fixture_http_client() -> Result<reqwest::Client> {
    let mut cached = FIXTURE_HTTP_CLIENT.lock();
    if let Some(http) = cached.as_ref() {
        return Ok(http.clone());
    }
    let http = reqwest::Client::builder()
        .user_agent("Kurisu")
        .timeout(std::time::Duration::from_secs(20))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    *cached = Some(http.clone());
    Ok(http)
}

#[cfg(feature = "test-support")]
fn is_fixture_feed(feed: &str, origin: &reqwest::Url) -> bool {
    reqwest::Url::parse(feed).is_ok_and(|url| url.origin() == origin.origin())
}

pub async fn fetch_all(feeds: &[String]) -> Result<FeedFetch> {
    #[cfg(not(feature = "test-support"))]
    let http = http_client()?;
    #[cfg(feature = "test-support")]
    let fixture_origin = configured_fixture_rss_origin()?;
    let mut tasks = FeedTasks(Vec::with_capacity(feeds.len()));
    for feed in feeds {
        #[cfg(feature = "test-support")]
        let http = if fixture_origin
            .as_ref()
            .is_some_and(|origin| is_fixture_feed(feed, origin))
        {
            fixture_http_client()?
        } else {
            http_client()?
        };
        #[cfg(not(feature = "test-support"))]
        let http = http.clone();
        let feed = feed.clone();
        tasks.0.push(tokio::spawn(async move {
            let _slot = FETCH_SLOTS.acquire().await.expect("RSS semaphore is open");
            let fetched: Result<String> = async {
                validate_feed_url(&reqwest::Url::parse(&feed)?)?;
                let mut resp = http.get(&feed).send().await?;
                let status = resp.status();
                if !status.is_success() || status == reqwest::StatusCode::PARTIAL_CONTENT {
                    return Err(anyhow!("HTTP {status}"));
                }
                if resp.content_length().unwrap_or(0) > MAX_FEED_BYTES {
                    return Err(anyhow!("response larger than {MAX_FEED_BYTES} bytes"));
                }
                let mut body: Vec<u8> = Vec::new();
                while let Some(chunk) = resp.chunk().await? {
                    body.extend_from_slice(&chunk);
                    // Enforce the cap even when Content-Length is missing or false.
                    if body.len() as u64 > MAX_FEED_BYTES {
                        return Err(anyhow!("response exceeded {MAX_FEED_BYTES} bytes"));
                    }
                }
                Ok(String::from_utf8_lossy(&body).into_owned())
            }
            .await;
            (feed, fetched)
        }));
    }
    let mut results = Vec::with_capacity(tasks.0.len());
    // Retain every handle while awaiting so cancellation also stops the current task.
    for (i, task) in tasks.0.iter_mut().enumerate() {
        match task.await {
            Ok(pair) => results.push(pair),
            Err(e) => results.push((feeds[i].clone(), Err(anyhow!("feed task failed: {e}")))),
        }
    }

    let mut out: Vec<RawItem> = Vec::new();
    let mut seen_guids = std::collections::HashSet::new();
    let mut failures: Vec<FeedFailure> = Vec::new();
    for (feed, fetched) in results {
        match fetched {
            Ok(xml) => {
                let parsed = parse_rss_checked(&xml);
                let items = parsed.items;
                // Distinguish an empty RSS feed from an error page returned with HTTP 200.
                if !parsed.is_rss {
                    let msg = match parsed.error {
                        Some(err) => format!("response was not an RSS feed: {err}"),
                        None => "response was not an RSS feed".into(),
                    };
                    log::warn!("{feed}: {msg}");
                    failures.push(FeedFailure {
                        url: feed,
                        error: msg,
                    });
                    continue;
                }
                if let Some(err) = parsed.error {
                    let msg = format!(
                        "feed broke off mid parse, kept {} items recovered before the error: {err}",
                        items.len()
                    );
                    log::warn!("{feed}: {msg}");
                    failures.push(FeedFailure {
                        url: feed.clone(),
                        error: msg,
                    });
                }
                for mut item in items {
                    // Keep entries distinct when different feeds reuse a raw GUID.
                    item.guid = format!("{feed}\u{1}{}", item.guid);
                    let hash = item
                        .info_hash
                        .as_deref()
                        .and_then(info_hash_aliases)
                        .map(|[hex, _]| hex);
                    if seen_guids.insert((item.guid.clone(), hash)) {
                        out.push(item);
                    }
                }
            }
            Err(e) => {
                log::warn!("RSS fetch failed for {feed}: {e}");
                failures.push(FeedFailure {
                    url: feed,
                    error: e.to_string(),
                });
            }
        }
    }
    if out.is_empty() && !failures.is_empty() && failures.len() == feeds.len() {
        let errors = failures
            .iter()
            .map(|failure| format!("{}: {}", failure.url, failure.error))
            .collect::<Vec<_>>()
            .join("\n");
        return Err(anyhow!(errors));
    }
    Ok(FeedFetch {
        items: out,
        failures,
    })
}

fn search_url(query: &str, category: &str, filter: &str) -> Result<String> {
    if !matches!(category, "1_0" | "1_1" | "1_2" | "1_3" | "1_4") {
        return Err(anyhow!("unsupported torrent category"));
    }
    if !matches!(filter, "0" | "1" | "2") {
        return Err(anyhow!("unsupported torrent filter"));
    }
    let url = reqwest::Url::parse("https://nyaa.si/")?;
    #[cfg(feature = "test-support")]
    let url = configured_fixture_rss_origin()?.unwrap_or(url);
    #[cfg(test)]
    let url = tests::SEARCH_ORIGIN.try_with(Clone::clone).unwrap_or(url);
    Ok(search_url_at(url, query, category, filter))
}

fn search_url_at(mut url: reqwest::Url, query: &str, category: &str, filter: &str) -> String {
    url.query_pairs_mut()
        .append_pair("page", "rss")
        .append_pair("c", category)
        .append_pair("f", filter)
        .append_pair("q", query);
    url.into()
}

pub async fn search(query: &str, category: &str, filter: &str) -> Result<Vec<RawItem>> {
    let url = search_url(query, category, filter)?;
    let fetched = fetch_all(&[url]).await?;
    if let Some(failure) = fetched.failures.first() {
        return Err(anyhow!(
            "Could not complete the search: {}: {}",
            failure.url,
            failure.error
        ));
    }
    Ok(fetched.items)
}

pub async fn search_variants(
    queries: &[String],
    category: &str,
    filter: &str,
) -> Result<FeedFetch> {
    let urls = queries
        .iter()
        .map(|query| {
            let mut url = reqwest::Url::parse(&search_url(query, category, filter)?)?;
            url.query_pairs_mut()
                .append_pair("s", "seeders")
                .append_pair("o", "desc");
            Ok(url.into())
        })
        .collect::<Result<Vec<String>>>()?;
    let fetched = fetch_all(&urls).await?;
    if urls.is_empty() {
        return Err(anyhow!("Could not search for this show. Please try again."));
    }
    Ok(fetched)
}

pub(crate) struct ParsedFeed {
    pub items: Vec<RawItem>,
    pub is_rss: bool,
    /// Keep recovered items, but report a truncated document.
    pub error: Option<String>,
}

#[cfg(test)]
pub fn parse_rss(xml: &str) -> Vec<RawItem> {
    parse_rss_checked(xml).items
}

pub(crate) fn parse_rss_checked(xml: &str) -> ParsedFeed {
    let mut reader = Reader::from_str(xml);
    let mut out = Vec::new();
    let mut item: Option<RawItem> = None;
    // Only the closing tag at this depth may commit the field.
    let mut field: Option<String> = None;
    let mut field_depth = 0usize;
    let mut depth = 0usize;
    let mut document_depth = 0usize;
    let mut saw_root = false;
    let mut rss_root = false;
    let mut saw_channel = false;
    let mut in_channel = false;
    let mut buf = String::new();
    let mut error = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                document_depth += 1;
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if document_depth == 1 {
                    if saw_root {
                        error = Some("multiple XML roots".to_string());
                        break;
                    }
                    saw_root = true;
                    rss_root = name == "rss";
                }
                if rss_root && document_depth == 2 && name == "channel" {
                    saw_channel = true;
                    in_channel = true;
                }
                if in_channel && document_depth == 3 && name == "item" {
                    item = Some(RawItem::default());
                    field = None;
                    depth = 0;
                } else if item.is_some() {
                    if field.is_none() {
                        field = Some(name);
                        field_depth = depth;
                        buf.clear();
                    }
                    depth += 1;
                }
            }
            Ok(Event::Empty(e)) => {
                if document_depth == 0 {
                    if saw_root {
                        error = Some("multiple XML roots".to_string());
                        break;
                    }
                    saw_root = true;
                } else if rss_root && document_depth == 1 && e.name().as_ref() == b"channel" {
                    saw_channel = true;
                }
            }
            Ok(Event::Text(t)) => {
                if document_depth == 0
                    && !t.iter().all(|&b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
                {
                    error = Some("text outside the XML root".into());
                    break;
                }
                if item.is_some() && field.is_some() {
                    buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                }
            }
            Ok(Event::GeneralRef(_) | Event::CData(_)) if document_depth == 0 => {
                error = Some("text outside the XML root".into());
                break;
            }
            Ok(Event::GeneralRef(t)) => {
                if item.is_some() && field.is_some() {
                    buf.push_str(&decode_reference(&t));
                }
            }
            Ok(Event::CData(t)) => {
                if item.is_some() && field.is_some() {
                    buf.push_str(&String::from_utf8_lossy(t.as_ref()));
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if document_depth == 3 && name == "item" && in_channel {
                    if let Some(it) = item.take() {
                        if !it.title.is_empty() && !it.link.is_empty() {
                            out.push(finish_item(it));
                        }
                    }
                    field = None;
                } else if item.is_some() {
                    depth = depth.saturating_sub(1);
                    if depth == field_depth {
                        if let (Some(it), Some(f)) = (item.as_mut(), field.take()) {
                            let v = buf.trim();
                            match f.as_str() {
                                "title" => it.title = v.to_string(),
                                "link" => it.link = v.to_string(),
                                "guid" => it.guid = v.to_string(),
                                "pubDate" | "dc:date" => {
                                    it.published = parse_date(v).or(it.published)
                                }
                                "nyaa:infoHash" => {
                                    it.info_hash = (!v.is_empty()).then(|| v.to_string())
                                }
                                "nyaa:size" => it.size = (!v.is_empty()).then(|| v.to_string()),
                                "nyaa:seeders" => it.seeders = v.parse().ok(),
                                "nyaa:leechers" => it.leechers = v.parse().ok(),
                                "nyaa:categoryId" => {
                                    it.category_id = (!v.is_empty()).then(|| v.to_string())
                                }
                                "nyaa:category" => {
                                    it.category = (!v.is_empty()).then(|| v.to_string())
                                }
                                "nyaa:trusted" => it.trusted = parse_flag(v),
                                "nyaa:remake" => it.remake = parse_flag(v),
                                _ => {}
                            }
                            buf.clear();
                        }
                    }
                }
                if document_depth == 2 && name == "channel" {
                    in_channel = false;
                }
                document_depth = document_depth.saturating_sub(1);
            }
            Ok(Event::Eof) => {
                if document_depth != 0 {
                    error = Some("unexpected end of RSS document".to_string());
                }
                break;
            }
            Err(e) => {
                log::warn!("RSS parse stopped early: {e}");
                error = Some(e.to_string());
                break;
            }
            _ => {}
        }
    }
    ParsedFeed {
        items: out,
        is_rss: rss_root && saw_channel,
        error,
    }
}

fn parse_flag(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "1" => Some(true),
        "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

/// Preserve unknown entities instead of discarding the entire text node.
fn decode_reference(t: &quick_xml::events::BytesRef) -> String {
    let escaped = format!("&{};", String::from_utf8_lossy(t.as_ref()));
    quick_xml::escape::unescape_with(&escaped, |name| {
        Some(match name {
            "amp" => "&",
            "lt" => "<",
            "gt" => ">",
            "quot" => "\"",
            "apos" => "'",
            "nbsp" => "\u{a0}",
            "mdash" => "—",
            "ndash" => "–",
            "hellip" => "…",
            "copy" => "©",
            "middot" => "·",
            "laquo" => "«",
            "raquo" => "»",
            "lsquo" => "‘",
            "rsquo" => "’",
            "ldquo" => "“",
            "rdquo" => "”",
            _ => return None,
        })
    })
    .map(|c| c.into_owned())
    .unwrap_or(escaped)
}

fn parse_iso_utc(candidate: &str) -> Option<i64> {
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(&format!("{candidate}Z")) {
        return Some(d.timestamp());
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(d) = chrono::NaiveDateTime::parse_from_str(candidate, fmt) {
            return Some(d.and_utc().timestamp());
        }
    }
    None
}

/// Dates without a timezone use UTC.
fn parse_date(s: &str) -> Option<i64> {
    if let Ok(d) = chrono::DateTime::parse_from_rfc2822(s) {
        return Some(d.timestamp());
    }
    if s.len() > 3 && s.as_bytes()[s.len() - 3..].eq_ignore_ascii_case(b"utc") {
        let prefix = &s[..s.len() - 3];
        if prefix.ends_with(|c: char| c.is_ascii_whitespace()) {
            let trimmed = prefix.trim_end();
            if let Ok(d) = chrono::DateTime::parse_from_rfc2822(&format!("{trimmed} +0000")) {
                return Some(d.timestamp());
            }
            if let Some(ts) = parse_iso_utc(trimmed) {
                return Some(ts);
            }
        }
    }
    if let Ok(d) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp());
    }
    if let Some(ts) = parse_iso_utc(s) {
        return Some(ts);
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|t| t.and_utc().timestamp());
    }
    None
}

fn finish_item(mut it: RawItem) -> RawItem {
    if it.guid.is_empty() {
        it.guid = it.link.clone();
    }
    it
}

pub fn details_url(item: &RawItem) -> Option<String> {
    for value in [&item.guid, &item.link] {
        let value = value.rsplit('\u{1}').next().unwrap_or(value);
        let Ok(url) = reqwest::Url::parse(value) else {
            continue;
        };
        if url.scheme() == "https"
            && matches!(url.host_str(), Some("nyaa.si" | "www.nyaa.si"))
            && url.port().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.username().is_empty()
            && url.password().is_none()
        {
            let path = url.path().trim_end_matches('/');
            if let Some(id) = path
                .strip_prefix("/view/")
                .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
            {
                return Some(format!("https://nyaa.si/view/{id}"));
            }
            if let Some(id) = path
                .strip_prefix("/download/")
                .and_then(|p| p.strip_suffix(".torrent"))
            {
                if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(format!("https://nyaa.si/view/{id}"));
                }
            }
        }
    }
    None
}

pub(crate) fn valid_info_hash(info_hash: &str) -> Option<&str> {
    let hash = info_hash.trim();
    let valid = (hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        || (hash.len() == 32
            && hash
                .chars()
                .all(|c| matches!(c, 'A'..='Z' | 'a'..='z' | '2'..='7')));
    valid.then_some(hash)
}

pub(crate) fn info_hash_aliases(info_hash: &str) -> Option<[String; 2]> {
    let hash = valid_info_hash(info_hash)?;
    let mut bytes = [0u8; 20];
    if hash.len() == 40 {
        for (byte, pair) in bytes.iter_mut().zip(hash.as_bytes().as_chunks::<2>().0) {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
        }
    } else {
        for (group, output) in hash
            .as_bytes()
            .as_chunks::<8>()
            .0
            .iter()
            .zip(bytes.as_chunks_mut::<5>().0)
        {
            let mut bits = 0u64;
            for byte in group {
                let value = match byte.to_ascii_uppercase() {
                    b'A'..=b'Z' => byte.to_ascii_uppercase() - b'A',
                    b'2'..=b'7' => byte - b'2' + 26,
                    _ => return None,
                };
                bits = (bits << 5) | u64::from(value);
            }
            output.copy_from_slice(&bits.to_be_bytes()[3..]);
        }
    }
    let hex = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut base32 = String::with_capacity(32);
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    for group in bytes.as_chunks::<5>().0 {
        let bits = group
            .iter()
            .fold(0u64, |bits, byte| (bits << 8) | u64::from(*byte));
        for shift in (0..8).rev() {
            base32.push(ALPHABET[((bits >> (shift * 5)) & 31) as usize] as char);
        }
    }
    Some([hex, base32])
}

/// Validate the hash before embedding it so feed text cannot inject magnet parameters.
pub fn magnet_for(info_hash: &str, title: &str) -> Option<String> {
    let Some(hash) = valid_info_hash(info_hash) else {
        log::warn!("feed item carried a malformed info hash: {info_hash:?}");
        return None;
    };
    Some(format!(
        "magnet:?xt=urn:btih:{hash}&dn={}",
        crate::anilist::urlencoding::encode(title)
    ))
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "test-support")]
    #[test]
    fn fixture_origin_preserves_search_query_and_rejects_unsafe_settings() {
        use std::env::VarError;

        let origin = super::fixture_rss_origin("http://127.0.0.1:39420").unwrap();
        let query = r#""進撃の巨人" -1080p &c=0_0"#;
        let url = reqwest::Url::parse(&super::search_url_at(origin, query, "1_2", "2")).unwrap();
        assert_eq!(
            url.as_str().split('?').next(),
            Some("http://127.0.0.1:39420/")
        );
        let fixture_origin = super::fixture_rss_origin("http://127.0.0.1:39420").unwrap();
        assert!(super::is_fixture_feed(url.as_str(), &fixture_origin));
        assert!(!super::is_fixture_feed(
            "https://nyaa.si/?page=rss",
            &fixture_origin
        ));
        assert!(!super::is_fixture_feed(
            "http://127.0.0.2:39420/?page=rss",
            &fixture_origin
        ));
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs["page"], "rss");
        assert_eq!(pairs["c"], "1_2");
        assert_eq!(pairs["f"], "2");
        assert_eq!(pairs["q"], query);
        assert!(super::fixture_rss_origin("http://[::1]:39420/").is_ok());
        assert!(super::fixture_rss_from_env_value(Err(VarError::NotPresent))
            .unwrap()
            .is_none());
        for invalid in [
            "https://127.0.0.1:39420",
            "http://localhost:39420",
            "http://2130706433:39420",
            "http://192.0.2.1:39420",
            "http://user@127.0.0.1:39420",
            "http://127.0.0.1:39420/feed",
            "http://127.0.0.1:39420/%2e",
            "http://127.0.0.1:39420/?page=rss",
            "http://127.0.0.1:39420/#fragment",
        ] {
            assert!(
                super::fixture_rss_from_env_value(Ok(invalid.into())).is_err(),
                "{invalid}"
            );
        }
    }

    #[cfg(feature = "test-support")]
    #[tokio::test]
    async fn fixture_client_does_not_follow_redirects() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", source.local_addr().unwrap());
        let location = format!("http://{}/elsewhere", destination.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = source.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await.unwrap();
            socket
                .write_all(
                    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
        });
        let response = super::fixture_http_client()
            .unwrap()
            .get(url)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        server.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), destination.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn feed_edits_preserve_unreadable_saved_settings() {
        for saved in [
            rusqlite::types::Value::Text("[invalid".into()),
            rusqlite::types::Value::Blob(b"unreadable".to_vec()),
        ] {
            for add in [true, false] {
                let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
                db.0.lock()
                    .execute(
                        "INSERT INTO settings (key, value) VALUES (?, ?)",
                        rusqlite::params![super::FEEDS_KEY, saved],
                    )
                    .unwrap();
                assert!(super::get_feeds(&db).is_err());
                let result = if add {
                    super::add_feed(&db, "https://example.com/rss")
                } else {
                    super::remove_feed(&db, "https://example.com/rss")
                };
                let retained: rusqlite::types::Value =
                    db.0.lock()
                        .query_row(
                            "SELECT value FROM settings WHERE key = ?",
                            [super::FEEDS_KEY],
                            |row| row.get(0),
                        )
                        .unwrap();
                assert_eq!(retained, saved);
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn only_unset_feeds_use_defaults() {
        let db = crate::db::Db::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(super::get_feeds(&db).unwrap(), super::DEFAULT_FEEDS);
        assert!(super::remove_feed(&db, super::DEFAULT_FEEDS[0])
            .unwrap()
            .is_empty());
        assert!(super::get_feeds(&db).unwrap().is_empty());
        super::add_feed(&db, "https://example.com/rss").unwrap();
        assert_eq!(
            super::get_feeds(&db).unwrap(),
            vec!["https://example.com/rss"]
        );
    }

    #[test]
    fn only_the_latest_feed_read_can_prune_seen_marks() {
        let db = Arc::new(Db::open(std::path::Path::new(":memory:")).unwrap());
        db.0.lock()
            .execute("INSERT INTO rss_seen VALUES ('older-mark',0)", [])
            .unwrap();
        let earlier = read_feeds(&db).unwrap();
        let latest = read_feeds(&db).unwrap();
        latest.prune_seen(&["older-mark".into()]).unwrap();
        drop(latest);
        earlier.prune_seen(&[]).unwrap();
        assert!(db.rss_seen_set().unwrap().contains("older-mark"));
    }

    #[test]
    fn release_pages_are_derived_only_from_valid_nyaa_urls() {
        for (guid, link, expected) in [
            (
                "https://nyaa.si/view/123",
                "https://nyaa.si/download/123.torrent",
                Some("https://nyaa.si/view/123"),
            ),
            (
                "feed\u{1}https://nyaa.si/view/42",
                "",
                Some("https://nyaa.si/view/42"),
            ),
            (
                "opaque-guid",
                "https://nyaa.si/download/99.torrent",
                Some("https://nyaa.si/view/99"),
            ),
            ("javascript:alert(1)", "https://evil.example/view/1", None),
            ("https://nyaa.si@evil.example/view/1", "", None),
            ("https://evil@nyaa.si/view/1", "", None),
            ("https://nyaa.si/view/not-a-release", "", None),
        ] {
            let item = RawItem {
                guid: guid.into(),
                link: link.into(),
                ..Default::default()
            };
            assert_eq!(details_url(&item).as_deref(), expected);
        }
    }
    use super::*;

    #[test]
    fn invalid_feed_hash_does_not_offer_a_magnet() {
        for hash in ["", "not-a-hash", "abcdef&tr=https://example.com"] {
            assert!(serde_json::to_value(magnet_for(hash, "Some Show - 05"))
                .unwrap()
                .is_null());
        }
    }

    #[tokio::test]
    async fn truncated_xml_reports_recovered_items() {
        let first =
            "<rss><channel><item><title>First</title><link>https://example.com/1</link></item>";
        for suffix in ["<item><title>Second", "", "</channel>"] {
            let xml = format!("{first}{suffix}");
            let parsed = parse_rss_checked(&xml);
            assert_eq!(parsed.items.len(), 1);
            assert!(parsed.error.is_some());
            let fetched = fetch_full(serve_body(&xml)).await.unwrap();
            assert_eq!(fetched.items.len(), 1);
            assert_eq!(fetched.failures.len(), 1);
        }
        for xml in [
            "<rss><channel/></rss>",
            "<rss/>",
            "<rss><channel></channel></rss>",
        ] {
            let parsed = parse_rss_checked(xml);
            assert!(parsed.items.is_empty());
            assert!(parsed.error.is_none());
        }
    }

    const SAMPLE: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa">
  <channel>
    <title>Nyaa - Home</title>
    <item>
      <title>[SubsPlease] Some Show - 05 (1080p) [ABC123].mkv</title>
      <link>https://nyaa.si/download/1000001.torrent</link>
      <guid isPermaLink="true">https://nyaa.si/view/1000001</guid>
      <pubDate>Mon, 20 Jul 2026 21:38:00 -0000</pubDate>
      <nyaa:seeders>123</nyaa:seeders>
      <nyaa:leechers>7</nyaa:leechers>
      <nyaa:infoHash>abcdef0123456789abcdef0123456789abcdef01</nyaa:infoHash>
      <nyaa:size>1.4 GiB</nyaa:size>
      <nyaa:categoryId>1_2</nyaa:categoryId>
      <nyaa:category>Anime - English-translated</nyaa:category>
      <nyaa:trusted>Yes</nyaa:trusted>
      <nyaa:remake>No</nyaa:remake>
    </item>
    <item>
      <title><![CDATA[[Group] R&D Show - 02 [720p]]]></title>
      <link>https://nyaa.si/download/1000002.torrent</link>
      <guid>https://nyaa.si/view/1000002</guid>
      <pubDate>not a date</pubDate>
      <nyaa:categoryId>1_3</nyaa:categoryId>
      <nyaa:category>Anime - Non-English-translated</nyaa:category>
      <nyaa:trusted>No</nyaa:trusted>
      <nyaa:remake>Yes</nyaa:remake>
    </item>
    <item>
      <title>Entity &amp; Escapes - 09</title>
      <link>https://nyaa.si/download/1000003.torrent</link>
    </item>
  </channel>
</rss>"#;

    #[test]
    fn parses_nyaa_items() {
        let items = parse_rss(SAMPLE);
        assert_eq!(items.len(), 3);
        let a = &items[0];
        assert_eq!(a.title, "[SubsPlease] Some Show - 05 (1080p) [ABC123].mkv");
        assert_eq!(a.link, "https://nyaa.si/download/1000001.torrent");
        assert_eq!(a.guid, "https://nyaa.si/view/1000001");
        assert_eq!(a.seeders, Some(123));
        assert_eq!(a.leechers, Some(7));
        assert_eq!(a.size.as_deref(), Some("1.4 GiB"));
        assert_eq!(a.category_id.as_deref(), Some("1_2"));
        assert_eq!(a.category.as_deref(), Some("Anime - English-translated"));
        assert_eq!(a.trusted, Some(true));
        assert_eq!(a.remake, Some(false));
        assert!(a.published.is_some());
        assert_eq!(
            a.info_hash.as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        let b = &items[1];
        assert_eq!(b.title, "[Group] R&D Show - 02 [720p]");
        assert_eq!(b.published, None);
        assert_eq!(b.category_id.as_deref(), Some("1_3"));
        assert_eq!(b.trusted, Some(false));
        assert_eq!(b.remake, Some(true));
        let c = &items[2];
        assert_eq!(c.title, "Entity & Escapes - 09");
        assert_eq!(c.guid, c.link);
        assert_eq!(c.category_id, None);
        assert_eq!(c.category, None);
        assert_eq!(c.trusted, None);
        assert_eq!(c.remake, None);
    }

    #[test]
    fn malformed_release_flags_stay_unknown() {
        let items = parse_rss(
            r#"<rss xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel><item>
            <title>Unknown</title><link>https://example.com/1</link>
            <nyaa:trusted>maybe</nyaa:trusted><nyaa:remake>unknown</nyaa:remake>
            </item></channel></rss>"#,
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].trusted, None);
        assert_eq!(items[0].remake, None);
    }

    #[test]
    fn search_filters_preserve_query_syntax() {
        let query = r#""進撃の巨人"|"Attack on Titan" -1080p &c=0_0"#;
        for category in ["1_0", "1_1", "1_2", "1_3", "1_4"] {
            for filter in ["0", "1", "2"] {
                let url =
                    reqwest::Url::parse(&search_url(query, category, filter).unwrap()).unwrap();
                let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
                assert_eq!(url.host_str(), Some("nyaa.si"));
                assert_eq!(pairs.len(), 4);
                assert_eq!(pairs["page"], "rss");
                assert_eq!(pairs["c"], category);
                assert_eq!(pairs["f"], filter);
                assert_eq!(pairs["q"], query);
            }
        }
        assert!(search_url(query, "1_2&f=0", "2").is_err());
        assert!(search_url(query, "1_2", "unknown").is_err());
    }

    #[test]
    fn magnet_builds() {
        let hash = "abcdef0123456789abcdef0123456789abcdef01";
        let m = magnet_for(hash, "My Show - 05");
        assert_eq!(
            m,
            Some(format!("magnet:?xt=urn:btih:{hash}&dn=My%20Show%20-%2005"))
        );
        assert!(magnet_for("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567", "t")
            .unwrap()
            .starts_with("magnet:?xt=urn:btih:"));
    }

    #[test]
    fn hash_aliases_preserve_the_same_twenty_bytes_in_both_encodings() {
        for (hex, base32) in [
            (
                "abcdef0123456789abcdef0123456789abcdef01",
                "vpg66ajdivtytk6n54asgrlhrgv433yb",
            ),
            (
                "0000000000000000000000000000000000000000",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            ),
            (
                "ffffffffffffffffffffffffffffffffffffffff",
                "77777777777777777777777777777777",
            ),
        ] {
            for value in [
                hex.to_string(),
                base32.to_string(),
                format!(" {} ", base32.to_uppercase()),
            ] {
                assert_eq!(info_hash_aliases(&value), Some([hex.into(), base32.into()]));
            }
        }
        for invalid in ["", "not-a-hash", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa1"] {
            assert!(info_hash_aliases(invalid).is_none());
        }
        assert_eq!(
            crate::show_torrents::seen_guid_aliases("opaque-guid"),
            ["opaque-guid"]
        );
        assert_eq!(
            crate::show_torrents::seen_guid_aliases("nyaa-show\u{1}invalid"),
            ["nyaa-show\u{1}invalid"]
        );
    }

    #[test]
    fn magnet_rejects_malformed_info_hash() {
        let m = magnet_for("abc&tr=http://evil/announce", "My Show");
        assert_eq!(m, None);
    }

    struct Capture;
    static CAPTURE: Capture = Capture;
    static LOG_LINES: parking_lot::Mutex<Vec<String>> = parking_lot::Mutex::new(Vec::new());
    impl log::Log for Capture {
        fn enabled(&self, _: &log::Metadata) -> bool {
            true
        }
        fn log(&self, record: &log::Record) {
            LOG_LINES.lock().push(record.args().to_string());
        }
        fn flush(&self) {}
    }
    fn install_logger() {
        let _ = log::set_logger(&CAPTURE);
        log::set_max_level(log::LevelFilter::Warn);
    }

    #[test]
    fn bad_entity_keeps_text() {
        let xml = r#"<rss version="2.0"><channel>
            <item>
              <title>Show&nbsp;Name &amp; Friends - 01</title>
              <link>https://example.com/1.torrent</link>
            </item>
            <item>
              <title>Odd &bogus; Entity - 02</title>
              <link>https://example.com/2.torrent</link>
            </item>
        </channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].title, "Show\u{a0}Name & Friends - 01");
        assert_eq!(items[1].title, "Odd &bogus; Entity - 02");
    }

    #[test]
    fn feed_entities_decode_once_and_preserve_unknown_names() {
        let items = parse_rss(
            "<rss><channel><item><title>A &amp; &bogus; &#x65E5;&#26412; &amp;lt;</title>\
             <link>https://example.com/?a=1&amp;b=2</link></item></channel></rss>",
        );
        assert_eq!(items[0].title, "A & &bogus; 日本 &lt;");
        assert_eq!(items[0].link, "https://example.com/?a=1&b=2");
    }

    #[test]
    fn nested_element_inside_field() {
        let xml = r#"<rss version="2.0"><channel>
            <item>
              <title>Foo <b>Bar</b> Baz - 03</title>
              <link>https://example.com/3.torrent</link>
            </item>
        </channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Foo Bar Baz - 03");
        assert_eq!(items[0].link, "https://example.com/3.torrent");
    }

    #[test]
    fn truncated_feed_keeps_items_and_warns() {
        install_logger();
        let xml = r#"<rss version="2.0"><channel>
            <item>
              <title>Good - 01</title>
              <link>https://example.com/1.torrent</link>
            </item>
            <item>
              <title>Broken</oops>
              <link>https://example.com/2.torrent</link>
            </item>
        </channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Good - 01");
        assert!(
            LOG_LINES.lock().iter().any(|l| l.contains("stopped early")),
            "expected a truncation warning, got: {:?}",
            LOG_LINES.lock()
        );
    }

    #[test]
    fn parses_iso_and_dc_dates() {
        let xml = r#"<rss version="2.0"><channel>
            <item>
              <title>RFC2822 - 01</title>
              <link>https://example.com/1.torrent</link>
              <pubDate>Mon, 20 Jul 2026 21:38:00 -0000</pubDate>
            </item>
            <item>
              <title>ISO pubDate - 02</title>
              <link>https://example.com/2.torrent</link>
              <pubDate>2026-07-20T21:38:00+00:00</pubDate>
            </item>
            <item>
              <title>dc:date - 03</title>
              <link>https://example.com/3.torrent</link>
              <dc:date>2026-07-20T21:38:00Z</dc:date>
            </item>
            <item>
              <title>Naive - 04</title>
              <link>https://example.com/4.torrent</link>
              <pubDate>2026-07-20 21:38:00</pubDate>
            </item>
            <item>
              <title>Date only - 05</title>
              <link>https://example.com/5.torrent</link>
              <dc:date>2026-07-20</dc:date>
            </item>
        </channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 5);
        let ts = items[0].published.expect("rfc2822 pubDate");
        assert_eq!(items[1].published, Some(ts));
        assert_eq!(items[2].published, Some(ts));
        assert_eq!(items[3].published, Some(ts));
        assert_eq!(items[4].published, Some(ts - (21 * 3600 + 38 * 60)));
    }

    #[test]
    fn parses_utc_suffixed_dates_and_treats_empty_nyaa_metadata_as_absent() {
        let xml = r#"<rss version="2.0" xmlns:nyaa="https://nyaa.si/xmlns/nyaa"><channel>
            <item>
              <title>RFC2822 - 01</title>
              <link>https://example.com/1.torrent</link>
              <pubDate>Mon, 20 Jul 2026 21:38:00 -0000</pubDate>
            </item>
            <item>
              <title>RFC2822 UTC - 02</title>
              <link>https://example.com/2.torrent</link>
              <pubDate>Mon, 20 Jul 2026 21:38:00 UTC</pubDate>
              <nyaa:infoHash></nyaa:infoHash>
              <nyaa:size>   </nyaa:size>
            </item>
            <item>
              <title>Naive UTC - 03</title>
              <link>https://example.com/3.torrent</link>
              <pubDate>2026-07-20 21:38:00 UTC</pubDate>
            </item>
            <item>
              <title>ISO space utc - 04</title>
              <link>https://example.com/4.torrent</link>
              <dc:date>2026-07-20T21:38:00  utc</dc:date>
            </item>
            <item>
              <title>Bad UTC suffix - 05</title>
              <link>https://example.com/5.torrent</link>
              <pubDate>Mon, 20 Jul 2026 21:38:00 fooUTC</pubDate>
            </item>
        </channel></rss>"#;
        let items = parse_rss(xml);
        assert_eq!(items.len(), 5);
        let ts = items[0].published.expect("rfc2822 pubDate");
        assert_eq!(items[1].published, Some(ts));
        assert_eq!(items[1].info_hash, None);
        assert_eq!(items[1].size, None);
        assert_eq!(items[2].published, Some(ts));
        assert_eq!(items[3].published, Some(ts));
        assert_eq!(items[4].published, None);
    }

    #[test]
    fn parses_mixed_case_utc_and_fractional_iso_dates_while_rejecting_double_zones() {
        let ts = parse_date("Mon, 20 Jul 2026 21:38:00 +0000").unwrap();
        for positive in [
            "Mon, 20 Jul 2026 21:38:00 Utc",
            "2026-07-20 21:38:00 Utc",
            "2026-07-20T21:38:00.123",
            "2026-07-20 21:38:00.123 UTC",
            "2026-07-20t21:38:00 utc",
            "2026-07-20t21:38:00.5 Utc",
            "2026-7-20 21:38:00.123",
        ] {
            assert_eq!(
                parse_date(positive),
                Some(ts),
                "expected valid date: {positive}"
            );
        }
        assert!(parse_date("2026-07-20T23:59:60").is_some());
        assert!(parse_date("2026-07-20 23:59:60 UTC").is_some());

        for negative in [
            "Mon, 20 Jul 2026 21:38:00 +0900 UTC",
            "2026-07-20T21:38:00+09:00 UTC",
            "2026-07-20T21:38:00Z UTC",
            "Mon, 20 Jul 2026 21:38:00 JST",
            "あ",
            "あa",
            "😀",
            "日本語utc",
            "2026-07-20 21:38:00\u{3000}utc",
        ] {
            assert_eq!(
                parse_date(negative),
                None,
                "expected invalid date: {negative}"
            );
        }
    }

    async fn fetch_with_server(
        respond: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    ) -> Result<Vec<RawItem>> {
        fetch_full(respond).await.map(|f| f.items)
    }

    async fn fetch_full(
        respond: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    ) -> Result<FeedFetch> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            respond(&mut stream);
        });
        fetch_all(&[format!("http://127.0.0.1:{port}/rss")]).await
    }

    fn serve_body(body: &str) -> impl FnOnce(&mut std::net::TcpStream) + Send + 'static {
        let body = body.to_owned();
        move |stream| {
            use std::io::{Read, Write};
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        }
    }

    tokio::task_local! {
        pub(super) static SEARCH_ORIGIN: reqwest::Url;
    }

    struct PersistentFeedServer {
        origin: reqwest::Url,
        requests: std::sync::Arc<parking_lot::Mutex<Vec<(usize, String)>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl PersistentFeedServer {
        async fn start(responses: Vec<String>) -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin =
                reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap()))
                    .unwrap();
            let requests = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
            let received = requests.clone();
            let responses = std::sync::Arc::new(parking_lot::Mutex::new(
                std::collections::VecDeque::from(responses),
            ));
            let task = tokio::spawn(async move {
                let mut handlers = tokio::task::JoinSet::new();
                let mut connections = 0;
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.unwrap();
                            connections += 1;
                            let connection = connections;
                            let received = received.clone();
                            let responses = responses.clone();
                            handlers.spawn(async move {
                                let mut socket = BufReader::new(socket);
                                loop {
                                    let mut request = String::new();
                                    loop {
                                        let mut line = String::new();
                                        if socket.read_line(&mut line).await.unwrap() == 0 {
                                            return;
                                        }
                                        request.push_str(&line);
                                        if line == "\r\n" {
                                            break;
                                        }
                                    }
                                    received.lock().push((connection, request));
                                    let response = responses.lock().pop_front().unwrap();
                                    socket.get_mut().write_all(response.as_bytes()).await.unwrap();
                                    if response.is_empty() || response.contains("\r\nConnection: close\r\n") {
                                        return;
                                    }
                                }
                            });
                        }
                        Some(result) = handlers.join_next(), if !handlers.is_empty() => {
                            result.unwrap();
                        }
                    }
                }
            });
            Self {
                origin,
                requests,
                task,
            }
        }
    }

    impl Drop for PersistentFeedServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn persistent_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    struct ObservedFeedServer {
        origin: reqwest::Url,
        requests:
            tokio::sync::mpsc::UnboundedReceiver<(String, tokio::sync::oneshot::Sender<String>)>,
        closed: tokio::sync::mpsc::UnboundedReceiver<String>,
        stop: tokio::sync::oneshot::Sender<()>,
        tasks: tokio::task::JoinSet<()>,
    }

    fn closing_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    impl ObservedFeedServer {
        async fn start() -> Self {
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin =
                reqwest::Url::parse(&format!("http://{}/", listener.local_addr().unwrap()))
                    .unwrap();
            let (requests_tx, requests) = tokio::sync::mpsc::unbounded_channel();
            let (closed_tx, closed) = tokio::sync::mpsc::unbounded_channel();
            let (stop, mut stopped) = tokio::sync::oneshot::channel();
            let mut tasks = tokio::task::JoinSet::new();
            tasks.spawn(async move {
                let mut handlers = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _ = &mut stopped => break,
                        accepted = listener.accept() => {
                            let (socket, _) = accepted.unwrap();
                            let requests = requests_tx.clone();
                            let closed = closed_tx.clone();
                            handlers.spawn(async move {
                                let mut socket = BufReader::new(socket);
                                let mut line = String::new();
                                socket.read_line(&mut line).await.unwrap();
                                let target = line.split_whitespace().nth(1).unwrap().to_owned();
                                loop {
                                    line.clear();
                                    assert_ne!(socket.read_line(&mut line).await.unwrap(), 0);
                                    if line == "\r\n" {
                                        break;
                                    }
                                }
                                let (respond, response) = tokio::sync::oneshot::channel::<String>();
                                requests.send((target.clone(), respond)).unwrap();
                                let mut byte = [0];
                                tokio::select! {
                                    response = response => {
                                        socket.get_mut().write_all(response.unwrap().as_bytes()).await.unwrap();
                                    }
                                    read = socket.read(&mut byte) => {
                                        assert_eq!(read.unwrap(), 0, "unexpected request body");
                                        closed.send(target).unwrap();
                                    }
                                }
                            });
                        }
                        Some(result) = handlers.join_next(), if !handlers.is_empty() => {
                            result.unwrap();
                        }
                    }
                }
                drop(listener);
                while let Some(result) = handlers.join_next().await {
                    result.unwrap();
                }
            });
            Self {
                origin,
                requests,
                closed,
                stop,
                tasks,
            }
        }

        async fn request(&mut self) -> (String, tokio::sync::oneshot::Sender<String>) {
            tokio::time::timeout(std::time::Duration::from_secs(2), self.requests.recv())
                .await
                .expect("feed request did not dispatch")
                .expect("feed observer stopped")
        }

        async fn assert_idle(&mut self) {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), self.requests.recv())
                    .await
                    .is_err(),
                "unexpected feed request"
            );
        }

        async fn finish(mut self) {
            self.stop.send(()).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), self.tasks.join_next())
                .await
                .expect("feed handlers did not finish")
                .unwrap()
                .unwrap();
            assert!(self.tasks.is_empty());
            assert!(self.requests.try_recv().is_err());
            assert!(self.closed.try_recv().is_err());
        }
    }

    #[test]
    fn cancelled_searches_release_active_and_queued_feed_work() {
        const CHILD: &str = "KURISU_TEST_RSS_CANCELLATION";
        if std::env::var_os(CHILD).is_none() {
            // Isolate the shared semaphore and client from parallel tests.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rss::tests::cancelled_searches_release_active_and_queued_feed_work",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("KURISU_FIXTURE_RSS")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .env("no_proxy", "127.0.0.1,localhost")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                exercise_feed_cancellation(),
            )
            .await
            .expect("feed cancellation regression exceeded its deadline");
        });
    }

    async fn exercise_feed_cancellation() {
        use std::future::Future;
        use std::task::Poll;

        let mut server = ObservedFeedServer::start().await;
        let mut jobs = tokio::task::JoinSet::new();
        for count in [1, 8] {
            let origin = server.origin.clone();
            let feeds: Vec<String> = (0..count)
                .map(|i| origin.join(&format!("old-{i}")).unwrap().into())
                .collect();
            let job = jobs.spawn(async move {
                if count == 1 {
                    SEARCH_ORIGIN
                        .scope(origin, search("old", "1_2", "0"))
                        .await
                        .unwrap();
                } else {
                    fetch_all(&feeds).await.unwrap();
                }
            });
            let mut held = std::collections::BTreeMap::new();
            for _ in 0..count.min(4) {
                let (target, respond) = server.request().await;
                assert!(held.insert(target, respond).is_none());
            }
            assert_eq!(FETCH_SLOTS.available_permits(), 4 - count.min(4));
            server.assert_idle().await;
            job.abort();
            assert!(jobs.join_next().await.unwrap().unwrap_err().is_cancelled());
            let mut closed = std::collections::BTreeSet::new();
            for _ in 0..held.len() {
                closed.insert(
                    tokio::time::timeout(std::time::Duration::from_secs(2), server.closed.recv())
                        .await
                        .expect("cancelled feed connection stayed open")
                        .unwrap(),
                );
            }
            assert_eq!(closed, held.keys().cloned().collect());
            assert_eq!(FETCH_SLOTS.available_permits(), 4);
            let origin = server.origin.clone();
            jobs.spawn(async move {
                let items = SEARCH_ORIGIN
                    .scope(origin, search("fresh", "1_3", "2"))
                    .await
                    .unwrap();
                assert_eq!(items.len(), 3);
            });
            let (target, respond) = server.request().await;
            let url = server.origin.join(&target).unwrap();
            assert!(url
                .query_pairs()
                .any(|(key, value)| key == "q" && value == "fresh"));
            respond.send(closing_response(SAMPLE)).unwrap();
            jobs.join_next().await.unwrap().unwrap();
            server.assert_idle().await;
            drop(held);
        }

        let feeds: Vec<String> = (0..4)
            .map(|i| server.origin.join(&format!("held-{i}")).unwrap().into())
            .collect();
        let expected = feeds.clone();
        jobs.spawn(async move {
            let fetched = fetch_all(&expected).await.unwrap();
            assert_eq!(fetched.items.len(), 6);
            assert!(fetched.items[..3]
                .iter()
                .all(|item| item.guid.starts_with(&expected[0])));
            assert!(fetched.items[3..]
                .iter()
                .all(|item| item.guid.starts_with(&expected[2])));
            assert_eq!(
                fetched
                    .failures
                    .iter()
                    .map(|failure| failure.url.as_str())
                    .collect::<Vec<_>>(),
                [expected[1].as_str(), expected[3].as_str()]
            );
            assert!(fetched.failures[0].error.contains("503"));
            assert!(fetched.failures[1].error.contains("not an RSS feed"));
        });
        let mut held = std::collections::BTreeMap::new();
        for _ in 0..4 {
            let (target, respond) = server.request().await;
            held.insert(target, respond);
        }
        assert_eq!(FETCH_SLOTS.available_permits(), 0);
        for (category, filter) in [("1_0", "0"), ("1_1", "1"), ("1_2", "2"), ("1_3", "0")] {
            let mut stale = Box::pin(SEARCH_ORIGIN.scope(
                server.origin.clone(),
                search("queued-old", category, filter),
            ));
            assert!(
                std::future::poll_fn(|cx| Poll::Ready(stale.as_mut().poll(cx).is_pending())).await
            );
            server.assert_idle().await;
            drop(stale);
        }
        let origin = server.origin.clone();
        jobs.spawn(async move {
            assert_eq!(
                SEARCH_ORIGIN
                    .scope(origin, search("queued-fresh", "1_4", "1"))
                    .await
                    .unwrap()
                    .len(),
                3
            );
        });
        server.assert_idle().await;
        assert_eq!(FETCH_SLOTS.available_permits(), 0);
        for (target, respond) in held.into_iter().rev() {
            let response = match target.as_str() {
                "/held-1" => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                "/held-3" => "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(),
                _ => closing_response(SAMPLE),
            };
            respond.send(response).unwrap();
        }
        let (target, respond) = server.request().await;
        let url = server.origin.join(&target).unwrap();
        assert!(url
            .query_pairs()
            .any(|(key, value)| key == "q" && value == "queued-fresh"));
        respond.send(closing_response(SAMPLE)).unwrap();
        while let Some(result) = jobs.join_next().await {
            result.unwrap();
        }
        assert_eq!(FETCH_SLOTS.available_permits(), 4);
        server.assert_idle().await;
        server.finish().await;
    }

    #[tokio::test]
    async fn sequential_refreshes_and_searches_share_one_connection() {
        let server = PersistentFeedServer::start(vec![persistent_response(SAMPLE); 6]).await;
        let feeds = [server.origin.join("rss").unwrap().into()];
        SEARCH_ORIGIN
            .scope(server.origin.clone(), async {
                for _ in 0..2 {
                    let fetched = fetch_all(&feeds).await.unwrap();
                    assert_eq!(fetched.items.len(), 3);
                    assert!(fetched.failures.is_empty());
                }
                for query in ["First search", "Second search"] {
                    assert_eq!(search(query, "1_2", "2").await.unwrap().len(), 3);
                }
                for query in ["First show", "Second show"] {
                    let fetched = search_variants(&[query.into()], "1_2", "2").await.unwrap();
                    assert_eq!(fetched.items.len(), 3);
                    assert!(fetched.failures.is_empty());
                }
                assert!(search("Invalid", "0_0", "2").await.is_err());
                assert!(search_variants(&["Invalid".into()], "1_2", "3")
                    .await
                    .is_err());
            })
            .await;
        let requests = server.requests.lock();
        assert_eq!(requests.len(), 6);
        let connections: std::collections::HashSet<_> = requests.iter().map(|(id, _)| id).collect();
        assert_eq!(
            connections.len(),
            1,
            "six calls must share one HTTP/1 connection"
        );
        for (_, request) in requests.iter() {
            assert!(request.lines().next().unwrap().ends_with(" HTTP/1.1"));
            assert!(request
                .to_ascii_lowercase()
                .contains("\r\nuser-agent: kurisu\r\n"));
        }
        for (index, query) in ["First search", "Second search", "First show", "Second show"]
            .iter()
            .enumerate()
        {
            let target = requests[index + 2].1.split_whitespace().nth(1).unwrap();
            let url = server.origin.join(target).unwrap();
            let pairs: std::collections::HashMap<_, _> = url.query_pairs().collect();
            assert_eq!(pairs["q"], *query);
            assert_eq!(pairs["page"], "rss");
            assert_eq!(pairs["c"], "1_2");
            assert_eq!(pairs["f"], "2");
            if index >= 2 {
                assert_eq!(pairs["s"], "seeders");
                assert_eq!(pairs["o"], "desc");
            }
        }
    }

    #[tokio::test]
    async fn shared_client_recovers_after_transport_failure_and_connection_close() {
        let closed = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SAMPLE}",
            SAMPLE.len()
        );
        let server = PersistentFeedServer::start(vec![
            String::new(),
            closed,
            persistent_response(SAMPLE),
            persistent_response(SAMPLE),
        ])
        .await;
        let feeds = [server.origin.join("rss").unwrap().into()];
        assert!(fetch_all(&feeds).await.is_err());
        for _ in 0..3 {
            let fetched = fetch_all(&feeds).await.unwrap();
            assert_eq!(fetched.items.len(), 3);
            assert!(fetched.failures.is_empty());
        }
        let requests = server.requests.lock();
        assert_eq!(requests.len(), 4);
        assert_eq!(
            requests.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            [1, 2, 3, 3]
        );
    }

    #[tokio::test]
    async fn search_failures_do_not_poison_later_requests() {
        let unavailable = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
        let truncated =
            "<rss><channel><item><title>Recovered</title><link>https://example.com/1</link></item>";
        let server = PersistentFeedServer::start(vec![
            unavailable.into(),
            persistent_response("<html><body>Unavailable</body></html>"),
            persistent_response(SAMPLE),
            unavailable.into(),
            persistent_response(truncated),
            persistent_response(SAMPLE),
        ])
        .await;
        SEARCH_ORIGIN
            .scope(server.origin.clone(), async {
                assert!(search("HTTP failure", "1_2", "0")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("503"));
                assert!(search("Invalid feed", "1_2", "0")
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("not an RSS feed"));
                assert_eq!(search("Recovered", "1_2", "0").await.unwrap().len(), 3);
                assert!(search_variants(&["HTTP failure".into()], "1_2", "0")
                    .await
                    .is_err());
                let partial = search_variants(&["Partial".into()], "1_2", "0")
                    .await
                    .unwrap();
                assert_eq!(partial.items.len(), 1);
                assert_eq!(partial.items[0].title, "Recovered");
                assert_eq!(partial.failures.len(), 1);
                let recovered = search_variants(&["Recovered".into()], "1_2", "0")
                    .await
                    .unwrap();
                assert_eq!(recovered.items.len(), 3);
                assert!(recovered.failures.is_empty());
            })
            .await;
        let requests = server.requests.lock();
        assert_eq!(requests.len(), 6);
        assert!(requests.iter().all(|(id, _)| *id == 1));
    }

    #[tokio::test]
    async fn saved_urls_and_redirects_keep_the_feed_transport_rules_and_limit() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (host, direct, endless, expected_requests) in [
            ("0.0.0.0", false, false, 1),
            ("0.0.0.0", true, false, 0),
            ("localhost", false, false, 2),
            ("127.0.0.1", false, true, 4),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let requests = Arc::new(AtomicUsize::new(0));
            let received = requests.clone();
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        request.push(socket.read_u8().await.unwrap());
                    }
                    let index = received.fetch_add(1, Ordering::SeqCst);
                    let response = if index == 0 || endless {
                        format!("HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}/rss\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    } else {
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{SAMPLE}", SAMPLE.len())
                    };
                    socket.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let initial_host = if direct { host } else { "127.0.0.1" };
            let result = fetch_all(&[format!("http://{initial_host}:{port}/start")]).await;
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
            assert_eq!(requests.load(Ordering::SeqCst), expected_requests, "{host}");
            if host == "localhost" {
                let fetched = result.unwrap();
                assert!(fetched.failures.is_empty());
                assert_eq!(fetched.items.len(), 3);
            } else {
                assert!(result.is_err(), "{host}");
            }
        }
    }

    #[tokio::test]
    async fn empty_but_valid_feed_is_not_a_failure() {
        let f = fetch_full(serve_body(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<rss version=\"2.0\"><channel><title>Nyaa - Search</title></channel></rss>",
        ))
        .await
        .unwrap();
        assert!(f.items.is_empty());
        assert!(
            f.failures.is_empty(),
            "an empty valid feed must not be reported failed"
        );
    }

    #[tokio::test]
    async fn non_rss_response_is_still_a_failure() {
        let error = fetch_full(serve_body("<html><body>moved</body></html>"))
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("/rss: response was not an RSS feed"));
    }

    #[tokio::test]
    async fn rss_with_text_outside_the_root_is_not_an_empty_feed() {
        for body in [
            "Unavailable\n<rss><channel/></rss>",
            "<rss><channel/></rss>\nUnavailable",
        ] {
            let error = fetch_with_server(serve_body(body)).await.unwrap_err();
            assert!(error.to_string().contains("text outside the XML root"));
        }
    }

    #[tokio::test]
    async fn partial_http_response_is_not_an_empty_feed() {
        use std::io::{Read, Write};

        let error = fetch_with_server(|stream| {
            let mut request = [0; 1024];
            assert!(stream.read(&mut request).unwrap() > 0);
            let body = "<rss><channel/></rss>";
            write!(
                stream,
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/200\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() - 1,
                body.len(),
            )
            .unwrap();
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("206 Partial Content"));
    }

    #[tokio::test]
    async fn rss_words_in_an_error_page_do_not_make_it_a_feed() {
        for body in [
            "<html><body><!-- <rss> --><p>Feed unavailable</p></body></html>",
            "<rssError>Feed unavailable</rssError>",
            "<channelError>Feed unavailable</channelError>",
        ] {
            assert!(fetch_full(serve_body(body)).await.is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn non_feed_items_are_not_downloads() {
        let body = "<html><body><item><title>Error</title><link>https://example.com/error</link></item></body></html>";
        assert!(fetch_full(serve_body(body)).await.is_err());
    }

    #[test]
    fn feed_structure_keeps_empty_channels_and_ignores_nested_items() {
        let empty = parse_rss_checked("<rss><channel/></rss>");
        assert!(empty.is_rss);
        assert!(empty.error.is_none());
        assert!(empty.items.is_empty());
        assert!(!parse_rss_checked("<rssError><channel/></rssError>").is_rss);
        assert!(!parse_rss_checked("<rss/>").is_rss);

        let nested = parse_rss_checked(
            "<rss><channel><description><item><title>Not a release</title>\
             <link>https://example.com/error</link></item></description>\
             <item><title>Show 01</title><link>https://example.com/1</link></item>\
             </channel></rss>",
        );
        assert!(nested.is_rss);
        assert_eq!(nested.items.len(), 1);
        assert_eq!(nested.items[0].title, "Show 01");
    }

    #[tokio::test]
    async fn oversized_feed_is_rejected() {
        use std::io::{Read, Write};
        let err = fetch_with_server(move |stream| {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_FEED_BYTES + 1
            )
            .unwrap();
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("larger than"), "got: {err}");
    }

    #[tokio::test]
    async fn streamed_oversize_is_rejected() {
        use std::io::{Read, Write};
        let err = fetch_with_server(move |stream| {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            let chunk = vec![b'a'; 4 * 1024 * 1024];
            for _ in 0..4 {
                let head = format!("{:x}\r\n", chunk.len());
                if stream.write_all(head.as_bytes()).is_err()
                    || stream.write_all(&chunk).is_err()
                    || stream.write_all(b"\r\n").is_err()
                {
                    break;
                }
            }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("exceeded"), "got: {err}");
    }

    #[test]
    fn plain_http_loopback_check_is_not_a_prefix_match() {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        assert!(add_feed(&db, "http://127.0.0.1.evil.com/feed").is_err());
        assert!(add_feed(&db, "http://127.0.0.1@evil.com/feed").is_err());
        assert!(add_feed(&db, "http://localhost@evil.com/").is_err());
        assert!(add_feed(&db, "http://evil.com/").is_err());
        assert!(add_feed(&db, "ftp://127.0.0.1/rss").is_err());
        assert!(add_feed(&db, "not a url").is_err());
        assert!(add_feed(&db, "http://127.0.0.1:8123/rss").is_ok());
        assert!(add_feed(&db, "http://localhost/rss").is_ok());
        assert!(add_feed(&db, "http://[::1]/rss").is_ok());
        assert!(add_feed(&db, "https://nyaa.si/?page=rss&c=1_2&f=0").is_ok());
    }

    #[tokio::test]
    async fn a_feed_that_breaks_mid_document_is_reported() {
        let body = "<rss version=\"2.0\"><channel>
            <item>
              <title>Good - 01</title>
              <link>https://example.com/1.torrent</link>
            </item>
            <item>
              <title>Broken</oops>
              <link>https://example.com/2.torrent</link>
            </item>
        </channel></rss>";
        let f = fetch_full(serve_body(body)).await.unwrap();
        assert_eq!(f.items.len(), 1, "the recovered item rides along");
        assert_eq!(f.failures.len(), 1);
        assert!(
            f.failures[0].error.contains("broke off mid parse"),
            "got: {}",
            f.failures[0].error
        );
    }

    #[tokio::test]
    async fn guid_collisions_across_feeds_stay_distinct() {
        let body = "<rss version=\"2.0\"><channel>
            <item>
              <title>Feed A - 01</title>
              <link>https://a.example/1.torrent</link>
              <guid>1</guid>
            </item>
        </channel></rss>";
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                responder2(&mut stream, body);
            }
        });
        let feeds = vec![
            format!("http://127.0.0.1:{port}/a"),
            format!("http://127.0.0.1:{port}/b"),
        ];
        let f = fetch_all(&feeds).await.unwrap();
        assert_eq!(f.items.len(), 2, "both feeds' items survive");
        assert!(f.failures.is_empty());
        assert_ne!(f.items[0].guid, f.items[1].guid);
    }

    #[tokio::test]
    async fn shared_download_link_keeps_distinct_hashes_and_deduplicates_hash_aliases() {
        let item = |title, hash| {
            format!(
                "<item><title>{title}</title><link>https://example.invalid/shared</link>\
                <nyaa:infoHash>{hash}</nyaa:infoHash></item>"
            )
        };
        let first = "abcdef0123456789abcdef0123456789abcdef01";
        let [_, base32] = super::info_hash_aliases(first).unwrap();
        let second = "0123456789abcdef0123456789abcdef01234567";
        let feed = format!(
            "<rss xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel>{}{}{}</channel></rss>",
            item("First", first),
            item("Alias", &base32),
            item("Second", second),
        );
        let fetched = fetch_full(serve_body(&feed)).await.unwrap();
        let titles: Vec<_> = fetched
            .items
            .iter()
            .map(|item| item.title.as_str())
            .collect();
        assert_eq!(titles, ["First", "Second"]);
        assert_eq!(fetched.items[0].guid, fetched.items[1].guid);
        assert!(fetched.failures.is_empty());
    }

    fn responder2(stream: &mut std::net::TcpStream, body: &str) {
        use std::io::{Read, Write};
        let mut req = [0u8; 1024];
        let _ = stream.read(&mut req);
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    }

    #[test]
    fn redirect_policy_blocks_https_downgrade_and_loopback_targets() {
        let remote = reqwest::Url::parse("https://nyaa.si/?page=rss").unwrap();
        let tls_local = reqwest::Url::parse("https://localhost/rss").unwrap();
        let tls_remote = reqwest::Url::parse("https://www.nyaa.si/?page=rss").unwrap();
        for blocked in [
            "http://nyaa.si/?page=rss",
            "http://127.0.0.1:8080/rss",
            "https://localhost/rss",
            "https://localhost./rss",
            "https://sub.localhost/rss",
            "https://[::ffff:127.0.0.1]/rss",
            "https://0.0.0.0/rss",
            "https://0.1.2.3/rss",
            "https://10.0.0.1/rss",
            "https://100.64.0.1/rss",
            "https://100.127.255.254/rss",
            "https://169.254.169.254/rss",
            "https://172.16.0.1/rss",
            "https://192.0.2.1/rss",
            "https://192.168.1.1/rss",
            "https://198.51.100.1/rss",
            "https://203.0.113.1/rss",
            "https://224.0.0.1/rss",
            "https://240.0.0.1/rss",
            "https://255.255.255.255/rss",
            "https://[::]/rss",
            "https://[::10.0.0.1]/rss",
            "https://[::ffff:192.168.1.1]/rss",
            "https://[::ffff:169.254.169.254]/rss",
            "https://[fc00::1]/rss",
            "https://[fd12::1]/rss",
            "https://[fe80::1]/rss",
            "https://[ff02::1]/rss",
        ] {
            let target = reqwest::Url::parse(blocked).unwrap();
            assert!(
                validate_redirect(std::slice::from_ref(&remote), &target).is_err(),
                "{blocked}"
            );
        }
        assert!(validate_redirect(
            std::slice::from_ref(&tls_local),
            &reqwest::Url::parse("http://localhost/rss").unwrap()
        )
        .is_err());
        for allowed in [
            "https://1.1.1.1/rss",
            "https://100.128.0.1/rss",
            "https://[2606:4700:4700::1111]/rss",
        ] {
            let target = reqwest::Url::parse(allowed).unwrap();
            assert!(
                validate_redirect(std::slice::from_ref(&remote), &target).is_ok(),
                "{allowed}"
            );
        }
        let lan = reqwest::Url::parse("https://192.168.1.50/rss").unwrap();
        let lan_next = reqwest::Url::parse("https://192.168.1.50/feed").unwrap();
        assert!(validate_redirect(std::slice::from_ref(&lan), &lan_next).is_ok());
        assert!(validate_redirect(
            std::slice::from_ref(&lan),
            &reqwest::Url::parse("http://192.168.1.50/feed").unwrap()
        )
        .is_err());
        assert!(validate_redirect(
            &[lan, remote.clone()],
            &reqwest::Url::parse("https://169.254.169.254/latest").unwrap()
        )
        .is_err());
        assert!(validate_redirect(&[remote], &tls_remote).is_ok());

        let dirty = RawItem {
            title: "Show - 01".into(),
            link: "https://nyaa.si:443/view/123?x=1#frag".into(),
            guid: "https://nyaa.si/view/123?x=1".into(),
            info_hash: None,
            size: None,
            seeders: None,
            leechers: None,
            category_id: None,
            category: None,
            trusted: None,
            remake: None,
            published: None,
        };
        assert_eq!(details_url(&dirty), None);
        for (link, guid) in [
            (
                "https://nyaa.si:8443/view/123",
                "https://www.nyaa.si:8443/view/123",
            ),
            (
                "https://nyaa.si/view/123?x=1",
                "https://www.nyaa.si/view/123?x=1",
            ),
            (
                "https://nyaa.si/view/123#frag",
                "https://www.nyaa.si/view/123#frag",
            ),
            ("https://nyaa.si/view/123?", "https://nyaa.si/view/123#"),
            (
                "https://user@nyaa.si/view/123",
                "https://:pass@nyaa.si/view/123",
            ),
            (
                "https://nyaa.si/view/123/extra",
                "https://nyaa.si/download/123.torrent?x=1",
            ),
            ("http://nyaa.si/view/123", "https://nyaa.si./view/123"),
            (
                "https://evil-nyaa.si/view/123",
                "https://nyaa.si.evil.example/view/123",
            ),
        ] {
            let rejected = RawItem {
                link: link.into(),
                guid: guid.into(),
                ..dirty.clone()
            };
            assert_eq!(details_url(&rejected), None, "{link} / {guid}");
        }
        for guid in [
            "https://www.nyaa.si/view/123/",
            "https://nyaa.si:443/view/123",
        ] {
            let clean = RawItem {
                guid: guid.into(),
                ..dirty.clone()
            };
            assert_eq!(
                details_url(&clean).as_deref(),
                Some("https://nyaa.si/view/123"),
                "{guid}"
            );
        }
    }
}
