use std::num::NonZeroUsize;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use lru::LruCache;
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::models::{collapse_whitespace, truncate_chars, WeatherSubscription};

pub const DEFAULT_WEATHER_WEEKDAYS: &str = "1,2,3,4,5,6,7";

pub const OPEN_METEO_GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
pub const OPEN_METEO_FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
pub const OSM_NOMINATIM_URL: &str = "https://nominatim.openstreetmap.org/search";
const NOMINATIM_UA: &str = "TinyRobots-weather/0.2 (personal-qq-bot)";

const GEOCODE_CACHE_TTL: Duration = Duration::from_secs(86_400);
const GEOCODE_CACHE_MAX: usize = 64;

const ADMIN_ADDR_TYPES: &[&str] = &[
    "municipality",
    "city",
    "district",
    "city_district",
    "county",
    "borough",
    "suburb",
    "town",
    "province",
    "state",
];

const SNOW_CODES: &[i32] = &[71, 73, 75, 77, 85, 86];
const RAIN_SNOW_CODES: &[i32] = &[
    51, 53, 55, 56, 57, 61, 63, 65, 66, 67, 71, 73, 75, 77, 80, 81, 82, 85, 86, 95, 96, 99,
];

#[derive(Debug, Error)]
pub enum WeatherError {
    #[error("{0}")]
    Message(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeoLocation {
    pub name: String,
    pub display_name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub country_code: String,
    pub admin1: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DayForecast {
    pub date: String,
    pub weather_code: i32,
    pub label: String,
    pub emoji: String,
    pub temp_max: f64,
    pub temp_min: f64,
    pub precip_prob: i32,
    pub precip_mm: f64,
    pub wind_max: f64,
}

impl DayForecast {
    pub fn is_snow(&self) -> bool {
        SNOW_CODES.contains(&self.weather_code)
    }

    pub fn is_rain_or_snow(&self) -> bool {
        RAIN_SNOW_CODES.contains(&self.weather_code)
            || self.precip_prob >= 50
            || self.precip_mm >= 0.5
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeatherReport {
    pub location_name: String,
    pub current_temp: f64,
    pub apparent_temp: f64,
    pub humidity: i32,
    pub current_label: String,
    pub current_emoji: String,
    pub today: DayForecast,
    pub tomorrow: Option<DayForecast>,
}

#[derive(Debug, Clone)]
pub struct WeatherEndpoints {
    pub nominatim_url: String,
    pub geocode_url: String,
    pub forecast_url: String,
}

impl Default for WeatherEndpoints {
    fn default() -> Self {
        Self {
            nominatim_url: OSM_NOMINATIM_URL.to_string(),
            geocode_url: OPEN_METEO_GEOCODE_URL.to_string(),
            forecast_url: OPEN_METEO_FORECAST_URL.to_string(),
        }
    }
}

pub struct WeatherClient {
    http: Client,
    endpoints: WeatherEndpoints,
    geo_cache: Mutex<LruCache<String, (Instant, GeoLocation)>>,
}

impl WeatherClient {
    pub fn new(http: Client) -> Self {
        Self::with_endpoints(http, WeatherEndpoints::default())
    }

    pub fn with_endpoints(http: Client, endpoints: WeatherEndpoints) -> Self {
        Self {
            http,
            endpoints,
            geo_cache: Mutex::new(LruCache::new(
                NonZeroUsize::new(GEOCODE_CACHE_MAX).expect("non-zero"),
            )),
        }
    }

    pub async fn geocode_location(&self, query: &str) -> Result<GeoLocation, WeatherError> {
        let clean = truncate_chars(&collapse_whitespace(query), 60);
        if clean.is_empty() {
            return Err(WeatherError::Message(
                "请提供有效的城市或地区名称".to_string(),
            ));
        }
        let q_key = clean.to_lowercase();
        {
            let mut cache = self.geo_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((exp, geo)) = cache.get(&q_key) {
                if *exp > Instant::now() {
                    return Ok(geo.clone());
                }
                cache.pop(&q_key);
            }
        }

        let store_geo = |geo: GeoLocation| -> GeoLocation {
            let mut cache = self.geo_cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.put(
                q_key.clone(),
                (Instant::now() + GEOCODE_CACHE_TTL, geo.clone()),
            );
            geo
        };

        let has_cjk = has_cjk_chars(&clean);
        if has_cjk {
            if let Some(nom) = self.geocode_nominatim(&clean, true).await {
                return Ok(store_geo(nom));
            }
        }

        let mut candidates = vec![clean.clone()];
        let simplified = simplify_cn_place(&clean);
        if !simplified.is_empty() && simplified != clean {
            candidates.push(simplified);
        }

        let mut results: Vec<Value> = Vec::new();
        for cand in &candidates {
            let resp = self
                .http
                .get(&self.endpoints.geocode_url)
                .query(&[
                    ("name", cand.as_str()),
                    ("count", "5"),
                    ("language", "zh"),
                    ("format", "json"),
                ])
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        WeatherError::Message("查询城市坐标超时，请稍后再试".to_string())
                    } else {
                        WeatherError::Message(format!("查询城市坐标失败：{e}"))
                    }
                })?;
            if resp.status().as_u16() >= 400 {
                return Err(WeatherError::Message(format!(
                    "城市查询接口异常（HTTP {}）",
                    resp.status().as_u16()
                )));
            }
            let data: Value = crate::net::json_capped(resp, 256 * 1024)
                .await
                .ok_or_else(|| WeatherError::Message("城市查询返回了无效数据".to_string()))?;
            if let Some(arr) = data.get("results").and_then(|v| v.as_array()) {
                let objs: Vec<Value> = arr.iter().filter(|v| v.is_object()).cloned().collect();
                if !objs.is_empty() {
                    results = objs;
                    break;
                }
            }
        }

        if results.is_empty() {
            if !has_cjk {
                if let Some(nom) = self.geocode_nominatim(&clean, false).await {
                    return Ok(store_geo(nom));
                }
            }
            return Err(WeatherError::Message(format!(
                "没找到「{clean}」这个地方，换个常见城市或市区名试试（例如：深圳南山区、杭州余杭区、北京朝阳区）"
            )));
        }

        let picked = if has_cjk {
            results
                .iter()
                .find(|r| {
                    r.get("country_code")
                        .and_then(|v| v.as_str())
                        .map(|s| s.eq_ignore_ascii_case("CN"))
                        .unwrap_or(false)
                })
                .unwrap_or(&results[0])
        } else {
            &results[0]
        };

        let name = picked
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&clean)
            .to_string();
        let admin1 = picked
            .get("admin1")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let cc = picked
            .get("country_code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_uppercase();
        let lat = picked
            .get("latitude")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| WeatherError::Message("城市坐标缺失".to_string()))?;
        let lon = picked
            .get("longitude")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| WeatherError::Message("城市坐标缺失".to_string()))?;

        Ok(store_geo(GeoLocation {
            display_name: format_display_name(&name, &admin1, &cc),
            name,
            latitude: lat,
            longitude: lon,
            country_code: cc,
            admin1,
        }))
    }

    async fn geocode_nominatim(&self, query: &str, has_cjk: bool) -> Option<GeoLocation> {
        let is_admin = |x: &Value| -> bool {
            x.get("class").and_then(|v| v.as_str()) == Some("boundary")
                || x.get("addresstype")
                    .and_then(|v| v.as_str())
                    .map(|s| ADMIN_ADDR_TYPES.contains(&s.to_ascii_lowercase().as_str()))
                    .unwrap_or(false)
        };
        let to_geo = |picked: &Value| -> Option<GeoLocation> {
            let lat = value_to_f64(picked.get("lat"))?;
            let lon = value_to_f64(picked.get("lon"))?;
            let addr = picked.get("address");
            let cc = addr
                .and_then(|a| a.get("country_code"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_uppercase();
            let admin1 = addr
                .and_then(|a| {
                    a.get("province")
                        .or_else(|| a.get("state"))
                        .or_else(|| a.get("city"))
                })
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let name = picked
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(query)
                .to_string();
            Some(GeoLocation {
                name,
                display_name: format_nominatim_display(picked, query),
                latitude: lat,
                longitude: lon,
                country_code: cc,
                admin1,
            })
        };

        let passes: &[bool] = if has_cjk { &[true, false] } else { &[false] };
        let mut cn_non_admin_fallback: Option<GeoLocation> = None;

        for &cn_only in passes {
            let mut params = vec![
                ("q", query),
                ("format", "jsonv2"),
                ("addressdetails", "1"),
                ("limit", "5"),
                ("accept-language", "zh-CN,zh;q=0.9"),
            ];
            if cn_only {
                params.push(("countrycodes", "cn"));
            }
            let resp = self
                .http
                .get(&self.endpoints.nominatim_url)
                .query(&params)
                .header(reqwest::header::USER_AGENT, NOMINATIM_UA)
                .timeout(Duration::from_secs(10))
                .send()
                .await
                .ok()?;
            if resp.status().as_u16() != 200 {
                return cn_non_admin_fallback;
            }
            let items: Value = crate::net::json_capped(resp, 256 * 1024).await?;
            let arr = items.as_array()?;
            let dicts: Vec<&Value> = arr
                .iter()
                .filter(|x| x.is_object() && x.get("lat").is_some() && x.get("lon").is_some())
                .collect();
            if dicts.is_empty() {
                continue;
            }
            if let Some(admin_hit) = dicts.iter().copied().find(|x| is_admin(x)) {
                if let Some(geo) = to_geo(admin_hit) {
                    return Some(geo);
                }
            }
            if cn_only {
                // Only roads/POIs matched in China (e.g. "东京大道"): save fallback and check global pass!
                cn_non_admin_fallback = to_geo(dicts[0]);
                continue;
            }
            if let Some(geo) = to_geo(dicts[0]) {
                return Some(geo);
            }
        }
        cn_non_admin_fallback
    }

    pub async fn fetch_weather(
        &self,
        latitude: f64,
        longitude: f64,
        location_name: &str,
        tz_name: &str,
    ) -> Result<WeatherReport, WeatherError> {
        let lat_s = format!("{:.4}", latitude);
        let lon_s = format!("{:.4}", longitude);
        let tz = if tz_name.trim().is_empty() {
            "Asia/Shanghai"
        } else {
            tz_name.trim()
        };
        let resp = self
            .http
            .get(&self.endpoints.forecast_url)
            .query(&[
                ("latitude", lat_s.as_str()),
                ("longitude", lon_s.as_str()),
                (
                    "current",
                    "temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m",
                ),
                (
                    "daily",
                    "weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max,precipitation_sum,wind_speed_10m_max",
                ),
                ("timezone", tz),
                ("forecast_days", "2"),
            ])
            .timeout(Duration::from_secs(12))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    WeatherError::Message("获取天气预报超时，请稍后重试".to_string())
                } else {
                    WeatherError::Message(format!("获取天气预报失败：{e}"))
                }
            })?;

        if resp.status().as_u16() >= 400 {
            return Err(WeatherError::Message(format!(
                "天气预报接口异常（HTTP {}）",
                resp.status().as_u16()
            )));
        }
        let data: Value = crate::net::json_capped(resp, 256 * 1024)
            .await
            .ok_or_else(|| WeatherError::Message("天气接口返回了无效 JSON".to_string()))?;

        let cur = data
            .get("current")
            .and_then(|v| v.as_object())
            .ok_or_else(|| WeatherError::Message("天气数据缺少关键字段".to_string()))?;
        let daily = data
            .get("daily")
            .and_then(|v| v.as_object())
            .ok_or_else(|| WeatherError::Message("天气数据缺少关键字段".to_string()))?;

        let dates = daily
            .get("time")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let codes = daily
            .get("weather_code")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let t_maxs = daily
            .get("temperature_2m_max")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let t_mins = daily
            .get("temperature_2m_min")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let p_probs = daily
            .get("precipitation_probability_max")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let p_sums = daily
            .get("precipitation_sum")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let w_maxs = daily
            .get("wind_speed_10m_max")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if dates.is_empty() || codes.is_empty() {
            return Err(WeatherError::Message("未获取到当日天气预报".to_string()));
        }

        let build_day = |idx: usize| -> DayForecast {
            let wcode = codes.get(idx).and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let (lbl, emo) = wmo_label_emoji(wcode);
            DayForecast {
                date: dates
                    .get(idx)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                weather_code: wcode,
                label: lbl.to_string(),
                emoji: emo.to_string(),
                temp_max: t_maxs.get(idx).and_then(|v| v.as_f64()).unwrap_or(0.0),
                temp_min: t_mins.get(idx).and_then(|v| v.as_f64()).unwrap_or(0.0),
                precip_prob: p_probs.get(idx).and_then(|v| v.as_i64()).unwrap_or(0) as i32,
                precip_mm: p_sums.get(idx).and_then(|v| v.as_f64()).unwrap_or(0.0),
                wind_max: w_maxs.get(idx).and_then(|v| v.as_f64()).unwrap_or(0.0),
            }
        };

        let cur_code = cur
            .get("weather_code")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let (cur_lbl, cur_emo) = wmo_label_emoji(cur_code);
        let cur_t = cur
            .get("temperature_2m")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // Preserve exact 0.0°C apparent temperature (never treat 0.0 as missing!)
        let app_t = cur
            .get("apparent_temperature")
            .and_then(|v| v.as_f64())
            .unwrap_or(cur_t);
        let hum = cur
            .get("relative_humidity_2m")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;

        let today = build_day(0);
        let tomorrow = if dates.len() > 1 && codes.len() > 1 {
            Some(build_day(1))
        } else {
            None
        };

        Ok(WeatherReport {
            location_name: location_name.to_string(),
            current_temp: cur_t,
            apparent_temp: app_t,
            humidity: hum,
            current_label: cur_lbl.to_string(),
            current_emoji: cur_emo.to_string(),
            today,
            tomorrow,
        })
    }
}

fn value_to_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn has_cjk_chars(s: &str) -> bool {
    s.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

pub fn simplify_cn_place(raw: &str) -> String {
    let normalized = raw.replace(['，', ',', '·', '/', '、', '。'], " ");
    let mut text = collapse_whitespace(&normalized);
    for sep in ["自治区", "省", "市"] {
        if let Some((_, tail)) = text.rsplit_once(sep) {
            let t = tail.trim();
            if t.chars().count() >= 2 {
                text = t.to_string();
            }
        }
    }
    let keep_district_suffix = ["高新区", "经开区", "开发区", "示范区", "保税区", "新区"]
        .iter()
        .any(|suf| text.ends_with(suf));
    if text.chars().count() >= 3 && !keep_district_suffix {
        if let Some(stripped) = text
            .strip_suffix('市')
            .or_else(|| text.strip_suffix('区'))
            .or_else(|| text.strip_suffix('县'))
        {
            text = stripped.to_string();
        }
    }
    text.trim().to_string()
}

fn format_display_name(name: &str, admin1: &str, cc: &str) -> String {
    if !admin1.is_empty()
        && admin1 != name
        && !name.starts_with(admin1)
        && !admin1.starts_with(name)
    {
        return format!("{admin1}·{name}");
    }
    if !cc.is_empty() && cc != "CN" && !name.is_empty() {
        return format!("{name} ({cc})");
    }
    if !name.is_empty() {
        name.to_string()
    } else {
        admin1.to_string()
    }
}

fn format_nominatim_display(picked: &Value, fallback: &str) -> String {
    let addr = picked.get("address");
    let get_s = |keys: &[&str]| -> String {
        for k in keys {
            if let Some(s) = addr
                .and_then(|a| a.get(*k))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return s.to_string();
            }
        }
        String::new()
    };
    let prov = get_s(&["province", "state"]);
    let city = get_s(&["city", "municipality", "state_district"]);
    let dist = get_s(&["city_district", "county", "district", "suburb", "town"]);
    let name = picked
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback)
        .to_string();

    let first = if !city.is_empty() { city } else { prov.clone() };
    let second = if !dist.is_empty() { dist } else { name };
    let mut parts: Vec<String> = Vec::new();
    for seg in [first, second] {
        if seg.is_empty() {
            continue;
        }
        if !parts
            .iter()
            .any(|p| p == &seg || p.contains(&seg) || seg.contains(p.as_str()))
        {
            parts.push(seg);
        }
    }
    if parts.len() == 1
        && !prov.is_empty()
        && !parts[0].contains(&prov)
        && !prov.contains(&parts[0])
    {
        parts.insert(0, prov);
    }
    if parts.is_empty() {
        fallback.to_string()
    } else {
        parts.join("·")
    }
}

pub fn wmo_label_emoji(code: i32) -> (&'static str, &'static str) {
    match code {
        0 => ("晴", "☀️"),
        1 => ("大部晴朗", "🌤️"),
        2 => ("多云", "⛅"),
        3 => ("阴", "☁️"),
        45 => ("雾", "🌫️"),
        48 => ("冻雾", "🌫️"),
        51 => ("小毛毛雨", "🌦️"),
        53 => ("毛毛雨", "🌦️"),
        55 => ("浓毛毛雨", "🌧️"),
        56 => ("冻毛毛雨", "🌧️"),
        57 => ("强冻毛毛雨", "🌧️"),
        61 => ("小雨", "🌧️"),
        63 => ("中雨", "🌧️"),
        65 => ("大雨", "🌧️"),
        66 => ("小冻雨", "🌧️"),
        67 => ("大冻雨", "🌧️"),
        71 => ("小雪", "❄️"),
        73 => ("中雪", "❄️"),
        75 => ("大雪", "❄️"),
        77 => ("雪粒", "❄️"),
        80 => ("小阵雨", "🌦️"),
        81 => ("中阵雨", "🌧️"),
        82 => ("强阵雨", "⛈️"),
        85 => ("小阵雪", "🌨️"),
        86 => ("强阵雪", "❄️"),
        95 => ("雷阵雨", "⛈️"),
        96 => ("雷暴夹小冰雹", "⛈️"),
        99 => ("强雷暴冰雹", "⛈️"),
        _ => ("多云", "🌤️"),
    }
}

pub fn weather_mode_label(mode: &str) -> &str {
    match mode {
        "daily" => "每天提醒",
        "rain_snow" => "仅雨雪提醒",
        other => other,
    }
}

fn parse_single_weekday_token(tok: &str) -> Option<u8> {
    let clean = tok
        .trim()
        .to_ascii_lowercase()
        .trim_start_matches("每个")
        .trim_start_matches('每')
        .trim_start_matches("星期")
        .trim_start_matches("礼拜")
        .trim_start_matches('周')
        .to_string();
    match clean.as_str() {
        "1" | "一" | "mon" | "monday" => Some(1),
        "2" | "二" | "tue" | "tues" | "tuesday" => Some(2),
        "3" | "三" | "wed" | "wednesday" => Some(3),
        "4" | "四" | "thu" | "thur" | "thurs" | "thursday" => Some(4),
        "5" | "五" | "fri" | "friday" => Some(5),
        "6" | "六" | "sat" | "saturday" => Some(6),
        "7" | "0" | "日" | "天" | "sun" | "sunday" => Some(7),
        _ => None,
    }
}

fn parse_weekday_flags(raw: &str) -> Option<[bool; 8]> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let low = trimmed.to_ascii_lowercase();
    let mut flags = [false; 8];
    match low.as_str() {
        "all" | "everyday" | "every_day" | "daily" | "1-7" | "1~7" | "每天" | "每日" | "天天"
        | "全周" | "周一到周日" | "周一至周日" | "周一到周天" | "周一至周天" =>
        {
            for f in &mut flags[1..=7] {
                *f = true;
            }
            return Some(flags);
        }
        "weekdays" | "weekday" | "workdays" | "workday" | "mon-fri" | "1-5" | "1~5" | "工作日"
        | "仅工作日" | "周一到周五" | "周一至周五" | "周末不发" | "周末除外" =>
        {
            for f in &mut flags[1..=5] {
                *f = true;
            }
            return Some(flags);
        }
        "weekends" | "weekend" | "sat-sun" | "6-7" | "6~7" | "周末" | "仅周末" | "双休日"
        | "周六周日" | "周六周天" | "周六日" => {
            flags[6] = true;
            flags[7] = true;
            return Some(flags);
        }
        _ => {}
    }

    let normalized = low
        .replace(['，', '、', ';', '；', '|', '/'], ",")
        .replace(['～', '至', '到'], "-");
    let mut any = false;
    for part in normalized.split(|c: char| c == ',' || c.is_whitespace()) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((lhs, rhs)) = p.split_once('-') {
            if let (Some(a), Some(b)) = (
                parse_single_weekday_token(lhs),
                parse_single_weekday_token(rhs),
            ) {
                if a <= b {
                    for d in a..=b {
                        flags[d as usize] = true;
                    }
                } else {
                    for d in a..=7 {
                        flags[d as usize] = true;
                    }
                    for d in 1..=b {
                        flags[d as usize] = true;
                    }
                }
                any = true;
                continue;
            }
        }
        if let Some(d) = parse_single_weekday_token(p) {
            flags[d as usize] = true;
            any = true;
            continue;
        }
        // Compact Chinese shorthand like "周一三五" or "周六日"
        let stripped = p
            .trim_start_matches('每')
            .trim_start_matches("星期")
            .trim_start_matches("礼拜")
            .trim_start_matches('周');
        if stripped.chars().count() >= 2
            && stripped
                .chars()
                .all(|ch| matches!(ch, '一' | '二' | '三' | '四' | '五' | '六' | '日' | '天'))
        {
            for ch in stripped.chars() {
                let mut buf = [0u8; 4];
                if let Some(d) = parse_single_weekday_token(ch.encode_utf8(&mut buf)) {
                    flags[d as usize] = true;
                    any = true;
                }
            }
            continue;
        }
        // Unknown token invalidates the whole specification so bogus strings never silently pass
        return None;
    }

    if any {
        Some(flags)
    } else {
        None
    }
}

/// Normalize a weekday specification (1=Mon..7=Sun) into canonical `"1,2,3,4,5"` form.
pub fn normalize_weather_weekdays(raw: &str) -> Option<String> {
    let flags = parse_weekday_flags(raw)?;
    let mut parts = Vec::with_capacity(7);
    for d in 1..=7u8 {
        if flags[d as usize] {
            parts.push(d.to_string());
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(","))
    }
}

/// Parse explicit weekday tokens for `/weather` CLI command (excludes `"每天"` / `"每日"` / `"daily"`
/// so those remain mode tokens unless written as `"全周"` / `"工作日"` / `"仅周末"` / `"周一三五"`).
pub fn parse_weather_cmd_weekdays(tok: &str) -> Option<String> {
    let low = tok.trim().to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "daily" | "all" | "everyday" | "每天" | "每日" | "天天" | "全部"
    ) {
        return None;
    }
    normalize_weather_weekdays(tok)
}

/// Check if a subscription's `weekdays` allows pushing on `weekday`.
/// Empty or malformed values default to `true` (every day) for backward compatibility.
pub fn weather_weekdays_contains(weekdays: &str, weekday: chrono::Weekday) -> bool {
    let Some(flags) = parse_weekday_flags(weekdays) else {
        return true;
    };
    let idx = weekday.number_from_monday() as usize;
    flags.get(idx).copied().unwrap_or(true)
}

pub fn weather_weekdays_label(weekdays: &str) -> String {
    const NAMES: [&str; 8] = ["", "一", "二", "三", "四", "五", "六", "日"];
    let Some(flags) = parse_weekday_flags(weekdays) else {
        return "每天".to_string();
    };
    let days: Vec<usize> = (1..=7).filter(|&d| flags[d]).collect();
    match days.as_slice() {
        [] | [1, 2, 3, 4, 5, 6, 7] => "每天".to_string(),
        [1, 2, 3, 4, 5] => "工作日".to_string(),
        [6, 7] => "仅周末".to_string(),
        _ if days.len() == 6 => {
            let missing = (1..=7).find(|&d| !flags[d]).unwrap_or(7);
            format!("除周{}外每天", NAMES[missing])
        }
        _ if days.len() >= 3 && (days[days.len() - 1] - days[0] + 1 == days.len()) => {
            format!("周{}至周{}", NAMES[days[0]], NAMES[days[days.len() - 1]])
        }
        _ => {
            let joined: Vec<&str> = days.iter().map(|&d| NAMES[d]).collect();
            format!("周{}", joined.join("、"))
        }
    }
}

/// Normalize `paused_until`: empty / `"none"` / `"clear"` -> `Some("")`, valid `"YYYY-MM-DD"` -> `Some(date)`.
pub fn normalize_paused_until(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty()
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "none" | "null" | "clear" | "off" | "无" | "取消" | "恢复"
        )
    {
        return Some(String::new());
    }
    let dt = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(dt.format("%Y-%m-%d").to_string())
}

/// Concise human-readable summary of a weather subscription's active policy.
pub fn format_weather_policy_summary(sub: &WeatherSubscription, today_str: &str) -> String {
    if !sub.enabled {
        return format!("{} 天气提醒已关闭", sub.location_name);
    }
    let days_lbl = weather_weekdays_label(&sub.weekdays);
    let mode_lbl = if sub.mode == "daily" {
        if days_lbl == "每天" {
            "每天提醒"
        } else {
            "定时播报"
        }
    } else {
        "仅雨雪提醒"
    };
    let schedule = if sub.mode == "daily" && days_lbl == "每天" {
        format!("{} · 每天 {}", mode_lbl, sub.notify_time)
    } else {
        format!("{} · {} {}", mode_lbl, days_lbl, sub.notify_time)
    };
    let pause_part = if !sub.paused_until.is_empty()
        && (today_str.is_empty() || sub.paused_until.as_str() >= today_str)
    {
        format!(" · 暂停至 {}（含当天）", sub.paused_until)
    } else {
        String::new()
    };
    format!("{} · {schedule}{pause_part}", sub.location_name)
}

pub fn normalize_weather_mode(raw: &str) -> Option<&'static str> {
    let tok = raw.trim().to_ascii_lowercase();
    match tok.as_str() {
        "daily" | "all" | "everyday" | "每天" | "每日" | "天天" | "全部" | "每天提醒"
        | "每日提醒" => Some("daily"),
        "rain_snow" | "rain" | "snow" | "雨雪" | "仅雨雪" | "雨雪天" | "仅雨雪天"
        | "仅雨雪提醒" | "下雨" | "仅下雨" => Some("rain_snow"),
        _ => None,
    }
}

pub fn normalize_notify_time(raw: &str) -> Option<String> {
    static COLON_RE: OnceLock<Regex> = OnceLock::new();
    static CN_RE: OnceLock<Regex> = OnceLock::new();
    let tok = raw.trim();
    if tok.is_empty() {
        return None;
    }
    let colon = COLON_RE.get_or_init(|| Regex::new(r"^(\d{1,2})\s*[:：]\s*(\d{2})$").unwrap());
    if let Some(c) = colon.captures(tok) {
        let hh: u32 = c[1].parse().ok()?;
        let mm: u32 = c[2].parse().ok()?;
        if hh <= 23 && mm <= 59 {
            return Some(format!("{hh:02}:{mm:02}"));
        }
        return None;
    }
    let cn = CN_RE.get_or_init(|| Regex::new(r"^(\d{1,2})点(?:(半)|(\d{1,2})分?)?$").unwrap());
    if let Some(c) = cn.captures(tok) {
        let hh: u32 = c[1].parse().ok()?;
        let mm: u32 = if c.get(2).is_some() {
            30
        } else if let Some(m) = c.get(3) {
            m.as_str().parse().ok()?
        } else {
            0
        };
        if hh <= 23 && mm <= 59 {
            return Some(format!("{hh:02}:{mm:02}"));
        }
    }
    None
}

fn fmt_temp_int(val: f64) -> String {
    let n = val.round() as i64;
    if n == 0 {
        "0".to_string()
    } else {
        n.to_string()
    }
}

fn fmt_temp_1(val: f64) -> String {
    if val.abs() < 0.05 {
        "0.0".to_string()
    } else {
        format!("{val:.1}")
    }
}

const SNOW_REMARKS: &[&str] = &[
    "今天有雪，鞋底防滑点，出门提前留几分钟慢慢走。",
    "下雪天路面滑，穿暖和点也别走太急，安全第一。",
    "雪天又冷又滑，帽子手套都带上，路上多留神脚下。",
    "飘雪的天最容易冻手冻脚，裹严实再出门，赶路别太冲。",
];
const RAIN_REMARKS: &[&str] = &[
    "今天大概率有雨，包里顺手带伞，别等下起来干瞪眼。",
    "有雨的天鞋容易湿，挑双耐造点的鞋，出门也别忘带伞。",
    "出门记得带伞，雨天路滑早晚能见度也差些，慢点走。",
    "看预报今天要淋点雨，提前带伞出门，省得半路淋成落汤鸡。",
];
const FREEZE_SUNNY_REMARKS: &[&str] = &[
    "别看太阳挂着挺亮堂，体感零下可一点不含糊，围巾拉链都拉紧点。",
    "纯属“假暖和”的晴冷天，风吹脸上照样刮皮，羽绒服别客气。",
    "阳光看着骗人，其实外头冷得直哈白气，出门手套最好带上。",
    "这种大晴冷天最容易穿少，看着亮堂实则冻耳朵，裹厚实点。",
    "今天是典型的晴但刺骨，出门先喝口热乎的再冲，别靠抖取暖。",
];
const FREEZE_GLOOMY_REMARKS: &[&str] = &[
    "又阴又冻的体感真挺考验人，厚羽绒服配围巾安排上，别跟冷风较劲。",
    "这温度配上阴天看着就冷，出门全副武装，能躲屋里就少在风口吹。",
    "体感已经钻进零下了，手揣兜里别露外头，早起出门多穿一层准没错。",
    "今儿冷空气存在感拉满，秋裤厚外套都别省，路上走快点暖和暖和。",
    "外面冻得挺扎实，脖子手腕护好了，别为了利落少穿那一件。",
];
const CHILLY_REMARKS: &[&str] = &[
    "早晚挺凉飕飕的，外套里面多叠一件，风吹着不至于透心凉。",
    "气温还是偏凉，出门顺手抓件厚点的外套，早起通勤别着凉。",
    "这天待在风口挺凉的，穿暖和点，中午暖和些再脱也不迟。",
    "冷意挺明显的，出门拉链拉好，喝杯热豆浆或热茶暖暖胃挺合适。",
    "温度不高，穿衣服宁可厚一点也别赌自己扛冻，舒服最重要。",
];
const HOT_REMARKS: &[&str] = &[
    "今天挺晒挺热，防晒和冰水都备上，中午尽量少往大太阳底下钻。",
    "高温天出门跟进桑拿似的，多补水，能走阴凉处就别硬晒。",
    "今儿热得挺实在，穿轻薄透气的，空调房进出也别贪凉过头。",
    "太阳毒温度高，出门戴个帽子或打把伞，记得多喝点水。",
];
const SWING_REMARKS: &[&str] = &[
    "早晚温差拉得挺开，洋葱式叠穿最稳妥，中午热了脱、晚上冷了套。",
    "早起冻手、中午暖和，带件好穿脱的外套最省心。",
    "一天里温差不小，早出晚归的话别光看最高温穿衣服。",
    "早晚和午后像两个季节，顺手带件外套兜底准没错。",
];
const WINDY_REMARKS: &[&str] = &[
    "今天风不小，穿件防风外层，发型什么的就随缘吧。",
    "外头风刮得挺起劲，防风外套安排上，骑车或走路慢点。",
    "大风天体感会比温度更冷一截，衣领拉好别灌风。",
    "风力挺明显，出门注意防风，帽子戴牢省得追着跑。",
];
const COMFORT_REMARKS: &[&str] = &[
    "今天温度和天气都挺友好，正常穿衣就行，出门心情都能松快点。",
    "难得挺舒服的天，不用太纠结穿啥，中午顺便出去透透气不错。",
    "天气稳稳当当的，没啥折腾人的地方，按平时习惯穿就妥。",
    "今天气候挺温和，出门不用全副武装，轻装上阵刚刚好。",
];

fn pick_variant(pool: &'static [&'static str], seed: &str) -> &'static str {
    let idx = (crc32fast::hash(seed.as_bytes()) as usize) % pool.len();
    pool[idx]
}

pub fn summarize_day(day: &DayForecast) -> String {
    let mut base = format!(
        "{}{} {}~{}°C",
        day.emoji,
        day.label,
        fmt_temp_int(day.temp_min),
        fmt_temp_int(day.temp_max)
    );
    if day.is_rain_or_snow() || day.precip_prob >= 30 {
        base.push_str(&format!(
            "（降水{}%/{:.1}mm）",
            day.precip_prob, day.precip_mm
        ));
    }
    base
}

pub fn build_weather_fact_sheet(
    report: &WeatherReport,
    mode: &str,
    notify_time: &str,
    enabled: bool,
) -> String {
    let d = &report.today;
    let mut lines = vec![
        format!("地点：{}", report.location_name),
        format!(
            "实况：{}，{}°C，体感 {}°C，湿度 {}%",
            report.current_label,
            fmt_temp_1(report.current_temp),
            fmt_temp_1(report.apparent_temp),
            report.humidity
        ),
        format!(
            "今天（{}）：{}，{}~{}°C，降水概率 {}%，降水量 {:.1}mm，最大风速 {:.0}km/h{}",
            d.date,
            d.label,
            fmt_temp_int(d.temp_min),
            fmt_temp_int(d.temp_max),
            d.precip_prob,
            d.precip_mm,
            d.wind_max,
            if d.is_rain_or_snow() {
                "（有雨雪）"
            } else {
                ""
            }
        ),
    ];
    if let Some(t) = &report.tomorrow {
        lines.push(format!(
            "明天（{}）：{}，{}~{}°C，降水概率 {}%，降水量 {:.1}mm{}",
            t.date,
            t.label,
            fmt_temp_int(t.temp_min),
            fmt_temp_int(t.temp_max),
            t.precip_prob,
            t.precip_mm,
            if t.is_rain_or_snow() {
                "（有雨雪）"
            } else {
                ""
            }
        ));
    }
    if enabled {
        let mode_lbl = weather_mode_label(mode);
        let time_part = if !notify_time.is_empty() {
            format!("，每天 {notify_time}")
        } else {
            String::new()
        };
        lines.push(format!("提醒设置：{mode_lbl}{time_part}"));
    } else {
        lines.push("提醒设置：当前已关闭".to_string());
    }
    lines.join("\n")
}

pub fn format_weather_card(
    report: &WeatherReport,
    mode: &str,
    notify_time: &str,
    enabled: bool,
    show_sub: bool,
) -> String {
    let d = &report.today;
    let mut title = format!("{} {}", d.emoji, report.location_name);
    if show_sub {
        if enabled && !mode.is_empty() {
            let mode_lbl = weather_mode_label(mode);
            let time_part = if !notify_time.is_empty() {
                format!(" · {notify_time}")
            } else {
                String::new()
            };
            title.push_str(&format!("（{mode_lbl}{time_part}）"));
        } else if !enabled {
            title.push_str("（提醒已关闭）");
        }
    }
    let mut lines = vec![
        title,
        format!(
            "实况：{} {}°C（体感 {}°C · 湿度 {}%）",
            report.current_label,
            fmt_temp_1(report.current_temp),
            fmt_temp_1(report.apparent_temp),
            report.humidity
        ),
        format!("今天：{}", summarize_day(d)),
    ];
    if let Some(t) = &report.tomorrow {
        lines.push(format!("明天：{}", summarize_day(t)));
    }
    lines.join("\n")
}

pub fn default_weather_remark(report: &WeatherReport, scene: &str, notify_time: &str) -> String {
    let d = &report.today;
    let seed = format!("{}|{}|{scene}", d.date, report.location_name);
    let is_sunny_now = matches!(report.current_label.as_str(), "晴" | "大部晴朗");

    let primary = if d.is_snow() {
        pick_variant(SNOW_REMARKS, &format!("{seed}|snow"))
    } else if d.is_rain_or_snow() {
        pick_variant(RAIN_REMARKS, &format!("{seed}|rain"))
    } else if d.temp_max >= 35.0 {
        pick_variant(HOT_REMARKS, &format!("{seed}|hot"))
    } else if report.apparent_temp <= -5.0 || d.temp_min <= -3.0 {
        let pool = if is_sunny_now {
            FREEZE_SUNNY_REMARKS
        } else {
            FREEZE_GLOOMY_REMARKS
        };
        pick_variant(pool, &format!("{seed}|freeze"))
    } else if (d.temp_max - d.temp_min) >= 10.0 {
        pick_variant(SWING_REMARKS, &format!("{seed}|swing"))
    } else if d.temp_min <= 5.0 {
        pick_variant(CHILLY_REMARKS, &format!("{seed}|chilly"))
    } else if d.wind_max >= 35.0 {
        pick_variant(WINDY_REMARKS, &format!("{seed}|wind"))
    } else {
        pick_variant(COMFORT_REMARKS, &format!("{seed}|ok"))
    };

    let mut extra = "";
    if d.wind_max >= 35.0 && !WINDY_REMARKS.contains(&primary) {
        extra = "另外今天风挺大，外层挑防风点的。";
    } else if let Some(tmr) = &report.tomorrow {
        let delta = tmr.temp_max - d.temp_max;
        if !d.is_rain_or_snow() && tmr.is_snow() {
            extra = "顺带提一嘴，明天预报有雪，提前把保暖鞋找出来。";
        } else if !d.is_rain_or_snow() && tmr.is_rain_or_snow() {
            extra = "明天看样子要变天下雨，伞记得放顺手的地方。";
        } else if delta >= 4.0 && d.temp_max <= 18.0 {
            extra = "好消息是明天能回暖一点，先扛过今天。";
        } else if delta <= -4.0 && tmr.temp_min <= 15.0 {
            extra = "明天还要再降一波温，厚衣服别急着收。";
        }
    }

    let body = format!("{primary}{extra}");
    if scene == "setup" && !notify_time.is_empty() {
        format!("行，记下了，每天 {notify_time} 喊你看天气。{body}")
    } else {
        body
    }
}

pub fn format_weather_push(report: &WeatherReport, mode: &str) -> String {
    let card = format_weather_card(report, mode, "", true, false);
    let remark = default_weather_remark(report, "push", "");
    format!("{card}\n\n{remark}")
}

pub fn format_weather_reply(
    report: &WeatherReport,
    mode: &str,
    notify_time: &str,
    enabled: bool,
    has_header: bool,
) -> String {
    let card = format_weather_card(report, mode, notify_time, enabled, true);
    let scene = if has_header { "setup" } else { "query" };
    let remark = default_weather_remark(report, scene, if enabled { notify_time } else { "" });
    format!("{card}\n\n{remark}")
}
