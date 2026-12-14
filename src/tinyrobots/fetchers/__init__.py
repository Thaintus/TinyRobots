from __future__ import annotations

from ..config import SourceConfig
from .aihot import AIHotFetcher
from .antigravity_resets import AntigravityResetsFetcher
from .base import BaseFetcher
from .json_api import JsonApiFetcher
from .resetbeacon import ResetBeaconFetcher
from .rss import RSSFetcher
from .v2ex import V2EXFetcher

FETCHER_REGISTRY: dict[str, type[BaseFetcher]] = {
    "antigravity_resets": AntigravityResetsFetcher,
    "resetbeacon": ResetBeaconFetcher,
    "aihot": AIHotFetcher,
    "v2ex": V2EXFetcher,
    "rss": RSSFetcher,
    "atom": RSSFetcher,
    "json_api": JsonApiFetcher,
}


def create_fetcher(source: SourceConfig) -> BaseFetcher:
    cls = FETCHER_REGISTRY.get(source.type)
    if cls is None:
        supported = ", ".join(sorted(FETCHER_REGISTRY))
        raise ValueError(f"Unsupported source type {source.type!r} for {source.name!r}. Supported: {supported}")
    return cls(source)


__all__ = [
    "BaseFetcher",
    "FETCHER_REGISTRY",
    "create_fetcher",
]
