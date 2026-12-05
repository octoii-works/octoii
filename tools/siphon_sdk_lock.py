#!/usr/bin/env python3
"""Print the Siphon ABI v1 artifact pin for a staged deployment."""

import argparse
import hashlib
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("library", type=Path)
    library = parser.parse_args().library
    if library.name not in {"libsiphon.a", "libsiphon.dylib", "libsiphon.so"}:
        parser.error("expected libsiphon.a, libsiphon.dylib or libsiphon.so")
    digest = hashlib.sha256()
    with library.open("rb") as source:
        for block in iter(lambda: source.read(64 * 1024), b""):
            digest.update(block)
    print("siphon_abi_v1")
    print(f"sha256 {digest.hexdigest()}")


if __name__ == "__main__":
    main()
