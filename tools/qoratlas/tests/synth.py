"""Synthetic DualSense Edge hand timelines for tests (no real session data)."""

from __future__ import annotations

import json
import math
from pathlib import Path


def write_session(root: Path, session_id: str, device_model: str = "dualsense_edge",
                  seconds: float = 12.0, hz: float = 200.0, seed: int = 1,
                  idle_gap_s: float = 0.0, still: bool = False) -> Path:
    d = root / session_id
    d.mkdir(parents=True, exist_ok=True)
    lines = [{"type": "header", "schema": "qorcap-hand-timeline/v0", "device_model": device_model,
              "transport": "usb-hid", "analog_min_gap_us": 4000,
              "clock_domain": "qorcap-engine-instant-us", "t_us": 0}]
    n = int(seconds * hz)
    t = 300_000
    step = int(1e6 / hz)
    for i in range(n):
        x = i / hz
        if still:
            lx = ly = rx = ry = 128
        else:
            lx = int(128 + 90 * math.sin(2 * math.pi * 0.7 * x + seed))
            ly = int(128 + 100 * math.sin(2 * math.pi * 0.3 * x + seed * 2))
            rx = int(128 + 70 * math.sin(2 * math.pi * 1.1 * x + seed * 3))
            ry = int(128 + 25 * math.sin(2 * math.pi * 1.7 * x + seed * 4))
        l2 = 255 if (int(x) % 4 == 1) else 0
        r2 = 255 if (int(x) % 4 == 1 and (i // 10) % 2 == 0) else 0
        buttons = 2 if (int(x * 2) % 5 == 0) else 0
        lines.append({"type": "in", "t_us": t, "lx": lx, "ly": ly, "rx": rx, "ry": ry,
                      "l2": l2, "r2": r2, "buttons": buttons, "device_model": device_model})
        t += step
        if idle_gap_s and i == n // 2:
            t += int(idle_gap_s * 1e6)
        if i % 50 == 0:
            lines.append({"type": "hb", "t_us": t})
    with open(d / "hand_timeline.v0.jsonl", "w", encoding="utf-8", newline="\n") as f:
        for r in lines:
            f.write(json.dumps(r) + "\n")
    return d
