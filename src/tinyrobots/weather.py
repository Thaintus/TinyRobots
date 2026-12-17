from __future__ import annotations

import re
import time
import weakref
import zlib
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


_SNOW_REMARKS = (
    "今天有雪，鞋底防滑点，出门提前留几分钟慢慢走。",
    "下雪天路面滑，穿暖和点也别走太急，安全第一。",
    "雪天又冷又滑，帽子手套都带上，路上多留神脚下。",
    "飘雪的天最容易冻手冻脚，裹严实再出门，赶路别太冲。",
)
_RAIN_REMARKS = (
    "今天大概率有雨，包里顺手带伞，别等下起来干瞪眼。",
    "有雨的天鞋容易湿，挑双耐造点的鞋，出门也别忘带伞。",
    "出门记得带伞，雨天路滑早晚能见度也差些，慢点走。",
    "看预报今天要淋点雨，提前带伞出门，省得半路淋成落汤鸡。",
)
_FREEZE_SUNNY_REMARKS = (
    "别看太阳挂着挺亮堂，体感零下可一点不含糊，围巾拉链都拉紧点。",
    "纯属“假暖和”的晴冷天，风吹脸上照样刮皮，羽绒服别客气。",
    "阳光看着骗人，其实外头冷得直哈白气，出门手套最好带上。",
    "这种大晴冷天最容易穿少，看着亮堂实则冻耳朵，裹厚实点。",
    "今天是典型的晴但刺骨，出门先喝口热乎的再冲，别靠抖取暖。",
)
_FREEZE_GLOOMY_REMARKS = (
    "又阴又冻的体感真挺考验人，厚羽绒服配围巾安排上，别跟冷风较劲。",
    "这温度配上阴天看着就冷，出门全副武装，能躲屋里就少在风口吹。",
    "体感已经钻进零下了，手揣兜里别露外头，早起出门多穿一层准没错。",
    "今儿冷空气存在感拉满，秋裤厚外套都别省，路上走快点暖和暖和。",
    "外面冻得挺扎实，脖子手腕护好了，别为了利落少穿那一件。",
)
_CHILLY_REMARKS = (
    "早晚挺凉飕飕的，外套里面多叠一件，风吹着不至于透心凉。",
    "气温还是偏凉，出门顺手抓件厚点的外套，早起通勤别着凉。",
    "这天待在风口挺凉的，穿暖和点，中午暖和些再脱也不迟。",
    "冷意挺明显的，出门拉链拉好，喝杯热豆浆或热茶暖暖胃挺合适。",
    "温度不高，穿衣服宁可厚一点也别赌自己扛冻，舒服最重要。",
)
_HOT_REMARKS = (
    "今天挺晒挺热，防晒和冰水都备上，中午尽量少往大太阳底下钻。",
    "高温天出门跟进桑拿似的，多补水，能走阴凉处就别硬晒。",
    "今儿热得挺实在，穿轻薄透气的，空调房进出也别贪凉过头。",
    "太阳毒温度高，出门戴个帽子或打把伞，记得多喝点水。",
)
_SWING_REMARKS = (
    "早晚温差拉得挺开，洋葱式叠穿最稳妥，中午热了脱、晚上冷了套。",
    "早起冻手、中午暖和，带件好穿脱的外套最省心。",
    "一天里温差不小，早出晚归的话别光看最高温穿衣服。",
    "早晚和午后像两个季节，顺手带件外套兜底准没错。",
)
_WINDY_REMARKS = (
    "今天风不小，穿件防风外层，发型什么的就随缘吧。",
    "外头风刮得挺起劲，防风外套安排上，骑车或走路慢点。",
    "大风天体感会比温度更冷一截，衣领拉好别灌风。",
    "风力挺明显，出门注意防风，帽子戴牢省得追着跑。",
)
_COMFORT_REMARKS = (
    "今天温度和天气都挺友好，正常穿衣就行，出门心情都能松快点。",
    "难得挺舒服的天，不用太纠结穿啥，中午顺便出去透透气不错。",
    "天气稳稳当当的，没啥折腾人的地方，按平时习惯穿就妥。",
    "今天气候挺温和，出门不用全副武装，轻装上阵刚刚好。",
)


def _pick_variant(pool: tuple[str, ...], seed_key: str) -> str:
    idx = zlib.crc32(seed_key.encode("utf-8")) % len(pool)
    return pool[idx]


def build_weather_tips(day: DayForecast) -> list[str]:
    seed = f"{day.date}:{day.weather_code}"
    tips: list[str] = []
    if day.is_snow:
        tips.append(_pick_variant(_SNOW_REMARKS, seed + ":snow").rstrip("。"))
    elif day.is_rain_or_snow:
        tips.append(_pick_variant(_RAIN_REMARKS, seed + ":rain").rstrip("。"))
    if (day.temp_max - day.temp_min) >= 10.0:
        tips.append(_pick_variant(_SWING_REMARKS, seed + ":swing").rstrip("。"))
    if day.temp_max >= 35.0:
        tips.append(_pick_variant(_HOT_REMARKS, seed + ":hot").rstrip("。"))
    elif day.temp_min <= -3.0:
        tips.append(_pick_variant(_FREEZE_GLOOMY_REMARKS, seed + ":freeze").rstrip("。"))
    elif day.temp_min <= 5.0:
        tips.append(_pick_variant(_CHILLY_REMARKS, seed + ":cold").rstrip("。"))
    if day.wind_max >= 35.0:
        tips.append(_pick_variant(_WINDY_REMARKS, seed + ":wind").rstrip("。"))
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
    d = report.today
    seed = f"{d.date}|{report.location_name}|{scene}"
    is_sunny_now = report.current_label in ("晴", "大部晴朗")
    if d.is_snow:
        primary = _pick_variant(_SNOW_REMARKS, seed + "|snow")
    elif d.is_rain_or_snow:
        primary = _pick_variant(_RAIN_REMARKS, seed + "|rain")
    elif d.temp_max >= 35.0:
        primary = _pick_variant(_HOT_REMARKS, seed + "|hot")
    elif report.apparent_temp <= -5.0 or d.temp_min <= -3.0:
        pool = _FREEZE_SUNNY_REMARKS if is_sunny_now else _FREEZE_GLOOMY_REMARKS
        primary = _pick_variant(pool, seed + "|freeze")
    elif (d.temp_max - d.temp_min) >= 10.0:
        primary = _pick_variant(_SWING_REMARKS, seed + "|swing")
    elif d.temp_min <= 5.0:
        primary = _pick_variant(_CHILLY_REMARKS, seed + "|chilly")
    elif d.wind_max >= 35.0:
        primary = _pick_variant(_WINDY_REMARKS, seed + "|wind")
    else:
        primary = _pick_variant(_COMFORT_REMARKS, seed + "|ok")

    extra = ""
    if d.wind_max >= 35.0 and primary not in _WINDY_REMARKS:
        extra = "另外今天风挺大，外层挑防风点的。"
    elif report.tomorrow is not None:
        tmr = report.tomorrow
        delta = tmr.temp_max - d.temp_max
        if not d.is_rain_or_snow and tmr.is_snow:
            extra = "顺带提一嘴，明天预报有雪，提前把保暖鞋找出来。"
        elif not d.is_rain_or_snow and tmr.is_rain_or_snow:
            extra = "明天看样子要变天下雨，伞记得放顺手的地方。"
        elif delta >= 4.0:
            extra = "好消息是明天能回暖一点，先扛过今天。"
        elif delta <= -4.0:
            extra = "明天还要再降一波温，厚衣服别急着收。"

    body = f"{primary}{extra}"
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
