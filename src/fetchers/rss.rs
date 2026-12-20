use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::{Map, Value};

use crate::config::SourceConfig;
use crate::fetchers::{compact_fingerprint, opt_bool, opt_str, parse_timestamp};
use crate::matcher::{
    clean_text, extract_tweet_id, infer_event_kind, match_reset_announcement, normalize_url,
    strip_html,
};
use crate::models::{Confidence, Product, ResetEvent};

#[derive(Debug, Default)]
pub struct RawFeedEntry {
    pub entry_id: String,
    pub title: String,
    pub summary: String,
    pub link: String,
    pub published: String,
    pub author: String,
}

fn local_tag_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let local = s.rsplit_once(':').map(|(_, l)| l).unwrap_or(&s);
    local.to_ascii_lowercase()
}

/// Safe, zero-XXE streaming RSS 2.0 / RSS 1.0 / Atom 1.0 parser backed by `quick-xml`.
pub fn parse_feed_xml(raw_bytes: &[u8]) -> Result<Vec<RawFeedEntry>, String> {
    let mut reader = Reader::from_reader(raw_bytes);
    reader.config_mut().trim_text(false);
    // quick-xml never expands external DTD entities and ignores DOCTYPE by default

    let mut entries: Vec<RawFeedEntry> = Vec::new();
    let mut in_entry = false;
    let mut is_atom = false;
    let mut in_author = false;
    let mut cur_field = String::new();
    let mut text_buf = String::new();
    let mut cur = RawFeedEntry::default();
    let mut fallback_link = String::new();
    let mut has_alt_link = false;

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let tag = local_tag_name(e.name().as_ref());
                if !in_entry {
                    if tag == "feed" {
                        is_atom = true;
                    } else if tag == "entry" || tag == "item" {
                        in_entry = true;
                        if tag == "entry" {
                            is_atom = true;
                        }
                        cur = RawFeedEntry::default();
                        fallback_link.clear();
                        has_alt_link = false;
                        in_author = false;
                        cur_field.clear();
                        text_buf.clear();
                    }
                } else {
                    if tag == "link" {
                        let mut href = String::new();
                        let mut rel = String::from("alternate");
                        for attr in e.attributes().flatten() {
                            let k = local_tag_name(attr.key.as_ref());
                            let v = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).into_owned()
                                });
                            if k == "href" {
                                href = v.trim().to_string();
                            } else if k == "rel" {
                                rel = v.trim().to_ascii_lowercase();
                            }
                        }
                        if !href.is_empty() {
                            if rel == "alternate" {
                                cur.link = href;
                                has_alt_link = true;
                            } else if fallback_link.is_empty() {
                                fallback_link = href;
                            }
                        }
                    }
                    if tag == "author" {
                        in_author = true;
                    }
                    cur_field = tag;
                    text_buf.clear();
                }
            }
            Ok(Event::Empty(e)) => {
                if in_entry {
                    let tag = local_tag_name(e.name().as_ref());
                    if tag == "link" {
                        let mut href = String::new();
                        let mut rel = String::from("alternate");
                        for attr in e.attributes().flatten() {
                            let k = local_tag_name(attr.key.as_ref());
                            let v = attr
                                .unescape_value()
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).into_owned()
                                });
                            if k == "href" {
                                href = v.trim().to_string();
                            } else if k == "rel" {
                                rel = v.trim().to_ascii_lowercase();
                            }
                        }
                        if !href.is_empty() {
                            if rel == "alternate" {
                                cur.link = href;
                                has_alt_link = true;
                            } else if fallback_link.is_empty() {
                                fallback_link = href;
                            }
                        }
                    }
                }
            }
            Ok(Event::Text(t)) => {
                if in_entry && !cur_field.is_empty() {
                    let s = t
                        .unescape()
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(&t).into_owned());
                    text_buf.push_str(&s);
                }
            }
            Ok(Event::CData(c)) => {
                if in_entry && !cur_field.is_empty() {
                    text_buf.push_str(&String::from_utf8_lossy(&c));
                }
            }
            Ok(Event::End(e)) => {
                let tag = local_tag_name(e.name().as_ref());
                if in_entry {
                    let val = text_buf.trim().to_string();
                    if tag == "entry" || tag == "item" {
                        if cur.link.is_empty() && !fallback_link.is_empty() {
                            cur.link = fallback_link.clone();
                        }
                        if cur.entry_id.is_empty() {
                            cur.entry_id = if !cur.link.is_empty() {
                                cur.link.clone()
                            } else {
                                cur.title.clone()
                            };
                        }
                        cur.title = clean_text(&strip_html(&cur.title), 200);
                        cur.summary = clean_text(&strip_html(&cur.summary), 500);
                        cur.author = clean_text(&cur.author, 80);
                        entries.push(cur);
                        cur = RawFeedEntry::default();
                        in_entry = false;
                        in_author = false;
                        cur_field.clear();
                    } else if tag == "author" {
                        if cur.author.is_empty() && !val.is_empty() {
                            cur.author = val;
                        }
                        in_author = false;
                        cur_field.clear();
                    } else if !val.is_empty() {
                        match tag.as_str() {
                            "title" if !in_author && cur.title.is_empty() => cur.title = val,
                            "link" if !has_alt_link && cur.link.is_empty() => cur.link = val,
                            "guid" | "id" if !in_author && cur.entry_id.is_empty() => {
                                cur.entry_id = val
                            }
                            "summary" | "description" | "encoded" | "content"
                                if cur.summary.is_empty() =>
                            {
                                cur.summary = val;
                            }
                            "published" | "pubdate" | "updated" | "date"
                                if cur.published.is_empty() =>
                            {
                                cur.published = val;
                            }
                            "name" if in_author && cur.author.is_empty() => cur.author = val,
                            "creator" if cur.author.is_empty() => cur.author = val,
                            _ => {}
                        }
                        cur_field.clear();
                    }
                    text_buf.clear();
                } else if tag == "feed" {
                    let _ = is_atom;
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
    let default_prod = opt_str(source, "default_product").map(Product::from_str_lossy);
    let skip_filter = opt_bool(source, "skip_keyword_filter", false);

    let mut events = Vec::new();
    for entry in &entries {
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
            Some(Value::String(entry.published.clone()))
        };
        let (published_at, published_is_fallback) = parse_timestamp(pub_val.as_ref(), None);
        let tweet_id = extract_tweet_id(&[&entry.link, &entry.summary, &entry.entry_id]);

        events.push(ResetEvent {
            fingerprint: compact_fingerprint(&source.name, &raw_key),
            source_name: source.name.clone(),
            source_label: source.label.clone(),
            tier: source.tier,
            product,
            title: entry.title.clone(),
            summary: entry.summary.clone(),
            published_at,
            url: entry.link.clone(),
            original_url: entry.link.clone(),
            canonical_url: normalize_url(&entry.link),
            tweet_id,
            author: entry.author.clone(),
            event_kind: infer_event_kind(&format!("{}\n{}", entry.title, entry.summary))
                .to_string(),
            scope: String::new(),
            confidence,
            attribution: String::new(),
            published_is_fallback,
            match_reasons: reasons,
            extra: Map::new(),
        });
    }

    Ok((events, entries.len()))
}
