from datetime import datetime, timedelta, timezone
from pathlib import Path

from tinyrobots.models import PushTarget, ResetEvent
from tinyrobots.store import Store


def _make_event(fp: str, **overrides: object) -> ResetEvent:
    base = dict(
        fingerprint=fp,
        source_name="antigravity_resets",
        source_label="AG Resets",
        tier="official",
        product="antigravity",
        title="Gemini quota reset",
        summary="Resetting Gemini quota for everyone!",
        published_at=datetime(2026, 12, 6, 10, 0, tzinfo=timezone.utc),
        url="https://x.com/_mohansolo/status/123456",
        original_url="https://x.com/_mohansolo/status/123456",
        canonical_url="https://x.com/_mohansolo/status/123456",
        tweet_id="123456",
        confidence="high",
    )
    base.update(overrides)
    return ResetEvent(**base)  # type: ignore[arg-type]


def test_store_source_state_and_etag_preservation(tmp_path: Path) -> None:
    store = Store(tmp_path / "test.db")
    try:
        t1 = datetime(2026, 12, 6, 10, 0, tzinfo=timezone.utc)
        store.record_source_success("s1", checked_at=t1, etag='"abc"', new_count=3, raw_count=10, duration_ms=120)
        st = store.get_source_state("s1")
        assert st.initialized is True
        assert st.etag == '"abc"'
        assert st.total_seen == 3

        # 304 preserves existing ETag
        t2 = t1 + timedelta(minutes=1)
        store.record_source_success("s1", checked_at=t2, etag=None, preserve_validators=True, duration_ms=40)
        st2 = store.get_source_state("s1")
        assert st2.etag == '"abc"'
        assert st2.consecutive_errors == 0

        store.record_source_error("s1", checked_at=t2, error="HTTP 503", duration_ms=80)
        st3 = store.get_source_state("s1")
        assert st3.consecutive_errors == 1
        assert st3.last_error == "HTTP 503"
    finally:
        store.close()


def test_store_subscribers_and_push_queue_retries(tmp_path: Path) -> None:
    store = Store(tmp_path / "test.db")
    try:
        assert store.add_subscriber("c2c", "u1", "me") is True
        assert store.add_subscriber("c2c", "u1", "me") is False
        assert len(store.list_subscribers()) == 1
        assert store.remove_subscriber("c2c", "u1") is True
        assert store.remove_subscriber("c2c", "u1") is False
        assert store.list_subscribers() == []
        assert store.add_subscriber("c2c", "u1") is True

        ev = _make_event("ag:1")
        assert store.save_event(ev, status="queued") is True
        assert store.save_event(ev, status="queued") is False

        target = PushTarget("c2c", "u1")
        now = datetime(2026, 12, 6, 10, 5, tzinfo=timezone.utc)
        assert store.enqueue_push(ev.fingerprint, target, now=now) is True
        assert store.enqueue_push(ev.fingerprint, target, now=now) is False

        due = store.fetch_due_pushes(now=now)
        assert len(due) == 1
        # Retry #1 backs off 30s
        st = store.mark_push_retry(
            due[0].queue_id,
            error="rate limit",
            attempts_so_far=0,
            max_retries=2,
            created_at=now,
            retry_window_hours=24,
            now=now,
        )
        assert st == "pending"
        assert store.fetch_due_pushes(now=now + timedelta(seconds=10)) == []

        due2 = store.fetch_due_pushes(now=now + timedelta(seconds=31))
        assert len(due2) == 1
        # Retry #2 hits max_retries=2 -> failed
        st2 = store.mark_push_retry(
            due2[0].queue_id,
            error="still failing",
            attempts_so_far=1,
            max_retries=2,
            created_at=now,
            retry_window_hours=24,
            now=now + timedelta(seconds=31),
        )
        assert st2 == "failed"
        store.refresh_event_push_status(ev.fingerprint)
        assert store.count_events().get("failed") == 1
    finally:
        store.close()
