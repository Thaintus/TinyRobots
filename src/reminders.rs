use std::sync::OnceLock;

use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc, Weekday};
use regex::Regex;

use crate::formatter::get_zone;
use crate::models::{collapse_whitespace, truncate_chars};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReminder {
    pub fire_at: DateTime<Utc>,
    pub repeat_rule: String,
    pub notify_time: String,
    pub content: String,
}

fn chinese_digit(ch: char) -> Option<u32> {
    match ch {
        '零' | '〇' => Some(0),
        '一' | '壹' => Some(1),
        '二' | '两' | '俩' | '贰' => Some(2),
        '三' | '叁' => Some(3),
        '四' | '肆' => Some(4),
        '五' | '伍' => Some(5),
        '六' | '陆' => Some(6),
        '七' | '柒' => Some(7),
        '八' | '捌' => Some(8),
        '九' | '玖' => Some(9),
        _ => None,
    }
}

fn chinese_num_to_u32(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    if let Some((left, right)) = s.split_once('十') {
        let tens = if left.is_empty() {
            1
        } else {
            let mut it = left.chars();
            let d = chinese_digit(it.next()?)?;
            if it.next().is_some() {
                return None;
            }
            d
        };
        let ones = if right.is_empty() {
            0
        } else {
            let mut it = right.chars();
            let d = chinese_digit(it.next()?)?;
            if it.next().is_some() {
                return None;
            }
            d
        };
        return Some(tens * 10 + ones);
    }
    // Single digit or digit sequence like "零五" -> 5
    let mut val = 0u32;
    let mut count = 0usize;
    for ch in s.chars() {
        let d = chinese_digit(ch)?;
        val = val * 10 + d;
        count += 1;
        if count > 2 {
            return None;
        }
    }
    if count > 0 { Some(val) } else { None }
}

fn weekday_from_zh(ch: &str) -> Option<u32> {
    match ch.trim() {
        "一" | "1" => Some(1),
        "二" | "2" => Some(2),
        "三" | "3" => Some(3),
        "四" | "4" => Some(4),
        "五" | "5" => Some(5),
        "六" | "6" => Some(6),
        "日" | "天" | "7" => Some(7),
        _ => None,
    }
}

pub fn normalize_repeat_rule(raw: &str) -> String {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() || s == "once" || s == "none" {
        return String::new();
    }
    if s == "daily" || s == "每天" {
        return "daily".to_string();
    }
    if s == "weekdays" || s == "工作日" {
        return "weekdays".to_string();
    }
    if let Some(rest) = s.strip_prefix("weekly:") {
        if let Ok(d) = rest.trim().parse::<u32>() {
            if (1..=7).contains(&d) {
                return format!("weekly:{d}");
            }
        }
    }
    String::new()
}

pub fn format_repeat_label(repeat_rule: &str, notify_time: &str) -> String {
    let t = if notify_time.is_empty() {
        String::new()
    } else {
        format!(" {notify_time}")
    };
    match repeat_rule.trim() {
        "" => "单次".to_string(),
        "daily" => format!("每天{t}"),
        "weekdays" => format!("工作日{t}"),
        other => {
            if let Some(d) = other.strip_prefix("weekly:") {
                let lbl = match d {
                    "1" => "周一",
                    "2" => "周二",
                    "3" => "周三",
                    "4" => "周四",
                    "5" => "周五",
                    "6" => "周六",
                    "7" => "周日",
                    _ => "每周",
                };
                format!("每{lbl}{t}")
            } else {
                "单次".to_string()
            }
        }
    }
}

pub fn format_reminder_push(content: &str, repeat_rule: &str) -> String {
    let clean = content.trim();
    if repeat_rule.is_empty() {
        format!("⏰ 到点啦！提醒你：{clean}")
    } else {
        format!("⏰ 定时提醒到点啦：{clean}")
    }
}

fn local_date_time_to_utc(
    date: NaiveDate,
    hour: u32,
    min: u32,
    tz: chrono_tz::Tz,
) -> Option<DateTime<Utc>> {
    let time = NaiveTime::from_hms_opt(hour, min, 0)?;
    let naive = date.and_time(time);
    tz.from_local_datetime(&naive)
        .earliest()
        .or_else(|| tz.from_local_datetime(&naive).latest())
        .map(|dt| dt.with_timezone(&Utc))
}

fn parse_hhmm(raw: &str) -> Option<(u32, u32)> {
    let (h_s, m_s) = raw.trim().split_once(':')?;
    let h: u32 = h_s.parse().ok()?;
    let m: u32 = m_s.parse().ok()?;
    if h <= 23 && m <= 59 {
        Some((h, m))
    } else {
        None
    }
}

/// Compute the next UTC firing timestamp for a recurring reminder strictly after `after_utc`.
pub fn compute_next_fire_at(
    repeat_rule: &str,
    notify_time: &str,
    after_utc: DateTime<Utc>,
    tz_name: &str,
) -> Option<DateTime<Utc>> {
    let rule = normalize_repeat_rule(repeat_rule);
    if rule.is_empty() {
        return None;
    }
    let (h, m) = parse_hhmm(notify_time)?;
    let tz = get_zone(tz_name);
    let local_after = after_utc.with_timezone(&tz);
    let base_date = local_after.date_naive();

    for offset in 0..=14 {
        let cand_date = base_date + Duration::days(offset);
        let wd_num = cand_date.weekday().num_days_from_monday() + 1; // 1=Mon..7=Sun
        let day_ok = match rule.as_str() {
            "daily" => true,
            "weekdays" => matches!(
                cand_date.weekday(),
                Weekday::Mon | Weekday::Tue | Weekday::Wed | Weekday::Thu | Weekday::Fri
            ),
            other => other
                .strip_prefix("weekly:")
                .and_then(|s| s.parse::<u32>().ok())
                .map(|target| target == wd_num)
                .unwrap_or(false),
        };
        if !day_ok {
            continue;
        }
        if let Some(cand_utc) = local_date_time_to_utc(cand_date, h, m, tz) {
            if cand_utc > after_utc + Duration::seconds(5) {
                return Some(cand_utc);
            }
        }
    }
    None
}

fn clean_reminder_content(raw: &str) -> String {
    static LEAD_RE: OnceLock<Regex> = OnceLock::new();
    let re = LEAD_RE.get_or_init(|| {
        Regex::new(r"^(?:提醒我|叫我|喊我|通知我|记得|别忘了|帮我记一下|定时提醒)\s*").unwrap()
    });
    let step1 = re.replace(raw.trim(), "");
    truncate_chars(&collapse_whitespace(step1.trim()), 160)
}

/// Adjust Chinese time period to 24-hour clock; returns `(hour, extra_day_rollover)`.
/// Handles midnight wrap (`今晚12点` / `今晚0点` / `明晚12点` -> `00:00` +1 day).
fn adjust_period_hour(period: &str, mut hour: u32) -> Option<(u32, i64)> {
    if hour > 23 {
        return None;
    }
    let mut extra_days = 0i64;
    match period {
        "晚上" | "今晚" | "明晚" | "后晚" if hour == 12 || hour == 0 => {
            hour = 0;
            extra_days = 1;
        }
        "下午" | "傍晚" | "晚上" | "今晚" | "明晚" | "后晚" if (1..=11).contains(&hour) => {
            hour += 12;
        }
        "中午" if (1..=5).contains(&hour) => {
            hour += 12;
        }
        "凌晨" if hour == 12 => {
            hour = 0;
        }
        _ => {}
    }
    Some((hour, extra_days))
}

fn parse_time_part(period: &str, h_raw: &str, m_raw: &str, half: bool) -> Option<(u32, u32, i64)> {
    let h0 = chinese_num_to_u32(h_raw)?;
    let (hour, extra_days) = adjust_period_hour(period, h0)?;
    let min = if half {
        30
    } else if !m_raw.is_empty() {
        chinese_num_to_u32(m_raw)?
    } else {
        0
    };
    if min <= 59 {
        Some((hour, min, extra_days))
    } else {
        None
    }
}

/// Parse natural Chinese / shorthand reminder expressions into a concrete UTC schedule.
/// Examples:
/// - `20分钟后 拿快递` / `半小时后 喝水` / `1个半小时后 开会`
/// - `每天 08:30 吃维生素` / `工作日 09:00 打卡` / `每周五 17:00 写周报`
/// - `明早8点半 打卡` / `今晚21:00 健身` / `2026-12-28 10:00 体检` / `18:30 买菜`
pub fn parse_reminder_spec(
    input: &str,
    tz_name: &str,
    now_utc: DateTime<Utc>,
) -> Result<ParsedReminder, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("请告诉我提醒时间和内容，例如：/remind 20分钟后 拿快递 或 /remind 每周五 17:00 写周报".to_string());
    }
    let tz = get_zone(tz_name);
    let local_now = now_utc.with_timezone(&tz);

    // 1. Recurring: 每天 / 工作日 / 每周X + time + content
    // Require `分` or trailing whitespace after Chinese-numeral minutes so "8点一起吃火锅" doesn't steal "一" as minute=1
    static RECUR_RE: OnceLock<Regex> = OnceLock::new();
    let recur_re = RECUR_RE.get_or_init(|| {
        Regex::new(
            r"^(每天|每日|工作日|每(?:周|星期)([一二三四五六日天1-7]))\s*(早上|上午|中午|下午|傍晚|晚上|凌晨)?\s*(\d{1,2}|[零〇一二两三四五六七八九十]+)(?:[:：](\d{1,2})\s+|[点时](?:(半)\s*|[钟整]\s*|(\d{1,2})分?\s*|([零〇一二两三四五六七八九十]+)(?:分\s*|\s+)|\s*))(.+)$",
        )
        .unwrap()
    });
    if let Some(c) = recur_re.captures(text) {
        let rule_raw = &c[1];
        let period = c.get(3).map(|m| m.as_str()).unwrap_or("");
        let h_raw = &c[4];
        let colon_m = c.get(5).map(|m| m.as_str()).unwrap_or("");
        let half = c.get(6).is_some();
        let dig_m = c.get(7).map(|m| m.as_str()).unwrap_or("");
        let zh_m = c.get(8).map(|m| m.as_str()).unwrap_or("");
        let m_raw = if !colon_m.is_empty() {
            colon_m
        } else if !dig_m.is_empty() {
            dig_m
        } else {
            zh_m
        };
        let (h, m, roll) =
            parse_time_part(period, h_raw, m_raw, half).ok_or_else(|| "时间格式无效".to_string())?;
        let rule = if rule_raw == "每天" || rule_raw == "每日" {
            "daily".to_string()
        } else if rule_raw == "工作日" {
            "weekdays".to_string()
        } else {
            let mut wd = c
                .get(2)
                .and_then(|m| weekday_from_zh(m.as_str()))
                .ok_or_else(|| "星期格式无效".to_string())?;
            if roll > 0 {
                wd = (wd % 7) + 1;
            }
            format!("weekly:{wd}")
        };
        let hhmm = format!("{h:02}:{m:02}");
        let content = clean_reminder_content(&c[9]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        let fire_at = compute_next_fire_at(&rule, &hhmm, now_utc, tz_name)
            .ok_or_else(|| "无法计算下一次提醒时间".to_string())?;
        return Ok(ParsedReminder {
            fire_at,
            repeat_rule: rule,
            notify_time: hhmm,
            content,
        });
    }

    // 2. Relative: compound (1天2小时 / 1小时30分钟 / 2小时半) -> 半小时后 -> N个半小时后 -> N单位后
    static COMPOUND_DH_RE: OnceLock<Regex> = OnceLock::new();
    let compound_dh_re = COMPOUND_DH_RE.get_or_init(|| {
        Regex::new(r"^(\d{1,3}|[一二两三四五六七八九十]+)\s*天\s*(\d{1,2}|[一二两三四五六七八九十]+)\s*(?:个)?小时(?:以?后|之后)?[\s,，]*(.+)$")
            .unwrap()
    });
    if let Some(c) = compound_dh_re.captures(text) {
        let days = chinese_num_to_u32(&c[1]).ok_or_else(|| "天数格式无效".to_string())? as i64;
        let hrs = chinese_num_to_u32(&c[2]).ok_or_else(|| "小时数格式无效".to_string())? as i64;
        let content = clean_reminder_content(&c[3]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        let total_hrs = (days.clamp(0, 365) * 24 + hrs.clamp(0, 720)).max(1);
        return Ok(ParsedReminder {
            fire_at: now_utc + Duration::hours(total_hrs),
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    static COMPOUND_HM_RE: OnceLock<Regex> = OnceLock::new();
    let compound_hm_re = COMPOUND_HM_RE.get_or_init(|| {
        Regex::new(r"^(\d{1,3}|[一二两三四五六七八九十]+)\s*(?:个)?小时\s*(?:(半)|(\d{1,2}|[零〇一二两三四五六七八九十]+)\s*分钟?)(?:以?后|之后)?[\s,，]*(.+)$")
            .unwrap()
    });
    if let Some(c) = compound_hm_re.captures(text) {
        let hrs = chinese_num_to_u32(&c[1]).ok_or_else(|| "小时数格式无效".to_string())? as i64;
        let mins = if c.get(2).is_some() {
            30
        } else {
            chinese_num_to_u32(&c[3]).ok_or_else(|| "分钟数格式无效".to_string())? as i64
        };
        let content = clean_reminder_content(&c[4]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        let total_mins = (hrs.clamp(0, 24 * 30) * 60 + mins.clamp(0, 59)).max(1);
        return Ok(ParsedReminder {
            fire_at: now_utc + Duration::minutes(total_mins),
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    static HALF_HOUR_RE: OnceLock<Regex> = OnceLock::new();
    let half_hr_re = HALF_HOUR_RE
        .get_or_init(|| Regex::new(r"^半(?:个)?小时(?:以?后|之后)?[\s,，]*(.+)$").unwrap());
    if let Some(c) = half_hr_re.captures(text) {
        let content = clean_reminder_content(&c[1]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        return Ok(ParsedReminder {
            fire_at: now_utc + Duration::minutes(30),
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    static N_HALF_HOUR_RE: OnceLock<Regex> = OnceLock::new();
    let n_half_re = N_HALF_HOUR_RE.get_or_init(|| {
        Regex::new(r"^(\d{1,2}|[一二两三四五六七八九十]+)个半小时(?:以?后|之后)?[\s,，]*(.+)$")
            .unwrap()
    });
    if let Some(c) = n_half_re.captures(text) {
        let hrs = chinese_num_to_u32(&c[1]).ok_or_else(|| "小时数格式无效".to_string())?;
        let content = clean_reminder_content(&c[2]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        let mins = (hrs as i64).clamp(0, 168) * 60 + 30;
        return Ok(ParsedReminder {
            fire_at: now_utc + Duration::minutes(mins),
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    static REL_RE: OnceLock<Regex> = OnceLock::new();
    let rel_re = REL_RE.get_or_init(|| {
        Regex::new(
            r"^(\d{1,4}|[一二两三四五六七八九十]+)\s*(秒钟?|分钟?|小时|个小时|天)(?:(?:以?后|之后)[\s,，]*|[\s,，]+)(.+)$",
        )
        .unwrap()
    });
    if let Some(c) = rel_re.captures(text) {
        let qty = chinese_num_to_u32(&c[1]).ok_or_else(|| "时间数量无效".to_string())? as i64;
        if qty <= 0 {
            return Err("提醒时间必须大于 0".to_string());
        }
        let unit = &c[2];
        let delta = if unit.starts_with('秒') {
            Duration::seconds(qty.clamp(10, 86400))
        } else if unit.starts_with('分') {
            Duration::minutes(qty.clamp(1, 60 * 24 * 30))
        } else if unit.contains("小时") {
            Duration::hours(qty.clamp(1, 24 * 30))
        } else {
            Duration::days(qty.clamp(1, 365))
        };
        let content = clean_reminder_content(&c[3]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        return Ok(ParsedReminder {
            fire_at: now_utc + delta,
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    // 3. Explicit YYYY-MM-DD HH:MM content
    static ABS_DATE_RE: OnceLock<Regex> = OnceLock::new();
    let abs_re = ABS_DATE_RE
        .get_or_init(|| Regex::new(r"^(\d{4}-\d{2}-\d{2})\s+(\d{1,2})[:：](\d{2})\s+(.+)$").unwrap());
    if let Some(c) = abs_re.captures(text) {
        let date = NaiveDate::parse_from_str(&c[1], "%Y-%m-%d")
            .map_err(|_| "日期格式应为 YYYY-MM-DD".to_string())?;
        let h: u32 = c[2].parse().map_err(|_| "小时格式无效".to_string())?;
        let m: u32 = c[3].parse().map_err(|_| "分钟格式无效".to_string())?;
        let fire_at = local_date_time_to_utc(date, h, m, tz)
            .ok_or_else(|| "时间格式无效（00:00–23:59）".to_string())?;
        if fire_at <= now_utc {
            return Err("指定的时间已经过去了哦，请设置一个未来的时间".to_string());
        }
        let content = clean_reminder_content(&c[4]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        return Ok(ParsedReminder {
            fire_at,
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    // 3b. One-shot weekday: 下周一 / 本周三 / 周五 + time + content
    static WEEKDAY_ONCE_RE: OnceLock<Regex> = OnceLock::new();
    let wd_re = WEEKDAY_ONCE_RE.get_or_init(|| {
        Regex::new(
            r"^(下|本|这)?(?:周|星期)([一二三四五六日天1-7])\s*(早上|上午|中午|下午|傍晚|晚上|凌晨)?\s*(\d{1,2}|[零〇一二两三四五六七八九十]+)(?:[:：](\d{1,2})\s+|[点时](?:(半)\s*|[钟整]\s*|(\d{1,2})分?\s*|([零〇一二两三四五六七八九十]+)(?:分\s*|\s+)|\s*))(.+)$",
        )
        .unwrap()
    });
    if let Some(c) = wd_re.captures(text) {
        let qual = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let target_wd = weekday_from_zh(&c[2]).ok_or_else(|| "星期格式无效".to_string())? as i64;
        let period = c.get(3).map(|m| m.as_str()).unwrap_or("");
        let colon_m = c.get(5).map(|m| m.as_str()).unwrap_or("");
        let half = c.get(6).is_some();
        let dig_m = c.get(7).map(|m| m.as_str()).unwrap_or("");
        let zh_m = c.get(8).map(|m| m.as_str()).unwrap_or("");
        let m_raw = if !colon_m.is_empty() {
            colon_m
        } else if !dig_m.is_empty() {
            dig_m
        } else {
            zh_m
        };
        let (h, m, extra_days) =
            parse_time_part(period, &c[4], m_raw, half).ok_or_else(|| "时间格式无效".to_string())?;
        let base_date = local_now.date_naive();
        let cur_wd = base_date.weekday().num_days_from_monday() as i64 + 1;
        let mut days_ahead = if qual == "下" {
            // Next calendar week's Monday + (target_wd - 1)
            (7 - cur_wd) + target_wd
        } else if qual == "本" || qual == "这" {
            // Explicit current calendar week (past days fail the future-time check instead of silently wrapping)
            target_wd - cur_wd
        } else {
            let diff = target_wd - cur_wd;
            if diff >= 0 { diff } else { diff + 7 }
        };
        let mut fire_at = local_date_time_to_utc(base_date + Duration::days(days_ahead + extra_days), h, m, tz)
            .ok_or_else(|| "时间格式无效".to_string())?;
        if qual.is_empty() && fire_at <= now_utc {
            days_ahead += 7;
            fire_at = local_date_time_to_utc(base_date + Duration::days(days_ahead + extra_days), h, m, tz)
                .ok_or_else(|| "时间格式无效".to_string())?;
        }
        if fire_at <= now_utc {
            return Err("指定的时间已经过去了哦，请设置一个未来的时间".to_string());
        }
        let content = clean_reminder_content(&c[9]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        return Ok(ParsedReminder {
            fire_at,
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    // 4. Relative day + time: 今天/今晚/明天/明早/明晚/后天 + time + content
    static DAY_TIME_RE: OnceLock<Regex> = OnceLock::new();
    let dt_re = DAY_TIME_RE.get_or_init(|| {
        Regex::new(
            r"^(今天|今晚|今早|明天|明早|明晚|后天|后晚)?\s*(早上|上午|中午|下午|傍晚|晚上|凌晨)?\s*(\d{1,2}|[零〇一二两三四五六七八九十]+)(?:[:：](\d{1,2})\s+|[点时](?:(半)\s*|[钟整]\s*|(\d{1,2})分?\s*|([零〇一二两三四五六七八九十]+)(?:分\s*|\s+)|\s*))(.+)$",
        )
        .unwrap()
    });
    if let Some(c) = dt_re.captures(text) {
        let day_word = c.get(1).map(|m| m.as_str()).unwrap_or("");
        let mut period = c.get(2).map(|m| m.as_str()).unwrap_or("");
        if period.is_empty() {
            period = match day_word {
                "今晚" | "明晚" | "后晚" => "晚上",
                "今早" | "明早" => "早上",
                _ => "",
            };
        }
        let colon_m = c.get(4).map(|m| m.as_str()).unwrap_or("");
        let half = c.get(5).is_some();
        let dig_m = c.get(6).map(|m| m.as_str()).unwrap_or("");
        let zh_m = c.get(7).map(|m| m.as_str()).unwrap_or("");
        let m_raw = if !colon_m.is_empty() {
            colon_m
        } else if !dig_m.is_empty() {
            dig_m
        } else {
            zh_m
        };
        let (h, m, extra_days) = parse_time_part(period, &c[3], m_raw, half)
            .ok_or_else(|| "时间格式无效".to_string())?;
        let day_offset = match day_word {
            "明天" | "明早" | "明晚" => Some(1i64),
            "后天" | "后晚" => Some(2i64),
            "今天" | "今晚" | "今早" => Some(0i64),
            _ => None,
        };
        let base_date = local_now.date_naive();
        let mut fire_at = local_date_time_to_utc(
            base_date + Duration::days(day_offset.unwrap_or(0) + extra_days),
            h,
            m,
            tz,
        )
        .ok_or_else(|| "时间格式无效".to_string())?;
        if day_offset.is_none() && fire_at <= now_utc {
            fire_at = local_date_time_to_utc(base_date + Duration::days(1 + extra_days), h, m, tz)
                .ok_or_else(|| "时间格式无效".to_string())?;
        }
        if fire_at <= now_utc {
            return Err("指定的时间已经过去了哦，请设置一个未来的时间".to_string());
        }
        let content = clean_reminder_content(&c[8]);
        if content.is_empty() {
            return Err("请补充要提醒的事情内容哦".to_string());
        }
        return Ok(ParsedReminder {
            fire_at,
            repeat_rule: String::new(),
            notify_time: String::new(),
            content,
        });
    }

    Err("没看懂提醒时间，试试：/remind 20分钟后 拿快递、/remind 明早8点半 打卡 或 /remind 每周五 17:00 写周报".to_string())
}
