from __future__ import annotations

import re
import time
import weakref
from collections import OrderedDict
from dataclasses import dataclass
from typing import Any

import httpx

OPEN_METEO_GEOCODE_URL = "https://geocoding-api.open-meteo.com/v1/search"
OPEN_METEO_FORECAST_URL = "https://api.open-meteo.com/v1/forecast"
OSM_NOMINATIM_URL = "https://nominatim.openstreetmap.org/search"
_NOMINATIM_HEADERS = {"User-Agent": "TinyRobots-weather/0.2 (personal-qq-bot)"}
_ADMIN_ADDR_TYPES = frozenset({"municipality", "city", "district", "city_district", "county", "borough", "suburb", "town", "province", "state"})

WMO_CODE_LABELS: dict[int, tuple[str, str]] = {
    0: ("晴", "☀️"),
    1: ("大部晴朗", "🌤️"),
    2: ("多云", "⛅"),
    3: ("阴", "☁️"),
    45: ("雾", "🌫️"),
    48: ("冻雾", "🌫️"),
    51: ("小毛毛雨", "🌦️"),
    53: ("毛毛雨", "🌦️"),
    55: ("浓毛毛雨", "🌧️"),
    56: ("冻毛毛雨", "🌧️"),
    57: ("强冻毛毛雨", "🌧️"),
    61: ("小雨", "🌧️"),
    63: ("中雨", "🌧️"),
    65: ("大雨", "🌧️"),
    66: ("小冻雨", "🌧️"),
    67: ("大冻雨", "🌧️"),
    71: ("小雪", "❄️"),
    73: ("中雪", "❄️"),
    75: ("大雪", "❄️"),
    77: ("雪粒", "❄️"),
    80: ("小阵雨", "🌦️"),
    81: ("中阵雨", "🌧️"),
    82: ("强阵雨", "⛈️"),
    85: ("小阵雪", "🌨️"),
    86: ("强阵雪", "❄️"),
    95: ("雷阵雨", "⛈️"),
    96: ("雷暴夹小冰雹", "⛈️"),
    99: ("强雷暴冰雹", "⛈️"),
}

RAIN_SNOW_CODES = frozenset({
    51, 53, 55, 56, 57,
    61, 63, 65, 66, 67,
    71, 73, 75, 77,
    80, 81, 82, 85, 86,
    95, 96, 99,
})
SNOW_CODES = frozenset({71, 73, 75, 77, 85, 86})

WEATHER_MODE_LABELS = {
    "daily": "每天提醒",
    "rain_snow": "仅雨雪提醒",
}

_TIME_COLON_RE = re.compile(r"^(\d{1,2})\s*[:：]\s*(\d{2})$")
_TIME_CN_RE = re.compile(r"^(\d{1,2})点(?:(半)|(\d{1,2})分?)?$")
_CJK_RE = re.compile(r"[\u4e00-\u9fff]")
_GEOCODE_CACHE: weakref.WeakKeyDictionary[httpx.AsyncClient, OrderedDict[str, tuple[float, GeoLocation]]] = (
    weakref.WeakKeyDictionary()
)
_GEOCODE_CACHE_TTL = 86400.0
_GEOCODE_CACHE_MAX = 64


class WeatherError(RuntimeError):
    """Raised when geocoding or fetching weather fails."""


@dataclass(slots=True)
class GeoLocation:
    name: str
    display_name: str
    latitude: float
    longitude: float
    country_code: str = ""
    admin1: str = ""


@dataclass(slots=True)
class DayForecast:
    date: str
    weather_code: int
    label: str
    emoji: str
    temp_max: float
    temp_min: float
    precip_prob: int
    precip_mm: float
    wind_max: float

    @property
    def is_snow(self) -> bool:
        return self.weather_code in SNOW_CODES

    @property
    def is_rain_or_snow(self) -> bool:
        return (
            self.weather_code in RAIN_SNOW_CODES
            or self.precip_prob >= 50
            or self.precip_mm >= 0.5
        )


@dataclass(slots=True)
class WeatherReport:
    location_name: str
    current_temp: float
    apparent_temp: float
    humidity: int
    current_label: str
    current_emoji: str
    today: DayForecast
    tomorrow: DayForecast | None = None


def wmo_label_emoji(code: int) -> tuple[str, str]:
    return WMO_CODE_LABELS.get(int(code), ("多云", "🌤️"))


def normalize_weather_mode(raw: str | None) -> str | None:
    tok = (raw or "").strip().lower()
    if not tok:
        return None
    if tok in ("daily", "all", "everyday", "每天", "每日", "天天", "全部", "每天提醒", "每日提醒"):
        return "daily"
    if tok in ("rain_snow", "rain", "snow", "雨雪", "仅雨雪", "雨雪天", "仅雨雪天", "仅雨雪提醒", "下雨", "仅下雨"):
        return "rain_snow"
    return None


def normalize_notify_time(raw: str | None) -> str | None:
    tok = (raw or "").strip()
    if not tok:
        return None
    m = _TIME_COLON_RE.match(tok)
    if m:
        hh, mm = int(m.group(1)), int(m.group(2))
        if 0 <= hh <= 23 and 0 <= mm <= 59:
            return f"{hh:02d}:{mm:02d}"
        return None
    m2 = _TIME_CN_RE.match(tok)
    if m2:
        hh = int(m2.group(1))
        mm = 30 if m2.group(2) else (int(m2.group(3)) if m2.group(3) else 0)
        if 0 <= hh <= 23 and 0 <= mm <= 59:
            return f"{hh:02d}:{mm:02d}"
    return None


def _simplify_cn_place(query: str) -> str:
    q = " ".join(query.split()).strip()
    if not q:
        return ""
    for sep in ("省", "自治区", "市"):
        if sep in q:
            tail = q.split(sep)[-1].strip()
            if len(tail) >= 2:
                q = tail
    if len(q) >= 3 and q.endswith(("市", "区", "县")):
        return q[:-1]
    return q


def _format_display_name(name: str, admin1: str, country_code: str) -> str:
    n = name.strip()
    a = admin1.strip()
    if a and a != n and not a.startswith(n) and not n.startswith(a):
        return f"{a}·{n}"
    if country_code and country_code.upper() != "CN" and n:
        return f"{n} ({country_code.upper()})"
    return n or a


def _format_nominatim_display(item: dict[str, Any], fallback: str) -> str:
    addr = item.get("address") if isinstance(item.get("address"), dict) else {}
    prov = str(addr.get("province") or addr.get("state") or "").strip()
    city = str(addr.get("city") or addr.get("municipality") or addr.get("state_district") or "").strip()
    dist = str(addr.get("city_district") or addr.get("county") or addr.get("district") or addr.get("suburb") or addr.get("town") or "").strip()
    name = str(item.get("name") or "").strip()

    parts: list[str] = []
    for seg in (city or prov, dist or (name if name and name != (city or prov) else "")):
        s = seg.strip()
        if s and s not in parts and not any(s in p or p in s for p in parts):
            parts.append(s)
    if len(parts) == 1 and prov and prov not in parts[0] and parts[0] not in prov:
        parts.insert(0, prov)
    return "·".join(parts) if parts else (name or fallback)


async def _geocode_nominatim(
    client: httpx.AsyncClient,
    query: str,
    *,
    has_cjk: bool,
    timeout_seconds: float = 10.0,
) -> GeoLocation | None:
    """Resolve Chinese/international city & district names via free OSM Nominatim (best-effort)."""
    passes = (True, False) if has_cjk else (False,)
    for cn_only in passes:
        params: dict[str, Any] = {
            "q": query,
            "format": "jsonv2",
            "addressdetails": 1,
            "limit": 5,
            "accept-language": "zh-CN,zh;q=0.9",
        }
        if cn_only:
            params["countrycodes"] = "cn"
        try:
            resp = await client.get(
                OSM_NOMINATIM_URL,
                params=params,
                headers=_NOMINATIM_HEADERS,
                timeout=timeout_seconds,
            )
        except httpx.HTTPError:
            return None
        if resp.status_code != 200:
            return None
        try:
            items = resp.json()
        except ValueError:
            return None
        if not isinstance(items, list) or not items:
            continue
        dicts = [x for x in items if isinstance(x, dict) and x.get("lat") and x.get("lon")]
        if not dicts:
            continue
        # Prefer administrative boundary/place over POI hits (e.g. street/tunnel)
        picked = next(
            (
                x for x in dicts
                if str(x.get("class") or "") == "boundary"
                or str(x.get("addresstype") or "").lower() in _ADMIN_ADDR_TYPES
            ),
            dicts[0],
        )
        addr = picked.get("address") if isinstance(picked.get("address"), dict) else {}
        cc = str(addr.get("country_code") or "").strip().upper()
        admin1 = str(addr.get("province") or addr.get("state") or addr.get("city") or "").strip()
        return GeoLocation(
            name=str(picked.get("name") or query).strip(),
            display_name=_format_nominatim_display(picked, query),
            latitude=float(picked["lat"]),
            longitude=float(picked["lon"]),
            country_code=cc,
            admin1=admin1,
        )
    return None


async def geocode_location(
    client: httpx.AsyncClient,
    query: str,
    *,
    timeout_seconds: float = 10.0,
) -> GeoLocation:
    clean = " ".join((query or "").split()).strip()[:60]
    if not clean:
        raise WeatherError("请提供有效的城市或地区名称")

    q_key = clean.lower()
    client_cache: OrderedDict[str, tuple[float, GeoLocation]] | None = None
    try:
        client_cache = _GEOCODE_CACHE.get(client)
        if client_cache is not None:
            cached = client_cache.get(q_key)
            if cached is not None:
                if cached[0] > time.monotonic():
                    client_cache.move_to_end(q_key)
                    return cached[1]
                client_cache.pop(q_key, None)
    except TypeError:
        client_cache = None

    def _store_geo(geo: GeoLocation) -> GeoLocation:
        try:
            bucket = _GEOCODE_CACHE.get(client)
            if bucket is None:
                bucket = OrderedDict()
                _GEOCODE_CACHE[client] = bucket
            bucket[q_key] = (time.monotonic() + _GEOCODE_CACHE_TTL, geo)
            bucket.move_to_end(q_key)
            while len(bucket) > _GEOCODE_CACHE_MAX:
                bucket.popitem(last=False)
        except TypeError:
            pass
        return geo

    has_cjk = bool(_CJK_RE.search(clean))
    if has_cjk:
        nom = await _geocode_nominatim(client, clean, has_cjk=True, timeout_seconds=timeout_seconds)
        if nom is not None:
            return _store_geo(nom)

    candidates = [clean]
    simplified = _simplify_cn_place(clean)
    if simplified and simplified != clean:
        candidates.append(simplified)

    results: list[dict[str, Any]] = []
    for cand in candidates:
        try:
            resp = await client.get(
                OPEN_METEO_GEOCODE_URL,
                params={"name": cand, "count": 5, "language": "zh", "format": "json"},
                timeout=timeout_seconds,
            )
        except httpx.TimeoutException as exc:
            raise WeatherError("查询城市坐标超时，请稍后再试") from exc
        except httpx.HTTPError as exc:
            raise WeatherError(f"查询城市坐标失败：{type(exc).__name__}") from exc
        if resp.status_code >= 400:
            raise WeatherError(f"城市查询接口异常（HTTP {resp.status_code}）")
        try:
            data = resp.json()
        except ValueError as exc:
            raise WeatherError("城市查询返回了无效数据") from exc
        raw_res = data.get("results") if isinstance(data, dict) else None
        if isinstance(raw_res, list) and raw_res:
            results = [r for r in raw_res if isinstance(r, dict)]
            if results:
                break

    if not results:
        if not has_cjk:
            nom = await _geocode_nominatim(client, clean, has_cjk=False, timeout_seconds=timeout_seconds)
            if nom is not None:
                return _store_geo(nom)
        raise WeatherError(f"没找到「{clean}」这个地方，换个常见城市或市区名试试（例如：深圳南山区、杭州余杭区、北京朝阳区）")

    picked = results[0]
    if has_cjk:
        for r in results:
            if str(r.get("country_code") or "").upper() == "CN":
                picked = r
                break

    name = str(picked.get("name") or clean).strip()
    admin1 = str(picked.get("admin1") or "").strip()
    cc = str(picked.get("country_code") or "").strip().upper()
    return _store_geo(
        GeoLocation(
            name=name,
            display_name=_format_display_name(name, admin1, cc),
            latitude=float(picked["latitude"]),
            longitude=float(picked["longitude"]),
            country_code=cc,
            admin1=admin1,
        )
    )


async def fetch_weather(
    client: httpx.AsyncClient,
    latitude: float,
    longitude: float,
    *,
    location_name: str,
    tz_name: str = "Asia/Shanghai",
    timeout_seconds: float = 12.0,
) -> WeatherReport:
    params = {
        "latitude": round(float(latitude), 4),
        "longitude": round(float(longitude), 4),
        "current": "temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m",
        "daily": "weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max,precipitation_sum,wind_speed_10m_max",
        "timezone": tz_name or "Asia/Shanghai",
        "forecast_days": 2,
    }
    try:
        resp = await client.get(OPEN_METEO_FORECAST_URL, params=params, timeout=timeout_seconds)
    except httpx.TimeoutException as exc:
        raise WeatherError("获取天气预报超时，请稍后重试") from exc
    except httpx.HTTPError as exc:
        raise WeatherError(f"获取天气预报失败：{type(exc).__name__}") from exc

    if resp.status_code >= 400:
        raise WeatherError(f"天气预报接口异常（HTTP {resp.status_code}）")
    try:
        data = resp.json()
    except ValueError as exc:
        raise WeatherError("天气接口返回了无效 JSON") from exc

    cur = data.get("current") if isinstance(data, dict) else None
    daily = data.get("daily") if isinstance(data, dict) else None
    if not isinstance(cur, dict) or not isinstance(daily, dict):
        raise WeatherError("天气数据缺少关键字段")

    dates = daily.get("time") or []
    codes = daily.get("weather_code") or []
    t_maxs = daily.get("temperature_2m_max") or []
    t_mins = daily.get("temperature_2m_min") or []
    p_probs = daily.get("precipitation_probability_max") or []
    p_sums = daily.get("precipitation_sum") or []
    w_maxs = daily.get("wind_speed_10m_max") or []
    if not dates or not codes:
        raise WeatherError("未获取到当日天气预报")

    def _day(idx: int) -> DayForecast:
        wcode = int(codes[idx]) if idx < len(codes) and codes[idx] is not None else 0
        lbl, emo = wmo_label_emoji(wcode)
        return DayForecast(
            date=str(dates[idx]),
            weather_code=wcode,
            label=lbl,
            emoji=emo,
            temp_max=float(t_maxs[idx]) if idx < len(t_maxs) and t_maxs[idx] is not None else 0.0,
            temp_min=float(t_mins[idx]) if idx < len(t_mins) and t_mins[idx] is not None else 0.0,
            precip_prob=int(p_probs[idx]) if idx < len(p_probs) and p_probs[idx] is not None else 0,
            precip_mm=float(p_sums[idx]) if idx < len(p_sums) and p_sums[idx] is not None else 0.0,
            wind_max=float(w_maxs[idx]) if idx < len(w_maxs) and w_maxs[idx] is not None else 0.0,
        )

    cur_code_raw = cur.get("weather_code")
    cur_lbl, cur_emo = wmo_label_emoji(int(cur_code_raw) if cur_code_raw is not None else 0)
    cur_t_raw = cur.get("temperature_2m")
    cur_t = float(cur_t_raw) if cur_t_raw is not None else 0.0
    app_t_raw = cur.get("apparent_temperature")
    app_t = float(app_t_raw) if app_t_raw is not None else cur_t
    hum_raw = cur.get("relative_humidity_2m")
    return WeatherReport(
        location_name=location_name,
        current_temp=cur_t,
        apparent_temp=app_t,
        humidity=int(hum_raw) if hum_raw is not None else 0,
        current_label=cur_lbl,
        current_emoji=cur_emo,
        today=_day(0),
        tomorrow=_day(1) if len(dates) > 1 and len(codes) > 1 else None,
    )


def _fmt_temp_int(val: float) -> str:
    n = int(round(float(val)))
    return "0" if n == 0 else str(n)


def _fmt_temp_1(val: float) -> str:
    v = float(val)
    return "0.0" if abs(v) < 0.05 else f"{v:.1f}"


def build_weather_tips(day: DayForecast) -> list[str]:
    tips: list[str] = []
    if day.is_snow:
        tips.append("今天有雪，出门穿防滑保暖，路上慢点走")
    elif day.is_rain_or_snow:
        tips.append("今天大概率有雨，出门记得带伞，别淋成落汤鸡")
    if (day.temp_max - day.temp_min) >= 10.0:
        tips.append("早晚温差挺大，顺手带件外套")
    if day.temp_max >= 35.0:
        tips.append("今天挺晒挺热，注意防晒多喝水")
    elif day.temp_min <= 5.0:
        tips.append("气温偏低，多穿点别硬扛")
    if day.wind_max >= 35.0:
        tips.append("风有点大，注意防风")
    return tips[:2]


def summarize_day(day: DayForecast) -> str:
    base = f"{day.emoji}{day.label} {_fmt_temp_int(day.temp_min)}~{_fmt_temp_int(day.temp_max)}°C"
    if day.is_rain_or_snow or day.precip_prob >= 30:
        base += f"（降水{day.precip_prob}%/{day.precip_mm:.1f}mm）"
    return base


def build_weather_fact_sheet(
    report: WeatherReport,
    *,
    mode: str,
    notify_time: str = "",
    enabled: bool = True,
) -> str:
    d = report.today
    lines = [
        f"地点：{report.location_name}",
        f"实况：{report.current_label}，{_fmt_temp_1(report.current_temp)}°C，体感 {_fmt_temp_1(report.apparent_temp)}°C，湿度 {report.humidity}%",
        (
            f"今天（{d.date}）：{d.label}，{_fmt_temp_int(d.temp_min)}~{_fmt_temp_int(d.temp_max)}°C，"
            f"降水概率 {d.precip_prob}%，降水量 {d.precip_mm:.1f}mm，最大风速 {d.wind_max:.0f}km/h"
            + ("（有雨雪）" if d.is_rain_or_snow else "")
        ),
    ]
    if report.tomorrow is not None:
        t = report.tomorrow
        lines.append(
            f"明天（{t.date}）：{t.label}，{_fmt_temp_int(t.temp_min)}~{_fmt_temp_int(t.temp_max)}°C，"
            f"降水概率 {t.precip_prob}%，降水量 {t.precip_mm:.1f}mm"
            + ("（有雨雪）" if t.is_rain_or_snow else "")
        )
    if enabled:
        mode_lbl = WEATHER_MODE_LABELS.get(mode, mode)
        time_part = f"，每天 {notify_time}" if notify_time else ""
        lines.append(f"提醒设置：{mode_lbl}{time_part}")
    else:
        lines.append("提醒设置：当前已关闭")
    return "\n".join(lines)


def format_weather_card(
    report: WeatherReport,
    *,
    mode: str = "",
    notify_time: str = "",
    enabled: bool = True,
    show_sub: bool = False,
) -> str:
    d = report.today
    title = f"{d.emoji} {report.location_name}"
    if show_sub:
        if enabled and mode:
            mode_lbl = WEATHER_MODE_LABELS.get(mode, mode)
            time_part = f" · {notify_time}" if notify_time else ""
            title += f"（{mode_lbl}{time_part}）"
        elif not enabled:
            title += "（提醒已关闭）"
    lines = [
        title,
        f"实况：{report.current_label} {_fmt_temp_1(report.current_temp)}°C（体感 {_fmt_temp_1(report.apparent_temp)}°C · 湿度 {report.humidity}%）",
        f"今天：{summarize_day(d)}",
    ]
    if report.tomorrow is not None:
        lines.append(f"明天：{summarize_day(report.tomorrow)}")
    return "\n".join(lines)


def default_weather_remark(
    report: WeatherReport,
    *,
    scene: str = "query",
    notify_time: str = "",
) -> str:
    tips = build_weather_tips(report.today)
    body = "，".join(tips) + "。" if tips else "今天天气还算舒服，出门不用太操心。"
    if scene == "setup" and notify_time:
        return f"行，记下了，每天 {notify_time} 喊你看天气。{body}"
    return body


def format_weather_push(report: WeatherReport, *, mode: str) -> str:
    card = format_weather_card(report, mode=mode, show_sub=False)
    remark = default_weather_remark(report, scene="push")
    return f"{card}\n\n{remark}"


def format_weather_reply(
    report: WeatherReport,
    *,
    mode: str,
    notify_time: str,
    enabled: bool,
    header: str = "",
) -> str:
    card = format_weather_card(
        report,
        mode=mode,
        notify_time=notify_time,
        enabled=enabled,
        show_sub=True,
    )
    remark = default_weather_remark(
        report,
        scene="setup" if header else "query",
        notify_time=notify_time if enabled else "",
    )
    return f"{card}\n\n{remark}"
