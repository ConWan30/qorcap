"""QorAtlas command line: index, query, inspect, eval."""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import sys
from pathlib import Path

from . import __version__
from .core import BUTTON_BITS, low_motion_flags
from .errors import EXIT_BAD_INPUT, QorAtlasError
from .evaluate import SPENT_SESSIONS, canonical_bytes, guard_sessions, run_eval
from .search import PREFILTERS, QuerySpec, extract_query, run_query
from .store import (
    index_session, list_library, load_index, resolve_timeline, safe_write_bytes,
    sha256_file, validate_output_dir, validate_session_id,
)

QUERY_NOTE = "Similar stick motion between recorded moments. A search result, not a judgement about play."


def _parser():
    p = argparse.ArgumentParser(prog="qoratlas", description=
                                "Find moments with similar stick motion across recorded DualSense Edge sessions.")
    p.add_argument("--version", action="version", version=f"qoratlas {__version__}")
    sub = p.add_subparsers(dest="cmd", required=True)

    pi = sub.add_parser("index", help="build qoratlas.v0 sidecars for one finished session")
    pi.add_argument("session", help="session folder containing hand_timeline.v0.jsonl")
    pi.add_argument("--out", required=True, help="separate output folder for sidecars")
    pi.add_argument("--force", action="store_true", help="rebuild if the index exists")

    pq = sub.add_parser("query", help="find moments with similar stick motion")
    pq.add_argument("--from", dest="source", required=True, help="query session id")
    pq.add_argument("--at", dest="at", type=float, required=True, help="anchor seconds on the session clock (t_us / 1e6)")
    pq.add_argument("--library", required=True)
    pq.add_argument("--axes", choices=("aim", "move", "both"), default="both")
    pq.add_argument("--prefilter", choices=PREFILTERS, default="none")
    pq.add_argument("--button", default=None, help="button name, e.g. circle")
    pq.add_argument("--window", type=float, default=0.80)
    pq.add_argument("--stride", type=float, default=0.20)
    pq.add_argument("--sessions", default=None, help="comma-separated target session ids")
    pq.add_argument("--scope", choices=("cross", "within", "all"), default="cross")
    pq.add_argument("--top", type=int, default=5)
    pq.add_argument("--rerank", choices=("dtw", "none"), default="dtw")
    pq.add_argument("--include-low-motion", action="store_true")
    pq.add_argument("--json", action="store_true")
    pq.add_argument("--save", action="store_true", help="write queries/<id>.qoratlas.query.json in the library")

    pn = sub.add_parser("inspect", help="show an index summary, or one window's motion")
    pn.add_argument("session_id")
    pn.add_argument("--library", required=True)
    pn.add_argument("--at", dest="at", type=float, default=None)
    pn.add_argument("--window", type=float, default=0.80)
    pn.add_argument("--source", default=None, help="optional session folder to recheck the source SHA-256")

    pe = sub.add_parser("eval", help="deterministic evaluation on the two already-spent sessions")
    pe.add_argument("--sessions-root", required=True, help="folder holding the spent session folders")
    pe.add_argument("--sessions", default=None, help="comma-separated session ids (default: the two spent sessions)")
    pe.add_argument("--out", required=True)
    return p


def _cmd_index(a):
    m = index_session(a.session, a.out, force=a.force)
    s = m["stats"]
    print(f"indexed {m['session_id']}: in_rows={m['source']['in_rows']} segments={len(m['segments'])} "
          f"grid_samples={s['grid_samples']} duration_s={s['duration_s']} source_sha256={m['source']['sha256']}")
    print(f"wrote {Path(a.out) / (m['session_id'] + '.qoratlas.json')}")
    return 0


def _cmd_query(a):
    if not math.isfinite(a.at):
        raise QorAtlasError("--at must be a finite number", EXIT_BAD_INPUT)
    source_id = validate_session_id(a.source, "--from")
    spec = QuerySpec(axes=a.axes, prefilter=a.prefilter, button=a.button, window_s=a.window,
                     stride_s=a.stride, scope=a.scope, rerank=a.rerank, top=a.top,
                     include_low_motion=a.include_low_motion)
    spec.validate()
    src = load_index(a.library, source_id)
    ids = (
        [validate_session_id(s.strip(), "--sessions") for s in a.sessions.split(",")]
        if a.sessions
        else list_library(a.library)
    )
    targets = [load_index(a.library, s) for s in ids]
    res = run_query(src, a.at, targets, spec)
    qid = hashlib.sha256(json.dumps({"s": a.source, "t": a.at, "axes": a.axes, "pf": a.prefilter,
                                     "b": a.button, "w": a.window, "st": a.stride, "sc": a.scope,
                                     "r": a.rerank, "top": a.top, "ids": sorted(ids)},
                                   sort_keys=True).encode()).hexdigest()[:12]
    doc = {
        "schema": "qoratlas.query.v0",
        "query_id": qid,
        "query": {"session_id": a.source, "anchor_s": a.at, "window_s": a.window, "axes": a.axes,
                  "prefilter": a.prefilter, "button": a.button, "scope": a.scope,
                  "rerank": a.rerank, "stride_s": a.stride, "top": a.top,
                  "include_low_motion": a.include_low_motion, "targets": sorted(ids)},
        "query_low_motion": res["query_low_motion"],
        "low_motion_skipped": res["stats"]["low_motion_skipped"],
        "prefilter_removed": res["stats"]["prefilter_removed"],
        "hits": res["hits"],
        "note": QUERY_NOTE,
    }
    if a.save:
        lib_dir = validate_output_dir(Path(a.library), label="--library")
        qd = validate_output_dir(lib_dir / "queries", label="queries directory")
        qd.mkdir(parents=True, exist_ok=True)
        safe_write_bytes(
            qd / f"{qid}.qoratlas.query.json",
            (json.dumps(doc, indent=2, sort_keys=True) + "\n").encode("utf-8"),
        )
    if a.json:
        print(json.dumps(doc, indent=2, sort_keys=True))
    else:
        print(f"query {a.source} @ {a.at:.3f}s axes={a.axes} prefilter={a.prefilter} scope={a.scope} rerank={a.rerank}")
        if doc["query_low_motion"]:
            print("note: the query moment is low motion; sticks alone may not separate still poses. "
                  "Consider --prefilter ads|fire|ads_fire or --button.")
        if a.axes == "both":
            print("hint: for right-stick motion, --axes aim avoids left-stick movement dominating.")
        print(f"low-motion windows skipped: {doc['low_motion_skipped']}; removed by pre-filter: {doc['prefilter_removed']}")
        print(f"{'rank':>4}  {'session':<16} {'seg':>3} {'anchor_s':>10} {'l2':>9} {'dtw':>9}  source_rows")
        for h in doc["hits"]:
            dtw = f"{h['dtw_distance']:.4f}" if h["dtw_distance"] is not None else "-"
            print(f"{h['rank']:>4}  {h['session_id']:<16} {h['segment']:>3} {h['anchor_s']:>10.3f} "
                  f"{h['l2_distance']:>9.4f} {dtw:>9}  {h['source_rows'][0]}-{h['source_rows'][1]}")
        if not doc["hits"]:
            print("no candidate windows left after filters")
    return 0


def _cmd_inspect(a):
    session_id = validate_session_id(a.session_id, "session_id")
    if a.at is not None and not math.isfinite(a.at):
        raise QorAtlasError("--at must be a finite number", EXIT_BAD_INPUT)
    idx = load_index(a.library, session_id)
    m = idx.manifest
    out = {
        "session_id": idx.session_id,
        "schema": m["schema"],
        "segments": len(m["segments"]),
        "grid_samples": int(len(idx.sig)),
        "source_sha256": m["source"]["sha256"],
        "device_model": m["source"]["device_model"],
        "arrays": {k: v["sha256"] for k, v in sorted(m["arrays"].items())},
    }
    if a.source:
        src = resolve_timeline(a.source)
        out["source_sha256_matches"] = sha256_file(src) == m["source"]["sha256"]
    if a.at is not None:
        seg, start, win, _ = extract_query(idx, a.at, a.window)
        s0 = idx.seg_slice(seg).start + start
        w = slice(s0, s0 + win)
        info = {"anchor_s": a.at, "segment": seg["seg"], "window_s": a.window,
                "source_rows_segment": [seg["row_start"], seg["row_end"]]}
        for axes in ("aim", "move", "both"):
            low, pr, vr = low_motion_flags(idx.pos[w][None], idx.vel[w][None], axes)
            info[axes] = {"pos_rms": round(float(pr[0]), 4), "vel_rms": round(float(vr[0]), 4),
                          "low_motion": bool(low[0])}
        import numpy as np
        info["l2_frac_over_0.5"] = round(float(np.mean(idx.ctx[w, 0] > 0.5)), 3)
        info["r2_frac_over_0.5"] = round(float(np.mean(idx.ctx[w, 1] > 0.5)), 3)
        b = int(np.bitwise_or.reduce(idx.btn[w].astype(np.uint32))) if win else 0
        info["buttons_seen"] = [n for n, bit in BUTTON_BITS.items() if (b >> bit) & 1]
        out["window"] = info
    print(json.dumps(out, indent=2, sort_keys=True))
    return 0


def _fmt(s):
    return f"{s['p1']:.3f} / {s['p5']:.3f} / {s['mrr']:.3f}"


def _cmd_eval(a):
    sessions = [s.strip() for s in a.sessions.split(",")] if a.sessions else None
    if sessions:
        guard_sessions(sessions)
    res = run_eval(a.sessions_root, a.out, sessions)
    forbidden = tuple(Path(a.sessions_root) / sid for sid in SPENT_SESSIONS)
    out = validate_output_dir(Path(a.out), forbidden_roots=forbidden, label="--out")
    data = canonical_bytes(res)
    safe_write_bytes(
        out / "eval_results.json",
        json.dumps(res, indent=2, sort_keys=True).encode("utf-8") + b"\n",
        forbidden_roots=forbidden,
    )
    safe_write_bytes(
        out / "eval_results.deterministic.json",
        data,
        forbidden_roots=forbidden,
    )

    lines = []
    lines.append("Pilot reproduction (0.80 s window, 0.10 s stride, no gate, no pre-filter), cross-session, P@1 / P@5 / MRR")
    lines.append(f"{'config':<26} | {'all 20':<21} | {'non-stick 12':<21} | {'kinematic 8':<21}")
    for name, r in res["pilot_reproduction"].items():
        c = r["cross_session"]
        lines.append(f"{name:<26} | {_fmt(c['overall']):<21} | {_fmt(c['non_stick_only']):<21} | {_fmt(c['stick_kinematic']):<21}")
    lines.append("")
    for name, c in res["reproduction_checks"].items():
        lines.append(f"check {name}: expected {c['expected']} got {c['got']} -> {'MATCH' if c['match'] else 'MISMATCH'}")
    lines.append(f"reproduction_pass: {res['reproduction_pass']}")
    lines.append("")
    lines.append("v1 settings, cross-session and within-session, P@1 / P@5 / MRR")
    lines.append(f"{'variant':<32} | {'cross all 20':<21} | {'cross non-stick':<21} | {'within all 20':<21}")
    for name, r in res["v1_settings"].items():
        c = r["cross_session"]
        w = r.get("within_session")
        lines.append(f"{name:<32} | {_fmt(c['overall']):<21} | {_fmt(c['non_stick_only']):<21} | "
                     f"{(_fmt(w['overall']) if w else '-'):<21}")
    lines.append("")
    lines.append(f"source_unchanged: {res['source_unchanged']}")
    for sid in SPENT_SESSIONS:
        lines.append(f"  {sid} sha256 {res['source_sha256_after'][sid]}")
    lines.append(f"deterministic_sha256 (latency fields excluded): {hashlib.sha256(data).hexdigest()}")
    text = "\n".join(lines) + "\n"
    safe_write_bytes(out / "eval_report.txt", text.encode("utf-8"), forbidden_roots=forbidden)
    print(text, end="")
    return 0 if res["reproduction_pass"] and res["source_unchanged"] else 1


def main(argv=None) -> int:
    a = _parser().parse_args(argv)
    try:
        if a.cmd == "index":
            return _cmd_index(a)
        if a.cmd == "query":
            return _cmd_query(a)
        if a.cmd == "inspect":
            return _cmd_inspect(a)
        if a.cmd == "eval":
            return _cmd_eval(a)
    except QorAtlasError as e:
        print(f"qoratlas: {e}", file=sys.stderr)
        return e.code
    return EXIT_BAD_INPUT
