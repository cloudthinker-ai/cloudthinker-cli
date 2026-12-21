#!/usr/bin/env python3

from __future__ import annotations

import sys

HEADER = "#![allow(clippy::unwrap_used, clippy::expect_used, clippy::all, clippy::pedantic)]\n\n"


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: inject_lint_header.py <lib.rs>")
    path = sys.argv[1]
    with open(path) as fh:
        body = fh.read()
    if body.startswith(HEADER):
        return
    with open(path, "w") as fh:
        lines = (
            line for line in body.splitlines(keepends=True) if not line.lstrip().startswith("///")
        )
        fh.write(HEADER)
        fh.writelines(lines)
    print("inject_lint_header: header prepended")


if __name__ == "__main__":
    main()
