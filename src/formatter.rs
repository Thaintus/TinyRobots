use std::str::FromStr;
use std::sync::OnceLock;

use chrono::{DateTime, Datelike, Duration as ChronoDuration, FixedOffset, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;
use regex::{Captures, Regex};

use crate::models::{
    collapse_whitespace, event_kind_label, parse_iso_utc, truncate_chars, ResetEvent,
};

const MAX_QQ_TEXT_LEN: usize = 1200;

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:pic\.twitter\.com|t\.co|x\.com|twitter\.com|fxtwitter\.com|vxtwitter\.com|github\.com|youtu\.be|bit\.ly)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+)",
        )
        .expect("valid url regex")
    })
}

fn short_media_url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://(?:t\.co|pic\.twitter\.com)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:t\.co|pic\.twitter\.com)/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+)",
        )
        .expect("valid short media url regex")
    })
}

fn qq_defang_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://([a-z0-9.-]+)|(?-u:\b)((?:[a-z0-9-]+\.)+(?:com|org|net|io|ai|co|dev|app|gg|me|cn|uk|de|jp|tv|in|news|do|ly|be|xyz|cc|sh|to|info|site|tech|page))(?-u:\b))",
        )
        .expect("valid defang domain regex")
    })
}

fn qq_strip_domain_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:https?://[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]+|(?-u:\b)(?:[a-z0-9-]+\.)+(?:com|org|net|io|ai|co|dev|app|gg|me|cn|uk|de|jp|tv|in|news|do|ly|be|xyz|cc|sh|to|info|site|tech|page)(?-u:\b)(?::\d+)?(?:/[A-Za-z0-9\-._~:/?#@!$&'*+,;=%]*)?)",
        )
        .expect("valid strip domain regex")
    })
}

/// Defang URLs/domains for QQ (`https://x.com/a/b` -> `x[.]com/a/b`) while preserving version
/// numbers (`GPT-6.3`), code identifiers (`Cargo.toml`, `s.to_string()`), CJK prose, and nested URLs.
pub fn defang_urls_for_qq(text: &str) -> String {
    qq_defang_regex()
        .replace_all(text, |caps: &Captures<'_>| {
            let host = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str())
                .unwrap_or("");
            host.replace('.', "[.]")
        })
        .into_owned()
}

/// Aggressive fallback scrubber used only when QQ rejects a message for containing URL/domain text.
pub fn strip_all_domains_for_qq(text: &str) -> String {
    qq_strip_domain_regex()
        .replace_all(text, "[链接已省略]")
        .into_owned()
}

/// Count CJK Unified Ideographs in `text`.
pub fn cjk_char_count(text: &str) -> usize {
    text.chars()
        .filter(|c| ('\u{4E00}'..='\u{9FFF}').contains(c) || ('\u{3400}'..='\u{4DBF}').contains(c))
        .count()
}

/// Returns true if `text` contains at least one CJK Unified Ideograph.
pub fn contains_cjk(text: &str) -> bool {
    cjk_char_count(text) > 0
}

fn is_english_prose_word(word_lower: &str) -> bool {
    matches!(
        word_lower,
        "a" | "an"
            | "the"
            | "is"
            | "are"
            | "was"
            | "were"
            | "be"
            | "been"
            | "being"
            | "have"
            | "has"
            | "had"
            | "do"
            | "does"
            | "did"
            | "will"
            | "would"
            | "can"
            | "could"
            | "should"
            | "may"
            | "might"
            | "we"
            | "you"
            | "i"
            | "it"
            | "they"
            | "them"
            | "our"
            | "your"
            | "my"
            | "their"
            | "this"
            | "that"
            | "these"
            | "those"
            | "and"
            | "or"
            | "but"
            | "not"
            | "if"
            | "when"
            | "how"
            | "what"
            | "why"
            | "for"
            | "with"
            | "from"
            | "into"
            | "about"
            | "all"
            | "every"
            | "just"
            | "now"
            | "also"
            | "here"
            | "there"
            | "back"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "up"
            | "out"
            | "some"
            | "any"
            | "more"
            | "few"
            | "single"
    )
}

/// Heuristic check for whether a reset title/summary needs Simplified Chinese translation.
/// Avoids wasting LLM calls on Chinese text that merely embeds multiple product/model names
/// (e.g. `"Antigravity Claude Opus 4.5 / Gemini 3 Pro 额度重置"`).
pub fn needs_zh_translation(text: &str) -> bool {
    let cleaned = strip_urls(text);
    let mut cjk = 0usize;
    let mut latin = 0usize;
    let mut latin_words = 0usize;
    let mut lower_words = 0usize;
    let mut prose_words = 0usize;
    let mut word_buf = [0u8; 24];
    let mut cur_word_len = 0usize;
    let mut cur_all_lower = true;

    let flush_word = |len: &mut usize,
                      all_lower: &mut bool,
                      buf: &[u8; 24],
                      lw: &mut usize,
                      low_w: &mut usize,
                      pw: &mut usize| {
        if *len == 0 {
            return;
        }
        if *len >= 2 {
            *lw += 1;
            if *all_lower {
                *low_w += 1;
            }
        }
        if *len <= buf.len() {
            if let Ok(w) = std::str::from_utf8(&buf[..*len]) {
                if is_english_prose_word(w) {
                    *pw += 1;
                }
            }
        }
        *len = 0;
        *all_lower = true;
    };

    for c in cleaned.chars() {
        if ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c) {
            cjk += 1;
            flush_word(
                &mut cur_word_len,
                &mut cur_all_lower,
                &word_buf,
                &mut latin_words,
                &mut lower_words,
                &mut prose_words,
            );
        } else if c.is_ascii_alphabetic() {
            latin += 1;
            if !c.is_ascii_lowercase() {
                cur_all_lower = false;
            }
            if cur_word_len < word_buf.len() {
                word_buf[cur_word_len] = (c as u8).to_ascii_lowercase();
            }
            cur_word_len += 1;
        } else {
            flush_word(
                &mut cur_word_len,
                &mut cur_all_lower,
                &word_buf,
                &mut latin_words,
                &mut lower_words,
                &mut prose_words,
            );
        }
    }
    flush_word(
        &mut cur_word_len,
        &mut cur_all_lower,
        &word_buf,
        &mut latin_words,
        &mut lower_words,
        &mut prose_words,
    );

    if latin < 6 {
        return false;
    }
    if cjk == 0 {
        return latin_words >= 2;
    }
    // Mixed CJK + Latin: require English sentence prose (lowercase English words or prose function
    // words), so Chinese titles embedding capitalized model/product names stay untouched.
    latin_words >= 4 && latin >= cjk.saturating_mul(2) && (lower_words >= 3 || prose_words >= 2)
}

/// Best direct link to the original post (e.g. X tweet / V2EX topic / original article),
/// preferring `original_url`, then reconstructing the X status link from `tweet_id`, then `url`.
pub fn event_original_post_url(event: &ResetEvent) -> Option<String> {
    let orig = event.original_url.trim();
    if !orig.is_empty() {
        return Some(orig.to_string());
    }
    if let Some(tid) = event
        .tweet_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let handle = event.author.trim().trim_start_matches('@');
        if !handle.is_empty() && handle.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Some(format!("https://x.com/{handle}/status/{tid}"));
        }
        return Some(format!("https://x.com/i/status/{tid}"));
    }
    let fallback = event.url.trim();
    if !fallback.is_empty() {
        return Some(fallback.to_string());
    }
    None
}

pub fn get_zone(tz_name: &str) -> Tz {
    let name = tz_name.trim();
    if let Ok(tz) = Tz::from_str(name) {
        return tz;
    }
    match name {
        "Asia/Shanghai" | "Asia/Chongqing" | "Asia/Hong_Kong" | "Asia/Taipei" | "PRC" => {
            Tz::Asia__Shanghai
        }
        _ => Tz::UTC,
    }
}

pub fn format_local_time_tz(dt: DateTime<Utc>, tz: Tz, tz_name: &str) -> String {
    let local = dt.with_timezone(&tz);
    let label = if tz_name == "Asia/Shanghai" {
        "北京时间"
    } else {
        tz_name
    };
    format!("{} ({label})", local.format("%Y-%m-%d %H:%M"))
}

pub fn format_local_time(dt: DateTime<Utc>, tz_name: &str) -> String {
    format_local_time_tz(dt, get_zone(tz_name), tz_name)
}

pub fn strip_urls(text: &str) -> String {
    let cleaned = url_regex().replace_all(text, "");
    collapse_whitespace(&cleaned)
}

pub fn clean_event_body_text(text: &str, url_mode: &str) -> String {
    if url_mode == "omit" {
        strip_urls(text)
    } else {
        let cleaned = short_media_url_regex().replace_all(text, "");
        collapse_whitespace(&cleaned)
    }
}

fn truncate_qq(text: &str, max_len: usize) -> String {
    if text.chars().count() <= max_len {
        return text.to_string();
    }
    let head = truncate_chars(text, max_len.saturating_sub(1));
    format!("{}…", head.trim_end())
}

fn extra_str<'a>(event: &'a ResetEvent, key: &str) -> Option<&'a str> {
    event
        .extra
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetTimeQualifier {
    Before,
    At,
    Completed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedResetTime {
    pub at: DateTime<Utc>,
    pub qualifier: ResetTimeQualifier,
}

#[derive(Debug, Clone, Copy)]
enum SourceTz {
    Fixed(i32),
    Iana(Tz),
}

impl SourceTz {
    fn date_at(&self, dt: DateTime<Utc>) -> (NaiveDate, DateTime<Utc>) {
        match *self {
            SourceTz::Fixed(secs) => {
                let off = FixedOffset::east_opt(secs).unwrap_or_else(|| FixedOffset::east_opt(0).unwrap());
                let local = dt.with_timezone(&off);
                (local.date_naive(), dt)
            }
            SourceTz::Iana(tz) => {
                let local = dt.with_timezone(&tz);
                (local.date_naive(), dt)
            }
        }
    }

    fn local_to_utc(&self, naive: NaiveDateTime) -> Option<DateTime<Utc>> {
        match *self {
            SourceTz::Fixed(secs) => {
                let off = FixedOffset::east_opt(secs)?;
                off.from_local_datetime(&naive)
                    .earliest()
                    .map(|d| d.with_timezone(&Utc))
            }
            SourceTz::Iana(tz) => tz
                .from_local_datetime(&naive)
                .earliest()
                .or_else(|| {
                    // Handle DST spring-forward nonexistent hour by advancing 1 hour
                    tz.from_local_datetime(&(naive + ChronoDuration::hours(1)))
                        .earliest()
                })
                .map(|d| d.with_timezone(&Utc)),
        }
    }
}

fn parse_source_tz(raw: &str) -> Option<SourceTz> {
    let trimmed = raw.trim();
    let low = trimmed.to_ascii_lowercase();
    let compact: String = low.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(rest) = compact
        .strip_prefix("utc")
        .or_else(|| compact.strip_prefix("gmt"))
    {
        if rest.is_empty() {
            return Some(SourceTz::Fixed(0));
        }
        if let Ok(hours) = rest.parse::<i32>() {
            if (-12..=14).contains(&hours) {
                return Some(SourceTz::Fixed(hours * 3600));
            }
        }
    }
    match compact.as_str() {
        "pst" | "太平洋标准时间" => Some(SourceTz::Fixed(-8 * 3600)),
        "pdt" | "太平洋夏令时间" => Some(SourceTz::Fixed(-7 * 3600)),
        "pt" | "pacific" | "pacifictime" | "太平洋时间" | "美西时间" | "美西" => {
            Some(SourceTz::Iana(Tz::America__Los_Angeles))
        }
        "est" | "美东标准时间" => Some(SourceTz::Fixed(-5 * 3600)),
        "edt" | "美东夏令时间" => Some(SourceTz::Fixed(-4 * 3600)),
        "et" | "eastern" | "easterntime" | "美东时间" | "美东" | "东部时间" => {
            Some(SourceTz::Iana(Tz::America__New_York))
        }
        "mst" => Some(SourceTz::Fixed(-7 * 3600)),
        "mdt" => Some(SourceTz::Fixed(-6 * 3600)),
        "mt" => Some(SourceTz::Iana(Tz::America__Denver)),
        "cst" => Some(SourceTz::Fixed(-6 * 3600)),
        "cdt" => Some(SourceTz::Fixed(-5 * 3600)),
        "ct" => Some(SourceTz::Iana(Tz::America__Chicago)),
        "utc" | "gmt" | "世界协调时间" | "格林尼治" => Some(SourceTz::Fixed(0)),
        "bst" | "cet" => Some(SourceTz::Fixed(3600)),
        "cest" => Some(SourceTz::Fixed(2 * 3600)),
        "jst" | "kst" | "日本时间" | "韩国时间" => Some(SourceTz::Fixed(9 * 3600)),
        "bjt" | "sgt" | "hkt" | "北京时间" | "东八区" => Some(SourceTz::Fixed(8 * 3600)),
        _ => None,
    }
}

fn slice_before_chars(text: &str, byte_idx: usize, max_chars: usize) -> &str {
    let prefix = &text[..byte_idx.min(text.len())];
    let mut iter = prefix.char_indices().rev();
    let mut start = 0usize;
    for (n, (idx, _)) in iter.by_ref().enumerate() {
        start = idx;
        if n + 1 >= max_chars {
            break;
        }
    }
    if prefix.chars().count() < max_chars {
        prefix
    } else {
        &prefix[start..]
    }
}

fn slice_after_chars(text: &str, byte_idx: usize, max_chars: usize) -> &str {
    let suffix = &text[byte_idx.min(text.len())..];
    match suffix.char_indices().nth(max_chars) {
        Some((end, _)) => &suffix[..end],
        None => suffix,
    }
}

fn parse_en_month(m: &str) -> Option<u32> {
    match m.to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn resolve_month_day_near(pub_date: NaiveDate, month: u32, day: u32) -> Option<NaiveDate> {
    let year = if month == 1 && pub_date.month() == 12 {
        pub_date.year() + 1
    } else if month == 12 && pub_date.month() == 1 {
        pub_date.year() - 1
    } else {
        pub_date.year()
    };
    NaiveDate::from_ymd_opt(year, month, day)
}

fn detect_relative_day_offset(explicit: Option<&str>, pre_ctx: &str) -> Option<(i64, bool)> {
    // Returns (day_offset, is_tonight_word)
    if let Some(d) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let low = d.to_ascii_lowercase();
        if low == "yesterday" || matches!(d, "昨天" | "昨日") {
            return Some((-1, false));
        }
        if low == "tomorrow" || matches!(d, "明天" | "明日" | "次日") {
            return Some((1, false));
        }
        if d == "后天" {
            return Some((2, false));
        }
        if low == "tonight" || d == "今晚" {
            return Some((0, true));
        }
        if low == "today" || matches!(d, "今天" | "今日") {
            return Some((0, false));
        }
    }
    // Find the NEAREST relative day word before the clock expression so
    // "Today's reset stuck. Tomorrow there is another one. Lands by 4pm PST." resolves to +1 day.
    static REL_DAY_RE: OnceLock<Regex> = OnceLock::new();
    let re = REL_DAY_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:(?-u:\b)(?:yesterday|today|tonight|tomorrow)(?-u:\b)|昨天|昨日|今天|今日|今晚|明天|明日|次日|后天)")
            .expect("rel day regex")
    });
    let last_m = re.find_iter(pre_ctx).last()?;
    let tok = last_m.as_str().to_ascii_lowercase();
    if tok == "yesterday" || matches!(last_m.as_str(), "昨天" | "昨日") {
        Some((-1, false))
    } else if tok == "tomorrow" || matches!(last_m.as_str(), "明天" | "明日" | "次日") {
        Some((1, false))
    } else if last_m.as_str() == "后天" {
        Some((2, false))
    } else if tok == "tonight" || last_m.as_str() == "今晚" {
        Some((0, true))
    } else {
        Some((0, false))
    }
}

fn is_sentence_dot(s: &str, dot_idx: usize) -> bool {
    let rest = &s[dot_idx + 1..];
    match rest.chars().next() {
        None => true,
        Some(c) if c.is_whitespace() => {
            // Preserve abbreviated English months before a day number ("Dec. 30"),
            // while still splitting normal sentences followed by digits (". 100%", ". 2nd", ". 2026-12-30").
            let before = &s[..dot_idx];
            let word_start = before
                .char_indices()
                .rev()
                .find(|(_, ch)| !ch.is_ascii_alphabetic())
                .map(|(i, ch)| i + ch.len_utf8())
                .unwrap_or(0);
            let prev_word = &before[word_start..];
            let is_abbrev_month = matches!(
                prev_word.to_ascii_lowercase().as_str(),
                "jan" | "feb" | "mar" | "apr" | "jun" | "jul" | "aug" | "sep" | "sept" | "oct" | "nov" | "dec"
            );
            if is_abbrev_month
                && rest
                    .trim_start()
                    .chars()
                    .next()
                    .map(|n| n.is_ascii_digit())
                    .unwrap_or(false)
            {
                return false;
            }
            true
        }
        _ => false,
    }
}

fn truncate_pre_sentence(pre: &str) -> &str {
    let start = pre
        .char_indices()
        .rev()
        .find(|&(i, c)| {
            matches!(c, '。' | '!' | '！' | '?' | '？' | ';' | '；' | '\n')
                || (c == '.' && is_sentence_dot(pre, i))
        })
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    &pre[start..]
}

fn truncate_post_clause(post: &str) -> &str {
    let end = post
        .char_indices()
        .find(|&(i, c)| {
            matches!(
                c,
                ',' | '，' | '。' | '!' | '！' | '?' | '？' | ';' | '；' | '\n' | '(' | '（'
            ) || (c == '.' && is_sentence_dot(post, i))
        })
        .map(|(i, _)| i)
        .unwrap_or(post.len());
    &post[..end]
}

fn detect_explicit_date_in_slice(
    window: &str,
    pub_date: NaiveDate,
    take_last: bool,
) -> Option<NaiveDate> {
    static ISO_DATE_RE: OnceLock<Regex> = OnceLock::new();
    static EN_DATE_RE: OnceLock<Regex> = OnceLock::new();
    static ZH_DATE_RE: OnceLock<Regex> = OnceLock::new();
    let pick = |re: &Regex| {
        if take_last {
            re.captures_iter(window).last()
        } else {
            re.captures(window)
        }
    };
    let iso_re = ISO_DATE_RE.get_or_init(|| {
        Regex::new(r"(?-u:\b)(\d{4})[-/](\d{1,2})[-/](\d{1,2})(?-u:\b)").expect("iso date regex")
    });
    if let Some(cap) = pick(iso_re) {
        let y: i32 = cap[1].parse().ok()?;
        let m: u32 = cap[2].parse().ok()?;
        let d: u32 = cap[3].parse().ok()?;
        if let Some(nd) = NaiveDate::from_ymd_opt(y, m, d) {
            return Some(nd);
        }
    }
    let en_re = EN_DATE_RE.get_or_init(|| {
        Regex::new(r"(?i)(?-u:\b)(jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\.?\s+(\d{1,2})(?:st|nd|rd|th)?(?-u:\b)")
            .expect("en date regex")
    });
    if let Some(cap) = pick(en_re) {
        let m = parse_en_month(&cap[1])?;
        let d: u32 = cap[2].parse().ok()?;
        if let Some(nd) = resolve_month_day_near(pub_date, m, d) {
            return Some(nd);
        }
    }
    let zh_re = ZH_DATE_RE
        .get_or_init(|| Regex::new(r"(\d{1,2})\s*月\s*(\d{1,2})\s*[日号]").expect("zh date regex"));
    if let Some(cap) = pick(zh_re) {
        let m: u32 = cap[1].parse().ok()?;
        let d: u32 = cap[2].parse().ok()?;
        if let Some(nd) = resolve_month_day_near(pub_date, m, d) {
            return Some(nd);
        }
    }
    None
}

fn detect_explicit_date_around(pre: &str, post: &str, pub_date: NaiveDate) -> Option<NaiveDate> {
    detect_explicit_date_in_slice(truncate_pre_sentence(pre), pub_date, true)
        .or_else(|| detect_explicit_date_in_slice(truncate_post_clause(post), pub_date, false))
}

fn finalize_local_clock(
    src_tz: SourceTz,
    published_at: DateTime<Utc>,
    clock: (u32, u32),
    explicit_date: Option<NaiveDate>,
    day_offset: Option<i64>,
    extra_day_bump: i64,
    qualifier: ResetTimeQualifier,
) -> Option<ResolvedResetTime> {
    let (hour, min) = clock;
    if hour > 23 || min > 59 {
        return None;
    }
    let (pub_date, _) = src_tz.date_at(published_at);
    let target_date = if let Some(d) = explicit_date {
        d + ChronoDuration::days(extra_day_bump)
    } else if let Some(off) = day_offset {
        pub_date + ChronoDuration::days(off + extra_day_bump)
    } else {
        // No explicit day word: start from today (+ extra_day_bump, e.g. 晚上12点 -> 00:00 next day),
        // rolling forward 1 day only if that candidate timestamp has already passed.
        let cand_date = pub_date + ChronoDuration::days(extra_day_bump);
        let cand_naive = cand_date.and_hms_opt(hour, min, 0)?;
        let cand_utc = src_tz.local_to_utc(cand_naive)?;
        if cand_utc < published_at - ChronoDuration::minutes(15) {
            cand_date + ChronoDuration::days(1)
        } else {
            cand_date
        }
    };
    let naive = target_date.and_hms_opt(hour, min, 0)?;
    let at = src_tz.local_to_utc(naive)?;
    // Sanity bound: ignore stale past times (>6h ago) or distant future (>14 days)
    if at < published_at - ChronoDuration::hours(6) || at > published_at + ChronoDuration::days(14) {
        return None;
    }
    Some(ResolvedResetTime { at, qualifier })
}

fn strip_public_note(text: &str) -> &str {
    match text.find("（备注：") {
        Some(idx) => text[..idx].trim(),
        None => text.trim(),
    }
}

fn infer_before_qualifier(text: &str) -> ResetTimeQualifier {
    static BEFORE_RE: OnceLock<Regex> = OnceLock::new();
    let cleaned = strip_public_note(text);
    let re = BEFORE_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:(?-u:\b)(?:by|before|no\s+later\s+than)\s+(?:today|tonight|tomorrow|noon|midnight|\d{1,2}(?::\d{2}(?:\s*(?:a\.m\.|p\.m\.|(?:am|pm)(?-u:\b))|(?-u:\b))|\s*(?:a\.m\.|p\.m\.|(?:am|pm)(?-u:\b))))|最晚|最迟|之前|截至|截止|\d\s*点(?:半|\s*\d{1,2}\s*分?)?\s*前|:\d{2}\s*前)")
            .expect("before qual regex")
    });
    if re.is_match(cleaned) {
        ResetTimeQualifier::Before
    } else {
        ResetTimeQualifier::At
    }
}

fn slice_clause_around(text: &str, start: usize, end: usize) -> &str {
    let pre = slice_before_chars(text, start, 60);
    let pre_start_rel = pre
        .char_indices()
        .rev()
        .find(|&(i, c)| {
            matches!(c, ',' | '，' | '。' | '!' | '！' | '?' | '？' | ';' | '；' | '\n')
                || (c == '.' && is_sentence_dot(pre, i))
        })
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let post = slice_after_chars(text, end, 40);
    let post_end_rel = post
        .char_indices()
        .find(|&(i, c)| {
            matches!(c, ',' | '，' | '。' | '!' | '！' | '?' | '？' | ';' | '；' | '\n')
                || (c == '.' && is_sentence_dot(post, i))
        })
        .map(|(i, _)| i)
        .unwrap_or(post.len());
    let abs_start = start - (pre.len() - pre_start_rel);
    let abs_end = end + post_end_rel;
    &text[abs_start..abs_end]
}

/// Deterministically extract a concrete scheduled reset timestamp from English or Chinese
/// announcement text, resolving relative days (`today`/`tomorrow`/`明天`) in the **source
/// announcement's timezone** before returning UTC.
pub fn extract_reset_time_from_text(
    text: &str,
    published_at: DateTime<Utc>,
) -> Option<ResolvedResetTime> {
    let body_no_note = strip_public_note(text);
    if body_no_note.is_empty() {
        return None;
    }
    // Strip URLs first (preserving '\n' for clause-boundary checks) so slugs like
    // `https://t.co/abc4pmPST` cannot false-match clock tokens.
    let body = url_regex().replace_all(body_no_note, "").trim().to_string();
    if body.is_empty() {
        return None;
    }

    // Pattern A: English clock + timezone (e.g. "tomorrow by 4pm PST", "before 1pm PST today",
    // "by 8pm PST", "at 16:00:00 UTC", "midnight PT tonight", "by 4:30 pm PDT")
    static EN_CLOCK_TZ_RE: OnceLock<Regex> = OnceLock::new();
    let en_re = EN_CLOCK_TZ_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[^A-Za-z0-9:])(?P<expr>(?:(?P<qual>by|before|until|at|around|after)\s+)?(?:(?P<day_pre>yesterday|today|tonight|tomorrow)\s+(?:(?P<qual2>by|before|until|at|around|after)\s+)?)?(?:(?P<word>noon|midnight)|(?P<hour>\d{1,2})(?::(?P<min>\d{2})(?::\d{2})?)?\s*(?P<ampm>a\.?m\.?|p\.?m\.?)?)\s*(?P<tz>PST|PDT|PT|EST|EDT|ET|CST|CDT|CT|MST|MDT|MT|UTC(?:[+-]\d{1,2})?|GMT(?:[+-]\d{1,2})?|BST|CEST|CET|JST|KST|SGT|HKT|BJT|Pacific(?:\s+Time)?|Eastern(?:\s+Time)?)(?-u:\b)(?:\s*(?P<day_post>yesterday|today|tonight|tomorrow)(?-u:\b))?)",
        )
        .expect("en clock tz regex")
    });
    for cap in en_re.captures_iter(&body) {
        let Some(tz_m) = cap.name("tz") else { continue };
        let Some(src_tz) = parse_source_tz(tz_m.as_str()) else {
            continue;
        };
        let mut is_midnight_clock = false;
        let (hour, min) = if let Some(w) = cap.name("word") {
            if w.as_str().eq_ignore_ascii_case("noon") {
                (12, 0)
            } else {
                is_midnight_clock = true;
                (0, 0)
            }
        } else {
            let Some(hm) = cap.name("hour") else { continue };
            let raw_h: u32 = match hm.as_str().parse() {
                Ok(v) => v,
                Err(_) => continue,
            };
            let min_opt: Option<u32> = cap.name("min").and_then(|m| m.as_str().parse().ok());
            let ampm = cap.name("ampm").map(|m| m.as_str().to_ascii_lowercase());
            // Require either am/pm or :MM so bare numbers like "11 PST" don't false-match
            if ampm.is_none() && min_opt.is_none() {
                continue;
            }
            let minute = min_opt.unwrap_or(0);
            if minute > 59 {
                continue;
            }
            let h24 = if let Some(ap) = ampm {
                if raw_h == 0 || raw_h > 12 {
                    continue;
                }
                if ap.starts_with('p') {
                    if raw_h == 12 { 12 } else { raw_h + 12 }
                } else if raw_h == 12 {
                    is_midnight_clock = true;
                    0
                } else {
                    raw_h
                }
            } else {
                if raw_h > 23 {
                    continue;
                }
                if raw_h == 0 && minute == 0 {
                    is_midnight_clock = true;
                }
                raw_h
            };
            (h24, minute)
        };

        let expr_m = cap.name("expr").unwrap_or_else(|| cap.get(0).unwrap());
        let pre_ctx = slice_before_chars(&body, expr_m.start(), 140);
        let pre_near = slice_before_chars(&body, expr_m.start(), 40);
        let post_ctx = slice_after_chars(&body, expr_m.end(), 24);
        let (pub_date, _) = src_tz.date_at(published_at);

        // Prefer explicit calendar date ("Dec 30") near the clock match (pre before post)
        // over distant relative words ("Today's reset is done...")
        let explicit_day = cap
            .name("day_post")
            .or_else(|| cap.name("day_pre"))
            .map(|m| m.as_str());
        let explicit_date = if explicit_day.is_none() {
            detect_explicit_date_around(pre_near, post_ctx, pub_date)
        } else {
            None
        };
        let rel_day = if explicit_date.is_none() {
            detect_relative_day_offset(explicit_day, pre_ctx)
        } else {
            None
        };
        let day_offset = rel_day.map(|(off, _)| off);
        // "midnight PST tonight" / "Today ... by midnight/00:00 PST" means end of today (= tomorrow 00:00)
        // whenever today's 00:MM has already passed or "tonight" was stated.
        let extra_day_bump = if is_midnight_clock && explicit_date.is_none() && day_offset == Some(0)
        {
            let is_tonight = rel_day.map(|(_, t)| t).unwrap_or(false);
            let today_already_passed = pub_date
                .and_hms_opt(0, min, 0)
                .and_then(|n| src_tz.local_to_utc(n))
                .map(|c| c < published_at - ChronoDuration::minutes(15))
                .unwrap_or(false);
            if is_tonight || today_already_passed {
                1
            } else {
                0
            }
        } else {
            0
        };

        let matched_qual = cap
            .name("qual2")
            .or_else(|| cap.name("qual"))
            .map(|m| m.as_str().to_ascii_lowercase());
        let qual = match matched_qual.as_deref() {
            Some("by" | "before") => ResetTimeQualifier::Before,
            Some(_) => ResetTimeQualifier::At,
            None => {
                let near_pre = slice_before_chars(&body, expr_m.start(), 16)
                    .trim_end()
                    .to_ascii_lowercase();
                if near_pre.ends_with(" by")
                    || near_pre == "by"
                    || near_pre.ends_with(" before")
                    || near_pre == "before"
                {
                    ResetTimeQualifier::Before
                } else {
                    ResetTimeQualifier::At
                }
            }
        };
        if let Some(res) = finalize_local_clock(
            src_tz,
            published_at,
            (hour, min),
            explicit_date,
            day_offset,
            extra_day_bump,
            qual,
        ) {
            return Some(res);
        }
    }

    // Pattern B: Chinese timezone + clock (strict word boundaries around ASCII TZ tokens so
    // words like "reset", "tweet", "GPT", "latest" NEVER match "ET"/"PT"/"EST")
    static ZH_TZ_CLOCK_RE: OnceLock<Regex> = OnceLock::new();
    let zh_re = ZH_TZ_CLOCK_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?P<qual_pre>最晚|最迟|截至|截止)?(?:将于|将在|预计于?|于|在)?\s*(?P<day1>昨天|昨日|今天|今日|今晚|明天|明日|次日|后天)?\s*(?P<tz>太平洋标准时间|太平洋夏令时间|太平洋时间|美西时间|美西|美东标准时间|美东夏令时间|美东时间|东部时间|北京时间|东八区|日本时间|韩国时间|(?-u:\b)(?:UTC(?:[+-]\d{1,2})?|GMT(?:[+-]\d{1,2})?|PST|PDT|PT|EST|EDT|ET|JST|KST)(?-u:\b))\s*(?P<day2>昨天|昨日|今天|今日|今晚|明天|明日|次日|后天)?\s*(?:(?P<zh_m>\d{1,2})\s*月\s*(?P<zh_d>\d{1,2})\s*[日号]\s*)?(?P<period>凌晨|早上|早晨|上午|中午|下午|傍晚|晚上|晚间)?\s*(?P<hour>\d{1,2})\s*(?:(?P<half>点半)|[点时](?:[ \t]*(?P<min1>[0-5]?\d)[ \t]*(?P<min1_fen>分))?|:(?P<min2>\d{2})(?::\d{2})?)[ \t]*(?P<qual_post>前|之前)?",
        )
        .expect("zh tz clock regex")
    });
    static ZH_BARE_MIN_RE: OnceLock<Regex> = OnceLock::new();
    let zh_bare_min_re = ZH_BARE_MIN_RE.get_or_init(|| {
        Regex::new(r"^[ \t]*(?P<m>[0-5]\d)(?:(?P<q>[ \t]*(?:前|之前))|[ \t]+(?:[^0-9.\-/~～%％天次个人份倍元万亿月日号年点时小分秒条批组款项折\s]|\r?\n|$)|(?:[^A-Za-z0-9.\-/~～%％天次个人份倍元万亿月日号年点时小分秒条批组款项折\s]|\r?\n|$))")
            .expect("zh bare min regex")
    });
    for cap in zh_re.captures_iter(&body) {
        let Some(tz_m) = cap.name("tz") else { continue };
        let Some(src_tz) = parse_source_tz(tz_m.as_str()) else {
            continue;
        };
        let Some(hm) = cap.name("hour") else { continue };
        let raw_h: u32 = match hm.as_str().parse() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let full_m = cap.get(0).unwrap();
        let mut bare_min_before = false;
        let minute: u32 = if cap.name("half").is_some() {
            30
        } else if let Some(m1) = cap.name("min1") {
            if cap
                .name("min1_fen")
                .is_some_and(|mf| body[mf.end()..].starts_with('钟'))
            {
                0
            } else {
                match m1.as_str().parse() {
                    Ok(v) if v <= 59 => v,
                    _ => continue,
                }
            }
        } else if let Some(m2) = cap.name("min2") {
            match m2.as_str().parse() {
                Ok(v) if v <= 59 => v,
                _ => continue,
            }
        } else if cap.name("qual_post").is_none() {
            // Support bare Chinese minutes without "分" (e.g. "下午 4 点 30 前重置") while
            // keeping "4点100%" / "4点 50 %" / "4点 10 个" / "4点 12月28日" safe.
            let after = slice_after_chars(&body, full_m.end(), 12);
            if let Some(bcap) = zh_bare_min_re.captures(after) {
                bare_min_before = bcap.name("q").is_some();
                bcap["m"].parse().unwrap_or(0)
            } else {
                0
            }
        } else {
            0
        };
        let pre_ctx = slice_before_chars(&body, full_m.start(), 80);
        let pre_near = slice_before_chars(&body, full_m.start(), 40);
        let post_ctx = slice_after_chars(&body, full_m.end(), 24);
        let (pub_date, _) = src_tz.date_at(published_at);
        let explicit_day = cap.name("day2").or_else(|| cap.name("day1")).map(|m| m.as_str());
        let explicit_date = match (cap.name("zh_m"), cap.name("zh_d")) {
            (Some(mm), Some(dd)) => mm
                .as_str()
                .parse::<u32>()
                .ok()
                .zip(dd.as_str().parse::<u32>().ok())
                .and_then(|(m, d)| resolve_month_day_near(pub_date, m, d)),
            _ if explicit_day.is_none() => {
                detect_explicit_date_around(pre_near, post_ctx, pub_date)
            }
            _ => None,
        };
        let rel_day = if explicit_date.is_none() {
            detect_relative_day_offset(explicit_day, pre_ctx)
        } else {
            None
        };
        let day_offset = rel_day.map(|(off, _)| off);
        let is_tonight_day = rel_day.map(|(_, t)| t).unwrap_or(false);
        let period = cap.name("period").map(|m| m.as_str());
        let mut extra_day_bump = 0i64;
        let hour = match period {
            Some("下午" | "傍晚") => {
                if (1..=11).contains(&raw_h) {
                    raw_h + 12
                } else {
                    raw_h
                }
            }
            Some("晚上" | "晚间") => {
                if (1..=11).contains(&raw_h) {
                    raw_h + 12
                } else if raw_h == 12 || raw_h == 0 {
                    extra_day_bump = 1;
                    0
                } else {
                    raw_h
                }
            }
            Some("中午") => {
                if (1..=2).contains(&raw_h) {
                    raw_h + 12
                } else {
                    raw_h
                }
            }
            Some("凌晨") => {
                if raw_h == 12 { 0 } else { raw_h }
            }
            None if is_tonight_day => {
                if (1..=11).contains(&raw_h) {
                    raw_h + 12
                } else if raw_h == 12 || raw_h == 0 {
                    extra_day_bump = 1;
                    0
                } else {
                    raw_h
                }
            }
            _ => raw_h,
        };
        if hour > 23 {
            continue;
        }
        // Mirror Pattern A: "今天 0 点" / "今日 00:00" after today's midnight means end of today (= tomorrow 00:00)
        if hour == 0
            && minute == 0
            && extra_day_bump == 0
            && period != Some("凌晨")
            && explicit_date.is_none()
            && day_offset == Some(0)
        {
            let today_already_passed = pub_date
                .and_hms_opt(0, 0, 0)
                .and_then(|n| src_tz.local_to_utc(n))
                .map(|c| c < published_at - ChronoDuration::minutes(15))
                .unwrap_or(false);
            if today_already_passed {
                extra_day_bump = 1;
            }
        }
        let near_pre_zh = slice_before_chars(&body, full_m.start(), 16);
        let qual = if cap.name("qual_pre").is_some()
            || cap.name("qual_post").is_some()
            || bare_min_before
            || near_pre_zh.contains("最晚")
            || near_pre_zh.contains("最迟")
        {
            ResetTimeQualifier::Before
        } else {
            ResetTimeQualifier::At
        };
        if let Some(res) = finalize_local_clock(
            src_tz,
            published_at,
            (hour, minute),
            explicit_date,
            day_offset,
            extra_day_bump,
            qual,
        ) {
            return Some(res);
        }
    }

    // Pattern C: Relative duration ("Reset landing in 2 hours", "预计 2 小时后重置")
    // Strictly gated on reset/delivery context and absence of quota-consumption verbs in the
    // same clause so "Hit my 5-hour limit in 30 minutes, reset landing in 2 hours" skips the
    // consumption clause and extracts the real reset duration.
    static REL_RESET_CTX_RE: OnceLock<Regex> = OnceLock::new();
    static REL_CONSUME_RE: OnceLock<Regex> = OnceLock::new();
    let ctx_re = REL_RESET_CTX_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:(?-u:\b)(?:reset(?:s|ting)?|land(?:s|ing)?|roll(?:s|ing)?|live|drop(?:s|ping)?|coming|ready|back\s+to\s+100)(?-u:\b)|重置|恢复|上线|落地|到账|刷新)")
            .expect("rel reset ctx regex")
    });
    let consume_re = REL_CONSUME_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:(?-u:\b)(?:hit|burn(?:ed|t)?|used|spent|exhaust(?:ed)?|ran\s+out|rate\s*limit(?:ed)?)(?-u:\b)|用完|耗尽|限流|跑了|用爆|触发)")
            .expect("rel consume regex")
    });

    static EN_REL_RE: OnceLock<Regex> = OnceLock::new();
    let en_rel = EN_REL_RE.get_or_init(|| {
        Regex::new(r"(?i)(?-u:\b)(?P<prep>in|within)\s+(?:about\s+|around\s+|~)?(?P<num>\d{1,3}(?:\.\d+)?)\s*(?P<unit>hours?|hrs?|minutes?|mins?)(?-u:\b)")
            .expect("en rel regex")
    });
    for cap in en_rel.captures_iter(&body) {
        let m = cap.get(0).unwrap();
        let win = format!(
            "{} {}",
            slice_before_chars(&body, m.start(), 60),
            slice_after_chars(&body, m.end(), 40)
        );
        let clause = slice_clause_around(&body, m.start(), m.end());
        if ctx_re.is_match(&win) && !consume_re.is_match(clause) {
            if let Ok(num) = cap["num"].parse::<f64>() {
                let mins = if cap["unit"].to_ascii_lowercase().starts_with('h') {
                    (num * 60.0).round() as i64
                } else {
                    num.round() as i64
                };
                if (5..=72 * 60).contains(&mins) {
                    let qual = if cap["prep"].eq_ignore_ascii_case("within") {
                        ResetTimeQualifier::Before
                    } else {
                        ResetTimeQualifier::At
                    };
                    return Some(ResolvedResetTime {
                        at: published_at + ChronoDuration::minutes(mins),
                        qualifier: qual,
                    });
                }
            }
        }
    }

    static ZH_REL_RE: OnceLock<Regex> = OnceLock::new();
    let zh_rel = ZH_REL_RE.get_or_init(|| {
        Regex::new(r"(?:^|[^0-9.])(?P<expr>(?:(?:约|大约|预计)\s*)?(?P<num>\d{1,3}(?:\.\d+)?|半)\s*(?:个)?(?P<unit>小时|分钟)(?P<tail>后|之后|内|以内))")
            .expect("zh rel regex")
    });
    for cap in zh_rel.captures_iter(&body) {
        let m = cap.name("expr").unwrap_or_else(|| cap.get(0).unwrap());
        let win = format!(
            "{} {}",
            slice_before_chars(&body, m.start(), 40),
            slice_after_chars(&body, m.end(), 30)
        );
        let clause = slice_clause_around(&body, m.start(), m.end());
        if ctx_re.is_match(&win) && !consume_re.is_match(clause) {
            let num_opt = if &cap["num"] == "半" {
                Some(0.5f64)
            } else {
                cap["num"].parse::<f64>().ok()
            };
            if let Some(num) = num_opt {
                let mins = if &cap["unit"] == "小时" {
                    (num * 60.0).round() as i64
                } else {
                    num.round() as i64
                };
                if (5..=72 * 60).contains(&mins) {
                    let qual = if cap["tail"].contains('内') {
                        ResetTimeQualifier::Before
                    } else {
                        ResetTimeQualifier::At
                    };
                    return Some(ResolvedResetTime {
                        at: published_at + ChronoDuration::minutes(mins),
                        qualifier: qual,
                    });
                }
            }
        }
    }

    None
}

/// Resolve the scheduled/actual reset timestamp for an event using structured upstream metadata
/// first (`resolved_at` on completed events, then `target_at`), then deterministic timezone-aware
/// parsing of full summary before fragment title, and finally LLM-extracted `extra["reset_at"]`.
pub fn resolve_event_reset_time(event: &ResetEvent) -> Option<ResolvedResetTime> {
    let is_completed = event.event_kind.eq_ignore_ascii_case("completed")
        || extra_str(event, "status")
            .map(|s| s.eq_ignore_ascii_case("completed"))
            .unwrap_or(false);

    // Order fullest context first (summary -> summary_en -> title -> title_en) with `（备注：...）`
    // stripped per field so fragment titles ("Lands by 4pm PST.") never lose "Tomorrow..." context
    // from summary, and publicNote in summary never truncates title_en/summary_en.
    let mut fields: Vec<&str> = Vec::with_capacity(4);
    for cand in [
        Some(event.summary.as_str()),
        extra_str(event, "summary_en"),
        Some(event.title.as_str()),
        extra_str(event, "title_en"),
    ]
    .into_iter()
    .flatten()
    {
        let clean = strip_public_note(cand);
        if !clean.is_empty() && !fields.contains(&clean) {
            fields.push(clean);
        }
    }
    let combined = fields.join(" ");

    // 1. Upstream structured resolved_at on completed events (actual completion beats old target_at)
    if is_completed {
        if let Some(rdt) = parse_iso_utc(extra_str(event, "resolved_at")) {
            return Some(ResolvedResetTime {
                at: rdt,
                qualifier: ResetTimeQualifier::Completed,
            });
        }
    }

    // 2. Upstream structured target_at (Reset Beacon / AIHOT 2.0 resets tracker)
    if let Some(tdt) = parse_iso_utc(extra_str(event, "target_at")) {
        let qual = match extra_str(event, "reset_qualifier") {
            Some(q) if q.eq_ignore_ascii_case("before") => ResetTimeQualifier::Before,
            Some(q) if q.eq_ignore_ascii_case("at") => ResetTimeQualifier::At,
            _ => infer_before_qualifier(&combined),
        };
        return Some(ResolvedResetTime {
            at: tdt,
            qualifier: qual,
        });
    }

    // Completed events without resolved_at/target_at should NOT roll past clock mentions into tomorrow
    if is_completed {
        return None;
    }

    // 3. Deterministic timezone-aware extraction (summary first for full relative-day context)
    for field in &fields {
        if let Some(parsed) = extract_reset_time_from_text(field, event.published_at) {
            return Some(parsed);
        }
    }

    // 4. LLM-extracted reset_at fallback (sanity-bounded around published_at)
    if let Some(rdt) = parse_iso_utc(extra_str(event, "reset_at")) {
        if rdt >= event.published_at - ChronoDuration::hours(6)
            && rdt <= event.published_at + ChronoDuration::days(14)
        {
            let qual = match extra_str(event, "reset_qualifier") {
                Some(q) if q.eq_ignore_ascii_case("before") => ResetTimeQualifier::Before,
                Some(q) if q.eq_ignore_ascii_case("at") => ResetTimeQualifier::At,
                _ => infer_before_qualifier(&combined),
            };
            return Some(ResolvedResetTime {
                at: rdt,
                qualifier: qual,
            });
        }
    }

    None
}

pub fn format_reset_time_display_tz(resolved: ResolvedResetTime, tz: Tz, tz_name: &str) -> String {
    let local = resolved.at.with_timezone(&tz);
    let label = if tz_name == "Asia/Shanghai" {
        "北京时间"
    } else {
        tz_name
    };
    let suffix = match resolved.qualifier {
        ResetTimeQualifier::Before => " 前",
        ResetTimeQualifier::At | ResetTimeQualifier::Completed => "",
    };
    format!("{}{suffix} ({label})", local.format("%Y-%m-%d %H:%M"))
}

pub fn format_reset_time_display(resolved: ResolvedResetTime, tz_name: &str) -> String {
    format_reset_time_display_tz(resolved, get_zone(tz_name), tz_name)
}

fn event_kind_emoji(kind: &str) -> &'static str {
    match kind {
        "completed" | "regular" | "special_global" => "✅",
        "in_progress" | "started" | "rolling_out" => "⚡",
        "credit_granted" | "banked" => "🎁",
        "cancelled" => "🚫",
        "policy_change" => "📌",
        _ => "🔔",
    }
}

fn norm_for_overlap(s: &str) -> String {
    s.trim()
        .trim_end_matches(|c: char| {
            matches!(c, '.' | '!' | '?' | '。' | '！' | '？' | '…' | ',' | '，')
                || c.is_whitespace()
        })
        .to_lowercase()
}

fn text_subsumes(longer: &str, shorter: &str) -> bool {
    let a = norm_for_overlap(longer);
    let b = norm_for_overlap(shorter);
    if b.is_empty() {
        return true;
    }
    if a.is_empty() {
        return false;
    }
    a == b || (b.chars().count() >= 6 && a.contains(&b))
}

fn push_bilingual_field(
    lines: &mut Vec<String>,
    label: &str,
    raw: &str,
    zh_opt: Option<&str>,
    en_opt: Option<&str>,
    max_primary: usize,
    max_orig: usize,
) {
    if raw.is_empty() {
        return;
    }
    if let Some(zh) = zh_opt.filter(|s| !s.is_empty() && *s != raw) {
        lines.push(format!("• {label}：{}", truncate_chars(zh, max_primary)));
        lines.push(format!("  原文：{}", truncate_chars(raw, max_orig)));
    } else if let Some(en) = en_opt.filter(|s| !s.is_empty() && *s != raw) {
        lines.push(format!("• {label}：{}", truncate_chars(raw, max_primary)));
        lines.push(format!("  原文：{}", truncate_chars(en, max_orig)));
    } else {
        lines.push(format!("• {label}：{}", truncate_chars(raw, max_primary)));
    }
}

pub fn format_event_message(event: &ResetEvent, tz_name: &str, url_mode: &str) -> String {
    let prod_label = event.product.label();
    let tier_label = event.tier.label_zh();
    let kind_label = event_kind_label(&event.event_kind);
    let emoji = event_kind_emoji(&event.event_kind);

    let mut head: Vec<String> = Vec::with_capacity(4);
    head.push(format!("{emoji}【{prod_label} 额度重置 · {tier_label}】"));

    let status_line = if !event.scope.is_empty() {
        format!("• 状态：{kind_label}（{}）", event.scope)
    } else {
        format!("• 状态：{kind_label}")
    };
    head.push(status_line);

    if let Some(reset_time) = resolve_event_reset_time(event) {
        head.push(format!(
            "• 重置时间：{}",
            format_reset_time_display(reset_time, tz_name)
        ));
    }

    let pub_prefix = if event.published_is_fallback {
        "收录时间"
    } else {
        "发布时间"
    };
    head.push(format!(
        "• {pub_prefix}：{}",
        format_local_time(event.published_at, tz_name)
    ));

    let title = clean_event_body_text(&event.title, url_mode);
    let summary = clean_event_body_text(&event.summary, url_mode);
    let title_zh = extra_str(event, "title_zh").map(|s| clean_event_body_text(s, url_mode));
    let title_en = extra_str(event, "title_en").map(|s| clean_event_body_text(s, url_mode));
    let summary_zh = extra_str(event, "summary_zh").map(|s| clean_event_body_text(s, url_mode));
    let summary_en = extra_str(event, "summary_en").map(|s| clean_event_body_text(s, url_mode));

    // Avoid repeating the exact same sentence across title and summary (very common in Reset Beacon
    // where summaryFull starts with operativeSentence, and AIHOT where fullText starts with text).
    let summary_covers_title = !summary.is_empty()
        && (text_subsumes(&summary, &title)
            || match (title_zh.as_deref(), summary_zh.as_deref()) {
                (Some(tz), Some(sz)) => text_subsumes(sz, tz),
                _ => false,
            })
        && (summary_zh.is_some()
            || summary_en.is_some()
            || !needs_zh_translation(&summary)
            || title_zh.is_none());
    let title_covers_summary = !summary_covers_title
        && !title.is_empty()
        && (summary.is_empty()
            || text_subsumes(&title, &summary)
            || match (title_zh.as_deref(), summary_zh.as_deref()) {
                (Some(tz), Some(sz)) => text_subsumes(tz, sz),
                _ => false,
            });

    let mut tail: Vec<String> = Vec::with_capacity(2);
    let mut source_text = event.source_label.clone();
    if !event.author.is_empty() && !source_text.contains(&event.author) {
        source_text.push_str(&format!(" ({})", event.author));
    }
    if !event.attribution.is_empty()
        && !source_text
            .to_lowercase()
            .contains(&event.attribution.to_lowercase())
    {
        source_text.push_str(&format!(" · via {}", event.attribution));
    }
    tail.push(format!("• 来源：{source_text}"));

    if url_mode == "raw" {
        if let Some(post_url) = event_original_post_url(event) {
            tail.push(format!("• 原帖：{post_url}"));
        }
    } else {
        let mut refs: Vec<String> = Vec::new();
        if let Some(tid) = event.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            refs.push(format!("X 推文 ID {tid}"));
        }
        if event.attribution == "AIHOT" {
            refs.push("可在 AIHOT 站内检索标题查看原文".to_string());
        }
        if !refs.is_empty() {
            tail.push(format!("• 参考：{}", refs.join("；")));
        }
    }

    let build_with_cap = |primary_cap: usize, extra_cap: usize| -> String {
        let mut body_lines: Vec<String> = Vec::with_capacity(4);
        if summary_covers_title {
            push_bilingual_field(
                &mut body_lines,
                "内容",
                &summary,
                summary_zh.as_deref(),
                summary_en.as_deref(),
                primary_cap,
                primary_cap,
            );
        } else {
            push_bilingual_field(
                &mut body_lines,
                "内容",
                &title,
                title_zh.as_deref(),
                title_en.as_deref(),
                180,
                180,
            );
            if !title_covers_summary && !summary.is_empty() && extra_cap > 0 {
                push_bilingual_field(
                    &mut body_lines,
                    "补充",
                    &summary,
                    summary_zh.as_deref(),
                    summary_en.as_deref(),
                    extra_cap,
                    extra_cap,
                );
            }
        }

        let mut sections: Vec<String> = Vec::with_capacity(3);
        sections.push(head.join("\n"));
        if !body_lines.is_empty() {
            sections.push(body_lines.join("\n"));
        }
        sections.push(tail.join("\n"));
        sections.join("\n\n")
    };

    // Preserve 来源 & 原帖 tail intact by trimming content/supplement caps before hard truncation.
    let mut last = build_with_cap(360, 320);
    if last.chars().count() <= MAX_QQ_TEXT_LEN {
        return last;
    }
    for (p_cap, e_cap) in [(260, 200), (180, 120), (140, 60), (100, 0)] {
        let candidate = build_with_cap(p_cap, e_cap);
        if candidate.chars().count() <= MAX_QQ_TEXT_LEN {
            return candidate;
        }
        last = candidate;
    }
    truncate_qq(&last, MAX_QQ_TEXT_LEN)
}

pub fn format_latest_digest(events: &[ResetEvent], tz_name: &str, url_mode: &str) -> String {
    if events.is_empty() {
        return "暂无已记录的 Codex / Antigravity 重置消息。".to_string();
    }
    let tz = get_zone(tz_name);
    let tz_label = if tz_name == "Asia/Shanghai" {
        "北京时间"
    } else {
        tz_name
    };
    let mut blocks: Vec<String> = Vec::with_capacity(events.len() + 1);
    blocks.push(format!("📋 最近 {} 条重置记录（{tz_label}）", events.len()));
    for ev in events {
        let prod = ev.product.label();
        let tier = ev.tier.label_zh();
        let kind = event_kind_label(&ev.event_kind);
        let emoji = event_kind_emoji(&ev.event_kind);
        let pub_lbl = if ev.published_is_fallback { "收录" } else { "发布" };
        let pub_str = ev.published_at.with_timezone(&tz).format("%Y-%m-%d %H:%M");
        let time_line = match resolve_event_reset_time(ev) {
            Some(r) => {
                let r_local = r.at.with_timezone(&tz).format("%Y-%m-%d %H:%M");
                let suffix = match r.qualifier {
                    ResetTimeQualifier::Before => " 前",
                    ResetTimeQualifier::At | ResetTimeQualifier::Completed => "",
                };
                format!("重置：{r_local}{suffix} | {pub_lbl}：{pub_str}")
            }
            None => format!("{pub_lbl}：{pub_str}"),
        };
        let title_raw = clean_event_body_text(&ev.title, url_mode);
        let title_zh = extra_str(ev, "title_zh").map(|s| clean_event_body_text(s, url_mode));
        let title_display = match title_zh {
            Some(ref zh) if !zh.is_empty() && zh != &title_raw => {
                format!(
                    "{} ({})",
                    truncate_chars(zh, 60),
                    truncate_chars(&title_raw, 60)
                )
            }
            _ => truncate_chars(&title_raw, 90),
        };
        let mut item = format!(
            "• {emoji} [{prod}·{tier}·{kind}] {title_display}\n  {time_line} · {}",
            ev.source_label
        );
        if url_mode == "raw" {
            if let Some(link) = event_original_post_url(ev) {
                item.push_str(&format!("\n  {link}"));
            }
        } else if let Some(tid) = ev.tweet_id.as_deref().filter(|s| !s.is_empty()) {
            item.push_str(&format!(" (推文 {tid})"));
        }
        blocks.push(item);
    }
    truncate_qq(&blocks.join("\n\n"), MAX_QQ_TEXT_LEN)
}

/// Convert Markdown-flavored LLM output into clean, phone-readable plain text for QQ `msg_type=0`.
/// Preserves technical commands/code clearly without raw `###`, `**`, `` ` ``, or triple-backtick fences.
pub fn render_qq_plain_text(text: &str) -> String {
    static HEADING_RE: OnceLock<Regex> = OnceLock::new();
    static BOLD_STAR_RE: OnceLock<Regex> = OnceLock::new();
    static BOLD_UNDER_RE: OnceLock<Regex> = OnceLock::new();
    static INLINE_CODE_RE: OnceLock<Regex> = OnceLock::new();
    static MD_LINK_RE: OnceLock<Regex> = OnceLock::new();
    static LIST_RE: OnceLock<Regex> = OnceLock::new();
    static HR_RE: OnceLock<Regex> = OnceLock::new();
    static MULTI_NL_RE: OnceLock<Regex> = OnceLock::new();

    let heading_re =
        HEADING_RE.get_or_init(|| Regex::new(r"^\s*#{1,6}\s+(.+?)\s*#*$").expect("regex"));
    let bold_star_re =
        BOLD_STAR_RE.get_or_init(|| Regex::new(r"\*\*([^*\n]+?)\*\*").expect("regex"));
    let bold_under_re = BOLD_UNDER_RE.get_or_init(|| {
        Regex::new(r"(^|[\s，。！？；：(\[（【])__((?:[^_\n]|_[^_\n])+?)__").expect("regex")
    });
    let inline_code_re = INLINE_CODE_RE.get_or_init(|| Regex::new(r"`([^`\n]+?)`").expect("regex"));
    let md_link_re = MD_LINK_RE
        .get_or_init(|| Regex::new(r"\[([^\]\n]+?)\]\((https?://[^)\s]+)\)").expect("regex"));
    let list_re = LIST_RE.get_or_init(|| Regex::new(r"^(\s*)[-*]\s+").expect("regex"));
    let hr_re = HR_RE.get_or_init(|| Regex::new(r"^\s*[-*_]{3,}\s*$").expect("regex"));
    let multi_nl_re = MULTI_NL_RE.get_or_init(|| Regex::new(r"\n{3,}").expect("regex"));

    let normalized: std::borrow::Cow<'_, str> = if text.contains("\r\n") {
        std::borrow::Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let mut out_lines: Vec<String> = Vec::new();
    let mut in_fence = false;

    for raw_line in normalized.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_fence {
                in_fence = true;
                let lang = rest.trim();
                if !lang.is_empty() && lang.len() <= 20 {
                    out_lines.push(format!("〔{lang}〕"));
                }
            } else {
                in_fence = false;
            }
            continue;
        }
        if in_fence {
            if raw_line.trim().is_empty() {
                out_lines.push(String::new());
            } else {
                out_lines.push(format!("  {raw_line}"));
            }
            continue;
        }

        if (trimmed.len() >= 3
            && (trimmed.starts_with('-') || trimmed.starts_with('*') || trimmed.starts_with('_')))
            && hr_re.is_match(raw_line)
        {
            out_lines.push("────────".to_string());
            continue;
        }

        let mut line: std::borrow::Cow<'_, str> = if trimmed.starts_with('#') {
            if let Some(caps) = heading_re.captures(raw_line) {
                std::borrow::Cow::Owned(format!("【{}】", caps[1].trim()))
            } else {
                std::borrow::Cow::Borrowed(raw_line)
            }
        } else if trimmed.starts_with('-') || trimmed.starts_with('*') {
            list_re.replace(raw_line, "$1• ")
        } else {
            std::borrow::Cow::Borrowed(raw_line)
        };

        // Guard each regex with a cheap byte check so plain lines allocate zero times
        if line.contains("](") {
            if let std::borrow::Cow::Owned(next) = md_link_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains("**") {
            if let std::borrow::Cow::Owned(next) = bold_star_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains("__") {
            if let std::borrow::Cow::Owned(next) = bold_under_re.replace_all(&line, "$1$2") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        if line.contains('`') {
            if let std::borrow::Cow::Owned(next) = inline_code_re.replace_all(&line, "$1") {
                line = std::borrow::Cow::Owned(next);
            }
        }
        out_lines.push(line.trim_end().to_string());
    }

    multi_nl_re
        .replace_all(&out_lines.join("\n"), "\n\n")
        .trim()
        .to_string()
}
