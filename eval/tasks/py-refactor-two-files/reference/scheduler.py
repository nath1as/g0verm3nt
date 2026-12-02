"""When the next run happens."""
from durations import parse_duration


def next_run(now: int, every: str) -> int:
    """`now` is a Unix time in seconds; `every` is a duration such as '15m'."""
    return now + parse_duration(every)
