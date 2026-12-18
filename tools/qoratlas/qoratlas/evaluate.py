"""Deterministic evaluation harness for the two already-spent DualSense Edge sessions.

Fail-closed: only 20261121-124027 and 20261121-112923 may be read. Any other
session id stops the harness with exit code 6 before any session file is opened.
"""

from __future__ import annotations

import hashlib
import json
import time
from pathlib import Path

import numpy as np

from .core import (
    DTW_BAND, DTW_DOWNSAMPLE, DTW_TOP_K, FS, HIT_TOL_S, NMS_RADIUS_S, SELF_EXCL_S,
    sakoe_chiba_dtw,
)
from .errors import EXIT_BAD_INPUT, EXIT_SEALED_SESSION, QorAtlasError
from .search import QuerySpec, candidate_windows, extract_query, run_query
from .store import (
    index_session, load_index, resolve_timeline, sha256_file,
    validate_output_dir, validate_output_file,
)

SPENT_SESSIONS = ("20261121-124027", "20261121-112923")
CATEGORIES = [
    ("ads_fire", "non-stick"),
    ("ads_peek_no_fire", "non-stick"),
    ("btn1_sprint_action", "non-stick"),
    ("fast_turn_right", "stick-kinematic"),
    ("fast_turn_left", "stick-kinematic"),
]

PILOT_REFERENCE = {
    "stick_z_pv__l2_dtw": {"p1": 0.400, "p5": 0.350, "mrr": 0.595,
                           "ads_fire": {"p1": 0.50, "mrr": 0.75}},
    "right_stick_pv__l2": {"p5": 0.440},
}


def guard_sessions(session_ids) -> None:
    bad = sorted({s for s in session_ids if s not in SPENT_SESSIONS})
    if bad:
        raise QorAtlasError(
            "eval refused: only the already-spent sessions "
            + ", ".join(SPENT_SESSIONS)
            + " may be used; not allowed: " + ", ".join(bad),
            EXIT_SEALED_SESSION)


def find_event_runs(tg, mask, min_dur_s, min_sep_s=2.5):
    min_len = max(1, int(round(min_dur_s * FS)))
    padded = np.concatenate(([False], mask, [False]))
    starts = np.where(padded[1:] & ~padded[:-1])[0]
    ends = np.where(~padded[1:] & padded[:-1])[0]
    ev = []
    for a, b in zip(starts, ends):
        if b - a >= min_len:
            t_ev = float(tg[a])
            if not ev or (t_ev - ev[-1]) >= min_sep_s:
                ev.append(t_ev)
    return ev


def ground_truth(idx, window_s=0.80):
    pre = int(round(0.25 / 0.80 * window_s * FS))
    post = int(round(window_s * FS)) - pre
    gt = {c: [] for c, _ in CATEGORIES}
    for seg in idx.segments:
        sl = idx.seg_slice(seg)
        tg = idx.grid_s(seg)
        pos = idx.pos[sl]
        l2 = idx.ctx[sl, 0]
        r2 = idx.ctx[sl, 1]
        bt = idx.btn[sl]
        lo = tg[0] + pre / FS
        hi = tg[-1] - post / FS
        inb = lambda lst: [t for t in lst if lo <= t <= hi]
        gt["ads_fire"].extend(inb(find_event_runs(tg, (l2 > 0.5) & (r2 > 0.5), 0.30)))
        gt["ads_peek_no_fire"].extend(inb(find_event_runs(tg, (l2 > 0.5) & (r2 < 0.08), 0.40)))
        gt["btn1_sprint_action"].extend(inb(find_event_runs(tg, ((bt & 2) != 0) & (l2 < 0.08) & (r2 < 0.08), 0.04)))
        gt["fast_turn_right"].extend(inb(find_event_runs(tg, (pos[:, 2] > 0.80) & (l2 < 0.08), 0.25)))
        gt["fast_turn_left"].extend(inb(find_event_runs(tg, (pos[:, 2] < -0.80) & (l2 < 0.08), 0.25)))
    return gt


def is_hit(t, gt, tol=HIT_TOL_S):
    return any(abs(t - g) <= tol for g in gt)


def chance_metrics(anchors, gt, n_trials=2000, seed=42):
    rel = np.array([is_hit(t, gt) for t in anchors], dtype=bool)
    rng = np.random.default_rng(seed)
    p1s, p5s, mrrs = [], [], []
    n = len(anchors)
    for _ in range(n_trials):
        picked = []
        for _try in range(60):
            i = int(rng.integers(0, n))
            if all(abs(anchors[i] - anchors[p]) >= NMS_RADIUS_S for p in picked):
                picked.append(i)
                if len(picked) == 5:
                    break
        flags = [bool(rel[p]) for p in picked]
        p1s.append(1.0 if flags and flags[0] else 0.0)
        p5s.append(sum(flags) / 5.0)
        rr = 0.0
        for rank, fl in enumerate(flags, 1):
            if fl:
                rr = 1.0 / rank
                break
        mrrs.append(rr)
    return {"chance_p1": round(float(np.mean(p1s)), 4), "chance_p5": round(float(np.mean(p5s)), 4),
            "chance_mrr": round(float(np.mean(mrrs)), 4)}


def pilot_search(q_sig, cols, target, anchors_c, W_all, method, exclude_t=None, top_k=5):
    """Pilot retrieval on one target session: L2, or L2 shortlist of 40 + DTW.

    anchors_c / W_all are the target's candidate windows (already axis-masked).
    """
    F = W_all.reshape(len(W_all), -1).astype(np.float32)
    qf = q_sig.reshape(-1).astype(np.float32)
    sq = np.sum(F * F, axis=1)
    d2 = np.maximum(sq + float(np.dot(qf, qf)) - 2.0 * (F @ qf), 0.0)
    d = np.sqrt(d2 / len(qf))

    def nms(scores, k):
        order = np.argsort(scores)
        sel = []
        for i in order:
            t = float(anchors_c[i])
            if exclude_t is not None and abs(t - exclude_t) <= SELF_EXCL_S:
                continue
            if any(abs(t - anchors_c[j]) < NMS_RADIUS_S for j in sel):
                continue
            sel.append(int(i))
            if len(sel) >= k:
                break
        return sel

    if method == "l2":
        sel = nms(d, top_k)
        return [(float(anchors_c[i]), float(d[i])) for i in sel]
    short = nms(d, DTW_TOP_K)
    q_ds = q_sig[::DTW_DOWNSAMPLE]
    rr = [(float(anchors_c[i]), sakoe_chiba_dtw(q_ds, W_all[i, ::DTW_DOWNSAMPLE], band=DTW_BAND)) for i in short]
    rr.sort(key=lambda x: x[1])
    return rr[:top_k]


def _score(hits, gt):
    flags = [is_hit(t, gt) for t, _ in hits]
    p1 = 1.0 if flags and flags[0] else 0.0
    p5 = sum(flags) / 5.0
    rr = 0.0
    for rank, fl in enumerate(flags, 1):
        if fl:
            rr = 1.0 / rank
            break
    return p1, p5, rr


def _agg(rows):
    def m(rs, k):
        return round(float(np.mean([r[k] for r in rs])), 3) if rs else None
    out = {"n": len(rows)}
    for k in ("p1", "p5", "mrr"):
        out[k] = m(rows, k)
    if rows and "chance_p1" in rows[0]:
        for k in ("chance_p1", "chance_p5", "chance_mrr"):
            out[k] = m(rows, k)
    return out


def _summarize(rows):
    return {
        "overall": _agg(rows),
        "non_stick_only": _agg([r for r in rows if r["type"] == "non-stick"]),
        "stick_kinematic": _agg([r for r in rows if r["type"] == "stick-kinematic"]),
        "by_category": {c: _agg([r for r in rows if r["category"] == c]) for c, _ in CATEGORIES},
    }


def _queries(sessions, gts):
    qs = []
    qid = 1
    for cat, typ in CATEGORIES:
        for sid in SPENT_SESSIONS:
            evs = gts[sid][cat]
            if not evs:
                raise QorAtlasError(f"no {cat} events in {sid}")
            i1 = max(0, int(round(0.25 * (len(evs) - 1))))
            i2 = min(len(evs) - 1, int(round(0.75 * (len(evs) - 1))))
            if i1 == i2 and len(evs) > 1:
                i2 = min(len(evs) - 1, i1 + 1)
            for i in (i1, i2):
                src = sid
                tgt = SPENT_SESSIONS[1] if sid == SPENT_SESSIONS[0] else SPENT_SESSIONS[0]
                qs.append({"qid": f"Q{qid:02d}", "category": cat, "type": typ,
                           "source": src, "cross_target": tgt, "t_event": float(evs[i])})
                qid += 1
    return qs


def _qwindow(idx, t_event, cols):
    seg, start, win, _ = extract_query(idx, t_event, 0.80)
    a = idx.seg_slice(seg).start + start
    return idx.sig[a:a + win][:, cols].astype(np.float32)


def _pilot_windows(idx, cols, stride_samples=10):
    spec = QuerySpec(window_s=0.80)
    cands = candidate_windows(idx, spec, stride_override=stride_samples)
    win = int(round(0.80 * FS))
    W = np.stack([c["index"].sig[c["abs_start"]:c["abs_start"] + win][:, cols] for c in cands], axis=0).astype(np.float32)
    anchors = np.array([c["anchor_s"] for c in cands], dtype=np.float64)
    return anchors, W


def run_eval(sessions_root, out_dir, sessions=None) -> dict:
    root = Path(sessions_root)
    requested = list(sessions) if sessions else list(SPENT_SESSIONS)
    guard_sessions(requested)          # before opening anything
    if sorted(requested) != sorted(SPENT_SESSIONS):
        raise QorAtlasError("eval needs both spent sessions: " + ", ".join(SPENT_SESSIONS))

    srcs = {}
    for sid in SPENT_SESSIONS:
        srcs[sid] = resolve_timeline(root / sid, expected_root=root, expected_session_id=sid)

    forbidden = tuple(srcs[sid].parent for sid in SPENT_SESSIONS)
    out = validate_output_dir(Path(out_dir), forbidden_roots=forbidden, label="--out")
    lib = validate_output_dir(out / "library", forbidden_roots=forbidden, label="--out/library")
    for fname in ("eval_results.json", "eval_results.deterministic.json", "eval_report.txt"):
        validate_output_file(out / fname, forbidden_roots=forbidden)

    sha_before = {sid: sha256_file(p) for sid, p in srcs.items()}
    lib.mkdir(parents=True, exist_ok=True)
    build_ms = {}
    for sid in SPENT_SESSIONS:
        t0 = time.perf_counter()
        index_session(root / sid, lib, force=True)
        build_ms[sid] = round((time.perf_counter() - t0) * 1000.0, 1)
    idx = {sid: load_index(lib, sid) for sid in SPENT_SESSIONS}
    gts = {sid: ground_truth(idx[sid]) for sid in SPENT_SESSIONS}
    queries = _queries(idx, gts)

    # ---- Pilot reproduction settings: 0.10 s stride, no gate, no pre-filter ----
    configs = [
        ("stick_raw_pv__l2", "both", "l2", False),
        ("stick_z_pv__l2", "both", "l2", True),
        ("stick_z_pv__l2_dtw", "both", "l2_dtw", True),
        ("right_stick_pv__l2", "aim", "l2", True),
        ("right_stick_pv__l2_dtw", "aim", "l2_dtw", True),
    ]
    from .core import AXIS_COLUMNS, CANON_SCALE
    repro = {}
    for name, axes, method, scaled in configs:
        cols = AXIS_COLUMNS[axes]
        wins = {}
        for sid in SPENT_SESSIONS:
            anchors, W = _pilot_windows(idx[sid], cols)
            if not scaled:
                # pilot stick_raw_pv: unscaled pos + velocity * 0.15
                raw = W * CANON_SCALE[cols][None, None, :]
                raw[:, :, 4:] *= 0.15
                W = raw.astype(np.float32)
            wins[sid] = (anchors, W)
        chance = {(sid, c): chance_metrics(wins[sid][0], gts[sid][c]) for sid in SPENT_SESSIONS for c, _ in CATEGORIES}
        repro[name] = {}
        for mode in ("cross_session", "within_session"):
            rows = []
            lat = []
            for q in queries:
                tgt = q["cross_target"] if mode == "cross_session" else q["source"]
                excl = None if mode == "cross_session" else q["t_event"]
                qw = _qwindow(idx[q["source"]], q["t_event"], cols)
                if not scaled:
                    qw = (qw * CANON_SCALE[cols][None, :]).astype(np.float32)
                    qw[:, 4:] *= 0.15
                t0 = time.perf_counter()
                hits = pilot_search(qw, cols, idx[tgt], wins[tgt][0], wins[tgt][1], method, exclude_t=excl)
                lat.append((time.perf_counter() - t0) * 1000.0)
                p1, p5, rr = _score(hits, gts[tgt][q["category"]])
                ch = chance[tgt if mode == "cross_session" else q["source"], q["category"]]
                rows.append({"qid": q["qid"], "category": q["category"], "type": q["type"],
                             "p1": p1, "p5": p5, "mrr": rr, **ch})
            s = _summarize(rows)
            s["latency_mean_ms"] = round(float(np.mean(lat)), 2)
            repro[name][mode] = s

    checks = {
        "stick_z_pv__l2_dtw_cross": {
            "expected": {k: PILOT_REFERENCE["stick_z_pv__l2_dtw"][k] for k in ("p1", "p5", "mrr")},
            "got": {k: repro["stick_z_pv__l2_dtw"]["cross_session"]["overall"][k] for k in ("p1", "p5", "mrr")}},
        "ads_fire_stick_z_pv__l2_dtw_cross": {
            "expected": PILOT_REFERENCE["stick_z_pv__l2_dtw"]["ads_fire"],
            "got": {k: repro["stick_z_pv__l2_dtw"]["cross_session"]["by_category"]["ads_fire"][k] for k in ("p1", "mrr")}},
        "right_stick_pv__l2_cross_p5": {
            "expected": {"p5": PILOT_REFERENCE["right_stick_pv__l2"]["p5"]},
            "got": {"p5": repro["right_stick_pv__l2"]["cross_session"]["overall"]["p5"]}},
    }
    for c in checks.values():
        c["match"] = all(abs(c["expected"][k] - c["got"][k]) < 5e-4 for k in c["expected"])

    # ---- v1 defaults and variants through the product query path ----
    variants = [
        ("v1_default_both_dtw", dict(axes="both", rerank="dtw")),
        ("v1_aim_dtw", dict(axes="aim", rerank="dtw")),
        ("v1_move_dtw", dict(axes="move", rerank="dtw")),
        ("v1_both_l2", dict(axes="both", rerank="none")),
        ("v1_aim_l2", dict(axes="aim", rerank="none")),
        ("v1_both_dtw_no_gate", dict(axes="both", rerank="dtw", motion_gate=False)),
        ("v1_aim_dtw_no_gate", dict(axes="aim", rerank="dtw", motion_gate=False)),
        ("v1_both_dtw_stride010", dict(axes="both", rerank="dtw", stride_s=0.10)),
        ("v1_aim_dtw_stride010", dict(axes="aim", rerank="dtw", stride_s=0.10)),
    ]
    v1 = {}
    for name, kw in variants:
        spec = QuerySpec(window_s=0.80, stride_s=kw.get("stride_s", 0.20), axes=kw["axes"],
                         rerank=kw["rerank"], motion_gate=kw.get("motion_gate", True), top=5)
        v1[name] = {"settings": {"axes": spec.axes, "rerank": spec.rerank, "stride_s": spec.stride_s,
                                 "motion_gate": spec.motion_gate, "prefilter": spec.prefilter}}
        for mode in ("cross_session", "within_session"):
            rows = []
            lat = []
            skipped = 0
            for q in queries:
                spec.scope = "cross" if mode == "cross_session" else "within"
                tgt = q["cross_target"] if mode == "cross_session" else q["source"]
                t0 = time.perf_counter()
                res = run_query(idx[q["source"]], q["t_event"], [idx[s] for s in SPENT_SESSIONS], spec)
                lat.append((time.perf_counter() - t0) * 1000.0)
                skipped += res["stats"]["low_motion_skipped"]
                hits = [(h["anchor_s"], 0.0) for h in res["hits"]]
                while len(hits) < 5:
                    hits.append((float("inf"), 0.0))
                p1, p5, rr = _score(hits, gts[tgt][q["category"]])
                rows.append({"qid": q["qid"], "category": q["category"], "type": q["type"],
                             "p1": p1, "p5": p5, "mrr": rr})
            s = _summarize(rows)
            s["latency_mean_ms"] = round(float(np.mean(lat)), 2)
            s["low_motion_skipped_total"] = skipped
            v1[name][mode] = s

    # Pre-filter variants (cross-session, v1 defaults otherwise).
    for pf in ("ads", "fire", "ads_fire"):
        name = f"v1_both_dtw_prefilter_{pf}"
        spec = QuerySpec(axes="both", rerank="dtw", stride_s=0.20, prefilter=pf, scope="cross")
        rows = []
        for q in queries:
            tgt = q["cross_target"]
            res = run_query(idx[q["source"]], q["t_event"], [idx[s] for s in SPENT_SESSIONS], spec)
            hits = [(h["anchor_s"], 0.0) for h in res["hits"]]
            while len(hits) < 5:
                hits.append((float("inf"), 0.0))
            p1, p5, rr = _score(hits, gts[tgt][q["category"]])
            rows.append({"qid": q["qid"], "category": q["category"], "type": q["type"],
                         "p1": p1, "p5": p5, "mrr": rr})
        v1[name] = {"settings": {"axes": "both", "rerank": "dtw", "stride_s": 0.20,
                                 "motion_gate": True, "prefilter": pf},
                    "cross_session": _summarize(rows)}

    sha_after = {sid: sha256_file(p) for sid, p in srcs.items()}
    result = {
        "schema": "qoratlas.eval.v0",
        "sessions": list(SPENT_SESSIONS),
        "queries": [{k: (round(v, 3) if k == "t_event" else v) for k, v in q.items()} for q in queries],
        "gt_counts": {sid: {c: len(gts[sid][c]) for c, _ in CATEGORIES} for sid in SPENT_SESSIONS},
        "index_build_ms": build_ms,
        "pilot_reproduction": repro,
        "reproduction_checks": checks,
        "reproduction_pass": all(c["match"] for c in checks.values()),
        "v1_settings": v1,
        "source_sha256_before": sha_before,
        "source_sha256_after": sha_after,
        "source_unchanged": sha_before == sha_after,
    }
    return result


def strip_latency(obj):
    if isinstance(obj, dict):
        return {k: strip_latency(v) for k, v in obj.items() if "latency" not in k and k != "index_build_ms"}
    if isinstance(obj, list):
        return [strip_latency(v) for v in obj]
    return obj


def canonical_bytes(result: dict) -> bytes:
    return (json.dumps(strip_latency(result), indent=2, sort_keys=True) + "\n").encode("utf-8")
