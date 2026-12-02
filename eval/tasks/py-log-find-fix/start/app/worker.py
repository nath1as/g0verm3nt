"""Runs scheduled jobs."""
from app import settings


def retry_limit() -> int:
    """How many times a failed job is retried."""
    return settings.RETRY["limit"]


def backoff_seconds(attempt: int) -> int:
    """Seconds to wait before retry number `attempt` (1-based)."""
    return settings.RETRY["backoff_s"] * attempt


def run_job(name: str, action) -> str:
    limit = retry_limit()
    for attempt in range(1, limit + 2):
        try:
            action()
            return "ok"
        except RuntimeError:
            if attempt > limit:
                return "failed"
    return "failed"
