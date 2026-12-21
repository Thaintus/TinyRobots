use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{compact_fingerprint, opt_bool, opt_str, parse_timestamp};
use crate::matcher::{
    clean_text, extract_tweet_id, infer_event_kind, match_reset_announcement, normalize_url,
    strip_html_capped,
};
use crate::models::{Confidence, Product, ResetEvent};

const MAX_XML_SUMMARY_BUF: usize = 16 * 1024;
const MAX_XML_FIELD_BUF: usize = 2048;

#[derive(Debug, Default)]
pub struct RawFeedEntry {
    pub entry_id: String,
    pub title: String,
    pub summary: String,
    pub link: String,
    pub published: String,
    pub author: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FeedField {
    None,
    Title,
    Link,
    Id,
    Summary,
    Published,
    Author,
    AuthorName,
    Creator,
}

fn local_bytes(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(idx) => &raw[idx + 1..],
        None => raw,
    }
}

fn classify_field(raw: &[u8], in_author: bool) -> FeedField {
    let local = local_bytes(raw);
    if local.eq_ignore_ascii_case(b"title") {
        if !in_author {
            FeedField::Title
        } else {
            FeedField::None
        }
    } else if local.eq_ignore_ascii_case(b"link") {
        FeedField::Link
    } else if local.eq_ignore_ascii_case(b"guid") || local.eq_ignore_ascii_case(b"id") {
        if !in_author {
            FeedField::Id
        } else {
            FeedField::None
        }
    } else if local.eq_ignore_ascii_case(b"summary")
        || local.eq_ignore_ascii_case(b"description")
        || local.eq_ignore_ascii_case(b"encoded")
        || local.eq_ignore_ascii_case(b"content")
    {
        FeedField::Summary
    } else if local.eq_ignore_ascii_case(b"published")
        || local.eq_ignore_ascii_case(b"pubdate")
        || local.eq_ignore_ascii_case(b"updated")
        || local.eq_ignore_ascii_case(b"date")
    {
        FeedField::Published
    } else if local.eq_ignore_ascii_case(b"author") {
        FeedField::Author
    } else if local.eq_ignore_ascii_case(b"name") {
        if in_author {
            FeedField::AuthorName
        } else {
            FeedField::None
        }
    } else if local.eq_ignore_ascii_case(b"creator") {
        FeedField::Creator
    } else {
        FeedField::None
    }
}

fn should_capture(field: FeedField, cur: &RawFeedEntry, has_alt_link: bool) -> Option<usize> {
    match field {
        FeedField::Title if cur.title.is_empty() => Some(MAX_XML_FIELD_BUF),
        FeedField::Link if !has_alt_link && cur.link.is_empty() => Some(MAX_XML_FIELD_BUF),
        FeedField::Id if cur.entry_id.is_empty() => Some(MAX_XML_FIELD_BUF),
        FeedField::Summary if cur.summary.is_empty() => Some(MAX_XML_SUMMARY_BUF),
        FeedField::Published if cur.published.is_empty() => Some(MAX_XML_FIELD_BUF),
        FeedField::Author | FeedField::AuthorName | FeedField::Creator if cur.author.is_empty() => {
            Some(MAX_XML_FIELD_BUF)
        }
        _ => None,
    }
}

fn push_capped(dst: &mut String, src: &str, cap: usize) {
    if dst.len() >= cap {
        return;
    }
    let rem = cap - dst.len();
    if src.len() <= rem {
        dst.push_str(src);
    } else {
        let mut cut = rem;
        while cut > 0 && !src.is_char_boundary(cut) {
            cut -= 1;
        }
        dst.push_str(&src[..cut]);
    }
}

fn parse_link_attrs(
    e: &quick_xml::events::BytesStart<'_>,
    cur_link: &mut String,
    has_alt_link: &mut bool,
    fallback_link: &mut String,
) {
    let mut href = String::new();
    let mut is_alt = true;
    for attr in e.attributes().flatten() {
        let k = local_bytes(attr.key.as_ref());
        if k.eq_ignore_ascii_case(b"href") {
            let v = attr
                .unescape_value()
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
            href = v.trim().to_string();
        } else if k.eq_ignore_ascii_case(b"rel") {
            let v = attr
                .unescape_value()
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).into_owned());
            is_alt = v.trim().eq_ignore_ascii_case("alternate");
        }
    }
    if !href.is_empty() {
        if is_alt {
            *cur_link = href;
            *has_alt_link = true;
        } else if fallback_link.is_empty() {
            *fallback_link = href;
        }
    }
}

/// Safe, zero-XXE streaming RSS 2.0 / RSS 1.0 / Atom 1.0 parser backed by `quick-xml`.
pub fn parse_feed_xml(raw_bytes: &[u8]) -> Result<Vec<RawFeedEntry>, String> {
    let mut reader = Reader::from_reader(raw_bytes);
    reader.config_mut().trim_text(false);
    // quick-xml never expands external DTD entities and ignores DOCTYPE by default

    let mut entries: Vec<RawFeedEntry> = Vec::new();
    let mut in_entry = false;
    let mut in_author = false;
    let mut cur_field = FeedField::None;
    let mut text_buf = String::new();
    let mut cur = RawFeedEntry::default();
    let mut fallback_link = String::new();
    let mut has_alt_link = false;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.name();
                let local = local_bytes(name.as_ref());
                if !in_entry {
                    if local.eq_ignore_ascii_case(b"entry") || local.eq_ignore_ascii_case(b"item") {
                        in_entry = true;
                        cur = RawFeedEntry::default();
                        fallback_link.clear();
                        has_alt_link = false;
                        in_author = false;
                        cur_field = FeedField::None;
                        text_buf.clear();
                    }
                } else {
                    if local.eq_ignore_ascii_case(b"link") {
                        parse_link_attrs(&e, &mut cur.link, &mut has_alt_link, &mut fallback_link);
                    }
                    if local.eq_ignore_ascii_case(b"author") {
                        in_author = true;
                    }
                    cur_field = classify_field(e.name().as_ref(), in_author);
                    text_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry && local_bytes(e.name().as_ref()).eq_ignore_ascii_case(b"link") {
                    parse_link_attrs(&e, &mut cur.link, &mut has_alt_link, &mut fallback_link);
                }
            }
            Ok(Event::Text(t)) => {
                if in_entry {
                    if let Some(cap) = should_capture(cur_field, &cur, has_alt_link) {
                        match t.unescape() {
                            Ok(s) => push_capped(&mut text_buf, &s, cap),
                            Err(_) => push_capped(&mut text_buf, &String::from_utf8_lossy(&t), cap),
                        }
                    }
                }
            }
            Ok(Event::CData(c)) => {
                if in_entry {
                    if let Some(cap) = should_capture(cur_field, &cur, has_alt_link) {
                        push_capped(&mut text_buf, &String::from_utf8_lossy(&c), cap);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if in_entry {
                    let name = e.name();
                    let local = local_bytes(name.as_ref());
                    if local.eq_ignore_ascii_case(b"entry") || local.eq_ignore_ascii_case(b"item") {
                        if cur.link.is_empty() && !fallback_link.is_empty() {
                            cur.link = std::mem::take(&mut fallback_link);
                        }
                        if cur.entry_id.is_empty() {
                            cur.entry_id = if !cur.link.is_empty() {
                                cur.link.clone()
                            } else {
                                cur.title.clone()
                            };
                        }
                        cur.title = strip_html_capped(&cur.title, 200);
                        cur.summary = strip_html_capped(&cur.summary, 500);
                        cur.author = clean_text(&cur.author, 80);
                        entries.push(cur);
                        cur = RawFeedEntry::default();
                        in_entry = false;
                        in_author = false;
                        cur_field = FeedField::None;
                    } else if local.eq_ignore_ascii_case(b"author") {
                        let trimmed = text_buf.trim();
                        if cur.author.is_empty() && !trimmed.is_empty() {
                            cur.author = trimmed.to_string();
                        }
                        in_author = false;
                        cur_field = FeedField::None;
                    } else if cur_field != FeedField::None {
                        let trimmed = text_buf.trim();
                        if !trimmed.is_empty() {
                            match cur_field {
                                FeedField::Title if cur.title.is_empty() => {
                                    cur.title = trimmed.to_string()
                                }
                                FeedField::Link if !has_alt_link && cur.link.is_empty() => {
                                    cur.link = trimmed.to_string()
                                }
                                FeedField::Id if cur.entry_id.is_empty() => {
                                    cur.entry_id = trimmed.to_string()
                                }
                                FeedField::Summary if cur.summary.is_empty() => {
                                    cur.summary = trimmed.to_string()
                                }
                                FeedField::Published if cur.published.is_empty() => {
                                    cur.published = trimmed.to_string()
                                }
                                FeedField::AuthorName | FeedField::Creator
                                    if cur.author.is_empty() =>
                                {
                                    cur.author = trimmed.to_string()
                                }
                                _ => {}
                            }
                        }
                        cur_field = FeedField::None;
                    }
                    text_buf.clear();
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(format!("XML parse error: {e}")),
            _ => {}
        }
        buf.clear();
    }

    Ok(entries)
}

pub fn parse(source: &SourceConfig, raw_bytes: &[u8]) -> Result<(Vec<ResetEvent>, usize), String> {
    let entries = parse_feed_xml(raw_bytes)?;
    let raw_count = entries.len();
    let default_prod = opt_str(source, "default_product").map(Product::from_str_lossy);
    let skip_filter = opt_bool(source, "skip_keyword_filter", false);

    let mut events = Vec::new();
    for entry in entries {
        let (product, confidence, reasons) = if skip_filter {
            (
                default_prod.unwrap_or(Product::Unknown),
                Confidence::Medium,
                vec!["skip_keyword_filter".to_string()],
            )
        } else {
            let outcome =
                match_reset_announcement(&entry.title, &entry.summary, source.tier, default_prod);
            if !outcome.matched {
                continue;
            }
            (outcome.product, outcome.confidence, outcome.reasons)
        };

        let raw_key = if !entry.entry_id.is_empty() {
            entry.entry_id.clone()
        } else if !entry.link.is_empty() {
            entry.link.clone()
        } else {
            format!("{}|{}", entry.title, entry.published)
        };
        let pub_val = if entry.published.is_empty() {
            None
        } else {
            Some(Value::String(entry.published))
        };
        let (published_at, published_is_fallback) = parse_timestamp(pub_val.as_ref(), None);
        let tweet_id = extract_tweet_id(&[&entry.link, &entry.summary, &entry.entry_id]);
        let canonical_url = normalize_url(&entry.link);
        let event_kind =
            infer_event_kind(&format!("{}\n{}", entry.title, entry.summary)).to_string();
        let original_url = entry.link.clone();

        events.push(ResetEvent {
            fingerprint: compact_fingerprint(&source.name, &raw_key),
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product,
            title: entry.title,
            summary: entry.summary,
            published_at,
            url: entry.link,
            original_url,
            canonical_url,
            tweet_id,
            author: entry.author,
            event_kind,
            scope: String::new(),
            confidence,
            attribution: String::new(),
            published_is_fallback,
            match_reasons: reasons,
            extra: Map::new(),
        });
    }

    Ok((events, raw_count))
}
