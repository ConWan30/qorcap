"""Window extraction and two-stage retrieval (L2 shortlist, Sakoe-Chiba DTW rerank)."""

from __future__ import annotations

from dataclasses import dataclass, field
import math

import numpy as np

from .core import (
    AXIS_COLUMNS, BUTTON_BITS, DEFAULT_STRIDE_S, DEFAULT_WINDOW_S, DTW_BAND,
    DTW_DOWNSAMPLE, DTW_TOP_K, FS, MAX_WINDOW_S, MIN_WINDOW_S, NMS_RADIUS_S,
    PREFILTER_ADS_FRACTION, PREFILTER_FIRE_FRACTION, SELF_EXCL_S, TRIGGER_ON,
    l2_distances, low_motion_flags, pre_samples, sakoe_chiba_dtw, window_len,
)
from .errors import EXIT_MOMENT_IN_GAP, QorAtlasError

PREFILTERS = ("none", "ads", "fire", "ads_fire")


@dataclass
class QuerySpec:
    axes: str = "both"
    prefilter: str = "none"
    button: str | None = None
    window_s: float = DEFAULT_WINDOW_S
    stride_s: float = DEFAULT_STRIDE_S
    scope: str = "cross"
    rerank: str = "dtw"
    top: int = 5
    include_low_motion: bool = False
    motion_gate: bool = True
    shortlist: int = DTW_TOP_K

    def validate(self):
        if self.axes not in AXIS_COLUMNS:
            raise QorAtlasError(f"--axes must be aim, move or both (got {self.axes})")
        if self.prefilter not in PREFILTERS:
            raise QorAtlasError(f"--prefilter must be one of {', '.join(PREFILTERS)}")
        if self.button is not None and self.button.lower() not in BUTTON_BITS:
            raise QorAtlasError(f"unknown button {self.button!r}; known: {', '.join(BUTTON_BITS)}")
        if not math.isfinite(self.window_s) or not (MIN_WINDOW_S - 1e-9 <= self.window_s <= MAX_WINDOW_S + 1e-9):
            raise QorAtlasError(f"--window must be between {MIN_WINDOW_S} and {MAX_WINDOW_S} s")
        if not math.isfinite(self.stride_s) or self.stride_s <= 0 or not math.isfinite(self.stride_s * FS):
            raise QorAtlasError("--stride must be a finite number > 0")
        try:
            scaled_stride = int(round(self.stride_s * FS))
        except (OverflowError, ValueError) as e:
            raise QorAtlasError("--stride is too large") from e
        if scaled_stride >= (1 << 63):
            raise QorAtlasError("--stride is too large")
        if self.scope not in ("cross", "within", "all"):
            raise QorAtlasError("--scope must be cross, within or all")
        if self.rerank not in ("dtw", "none"):
            raise QorAtlasError("--rerank must be dtw or none")
        if isinstance(self.top, bool) or not isinstance(self.top, int) or self.top < 1:
            raise QorAtlasError("--top must be >= 1")


def extract_query(idx, anchor_s: float, window_s: float):
    """Return (segment meta, start sample, win_len, pre) for the window around anchor_s.

    Mirrors the pilot: the anchor maps to the nearest grid sample, and the window
    starts pre samples before it. The whole window must lie in one active segment.
    """
    if not math.isfinite(anchor_s):
        raise QorAtlasError("--at must be a finite number")
    if not math.isfinite(window_s) or not (MIN_WINDOW_S - 1e-9 <= window_s <= MAX_WINDOW_S + 1e-9):
        raise QorAtlasError(f"--window must be between {MIN_WINDOW_S} and {MAX_WINDOW_S} s")
    win = window_len(window_s)
    pre = pre_samples(window_s)
    post = win - pre
    for seg in idx.segments:
        tg = idx.grid_s(seg)
        if tg[0] + pre / FS <= anchor_s <= tg[-1] - post / FS:
            c = int(np.argmin(np.abs(tg - anchor_s)))
            start = c - pre
            if start < 0 or start + win > len(tg):
                continue
            return seg, start, win, pre
    raise QorAtlasError(
        f"moment {anchor_s:.3f} s in {idx.session_id} is inside or next to an idle gap, "
        f"or too close to a segment edge for a {window_s:.2f} s window",
        EXIT_MOMENT_IN_GAP)


def candidate_windows(idx, spec: QuerySpec, stride_override=None):
    win = window_len(spec.window_s)
    pre = pre_samples(spec.window_s)
    if stride_override:
        stride = int(stride_override)
    else:
        if not math.isfinite(spec.stride_s) or spec.stride_s <= 0 or not math.isfinite(spec.stride_s * FS):
            raise QorAtlasError("--stride must be a finite number > 0")
        try:
            stride = max(1, int(round(spec.stride_s * FS)))
        except (OverflowError, ValueError) as e:
            raise QorAtlasError("--stride is too large") from e
        if stride >= (1 << 63):
            raise QorAtlasError("--stride is too large")
    out = []
    for seg in idx.segments:
        sl = idx.seg_slice(seg)
        n = seg["n_samples"]
        tg = idx.grid_s(seg)
        for start in range(0, n - win + 1, stride):
            out.append({
                "session_id": idx.session_id,
                "seg": seg["seg"],
                "seg_meta": seg,
                "start": start,
                "abs_start": sl.start + start,
                "anchor_s": float(tg[start] + pre / FS),
                "index": idx,
            })
    return out


def _stack(cands, key_fn, win):
    return np.stack([key_fn(c)[c["abs_start"]:c["abs_start"] + win] for c in cands], axis=0)


def _prefilter_mask(cands, spec: QuerySpec, win):
    mask = np.ones(len(cands), dtype=bool)
    if spec.prefilter == "none" and spec.button is None:
        return mask
    for i, c in enumerate(cands):
        idx = c["index"]
        a = c["abs_start"]
        l2 = idx.ctx[a:a + win, 0]
        r2 = idx.ctx[a:a + win, 1]
        ads = float(np.mean(l2 > TRIGGER_ON)) >= PREFILTER_ADS_FRACTION
        fire = float(np.mean(r2 > TRIGGER_ON)) >= PREFILTER_FIRE_FRACTION
        ok = True
        if spec.prefilter == "ads":
            ok = ads
        elif spec.prefilter == "fire":
            ok = fire
        elif spec.prefilter == "ads_fire":
            ok = ads and fire
        if ok and spec.button is not None:
            bit = BUTTON_BITS[spec.button.lower()]
            ok = bool(np.any((idx.btn[a:a + win].astype(np.uint32) >> bit) & 1))
        mask[i] = ok
    return mask


def _nms(order, cands, k, exclude=None):
    """Greedy pick in `order`; suppress within 1.5 s in the same session."""
    picked = []
    for i in order:
        c = cands[i]
        if exclude is not None and c["session_id"] == exclude[0] and abs(c["anchor_s"] - exclude[1]) <= SELF_EXCL_S:
            continue
        if any(c["session_id"] == cands[j]["session_id"] and abs(c["anchor_s"] - cands[j]["anchor_s"]) < NMS_RADIUS_S
               for j in picked):
            continue
        picked.append(i)
        if len(picked) >= k:
            break
    return picked


def _trace(c, win):
    idx = c["index"]
    seg = c["seg_meta"]
    sl = idx.seg_slice(seg)
    a = c["abs_start"]
    n = seg["n_samples"]
    # Source rows: map window sample span back onto the segment's in-row line range.
    r0, r1 = seg["row_start"], seg["row_end"]
    span = max(1, n - 1)
    row_a = r0 + int(round((r1 - r0) * c["start"] / span))
    row_b = r0 + int(round((r1 - r0) * min(n - 1, c["start"] + win - 1) / span))
    return {
        "session_id": c["session_id"],
        "segment": int(c["seg"]),
        "anchor_us": int(round(c["anchor_s"] * 1e6)),
        "anchor_s": round(c["anchor_s"], 3),
        "t_start_us": int(idx.t_us[a]),
        "t_end_us": int(idx.t_us[a + win - 1]),
        "source_rows": [row_a, row_b],
        "source_sha256": idx.manifest["source"]["sha256"],
    }


def run_query(query_idx, anchor_s: float, targets: list, spec: QuerySpec, stride_override=None):
    spec.validate()
    cols = AXIS_COLUMNS[spec.axes]
    win = window_len(spec.window_s)
    qseg, qstart, _, _ = extract_query(query_idx, anchor_s, spec.window_s)
    qsl = query_idx.seg_slice(qseg)
    qa = qsl.start + qstart
    q_sig = query_idx.sig[qa:qa + win][:, cols].astype(np.float32)
    q_low, _, _ = low_motion_flags(query_idx.pos[qa:qa + win][None], query_idx.vel[qa:qa + win][None], spec.axes)

    cands = []
    for t in targets:
        if spec.scope == "cross" and t.session_id == query_idx.session_id:
            continue
        if spec.scope == "within" and t.session_id != query_idx.session_id:
            continue
        cands.extend(candidate_windows(t, spec, stride_override))
    exclude = None
    if spec.scope in ("within", "all"):
        exclude = (query_idx.session_id, float(anchor_s))

    stats = {"candidates_total": len(cands), "prefilter_removed": 0, "low_motion_skipped": 0,
             "self_excluded": 0}
    if cands:
        keep = _prefilter_mask(cands, spec, win)
        stats["prefilter_removed"] = int((~keep).sum())
        cands = [c for c, k in zip(cands, keep) if k]
    if cands and exclude is not None:
        before = len(cands)
        cands = [c for c in cands
                 if not (c["session_id"] == exclude[0] and abs(c["anchor_s"] - exclude[1]) <= SELF_EXCL_S)]
        stats["self_excluded"] = before - len(cands)
    if cands and spec.motion_gate and not spec.include_low_motion:
        pos_w = _stack(cands, lambda c: c["index"].pos, win)
        vel_w = _stack(cands, lambda c: c["index"].vel, win)
        low, _, _ = low_motion_flags(pos_w, vel_w, spec.axes)
        stats["low_motion_skipped"] = int(low.sum())
        cands = [c for c, l in zip(cands, low) if not l]

    hits = []
    if cands:
        W = _stack(cands, lambda c: c["index"].sig, win)[:, :, cols].astype(np.float32)
        F = W.reshape(len(cands), -1)
        d = l2_distances(F, q_sig.reshape(-1))
        # Stage 1 order: distance, then session id, then anchor (deterministic ties).
        order = sorted(range(len(cands)), key=lambda i: (float(d[i]), cands[i]["session_id"], cands[i]["anchor_s"]))
        if spec.rerank == "dtw":
            short = _nms(order, cands, spec.shortlist)
            q_ds = q_sig[::DTW_DOWNSAMPLE]
            scored = []
            for i in short:
                dtw = sakoe_chiba_dtw(q_ds, W[i, ::DTW_DOWNSAMPLE], band=DTW_BAND)
                scored.append((i, dtw))
            scored.sort(key=lambda x: (x[1], float(d[x[0]]), cands[x[0]]["session_id"], cands[x[0]]["anchor_s"]))
            chosen = [i for i, _ in scored[:spec.top]]
            dtw_of = dict(scored)
        else:
            chosen = _nms(order, cands, spec.top)
            dtw_of = {}
        for rank, i in enumerate(chosen, start=1):
            h = {"rank": rank}
            h.update(_trace(cands[i], win))
            h["l2_distance"] = round(float(d[i]), 6)
            h["dtw_distance"] = round(float(dtw_of[i]), 6) if i in dtw_of else None
            hits.append(h)
    return {
        "query_low_motion": bool(q_low[0]),
        "stats": stats,
        "hits": hits,
        "query_segment": int(qseg["seg"]),
    }
