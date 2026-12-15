from __future__ import annotations

import hashlib
import re
import xml.etree.ElementTree as ET
from dataclasses import dataclass

import httpx

from ..matcher import clean_text, extract_tweet_id, match_reset_announcement, normalize_url, strip_html
from ..models import Confidence, Product, ResetEvent
from ..store import SourceState
from .base import BaseFetcher, parse_timestamp

_DOCTYPE_RE = re.compile(rb"<!DOCTYPE\b(?:\[[^\]]*\]|[^\[>])*>", re.IGNORECASE | re.DOTALL)


def _local_name(tag: str) -> str:
    if "}" in tag:
        return tag.split("}", 1)[1].lower()
    return tag.lower()


def _child_text(elem: ET.Element, *names: str) -> str:
    wanted = {n.lower() for n in names}
    for child in elem:
        if _local_name(child.tag) in wanted:
            text = "".join(child.itertext()).strip()
            if text:
                return text
    return ""


def _atom_link(entry: ET.Element) -> str:
    fallback = ""
    for child in entry:
        if _local_name(child.tag) != "link":
            continue
        href = (child.attrib.get("href") or "").strip()
        rel = (child.attrib.get("rel") or "alternate").strip().lower()
        if not href:
            href = (child.text or "").strip()
        if href and rel == "alternate":
            return href
        if href and not fallback:
            fallback = href
    return fallback


def _atom_author(entry: ET.Element) -> str:
    for child in entry:
        if _local_name(child.tag) == "author":
            name = _child_text(child, "name")
            if name:
                return name
            txt = (child.text or "").strip()
            if txt:
                return txt
    return _child_text(entry, "creator", "author")


@dataclass(slots=True)
class RawFeedEntry:
    entry_id: str
    title: str
    summary: str
    link: str
    published: str
    author: str


def parse_feed_xml(raw_bytes: bytes) -> list[RawFeedEntry]:
    """Parse RSS 2.0 / Atom 1.0 XML bytes safely into RawFeedEntry items."""
    sanitized = _DOCTYPE_RE.sub(b"", raw_bytes) if b"<!" in raw_bytes else raw_bytes
    root = ET.fromstring(sanitized)
    root_name = _local_name(root.tag)
    entries: list[RawFeedEntry] = []

    if root_name == "feed":  # Atom 1.0
        for child in root:
            if _local_name(child.tag) != "entry":
                continue
            title = strip_html(_child_text(child, "title"))
            link = _atom_link(child)
            entry_id = _child_text(child, "id") or link or title
            summary_raw = _child_text(child, "summary", "content")
            published = _child_text(child, "published", "updated", "date")
            author = clean_text(_atom_author(child), max_len=80)
            entries.append(
                RawFeedEntry(
                    entry_id=entry_id.strip(),
                    title=clean_text(title, max_len=200),
                    summary=clean_text(strip_html(summary_raw), max_len=500),
                    link=link.strip(),
                    published=published.strip(),
                    author=author,
                )
            )
        return entries

    # RSS 2.0 or RSS 1.0 (RDF)
    item_nodes: list[ET.Element] = []
    for elem in root.iter():
        if _local_name(elem.tag) == "item":
            item_nodes.append(elem)

    for item in item_nodes:
        title = strip_html(_child_text(item, "title"))
        link = _child_text(item, "link") or _atom_link(item)
        guid = _child_text(item, "guid", "id") or link or title
        desc = _child_text(item, "description", "encoded", "summary", "content")
        pub = _child_text(item, "pubdate", "date", "published", "updated")
        author = clean_text(_child_text(item, "creator", "author"), max_len=80)
        entries.append(
            RawFeedEntry(
                entry_id=guid.strip(),
                title=clean_text(title, max_len=200),
                summary=clean_text(strip_html(desc), max_len=500),
                link=link.strip(),
                published=pub.strip(),
                author=author,
            )
        )
    return entries


class RSSFetcher(BaseFetcher):
    """Generic RSS 2.0 / Atom 1.0 fetcher with bilingual reset rule matching."""

    def build_headers(self, state: SourceState | None) -> dict[str, str]:
        headers = super().build_headers(state)
        headers["Accept"] = "application/rss+xml, application/atom+xml, application/xml, text/xml;q=0.9, */*;q=0.8"
        return headers

    def parse_response(self, response: httpx.Response) -> tuple[list[ResetEvent], int]:
        raw_entries = parse_feed_xml(response.content)
        skip_filter = bool(self.source.options.get("skip_keyword_filter", False))
        default_product_raw = self.source.options.get("default_product")
        default_product: Product | None = (
            str(default_product_raw).strip().lower() if default_product_raw else None  # type: ignore[assignment]
        )

        events: list[ResetEvent] = []
        for entry in raw_entries:
            if not entry.title and not entry.summary:
                continue

            if skip_filter:
                product: Product = default_product or "unknown"
                confidence: Confidence = "high" if self.source.tier == "official" else "medium"
                reasons = ["skip_keyword_filter"]
            else:
                outcome = match_reset_announcement(
                    title=entry.title,
                    summary=entry.summary,
                    tier=self.source.tier,
                    default_product=default_product,
                )
                if not outcome.matched:
                    continue
                product = outcome.product
                confidence = outcome.confidence
                reasons = outcome.reasons

            raw_key = entry.entry_id or entry.link or f"{entry.title}|{entry.published}"
            if len(raw_key) > 120:
                raw_key = hashlib.sha256(raw_key.encode("utf-8")).hexdigest()[:24]
            published_at, is_fb = parse_timestamp(entry.published)
            tweet_id = extract_tweet_id(entry.link, entry.entry_id, entry.summary)

            events.append(
                ResetEvent(
                    fingerprint=f"{self.source.name}:{raw_key}",
                    source_name=self.source.name,
                    source_label=self.source.label,
                    tier=self.source.tier,
                    product=product,
                    title=entry.title or entry.summary[:120],
                    summary=entry.summary,
                    published_at=published_at,
                    published_is_fallback=is_fb,
                    url=entry.link,
                    original_url=entry.link,
                    canonical_url=normalize_url(entry.link),
                    tweet_id=tweet_id,
                    author=entry.author,
                    event_kind="announcement",
                    confidence=confidence,
                    match_reasons=reasons,
                )
            )

        return events, len(raw_entries)
