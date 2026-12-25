"""Resident headless worker for EffectCraft unified Blender 3D rendering.

Reads newline-delimited JSON requests on stdin and replies with `@ec-bl <json>`
lines on stdout so Blender's own console output never corrupts the protocol.
"""

from __future__ import annotations

import json
import os
import sys
import traceback

_HERE = os.path.dirname(os.path.abspath(__file__))
if _HERE not in sys.path:
    sys.path.insert(0, _HERE)

import ec_blender_core  # noqa: E402

PREFIX = "@ec-bl "


def _reply(obj: dict) -> None:
    sys.stdout.write(PREFIX + json.dumps(obj, separators=(",", ":")) + "\n")
    sys.stdout.flush()


def main() -> None:
    _reply({"ok": True, "ready": True})
    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
            res = ec_blender_core.handle_request(req, live_mode=False)
            _reply(res)
            if res.get("shutdown"):
                break
        except Exception as exc:
            _reply({"ok": False, "error": str(exc), "trace": traceback.format_exc()})


if __name__ == "__main__":
    main()
