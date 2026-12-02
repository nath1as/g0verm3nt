"""Command line entry point."""
import sys


def parse_duration(text: str) -> int:
    """Turn '1h30m' into seconds. Units: h, m, s."""
    units = {"h": 3600, "m": 60, "s": 1}
    total, num = 0, ""
    for ch in text:
        if ch.isdigit():
            num += ch
        elif ch in units and num:
            total += int(num) * units[ch]
            num = ""
        else:
            raise ValueError(f"bad duration: {text!r}")
    if num:
        raise ValueError(f"bad duration: {text!r}")
    return total


def main(argv):
    print(parse_duration(argv[1]))


if __name__ == "__main__":
    main(sys.argv)
