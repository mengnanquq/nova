"""Refuse to build a release tag that disagrees with Cargo's package version."""

import argparse
import tomllib
from pathlib import Path


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path)
    parser.add_argument('tag')
    args = parser.parse_args()
    with args.manifest.open('rb') as source:
        version = tomllib.load(source)['workspace']['package']['version']
    if not isinstance(version, str) or not version or args.tag != f'v{version}':
        parser.exit(1, 'Release tag must be v followed by the exact workspace version.\n')


if __name__ == '__main__':
    main()
