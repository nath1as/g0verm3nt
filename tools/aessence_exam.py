"""Run the Aessence apple transfer exam from a sibling checkout."""
import argparse
import subprocess
import sys
from pathlib import Path


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path, help='new directory for checkpoints and results')
    parser.add_argument('--aessence', type=Path, default=Path(__file__).resolve().parents[2] / 'aessence')
    args = parser.parse_args()
    experiment = args.aessence / 'apple_exam.py'
    if not experiment.is_file():
        parser.error(f'Cannot find {experiment}. Supply the checkout with --aessence.')
    sys.exit(subprocess.call([sys.executable, experiment, args.output]))
