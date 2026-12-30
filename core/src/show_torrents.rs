use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use anyhow::{anyhow, Result};
use regex::Regex;

use crate::models::{ListEntry, Media, ShowTorrents, TorrentItem};
use crate::recognize::{self, Matcher, PACK_WORDS, RELEASE_WORDS};
use crate::rss::{self, RawItem};

static EXTRAS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?i)(?:\+|&|\band\b)[\s._]*(?:{})(?:[\s._-]*[0-9]+)?\b",
        recognize::RE_EXTRAS.as_str()
    ))
    .unwrap()
});
static SEASON_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(s\d{1,2})[ ._-]*e\d{1,4}(?:v\d+)?\b").unwrap());
static MARKED_EPISODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:[\s._]+[-_·–—][\s._]*|\bep(?:isode)?[\s._-]*|\be[\s._-]*|#)([0-9]{1,4})(?:v[0-9]+)?\b",
    )
    .unwrap()
});
static NAMED_SEASON: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:season (?P<number>[0-9]{1,2})|(?P<ordinal>[0-9]{1,2})(?:st|nd|rd|th) season)\b",
    )
    .unwrap()
});

fn next_episode(entry: &ListEntry) -> Option<i64> {
    let next = entry.progress.max(0).checked_add(1)?;
    entry
        .media
        .as_ref()
        .and_then(|m| m.episodes)
        .filter(|total| *total > 0)
        .is_none_or(|total| next <= total)
        .then_some(next)
}

fn search_title(title: &str) -> String {
    title
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn season_alias(title: &str) -> (String, Option<u32>) {
    let Some(captures) = NAMED_SEASON.captures(title) else {
        return (title.to_string(), None);
    };
    let season = captures
        .name("number")
        .or_else(|| captures.name("ordinal"))
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .filter(|n| (1..=50).contains(n));
    let base = search_title(&NAMED_SEASON.replace(title, " "));
    if base.is_empty() || season.is_none() {
        (title.to_string(), None)
    } else {
        (base, season)
    }
}

fn season_terms(season: u32) -> String {
    let suffix = if (11..=13).contains(&(season % 100)) {
        "th"
    } else {
        match season % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("\"S{season:02}\"|\"S{season}\"|\"Season {season}\"|\"{season}{suffix} Season\"|\"{season}\"")
}

fn queries(media: &Media, next: Option<i64>) -> Vec<String> {
    let mut aliases = Vec::new();
    for title in [
        media.title_english.as_deref(),
        media.title_romaji.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let title = search_title(title);
        if !title.is_empty()
            && !aliases
                .iter()
                .any(|a: &String| a.eq_ignore_ascii_case(&title))
        {
            aliases.push(title);
        }
    }
    if aliases.is_empty() {
        if let Some(title) = media.title_native.as_deref() {
            let title = search_title(title);
            if !title.is_empty() {
                aliases.push(title);
            }
        }
    }
    let mut queries = Vec::new();
    for alias in aliases {
        let (base, explicit_season) = season_alias(&alias);
        let title_query = explicit_season.map_or_else(
            || base.clone(),
            |season| format!("{base} {}", season_terms(season)),
        );
        queries.push(title_query.clone());
        let mut packs = vec![
            "batch".to_string(),
            "complete".to_string(),
            "BD".to_string(),
        ];
        if let Some(total) = media.episodes.filter(|n| *n > 1) {
            packs.push(format!("01-{total:02}"));
            packs.push(format!("1-{total}"));
        }
        let packs = packs
            .iter()
            .map(|p| format!("\"{p}\""))
            .collect::<Vec<_>>()
            .join("|");
        queries.push(format!("{title_query} {packs}"));
        if let Some(next) = next {
            let season = recognize::catalog_season(&alias)
                .or_else(|| {
                    [
                        media.title_english.as_deref(),
                        media.title_romaji.as_deref(),
                        media.title_native.as_deref(),
                    ]
                    .into_iter()
                    .flatten()
                    .find_map(recognize::catalog_season)
                })
                .unwrap_or(1);
            queries.push(format!(
                "{base} \"{next:02}\"|\"{next}\"|\"E{next:02}\"|\"S{season:02}E{next:02}\""
            ));
        }
    }
    queries
}

pub(crate) async fn find(
    entry: &ListEntry,
    matchers: &[Matcher],
    category: &str,
    filter: &str,
) -> Result<ShowTorrents> {
    let media = entry.media.as_ref().ok_or_else(|| {
        anyhow!("This show's details are not cached. Sync your list and try again.")
    })?;
    let next = next_episode(entry);
    let queries = queries(media, next);
    if queries.is_empty() {
        return Err(anyhow!("This show has no title to search for"));
    }
    if !matchers.iter().any(|m| m.media_id == entry.media_id) {
        return Err(anyhow!(
            "This show's titles are not available. Sync your list and try again."
        ));
    }
    let fetched = rss::search_variants(&queries, category, filter).await?;
    let mut result = classify(entry, matchers, fetched.items);
    if !fetched.failures.is_empty() {
        result.warnings.push(format!(
            "{} of {} searches could not finish. Some download options may be missing. Try again to retry them.",
            fetched.failures.len(), queries.len()
        ));
    }
    Ok(result)
}

struct EpisodeRange {
    span: std::ops::Range<usize>,
    first: i64,
    last: i64,
    fractional_end: bool,
    season: Option<u32>,
}

fn episode_ranges(masked: &str) -> Vec<EpisodeRange> {
    recognize::torrent_episode_ranges(masked)
        .map(|c| EpisodeRange {
            span: c.name("range").unwrap().range(),
            first: c["start"].parse().unwrap(),
            last: c["end"].parse().unwrap(),
            fractional_end: c.name("fraction").is_some(),
            season: c
                .name("season")
                .or_else(|| c.name("end_season"))
                .and_then(|m| m.as_str().parse().ok()),
        })
        .collect()
}

fn title_contains(matched: &Matcher, words: &str) -> bool {
    let words = format!(" {} ", recognize::norm_title(words));
    matched
        .variants
        .iter()
        .any(|variant| format!(" {} ", recognize::catalog_title_norm(variant)).contains(&words))
}

fn strip_release_words(title: &str, pattern: &Regex, matched: &Matcher) -> String {
    pattern
        .replace_all(title, |c: &regex::Captures| {
            if title_contains(matched, &c[0]) {
                c[0].to_string()
            } else {
                " ".to_string()
            }
        })
        .into_owned()
}

pub(crate) fn match_feed<'a>(
    matchers: &'a [Matcher],
    title: &str,
) -> (Option<&'a Matcher>, Option<i64>) {
    let matched = recognize::match_title(matchers, title, "");
    let episode = matched
        .filter(|matched| !recognize::excluded_playback_release(matched, title))
        .and_then(|matched| recognize::resolve_episode(matched, &[title]));
    (matched, episode)
}

fn matching_title(title: &str, matched: &Matcher, ranges: &[EpisodeRange], extras: bool) -> String {
    let mut title = matched.collapse_known_aliases(title).replace('_', " ");
    let episode = recognize::resolve_episode(matched, &[&title]);
    for range in ranges.iter().rev() {
        let scope = range.season.map_or_else(String::new, |n| format!("S{n}"));
        title.replace_range(range.span.clone(), &scope);
    }
    if extras {
        title = EXTRAS.replace_all(&title, " ").into_owned();
    }
    let title = strip_release_words(&title, &PACK_WORDS, matched);
    let title = strip_release_words(&title, &RELEASE_WORDS, matched);
    let alias = matched.release_title_span(&title);
    MARKED_EPISODE
        .replace_all(&title, |c: &regex::Captures| {
            let number = c.get(1).unwrap();
            let suffix = title[c.get(0).unwrap().end()..].trim_start();
            if !suffix.starts_with("- ")
                && episode.is_some()
                && number.as_str().parse::<i64>().ok() == episode
                && alias
                    .as_ref()
                    .is_none_or(|alias| !alias.contains(&number.start()))
            {
                " ".to_string()
            } else {
                c[0].to_string()
            }
        })
        .into_owned()
}

fn ambiguous_aliases(matchers: &[Matcher], media_id: i64) -> Vec<&Matcher> {
    let Some(target) = matchers.iter().find(|m| m.media_id == media_id) else {
        return vec![];
    };
    let norms: HashSet<String> = target
        .variants
        .iter()
        .map(|v| recognize::catalog_title_norm(v))
        .collect();
    let collisions: Vec<_> = matchers
        .iter()
        .filter(|m| {
            m.variants
                .iter()
                .any(|v| norms.contains(&recognize::catalog_title_norm(v)))
        })
        .collect();
    if collisions.len() < 2 {
        return vec![];
    }
    collisions
}

fn identifies_alias(ambiguous: &[&Matcher], title: &str, media_id: i64) -> bool {
    let mut hits = ambiguous
        .iter()
        .flat_map(|matched| {
            matched
                .release_alias_spans(title)
                .into_iter()
                .map(move |span| {
                    let exact = matched.alias_spelling(title, &span);
                    (matched.media_id, span, exact)
                })
        })
        .collect::<Vec<_>>();
    let mut cut = recognize::release_alias_cut(title, 0);
    while let Some(end) = hits
        .iter()
        .filter(|(_, span, exact)| exact.is_literal() && span.start < cut && span.end > cut)
        .map(|(_, span, _)| span.end)
        .max()
    {
        cut = recognize::release_alias_cut(title, end);
    }
    hits.retain(|(_, span, exact)| recognize::alias_before_episode(span, cut, exact.is_literal()));
    let mut identified = false;
    for (id, alias, exact) in &hits {
        if hits.iter().any(|(_, outer, other_exact)| {
            (outer != alias && outer.start <= alias.start && alias.end <= outer.end)
                || (outer == alias && other_exact > exact)
        }) {
            continue;
        }
        if *id != media_id {
            return false;
        }
        identified = true;
    }
    identified
}

fn strict_match<'a>(
    matchers: &'a [Matcher],
    release: &str,
    media_id: i64,
    ambiguous: &[&Matcher],
    ranges: &[EpisodeRange],
    extras: bool,
) -> Option<&'a Matcher> {
    let target = matchers.iter().find(|m| m.media_id == media_id)?;
    let title = recognize::strip_release_groups(release, matchers);
    let groups = &release[..release.len() - title.len()];
    if !ranges.is_empty()
        && recognize::match_title(matchers, release, "")
            .is_some_and(|owner| owner.media_id != media_id && owner.has_release_alias(release))
    {
        return None;
    }
    let cleaned = matching_title(title, target, ranges, extras);
    let candidates = if ambiguous.is_empty() {
        matchers
    } else {
        if !identifies_alias(ambiguous, title, media_id) {
            return None;
        }
        std::slice::from_ref(target)
    };
    let cleaned_release = format!("{groups}{cleaned}");
    let season = target.release_season(title, groups);
    let marked_title = title.replace('_', " ");
    let marked_prefix = recognize::marked_release_prefix(&marked_title);
    let match_source = if ranges.is_empty()
        && (target.release_season(&cleaned, groups) != season
            || (season.is_some()
                && marked_prefix.is_some()
                && recognize::marked_release_prefix(&cleaned).is_none()))
    {
        release
    } else {
        &cleaned_release
    };
    let matched = recognize::match_title(candidates, match_source, "")?;
    if matched.media_id != media_id {
        return None;
    }
    if matched.has_release_alias(&cleaned_release)
        || (ranges.is_empty() && matched.has_scoped_release_alias(release))
    {
        return Some(matched);
    }
    let without_episode = SEASON_EPISODE.replace_all(&cleaned, "$1");
    let (clean, alternate) = recognize::release_title_norms(&without_episode);
    let norm = recognize::catalog_title_norm(&without_episode);
    let marked = marked_prefix.unwrap_or(&without_episode);
    let prefix = recognize::marked_prefix_norm(marked);
    let season_prefix = season.map(|n| format!("{prefix} {n}"));
    let format_prefixes = recognize::format_prefix_norms(marked).collect::<Vec<_>>();
    matched
        .variants
        .iter()
        .any(|variant| {
            let variant = recognize::catalog_title_norm(variant);
            [&clean, &norm, &prefix]
                .into_iter()
                .chain(alternate.as_ref())
                .chain(season_prefix.as_ref())
                .chain(&format_prefixes)
                .any(|candidate| recognize::release_norm_matches(candidate, &variant))
        })
        .then_some(matched)
}

fn item_key(item: &RawItem) -> String {
    item.info_hash
        .as_deref()
        .and_then(rss::info_hash_aliases)
        .map(|[hex, _]| hex)
        .unwrap_or_else(|| {
            if !item.link.is_empty() {
                rss::normalized_link(&item.link)
            } else {
                item.guid
                    .rsplit('\u{1}')
                    .next()
                    .unwrap_or(&item.guid)
                    .to_string()
            }
        })
}

pub fn torrent_item(raw: RawItem) -> TorrentItem {
    TorrentItem {
        seen_guid: Some(stable_guid(&raw)),
        details_url: rss::details_url(&raw),
        magnet: raw
            .info_hash
            .as_deref()
            .and_then(|hash| rss::magnet_for(hash, &raw.title)),
        title: raw.title,
        link: raw.link,
        guid: raw.guid,
        size: raw.size,
        seeders: raw.seeders,
        leechers: raw.leechers,
        category_id: raw.category_id,
        category: raw.category,
        trusted: raw.trusted,
        remake: raw.remake,
        published: raw.published,
        ..Default::default()
    }
}

pub(crate) struct Seen {
    guids: HashSet<String>,
    legacy_links: HashMap<String, Vec<String>>,
}

impl Seen {
    pub(crate) fn read(db: &crate::Db) -> Result<Self> {
        let guids = db.rss_seen_set()?;
        let mut legacy_links = HashMap::<String, Vec<String>>::new();
        for guid in &guids {
            let Some(link) = guid
                .strip_prefix(SHOW_PREFIX)
                .filter(|key| key.contains(':'))
            else {
                continue;
            };
            let normalized = rss::normalized_link(link);
            if normalized != link {
                legacy_links
                    .entry(format!("{SHOW_PREFIX}{normalized}"))
                    .or_default()
                    .push(guid.clone());
            }
        }
        Ok(Self {
            guids,
            legacy_links,
        })
    }

    fn contains(&self, guid: &str) -> bool {
        self.guids.contains(guid)
            || self.legacy_links.contains_key(guid)
            || seen_guid_aliases(guid)
                .iter()
                .any(|alias| self.guids.contains(alias))
    }

    pub(crate) fn carried_guids(&self, items: &[TorrentItem]) -> Vec<String> {
        let mut carried = Vec::new();
        for item in items {
            carried.push(item.guid.clone());
            if let Some(guid) = &item.seen_guid {
                carried.push(guid.clone());
                if let Some(legacy) = self.legacy_links.get(guid) {
                    carried.extend_from_slice(legacy);
                }
            }
        }
        carried
    }
}

pub fn search_results(items: Vec<RawItem>, seen: &Seen) -> Vec<TorrentItem> {
    items
        .into_iter()
        .map(|raw| TorrentItem {
            seen: was_seen(&raw, seen),
            ..torrent_item(raw)
        })
        .collect()
}

const SHOW_PREFIX: &str = "nyaa-show\u{1}";

pub fn stable_guid(item: &RawItem) -> String {
    format!("{SHOW_PREFIX}{}", item_key(item))
}

pub(crate) fn seen_guid_aliases(guid: &str) -> Vec<String> {
    match guid
        .strip_prefix(SHOW_PREFIX)
        .and_then(rss::info_hash_aliases)
    {
        Some(hashes) => {
            let mut aliases: Vec<_> = hashes.map(|hash| format!("{SHOW_PREFIX}{hash}")).into();
            if !aliases.iter().any(|alias| alias == guid) {
                aliases.push(guid.to_string());
            }
            aliases
        }
        None => vec![guid.to_string()],
    }
}

pub fn was_seen(item: &RawItem, seen: &Seen) -> bool {
    seen.guids.contains(&item.guid) || seen.contains(&stable_guid(item))
}

pub fn restore_seen(result: &mut ShowTorrents, seen: &Seen) {
    for item in result
        .batches
        .iter_mut()
        .chain(result.episodes.iter_mut())
        .chain(result.other.iter_mut())
    {
        item.seen = seen.contains(&item.guid);
    }
}

fn classify(entry: &ListEntry, matchers: &[Matcher], items: Vec<RawItem>) -> ShowTorrents {
    let mut result = ShowTorrents {
        next_episode: next_episode(entry),
        ..Default::default()
    };
    let total = entry
        .media
        .as_ref()
        .and_then(|m| m.episodes)
        .filter(|t| *t > 0);
    let finished = entry.media.as_ref().and_then(|m| m.status.as_deref()) == Some("FINISHED");
    let format = entry.media.as_ref().and_then(|m| m.format.as_deref());
    let Some(target) = matchers.iter().find(|m| m.media_id == entry.media_id) else {
        return result;
    };
    let ambiguous = ambiguous_aliases(matchers, entry.media_id);
    let mut seen = HashSet::new();
    for raw in items {
        let folded = recognize::fold_digits(&raw.title);
        if target.is_season_pack(&folded) {
            continue;
        }
        let title = recognize::strip_release_groups(&folded, matchers);
        let groups = &folded[..folded.len() - title.len()];
        let groups = recognize::mask_release_format(&groups.replace('_', " "), true);
        if recognize::has_cross_season_range(&groups, groups.len())
            || recognize::leading_release_extra(&groups, format)
            || recognize::leading_fractional_release(&groups)
        {
            continue;
        }
        let span = target.release_title_span_in(&folded, title);
        let (masked, invalid_season_range) = recognize::episode_remainder(title, span);
        if recognize::has_cross_season_range(&masked, 0) {
            continue;
        }
        let mut ranges = episode_ranges(&masked);
        let mut conflicting_scope = false;
        for range in &mut ranges {
            if let Some(season) = recognize::preceding_season(&title[..range.span.start]) {
                conflicting_scope |= range.season.is_some_and(|scope| scope != season);
                range.season = Some(season);
            }
        }
        if conflicting_scope {
            continue;
        }
        if ranges
            .iter()
            .any(|r| r.fractional_end && total.is_some_and(|t| r.last >= t))
        {
            continue;
        }
        ranges.retain(|r| !r.fractional_end);
        if ranges.is_empty()
            && (recognize::has_fractional_episode(&masked)
                || recognize::has_conflicting_episode_markers(&masked, title))
        {
            continue;
        }
        let extras = total != Some(1)
            && EXTRAS.is_match(&masked)
            && (ranges
                .iter()
                .any(|r| r.first == 1 && total.is_some_and(|t| r.last == t))
                || (PACK_WORDS.is_match(&masked)
                    && recognize::resolve_episode(target, &[&folded]).is_none()));
        let metadata = if extras {
            EXTRAS.replace_all(&masked, " ").into_owned()
        } else {
            masked
        };
        if recognize::has_release_extra(&metadata, format, total == Some(1)) {
            continue;
        }
        let Some(matched) = strict_match(
            matchers,
            &folded,
            entry.media_id,
            &ambiguous,
            &ranges,
            extras,
        ) else {
            continue;
        };
        let episode = if ranges.is_empty() {
            recognize::resolve_episode(matched, &[&folded])
        } else {
            None
        };
        let leading_pack = if episode.is_none() && !groups.is_empty() {
            recognize::leading_release_tags(&groups, matched.release_season(title, "")).pack_matches
        } else {
            None
        };
        if leading_pack == Some(false) {
            continue;
        }
        if episode.is_none() {
            ranges.extend(
                episode_ranges(&groups)
                    .into_iter()
                    .filter(|r| recognize::bracketed_range(&groups, r.span.clone())),
            );
            if ranges.is_empty() && recognize::has_conflicting_episode_markers(&groups, &groups) {
                continue;
            }
        }
        if (invalid_season_range && episode.is_none())
            || episode.is_some_and(|ep| ep < 1 || total.is_some_and(|t| ep > t))
        {
            continue;
        }
        let mut seasons = ranges.iter().filter_map(|range| range.season);
        if seasons
            .next()
            .is_some_and(|first| seasons.any(|season| season != first))
            || ranges.iter().any(|r| total.is_some_and(|t| r.last > t))
        {
            continue;
        }
        if !seen.insert(item_key(&raw)) {
            continue;
        }
        let batch = episode.is_none()
            && if ranges.is_empty() {
                leading_pack == Some(true)
                    || PACK_WORDS.is_match(&metadata)
                    || (finished && total.is_some_and(|t| t > 1))
            } else {
                ranges.iter().any(|r| {
                    result
                        .next_episode
                        .is_none_or(|next| r.first <= next && next <= r.last)
                })
            };
        let item = TorrentItem {
            guid: stable_guid(&raw),
            media_id: Some(matched.media_id),
            matched: Some(matched.display.clone()),
            episode,
            is_new: false,
            seen: false,
            ..torrent_item(raw)
        };
        if batch {
            result.batches.push(item);
        } else if episode.is_some() && episode == result.next_episode {
            result.episodes.push(item);
        } else {
            result.other.push(item);
        }
    }
    for items in [&mut result.batches, &mut result.episodes, &mut result.other] {
        rank_alternatives(items);
    }
    result
}

fn group(title: &str) -> String {
    title
        .trim_start()
        .strip_prefix('[')
        .and_then(|t| t.split_once(']'))
        .map(|(g, _)| g.to_lowercase())
        .unwrap_or_default()
}

fn rank_alternatives(items: &mut Vec<TorrentItem>) {
    items.sort_by_key(|item| {
        (
            std::cmp::Reverse(item.seeders.unwrap_or(0)),
            std::cmp::Reverse(item.published.unwrap_or(0)),
        )
    });
    let mut groups = HashSet::new();
    let mut repeats = Vec::new();
    let mut diverse = Vec::new();
    for item in items.drain(..) {
        if groups.insert(group(&item.title)) {
            diverse.push(item);
        } else {
            repeats.push(item);
        }
    }
    diverse.extend(repeats);
    *items = diverse;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    fn entry() -> ListEntry {
        ListEntry {
            media_id: 1,
            status: "CURRENT".into(),
            progress: 4,
            media: Some(Media {
                id: 1,
                title_english: Some("Some Show".into()),
                title_romaji: Some("Watashi no Anime".into()),
                episodes: Some(12),
                status: Some("FINISHED".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn matchers(entry: &ListEntry) -> Vec<Matcher> {
        matchers_for(&[entry])
    }

    fn matchers_for(entries: &[&ListEntry]) -> Vec<Matcher> {
        let db = Db::open(std::path::Path::new(":memory:")).unwrap();
        for entry in entries {
            db.upsert_media(entry.media.as_ref().unwrap()).unwrap();
            db.upsert_entry(entry).unwrap();
        }
        recognize::build_matchers(&db)
    }

    fn raw(title: &str, seeders: i64) -> RawItem {
        RawItem {
            title: title.into(),
            link: format!("https://nyaa.si/view/{title}"),
            seeders: Some(seeders),
            ..Default::default()
        }
    }

    fn named_entry(id: i64, title: &str) -> ListEntry {
        let mut entry = entry();
        entry.media_id = id;
        let media = entry.media.as_mut().unwrap();
        media.id = id;
        media.title_english = Some(title.into());
        media.title_romaji = None;
        entry
    }

    #[test]
    fn scan_playback_feed_and_torrents_agree_on_episode_boundaries() {
        use crate::library::{resolve_bound_episode, LibraryBinding, ScanCache};
        use std::{collections::HashMap, fs, sync::Arc};

        let base = named_entry(1, "Some Show");
        let second = named_entry(2, "Some Show Season 2");
        let final_season = named_entry(3, "Some Show Final Season");
        let numeric = named_entry(4, "86");
        let entries = [&base, &second, &final_season, &numeric];
        let matchers = Arc::new(matchers_for(&entries));

        for (index, (release, entry, episode, batch)) in [
            (
                "[A] Some_Show_Final_Season_05 [1080p]",
                &final_season,
                Some(5),
                false,
            ),
            (
                "[A] Some Show Season 2-10 [1080p]",
                &second,
                Some(10),
                false,
            ),
            ("[A] Some Show Season 2-05 [1080p]", &second, Some(5), false),
            ("[A] Some Show Season 01-02", &base, None, false),
            ("[A] Some Show Season 1~2", &base, None, false),
            ("[A] Some Show Season 1–2", &base, None, false),
            ("[A] Some Show Season 1-2-3", &base, None, false),
            ("[A] Some Show Seasons 1-2", &base, None, false),
            ("[A] Some Show Season 1 - 2 Batch", &base, None, false),
            (
                "[A] Some Show Season 1 - 2 [1080p] [Batch]",
                &base,
                None,
                false,
            ),
            ("[A] Some Show Seasons 1, 2", &base, None, false),
            ("[A] Some Show Season 1 - 02", &base, Some(2), false),
            ("[A] Some Show S01.E05 S02.E05", &base, None, false),
            ("[A] Some Show S01.E.05 S02.E.05", &base, None, false),
            ("[A] Some Show [S02.E05] [S01.E05]", &second, None, false),
            ("[A] Some Show S01.E05 E05", &base, Some(5), false),
            ("[A] Some Show S02.E05 S2.E05v2", &second, Some(5), false),
            (
                "[A] Some Show [Season 2 BD] - 04 (2)",
                &second,
                Some(4),
                false,
            ),
            (
                "[A] Some Show [Season 2 10-bit] - 04",
                &second,
                Some(4),
                false,
            ),
            (
                "[A] Some Show [Season 2 (10-bit)] - 04 (2)",
                &second,
                Some(4),
                false,
            ),
            ("Some Show 2024-02-29 - E05", &base, Some(5), false),
            ("Some Show 2026-04-05 OVA 01", &base, None, false),
            ("Some Show 2026-04-05 - 01-12", &base, None, true),
            ("Some Show 5.1ch - 01-12", &base, None, true),
            ("Some Show 23.976fps - 05", &base, Some(5), false),
            ("Some Show S01-S02 - 01", &base, None, false),
            ("Some Show S01-02 - 01", &base, None, false),
            ("Some Show Season 1 - Season 2 - 01", &base, None, false),
            ("Some Show Season 1-2 - 01", &base, None, false),
            ("Some Show Seasons 1-2 - 01", &base, None, false),
            ("Some Show S01-S02 - 2024 [BD]", &base, None, false),
            ("Some Show S02-01 E05", &second, Some(5), false),
            ("Some Show [Season 2 - 03]", &second, Some(3), false),
            ("Some Show [Season 2 - 12]", &second, Some(12), false),
            ("[Season 2] Some Show 01-12", &second, None, true),
            ("[S02] Some Show E01-E12", &second, None, true),
            ("[Season 2] Some Show - 05", &second, Some(5), false),
            ("[2nd Season] Some Show - 05", &second, Some(5), false),
            ("[S02] Some Show - 05", &second, Some(5), false),
            ("[Group] 【S02E05】 Some Show", &second, Some(5), false),
            ("[Season 2 E05] Some Show", &second, Some(5), false),
            ("[Season 2 - 05] Some Show", &second, Some(5), false),
            ("[Season 2 - E05] Some Show", &second, Some(5), false),
            ("[E05] Some Show", &base, Some(5), false),
            ("[Ep05] Some Show", &base, Some(5), false),
            ("[#05] Some Show", &base, Some(5), false),
            ("[S02E05] Some Show - 06", &second, Some(6), false),
            ("[Season 2] Some Show S01E05", &base, Some(5), false),
            ("[S02E05] Some Show S01E06", &base, Some(6), false),
            ("[S02E05] Some Show [Season 1] - 06", &base, Some(6), false),
            (
                "[Season 1] Some Show E05 [Season 2]",
                &second,
                Some(5),
                false,
            ),
            (
                "[Season 2] Some Show - 05 - Season 1 Summary",
                &second,
                Some(5),
                false,
            ),
            ("[S02E05 1080p] Some Show", &second, Some(5), false),
            ("[S02E05 (10-bit)] Some Show", &second, Some(5), false),
            ("[S02E05 Dual Audio] Some Show", &second, Some(5), false),
            ("Some Show [S02E05 Dual Audio]", &second, Some(5), false),
            (
                "Some Show [Season 2 - 05 Dual Audio]",
                &second,
                Some(5),
                false,
            ),
            (
                "[Season 2 (10-bit)] Some Show - 05",
                &second,
                Some(5),
                false,
            ),
            (
                "[Season 2 Dual Audio] Some Show - 05",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show - 05 [Season 2 (10-bit)]",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show - 05 [Season 2 Dual Audio]",
                &second,
                Some(5),
                false,
            ),
            ("[Season 2 - 2024] Some Show", &second, None, true),
            ("[Season 2 - 1080] Some Show", &second, None, true),
            ("Some Show [Season 2 - 2024] - 05", &second, Some(5), false),
            ("Some Show [Season 2 – 1080] - 05", &second, Some(5), false),
            ("Some Show [Season 2 - 720] - 05", &second, Some(5), false),
            ("Some Show [Season 2 - 576] - 05", &second, Some(5), false),
            ("Some Show [Batch Season 2] - 05", &second, Some(5), false),
            (
                "Some Show [Season 2 - 1080p 2024] - 05",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show [Season 2 - 10-bit 2024] - 05",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show [Season 2 - 5.1 2024] - 05",
                &second,
                Some(5),
                false,
            ),
            ("Some Show [Season 2 - 1080p - 2024]", &second, None, true),
            (
                "Some Show [Season 2 - 2024] OVA - Behind the Scenes",
                &second,
                None,
                false,
            ),
            ("Some Show [Season 2 — 05v2]", &second, Some(5), false),
            ("[Season 2 OVA] Some Show - 01", &base, None, false),
            ("[S02 OVA] Some Show - 01", &base, None, false),
            ("[Season 2 E05 Preview] Some Show - 05", &base, None, false),
            ("[Season 2 E05.5] Some Show - 06", &base, None, false),
            ("[Season 2 - 05.5] Some Show", &base, None, false),
            ("[S02 E05.5] Some Show", &base, None, false),
            ("[Season 2 01-24] Some Show S02", &second, None, false),
            ("[S02 01-24] Some Show S02", &second, None, false),
            ("[Season 2 01-24] Some Show", &second, None, false),
            ("[S02 01-24] Some Show", &second, None, false),
            ("[Season 2 Batch] Some Show", &second, None, true),
            ("[Batch S02] Some Show", &second, None, true),
            (
                "[Season 2 E05][Season 2 E06] Some Show",
                &second,
                None,
                false,
            ),
            (
                "Some Show [Season 2 E05][Season 3 E05]",
                &second,
                None,
                false,
            ),
            ("[Season 2 - 05][S02E06] Some Show", &second, None, false),
            ("[Season 2 E05][S2E05v2] Some Show", &second, Some(5), false),
            ("Some Show [Season 2 - 05][S02E05]", &second, Some(5), false),
            ("[Season 2 01-12] Some Show", &second, None, true),
            ("[Season 2 01-12] Some Show - 06", &second, None, true),
            ("[S02E01-E12] Some Show", &second, None, true),
            ("Some Show [S02E05][S03E06]", &second, None, false),
            ("Some Show [S02E05][S03E05]", &second, None, false),
            ("Some Show [S02E05][S02E06]", &second, None, false),
            ("Some Show S02E05E06", &second, None, false),
            ("Some Show S02E05E05v2", &second, Some(5), false),
            (
                "Some Show Season 2 E05 + Season 3 E05",
                &second,
                None,
                false,
            ),
            (
                "Some Show Season 2 E05 + 2nd Season E05",
                &second,
                Some(5),
                false,
            ),
            ("Some Show E05 and E06", &base, None, false),
            ("Some Show E05 E06", &base, None, false),
            ("Some Show [E05 and E06] - 05", &base, None, false),
            ("[S02E05][S03E06] Some Show", &second, None, false),
            ("[S02E05][S2E05v2] Some Show", &second, Some(5), false),
            ("Some Show [S02E05][S2E05v2]", &second, Some(5), false),
            ("Some Show [S02E05][E05]", &second, Some(5), false),
            ("Some Show E05 E05v2", &base, Some(5), false),
            ("Some Show E05 and E05", &base, Some(5), false),
            ("86 E05 and E06", &numeric, None, false),
            ("86 E05 - The 86th Sector", &numeric, Some(5), false),
            ("Some Show E05 - A Special Episode 3", &base, Some(5), false),
            ("[Group Season 2 OVA] Some Show - 05", &base, Some(5), false),
            ("[Fansubs 01-24] Some Show - 05", &base, Some(5), false),
            (
                "Some Show S02E05 [NCOP Dual Audio] - Dawn",
                &second,
                None,
                false,
            ),
            ("[S03E05] Some Show S02", &second, None, true),
            ("[S99E05] Some Show S02", &second, None, true),
            ("[S03E05] Some Show [Season 2]", &second, None, true),
            ("[S02] [S03E05] Some Show", &second, None, true),
            ("[S03] [E05] Some Show S02", &second, None, true),
            ("[S99] [E05] Some Show S02", &second, None, true),
            ("[Season 99] [E05] Some Show S02", &second, None, true),
            ("[S02] [S03] [E05] Some Show S02", &second, None, true),
            ("[E05] [S03] Some Show S02", &second, None, true),
            ("[E05] Some Show S02", &second, Some(5), false),
            ("[S03] [E05] Some Show S02 - 06", &second, Some(6), false),
            ("Some Show [Fansubs Season 2] - 05", &base, Some(5), false),
            ("Some Show [Group S02E09] - 05", &base, Some(5), false),
            ("[S02] [E05] Some Show", &second, Some(5), false),
            ("[S02] [S02E05] Some Show", &second, Some(5), false),
            ("[S03E06] Some Show S02 - 05", &second, Some(5), false),
            ("Some.Show.S02E05.The.Target.1080p", &second, Some(5), false),
            ("Some Show Season 2 – 05", &second, Some(5), false),
            ("Some Show Season 2 — 01", &second, Some(1), false),
            ("Some Show Season 1—2", &base, None, false),
            ("Some Show [Season 1 – 2] - 05", &base, None, false),
            (
                "Some Show [Season 2 E05] - 12.5 Seconds",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show [Season 2 - 05] - 12.5 Seconds",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show 【2nd Season E05】 - 12.5 Seconds",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show [2nd Season - 05] - 12.5 Seconds",
                &second,
                Some(5),
                false,
            ),
            (
                "Some Show [Season 2 - E05] - 12.5 Seconds",
                &second,
                Some(5),
                false,
            ),
            ("Some Show [Season 2 E05.5]", &second, None, false),
            ("Some Show [Season 2 - 05.5]", &second, None, false),
            ("Some Show [Season 2 E05] [12.5]", &second, None, false),
            (
                "Some Show [Season 1 - 2 Dual Audio] - 05",
                &base,
                None,
                false,
            ),
            ("Some Show [Season 1 - 2 | 1080p] - 05", &base, None, false),
            ("Some Show [Season 1 - 2 - BD] - 05", &base, None, false),
            ("Some.Show.2026.04.05.05.1080p", &base, Some(5), false),
            ("Some_Show_2026_04_05_-_05", &base, Some(5), false),
            ("Some Show 23.976 fps - 05", &base, Some(5), false),
            ("Some Show 1.5GB OVA 01", &base, None, false),
            ("Some Show 6.1ch - 01-12", &base, None, true),
            ("Some.Show.01-12.2024.1080p", &base, None, true),
            ("Some.Show.S01E01-E12.2024.1080p", &base, None, true),
            ("Some.Show.S01E05.5.2024.1080p", &base, None, false),
            ("Some.Show.01-12.5.1080p", &base, None, false),
            ("Some Show 01-12.5 END", &base, None, false),
            ("Some Show - 05.25", &base, None, false),
            ("Some Show S01E05.75", &base, None, false),
            ("Some Show - 05 [OVAs]", &base, None, false),
            ("Some Show - 05 [CMs]", &base, None, false),
            ("Some Show 01-12 [BD + PVs]", &base, None, true),
            ("[01-12] Some Show", &base, None, true),
            ("[05.5] Some Show - 05", &base, None, false),
            ("[Group 1.5] Some Show - 05", &base, Some(5), false),
            ("Some Show DTS5.1 - 05", &base, Some(5), false),
            ("Some Show TrueHD7.1 - 05", &base, Some(5), false),
            ("Some Show LPCM2.0 - 05", &base, Some(5), false),
            ("Some Show HEVC10bit - 05", &base, Some(5), false),
            ("Some Show 576p - 05", &base, Some(5), false),
            ("Some Show 1280x720p - 05", &base, Some(5), false),
            ("Some Show S02-01", &second, None, false),
            ("Some Show S02-02", &second, None, false),
            ("Some Show Season 2-1", &second, None, false),
            ("Some Show S01-2024 - 05", &base, Some(5), false),
            ("Some Show S02-01 - 05", &second, Some(5), false),
            ("Some Show [Season 2 - 01]", &second, Some(1), false),
            ("Some Show [Season 1 - 2 [BD]] - 05", &base, None, false),
            ("Some Show [Season 1 - 2 Complete]", &base, None, false),
            ("Some.Show.2024.01-12.1080p", &base, None, true),
            ("Some.Show.2024.05.5.1080p", &base, None, false),
            ("Some.Show.2024.05.1080p", &base, Some(5), false),
            ("Some.Show.S01E05-E24.1080", &base, None, false),
            ("Some.Show.S01E05.5.1080", &base, None, false),
            ("[Group S02E07] Some Show - 05", &base, Some(5), false),
            ("[Fansubs S01-S02] Some Show - 05", &base, Some(5), false),
            (
                "[Fansubs S01E01-S02E05] Some Show - 05",
                &base,
                Some(5),
                false,
            ),
            (
                "[Fansubs S01-S02] Some Show S02E05",
                &second,
                Some(5),
                false,
            ),
            (
                "[Fansubs S01-S02] Some Show [Season 1 - 2]",
                &base,
                None,
                false,
            ),
            (
                "Some Show [05] - A Special Episode 3",
                &base,
                Some(5),
                false,
            ),
            ("Some Show [05] - 07.5 Seconds", &base, Some(5), false),
            ("Some Show [05] - Countdown 1-2-3", &base, Some(5), false),
            ("Some Show E05 - Countdown 1-2-3", &base, Some(5), false),
            ("[05] Some Show OVA 01", &base, None, false),
            ("Some Show [05] [01-12] [BD]", &base, None, true),
            ("Some Show [05] [05.5]", &base, None, false),
            ("[S01E01-S02E05] Some Show - 05", &base, None, false),
            ("[S01-S02] Some Show - 05", &base, None, false),
            ("【Group Season 2】 Some Show - 05", &base, Some(5), false),
            (
                "Some Show Uncensored - 05 - A Special Episode 3",
                &base,
                Some(5),
                false,
            ),
            ("Some Show - 05 [1920x1080 NCOP01v2]", &base, None, false),
            ("Some Show - 05 [PVs]", &base, None, false),
            ("Some Show - 05 [Menus]", &base, None, false),
            ("Some Show [Season 2 - E05]", &second, Some(5), false),
            ("Some Show [EP-05]", &base, Some(5), false),
            ("Some Show - 2024 - 05 (2)", &base, Some(5), false),
            (
                "Some Show yuv420p10le H-264 - 05 24bit",
                &base,
                Some(5),
                false,
            ),
            ("Some.Show.2024.E05.5.1080p", &base, None, false),
            ("[A] Some Show 2024 OVA 01", &base, None, false),
            ("[A] Some Show 2024 01-12 [1080p]", &base, None, true),
            ("[A] Some Show 2024 - 05.5 [1080p]", &base, None, false),
            ("[A] Some Show 2024 - 12.5 [1080p]", &base, None, false),
            ("[A] Some Show 2024 - 05 [1080p]", &base, Some(5), false),
            ("[A] Some_Show_S02E05_10bit", &second, Some(5), false),
            ("[A] Some_Show_S02_BD_1080p", &second, None, true),
            ("86_05_1080p", &numeric, Some(5), false),
            ("[A] Some_Show_05_1080p", &base, Some(5), false),
            (
                "[A] Some Show Final Season 05-08 [1080p]",
                &final_season,
                None,
                true,
            ),
            (
                "[A] Some Show [Season 2 E05] [1080p]",
                &second,
                Some(5),
                false,
            ),
            (
                "[A] Some Show [Season 2 Preview] - 05",
                &second,
                None,
                false,
            ),
            ("[A] Some Show [Season 2 OVA] - 01", &second, None, false),
            (
                "[A] Some Show [Season 2 E05 Preview] - 05",
                &second,
                None,
                false,
            ),
            (
                "[A] Some Show [Season 2 E05 [1080p]]",
                &second,
                Some(5),
                false,
            ),
            ("[A] Some Show [BD Season 1 - 2] - 05", &base, None, false),
            ("[A] Some Show - 05 [1080p_Sample]", &base, None, false),
            ("[A] Some Show - 05 [NCOP AAC2.0]", &base, None, false),
            ("[A] Some Show 10-bit - 05", &base, Some(5), false),
            ("[A] Some Show 10-bit OVA 01", &base, None, false),
            ("[A] Some Show 2.0 OVA 01", &base, None, false),
            ("[A] Some Show 5.1 - 01-12", &base, None, true),
            ("[A] Some Show 2024-E01-E12", &base, None, true),
            ("[A] Some Show 2024-01~12", &base, None, true),
            ("[A] Some Show - 2024 - 12.5", &base, None, false),
            ("Some.Show.S01E01-E12.1080p", &base, None, true),
            ("Some.Show.01-12.1080p", &base, None, true),
            ("Some.Show.S01E05-E24.1080p", &base, None, false),
            ("Some.Show.05.5.1080p", &base, None, false),
            ("Some.Show.S01E05.1080p", &base, Some(5), false),
            ("[A] Some Show S01-02", &base, None, false),
            ("[A] Some Show [Season 1 - 2]", &base, None, false),
            ("[A] Some Show [ Season 1 - 2 1080p ]", &base, None, false),
            ("[A] Some Show [S01 E10-S02 E03]", &base, None, false),
            ("[A] Some Show Season 1 - Season 2", &base, None, false),
            ("[A] Some Show S01+S02", &base, None, false),
            ("[A] Some Show S2 - 05", &second, Some(5), false),
            ("[A] Some Show [#05] [1080p]", &base, Some(5), false),
            ("[A] Some Show [S02E05] [1080p]", &second, Some(5), false),
            ("[A] 【Some Show】 - 05 [1080p]", &base, Some(5), false),
            ("Some.Show.05.DDP2.0.1080p", &base, Some(5), false),
            ("Some Show Hi10P - 05 AC3", &base, Some(5), false),
            ("Some Show - 05 8bit yuv420p10", &base, Some(5), false),
            ("[A] Some Show - 05 [Menu]", &base, None, false),
        ]
        .into_iter()
        .enumerate()
        {
            let (matched, feed_episode) = match_feed(&matchers, release);
            assert_eq!(feed_episode, episode, "feed: {release}");
            if episode.is_some() || batch {
                assert_eq!(
                    matched.map(|m| m.media_id),
                    Some(entry.media_id),
                    "feed: {release}"
                );
            }
            if let Some(matched) = matched {
                assert_eq!(
                    resolve_bound_episode(matched, &[release], None),
                    episode,
                    "playback: {release}"
                );
            }

            let folder = std::env::temp_dir().join(format!(
                "kurisu-release-test-{}-{index}",
                std::process::id()
            ));
            fs::create_dir(&folder).unwrap();
            // Windows reserves ASCII pipes in filenames.
            let file_stem = release.replace('|', "·");
            fs::write(folder.join(format!("{file_stem}.mkv")), []).unwrap();
            let root = folder.to_string_lossy().into_owned();
            let mut cache = ScanCache::default();
            let scan = cache.scan(std::slice::from_ref(&root), &matchers, &HashMap::new());
            let binding = LibraryBinding {
                media_id: entry.media_id,
                episode_offset: 0,
                scope: None,
            };
            let bound = cache.scan(
                std::slice::from_ref(&root),
                &matchers,
                &HashMap::from([(root.clone(), binding)]),
            );
            fs::remove_dir_all(folder).unwrap();
            assert_eq!(scan.files[0].episode, episode, "scan: {release}");
            assert_eq!(bound.files[0].episode, episode, "bound scan: {release}");
            if episode.is_some() || batch {
                assert_eq!(
                    scan.files[0].media_id,
                    Some(entry.media_id),
                    "scan: {release}"
                );
            }
            assert_eq!(
                bound.files[0].media_id,
                Some(entry.media_id),
                "bound scan: {release}"
            );

            let torrents = classify(entry, &matchers, vec![raw(release, 100)]);
            assert_eq!(
                torrents.batches.len(),
                usize::from(batch),
                "torrents: {release}"
            );
            let listed = torrents
                .episodes
                .iter()
                .chain(&torrents.other)
                .map(|item| item.episode)
                .collect::<Vec<_>>();
            assert_eq!(
                listed,
                episode.map(Some).into_iter().collect::<Vec<_>>(),
                "torrents: {release}"
            );
        }
    }

    #[test]
    fn catalog_episode_like_numbers_belong_to_the_title() {
        for (literal, other) in [
            ("Show - 91", "Show 91"),
            ("Show #1", "Show 1"),
            ("Show Episode 1", "Show"),
            ("Show (2)", "Show"),
            ("Show [2]", "Show"),
        ] {
            let mut owner = named_entry(2, literal);
            owner.media.as_mut().unwrap().title_romaji = Some("Alternate Title".into());
            let other = named_entry(1, other);
            let matchers = matchers_for(&[&other, &owner]);
            for (release, expected) in [
                (format!("{literal}.mkv"), None),
                (format!("[Group] {literal} - 05 [1080p]"), Some(5)),
                (format!("[Group] {literal} E05 [1080p]"), Some(5)),
                (format!("[Group] {literal} - 05 - Dawn [1080p]"), Some(5)),
                (format!("{literal} / Alternate Title - 05"), Some(5)),
                (format!("{}_-_05", literal.replace(' ', "_")), Some(5)),
                (format!("{}.-.05", literal.replace(' ', ".")), Some(5)),
            ] {
                let (matched, episode) = match_feed(&matchers, &release);
                assert_eq!(matched.map(|m| m.media_id), Some(2), "{release}");
                assert_eq!(episode, expected, "{release}");
                if expected.is_some() {
                    assert_eq!(
                        classify(&owner, &matchers, vec![raw(&release, 100)])
                            .episodes
                            .len(),
                        1,
                        "{release}"
                    );
                    assert!(
                        classify(&other, &matchers, vec![raw(&release, 100)])
                            .episodes
                            .is_empty(),
                        "{release}"
                    );
                }
            }
        }
        let base = named_entry(1, "Show - 91");
        let sequel = named_entry(2, "Show - 91 Season 2");
        let matchers = matchers_for(&[&base, &sequel]);
        let release = "Show - 91 - Season 2 - 05 - The Target";
        let (matched, episode) = match_feed(&matchers, release);
        assert_eq!(matched.map(|m| m.media_id), Some(2));
        assert_eq!(episode, Some(5));
        assert_eq!(
            classify(&sequel, &matchers, vec![raw(release, 100)])
                .episodes
                .len(),
            1
        );

        let plain = named_entry(3, "Show 91");
        let matchers = matchers_for(&[&base, &plain]);
        for (release, expected) in [
            ("Show - 91 / Show 91 - 05", 0),
            ("Show - 91 - 05 - Show 91", 1),
        ] {
            assert_eq!(
                classify(&base, &matchers, vec![raw(release, 100)])
                    .episodes
                    .len(),
                expected,
                "{release}"
            );
        }
    }

    #[test]
    fn complete_release_aliases_keep_codec_words_and_remake_years() {
        let base = named_entry(1, "Hunter x Hunter");
        let mut remake = named_entry(2, "Hunter x Hunter (2011)");
        remake.status = "COMPLETED".into();
        let opus = named_entry(3, "Opus.COLORs");
        let colors = named_entry(4, "COLORs");
        let dd = named_entry(5, "DD Hokuto no Ken");
        let hokuto = named_entry(6, "Hokuto no Ken");
        let entries = [&base, &remake, &opus, &colors, &dd, &hokuto];
        let matchers = matchers_for(&entries);
        for (id, release, episode) in [
            (1, "Hunter.x.Hunter.05.1080p", Some(5)),
            (2, "Hunter_x_Hunter_(2011)_-_05", Some(5)),
            (2, "Hunter.x.Hunter.(2011).05.1080p", Some(5)),
            (2, "Hunter.x.Hunter.(2011).01-12.1080p", None),
            (3, "Opus.COLORs.05.1080p", Some(5)),
            (3, "Opus.COLORs Season 1 - 05", Some(5)),
            (3, "Opus.COLORs 2024 - 05", Some(5)),
            (3, "Opus.COLORs Complete", None),
            (4, "COLORs - 05 Opus", Some(5)),
            (5, "DD.Hokuto.no.Ken.05.1080p", Some(5)),
            (5, "DD Hokuto no Ken 2024 - 05", Some(5)),
            (6, "Hokuto no Ken DD - 05", Some(5)),
        ] {
            let (matched, parsed) = match_feed(&matchers, release);
            assert_eq!(matched.map(|m| m.media_id), Some(id), "{release}");
            assert_eq!(parsed, episode, "{release}");
            for entry in entries {
                let result = classify(entry, &matchers, vec![raw(release, 100)]);
                assert_eq!(
                    result.episodes.len() + result.batches.len(),
                    usize::from(entry.media_id == id),
                    "{release} for {}",
                    entry.media_id
                );
                assert!(result.other.is_empty(), "{release} for {}", entry.media_id);
            }
        }
    }

    #[test]
    fn explicit_seasons_disambiguate_numbered_catalog_titles() {
        let standalone = [
            named_entry(1, "Lupin III"),
            named_entry(2, "FF VII"),
            named_entry(3, "Some Show 2"),
            named_entry(4, "Mob Psycho 100 II"),
        ];
        let paired = [
            named_entry(5, "Some Show"),
            named_entry(6, "Mob Psycho 100"),
            named_entry(7, "Lupin III: Part II"),
        ];
        for with_base in [false, true] {
            let entries = standalone
                .iter()
                .chain(paired.iter().take(if with_base { 3 } else { 0 }))
                .collect::<Vec<_>>();
            let matchers = matchers_for(&entries);
            for (release, owner) in [
                ("Lupin III S01E05", Some(1)),
                ("Lupin III S03E05", None),
                ("FF VII S01E05", Some(2)),
                ("FF VII S07E05", None),
                ("Some Show 2 S01E05", (!with_base).then_some(3)),
                ("Some Show 2 S02E05", with_base.then_some(3)),
                ("Some Show S02E05", with_base.then_some(3)),
                ("Some Show 2 - 05", Some(3)),
                ("Mob Psycho 100 II S01E05", (!with_base).then_some(4)),
                ("Mob Psycho 100 II S02E05", with_base.then_some(4)),
                ("Mob Psycho 100 S02E05", Some(4)),
                ("Lupin III Part II S01E05", None),
                ("Lupin III Part II Season 1 - 05", None),
                ("Lupin III S02E05", with_base.then_some(7)),
                ("Lupin III Part II Season 2 - 05", with_base.then_some(7)),
            ] {
                if !with_base && release.starts_with("Lupin III Part II") {
                    continue;
                }
                let (matched, episode) = match_feed(&matchers, release);
                assert_eq!(
                    matched.map(|m| m.media_id),
                    owner,
                    "{release} with base: {with_base}"
                );
                assert_eq!(episode, owner.map(|_| 5), "{release}");
                for entry in &entries {
                    let result = classify(entry, &matchers, vec![raw(release, 100)]);
                    assert_eq!(
                        result.episodes.len(),
                        usize::from(owner == Some(entry.media_id)),
                        "{release} for {}",
                        entry.media_id
                    );
                    assert!(
                        result.other.is_empty() && result.batches.is_empty(),
                        "{release} for {}",
                        entry.media_id
                    );
                }
            }
        }
    }

    #[test]
    fn native_and_spelled_seasons_keep_a_consistent_series() {
        let mut base = named_entry(1, "Sample Show");
        base.media.as_mut().unwrap().title_native = Some("サンプル ～副題～".into());
        let mut sequel = named_entry(2, "Sample Show Season 2");
        sequel.media.as_mut().unwrap().title_native = Some("サンプルⅡ ～副題～".into());
        let matchers = matchers_for(&[&base, &sequel]);
        for (title, id, episode, batch) in [
            ("サンプルⅡ - ０５", Some(2), Some(5), false),
            ("サンプル S02E05", Some(2), Some(5), false),
            ("サンプル ～副題～ Season 2 - 05", Some(2), Some(5), false),
            ("サンプル 第２期 - ０５", Some(2), Some(5), false),
            ("サンプルⅡ Season 1 - 05", None, None, false),
            ("サンプル Season 1 第2期 - 05", None, None, false),
            ("サンプル Season 2 第1期 - 05", None, None, false),
            ("サンプルⅡ", Some(2), None, true),
            ("サンプル - 05", Some(1), Some(5), false),
        ] {
            let (matched, parsed) = match_feed(&matchers, title);
            assert_eq!(matched.map(|m| m.media_id), id, "{title}");
            assert_eq!(parsed, episode, "{title}");
            let result = classify(&sequel, &matchers, vec![raw(title, 100)]);
            assert_eq!(
                result.episodes.len(),
                usize::from(id == Some(sequel.media_id) && episode.is_some()),
                "{title}"
            );
            assert_eq!(result.batches.len(), usize::from(batch), "{title}");
        }
    }

    #[test]
    fn catalog_numbers_and_season_aliases_use_the_same_evidence() {
        let mut base = named_entry(1, "My Hero Academia");
        let mut second = named_entry(2, "My Hero Academia Season 2");
        base.media.as_mut().unwrap().title_native = Some("僕のヒーローアカデミア".into());
        second.media.as_mut().unwrap().title_native = Some("僕のヒーローアカデミア 第2期".into());
        let mut movie = named_entry(3, "Final Fantasy VII: Advent Children");
        movie.progress = 0;
        movie.media.as_mut().unwrap().episodes = Some(1);
        let entries = [
            base,
            second,
            movie,
            named_entry(4, "Golgo 13"),
            named_entry(5, "Lupin III: Part 5"),
            named_entry(6, "Ranma 1/2"),
            named_entry(7, "Kaiju No. 8"),
            named_entry(8, "No.6"),
        ];
        let matcher = matchers_for(&entries.iter().collect::<Vec<_>>());

        for (index, season) in [(1, 2), (2, 1), (3, 1), (4, 5), (5, 1), (6, 1), (7, 1)] {
            let q = queries(entries[index].media.as_ref().unwrap(), Some(5));
            assert!(
                q.iter().any(|q| q.contains(&format!("S{season:02}E05"))),
                "{q:?}"
            );
        }

        for (index, title, episode) in [
            (1, "僕のヒーローアカデミア Season 2 - 05", 5),
            (1, "僕のヒーローアカデミア 第2期 Season 2 - 05", 5),
            (2, "Final Fantasy VII: Advent Children S01E01", 1),
            (2, "Final Fantasy VII: Advent Children 2024 - E01", 1),
            (3, "Golgo.13.S01E05.The.Target", 5),
            (4, "Lupin III Part 05 - 05", 5),
            (4, "Lupin III: Part 5 S05E05", 5),
        ] {
            let entry = &entries[index];
            let (matched, detected) = match_feed(&matcher, title);
            assert_eq!(matched.map(|m| m.media_id), Some(entry.media_id), "{title}");
            assert_eq!(detected, Some(episode), "{title}");
            assert_eq!(
                classify(entry, &matcher, vec![raw(title, 10)])
                    .episodes
                    .len(),
                1,
                "{title}"
            );
        }
        for title in [
            "Golgo 13 S13E05",
            "Ranma.1.2.S02E05.1080p",
            "Kaiju No. 8 S08E05",
            "No.6 S06E05",
            "Lupin III: Part 5 S03E05",
            "Final Fantasy VII: Advent Children S07E01",
            "僕のヒーローアカデミア 第2期 S01E05",
        ] {
            assert!(match_feed(&matcher, title).0.is_none(), "{title}");
        }
    }

    #[test]
    fn hashless_seen_links_survive_spelling_changes_in_search_and_show_discovery() {
        let entry = entry();
        let matchers = matchers(&entry);
        let canonical = "https://example.org/a";
        let alternate = "https://EXAMPLE.org:443/a";
        let distinct = "https://example.org/b";
        for (stored, current) in [(alternate, canonical), (canonical, alternate)] {
            let db = Db::open(std::path::Path::new(":memory:")).unwrap();
            db.mark_rss_seen(&[format!("{SHOW_PREFIX}{stored}")])
                .unwrap();
            let seen = Seen::read(&db).unwrap();
            let [item, duplicate, other] = [current, stored, distinct].map(|link| RawItem {
                link: link.into(),
                ..raw("[Group] Some Show - 05 [1080p]", 10)
            });
            assert_eq!(stable_guid(&item), stable_guid(&duplicate));
            let search = search_results(vec![item.clone(), other.clone()], &seen);
            let mut discovery = classify(&entry, &matchers, vec![item, duplicate, other]);
            restore_seen(&mut discovery, &seen);
            for items in [search, discovery.episodes] {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].link, current);
                assert!(items[0].seen);
                assert_eq!(items[1].link, distinct);
                assert!(!items[1].seen);
            }
        }
    }

    #[test]
    fn equivalent_hex_and_base32_hashes_share_releases_and_seen_marks() {
        let entry = entry();
        let first = RawItem {
            info_hash: Some("abcdef0123456789abcdef0123456789abcdef01".into()),
            ..raw("[Group] Some Show - 05 [1080p]", 10)
        };
        let second = RawItem {
            info_hash: Some("VPG66AJDIVTYTK6N54ASGRLHRGV433YB".into()),
            link: "https://another.example/release".into(),
            guid: "another-feed\u{1}release".into(),
            ..first.clone()
        };
        assert_eq!(stable_guid(&first), stable_guid(&second));
        let result = classify(
            &entry,
            &matchers(&entry),
            vec![first.clone(), second.clone()],
        );
        assert_eq!(result.episodes.len(), 1);
        for item in [&first, &second] {
            for old_key in [
                "nyaa-show\u{1}abcdef0123456789abcdef0123456789abcdef01",
                "nyaa-show\u{1}vpg66ajdivtytk6n54asgrlhrgv433yb",
            ] {
                let db = Db::open(std::path::Path::new(":memory:")).unwrap();
                db.mark_rss_seen(&[old_key.into()]).unwrap();
                let seen = Seen::read(&db).unwrap();
                assert!(was_seen(item, &seen));
                assert!(search_results(vec![item.clone()], &seen)[0].seen);
                let mut discovery = classify(&entry, &matchers(&entry), vec![item.clone()]);
                restore_seen(&mut discovery, &seen);
                assert!(discovery.episodes[0].seen);
            }
        }
    }
}
