# QorAtlas v1

QorAtlas is a local, trace-linked controller-motion search and comparison index:
find moments with similar stick motion across recorded DualSense Edge sessions.

It reads `hand_timeline.v0.jsonl` (schema `qorcap-hand-timeline/v0`) from finished
sessions, read-only, and writes its own sidecar files to a separate output folder.
It never changes the timeline or any receipt, and it makes no network calls.
DualSense Edge sessions only (`device_model` = `dualsense_edge`); other devices are refused.

Requirements: Python 3.11+ and NumPy. Nothing else.

## Commands

Run from this folder (`tools/qoratlas`):

```
python -m qoratlas index   <session_dir> --out <library_dir> [--force]
python -m qoratlas query   --from <session_id> --at <seconds> --library <library_dir>
                           [--axes aim|move|both] [--prefilter none|ads|fire|ads_fire]
                           [--button <name>] [--window 0.60..0.80] [--stride 0.20]
                           [--sessions <id,id>] [--scope cross|within|all]
                           [--top 5] [--rerank dtw|none] [--include-low-motion] [--json] [--save]
python -m qoratlas inspect <session_id> --library <library_dir> [--at <seconds>] [--source <session_dir>]
python -m qoratlas eval    --sessions-root <folder> --out <dir>
```

## Sidecars

Per session, in the library folder:

- `<session>.qoratlas.json`: manifest, schema `qoratlas.v0` (source SHA-256, segments with source row ranges, array hashes)
- `<session>.qoratlas.sig.npy`: float32 [N, 8], scaled stick position + velocity on a 100 Hz grid
- `<session>.qoratlas.ctx.npy`: float32 [N, 2], l2 and r2 in 0..1
- `<session>.qoratlas.btn.npy`: uint32 [N], buttons bitmask
- `<session>.qoratlas.t.npy`: int64 [N], grid time in t_us
- `qoratlas.library.json`: list of indexed sessions
- `queries/<id>.qoratlas.query.json`: saved query results, schema `qoratlas.query.v0`

## Search

1. Split on idle gaps >= 1.0 s, drop segments < 3.0 s, resample to 100 Hz.
2. Candidate windows every 0.20 s (default), 0.80 s long ([-0.25 s, +0.55 s] around the anchor).
3. Optional trigger/button pre-filter, then a low-motion gate (pos RMS < 0.05 and vel RMS < 0.10).
4. Stage 1: z-scored pos+vel L2 shortlist of 40 distinct moments (>= 1.5 s apart).
5. Stage 2: Sakoe-Chiba DTW rerank at 25 Hz, +/-160 ms band.

Axis modes: `aim` = right stick (rx, ry), `move` = left stick (lx, ly), `both` = all four.
Every hit lists session, segment, t_us range, source row numbers and source SHA-256.

## Evaluation

`eval` only accepts the two already-spent sessions `20261121-124027` and `20261121-112923`.
Any other session id stops it with exit code 6 before any session file is opened.

## Exit codes

0 ok, 2 bad input, 3 unsupported device, 4 output exists, 5 moment in or near an idle gap, 6 eval refused a non-spent session.

## Tests

```
python -m pytest -q tests
```
