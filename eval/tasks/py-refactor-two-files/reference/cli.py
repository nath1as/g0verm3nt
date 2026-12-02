"""Command line entry point."""
import sys

from durations import parse_duration


def main(argv):
    print(parse_duration(argv[1]))


if __name__ == "__main__":
    main(sys.argv)
