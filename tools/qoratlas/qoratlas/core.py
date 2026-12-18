"""Signal processing shared by index, query and eval.

The math mirrors the QorAtlas 20-query pilot (qoratlas_pilot.py) so the eval
harness can reproduce its numbers exactly.
"""

from __future__ import annotations

import numpy as np

FS = 100                  # uniform resampled grid (Hz)
GAP_SPLIT_S = 1.0         # split active segments on idle/menu gaps >= 1.0 s
MIN_SEG_S = 3.0           # minimum active segment length
DEFAULT_WINDOW_S = 0.80
MIN_WINDOW_S = 0.60
MAX_WINDOW_S = 0.80
DEFAULT_PRE_FRACTION = 0.25 / 0.80   # pilot layout [-0.25 s, +0.55 s]
DEFAULT_STRIDE_S = 0.20
PILOT_STRIDE_S = 0.10
NMS_RADIUS_S = 1.5
SELF_EXCL_S = 2.0
HIT_TOL_S = 1.0
DTW_TOP_K = 40
DTW_DOWNSAMPLE = 4        # 100 Hz -> 25 Hz
DTW_BAND = 4              # +/-4 steps at 25 Hz = +/-160 ms

CHANNELS = ["lx", "ly", "rx", "ry", "vlx", "vly", "vrx", "vry"]
CANON_SCALE = np.array([0.55, 0.60, 0.48, 0.18, 3.0, 3.0, 3.5, 1.5], dtype=np.float32)

AXIS_COLUMNS = {
    "aim": [2, 3, 6, 7],
    "move": [0, 1, 4, 5],
    "both": [0, 1, 2, 3, 4, 5, 6, 7],
}
AXIS_POS = {"aim": [2, 3], "move": [0, 1], "both": [0, 1, 2, 3]}
AXIS_VEL = {"aim": [6, 7], "move": [4, 5], "both": [4, 5, 6, 7]}

# Proposed defaults from the v1 spec; not tuned in the pilot.
LOW_MOTION_POS_RMS = 0.05
LOW_MOTION_VEL_RMS = 0.10
PREFILTER_ADS_FRACTION = 0.50
PREFILTER_FIRE_FRACTION = 0.10
TRIGGER_ON = 0.5

# buttons bit layout from qorcap src/hid.rs
BUTTON_BITS = {
    "cross": 0, "circle": 1, "square": 2, "triangle": 3,
    "l1": 4, "r1": 5, "l2": 6, "r2": 7,
    "create": 8, "options": 9, "l3": 10, "r3": 11,
    "up": 12, "down": 13, "left": 14, "right": 15,
    "ps": 16, "touchpad": 17, "mute": 18,
    "fn_left": 19, "fn_right": 20, "back_left": 21, "back_right": 22,
}


def smooth_deriv(x, fs=FS):
    k = 5  # 50 ms central difference
    dx = np.zeros_like(x)
    dx[k:-k] = (x[2 * k:] - x[:-2 * k]) / (2.0 * k / fs)
    dx[:k] = dx[k]
    dx[-k:] = dx[-k - 1]
    return dx


def window_len(window_s: float) -> int:
    return int(round(window_s * FS))


def pre_samples(window_s: float) -> int:
    return int(round(window_s * DEFAULT_PRE_FRACTION * FS))


def build_segments(t_us, sticks_raw, l2_raw, r2_raw, buttons, line_no):
    """Split, resample and featurize one session.

    Inputs are in-row arrays in file order. Returns a list of segment dicts with
    grid times (s), unscaled pos [n,4], scaled pos+vel [n,8] float32, l2, r2,
    buttons, and the source line range of the segment's in rows.
    """
    t_s = t_us / 1e6
    dt = np.diff(t_s)
    splits = np.where(dt >= GAP_SPLIT_S)[0] + 1
    raw_segs = np.split(np.arange(len(t_s)), splits)
    segments = []
    for s_idx in raw_segs:
        if len(s_idx) == 0:
            continue
        seg_dur = float(t_s[s_idx[-1]] - t_s[s_idx[0]])
        if seg_dur < MIN_SEG_S:
            continue
        ts = t_s[s_idx]
        tg = np.arange(ts[0], ts[-1], 1.0 / FS)
        if len(tg) == 0:
            continue
        pos = np.stack([np.interp(tg, ts, sticks_raw[s_idx, k]) for k in range(4)], axis=1)
        vel = np.stack([smooth_deriv(pos[:, k]) for k in range(4)], axis=1)
        pv = np.concatenate([pos, vel], axis=1)
        sig = (pv / CANON_SCALE[None, :]).astype(np.float32)
        idx = np.clip(np.searchsorted(ts, tg, side="right") - 1, 0, len(ts) - 1)
        segments.append({
            "tg": tg,
            "pos": pos.astype(np.float64),
            "vel": vel.astype(np.float64),
            "sig": sig,
            "l2": l2_raw[s_idx[idx]].astype(np.float32),
            "r2": r2_raw[s_idx[idx]].astype(np.float32),
            "btn": buttons[s_idx[idx]].astype(np.uint32),
            "row_start": int(line_no[s_idx[0]]),
            "row_end": int(line_no[s_idx[-1]]),
        })
    return segments


def window_starts(n: int, win_len: int, stride: int):
    return list(range(0, n - win_len + 1, stride))


def low_motion_flags(pos_w, vel_w, axes: str):
    """pos_w, vel_w: [..., win, 4] unscaled. Low motion = pos RMS < 0.05 and vel RMS < 0.10."""
    p = pos_w[..., AXIS_POS[axes]]
    v = vel_w[..., [c - 4 for c in AXIS_VEL[axes]]]
    pos_rms = np.sqrt(np.mean(np.sum(p * p, axis=-1), axis=-1))
    vel_rms = np.sqrt(np.mean(np.sum(v * v, axis=-1), axis=-1))
    return (pos_rms < LOW_MOTION_POS_RMS) & (vel_rms < LOW_MOTION_VEL_RMS), pos_rms, vel_rms


def l2_distances(feats: np.ndarray, q: np.ndarray) -> np.ndarray:
    """feats [M, D] float32, q [D] float32 -> RMS-style L2 as in the pilot."""
    sq = np.sum(feats * feats, axis=1)
    q_sq = float(np.dot(q, q))
    d2 = np.maximum(sq + q_sq - 2.0 * (feats @ q), 0.0)
    return np.sqrt(d2 / len(q))


def sakoe_chiba_dtw(a, b, band=DTW_BAND):
    n, m = len(a), len(b)
    diff = a[:, None, :] - b[None, :, :]
    cost = np.sum(diff * diff, axis=2)
    dp = np.full((n + 1, m + 1), np.inf, dtype=np.float64)
    dp[0, 0] = 0.0
    for i in range(1, n + 1):
        j_lo = max(1, i - band)
        j_hi = min(m, i + band)
        for j in range(j_lo, j_hi + 1):
            dp[i, j] = cost[i - 1, j - 1] + min(dp[i - 1, j], dp[i, j - 1], dp[i - 1, j - 1])
    return float(np.sqrt(dp[n, m] / n))
