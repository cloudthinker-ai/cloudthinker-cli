#!/usr/bin/env python3
"""Append the hand-written `ClientHooks` impl to the generated `cloudthinker-api` lib.rs.

The orphan rule keeps the impl inside the generated crate, and `make gen`
deletes that crate first, so the hook source lives in `client_hooks.rs` and
this step re-appends it. The hook adds `cyber_vocabulary=2` to every
`/api/v1/cyber/**` and `/api/v1/appsec/**` request, sends the CLI version and
command headers, and reports each call with its route template, read from the
committed snapshot into `ROUTES`. Idempotent.
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

HOOKS = Path(__file__).with_name("client_hooks.rs")
SNAPSHOT = Path(__file__).parent.parent / "openapi" / "cloudthinker-cli.json"
MARKER = "impl ClientHooks<()> for Client {"


def routes(body: str) -> str:
    spec = json.loads(SNAPSHOT.read_text())
    table: list[tuple[str, str]] = []
    for path, item in spec["paths"].items():
        for operation in item.values():
            if isinstance(operation, dict) and "operationId" in operation:
                name = re.sub(r"[^a-z0-9]+", "_", operation["operationId"].lower())
                if f'operation_id: "{name}"' not in body:
                    raise SystemExit(f"inject_client_hooks: no operation {name}")
                table.append((name, path))
    rows = "".join(f'    ("{name}", "{path}"),\n' for name, path in sorted(table))
    return f"\nconst ROUTES: &[(&str, &str)] = &[\n{rows}];\n"


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit("usage: inject_client_hooks.py <lib.rs>")
    path = Path(sys.argv[1])
    body = path.read_text()
    if MARKER in body:
        return
    path.write_text(body.rstrip("\n") + "\n" + HOOKS.read_text() + routes(body))
    print("inject_client_hooks: hooks appended")


if __name__ == "__main__":
    main()
