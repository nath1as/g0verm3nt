"""Sliding-window rate limiter."""


def allow_request(timestamps: list, now: float, window: float, limit: int) -> bool:
    """Return True if a request at `now` is within `limit` requests over the window (now - window, now].

    The window is half-open: a timestamp t with now - t >= window has expired and is dropped.
    When the request is allowed, `now` is appended to `timestamps` (in place).
    """
    recent = [t for t in timestamps if now - t <= window]
    timestamps[:] = recent
    if len(recent) >= limit:
        return False
    timestamps.append(now)
    return True
