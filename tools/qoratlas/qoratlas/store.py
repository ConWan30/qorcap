"""Read hand_timeline.v0.jsonl (read-only) and read/write qoratlas.v0 sidecars."""

from __future__ import annotations

import hashlib
import io
import json
import os
from pathlib import Path

import numpy as np

from . import __version__
from .core import (
    CANON_SCALE, CHANNELS, DEFAULT_STRIDE_S, DEFAULT_WINDOW_S, FS, GAP_SPLIT_S,
    LOW_MOTION_POS_RMS, LOW_MOTION_VEL_RMS, MIN_SEG_S, build_segments,
)
from .errors import EXIT_BAD_INPUT, EXIT_OUTPUT_EXISTS, EXIT_UNSUPPORTED_DEVICE, QorAtlasError

TIMELINE_NAME = "hand_timeline.v0.jsonl"
TIMELINE_SCHEMA = "qorcap-hand-timeline/v0"
EDGE_MODEL = "dualsense_edge"
INDEX_SCHEMA = "qoratlas.v0"
LIBRARY_NAME = "qoratlas.library.json"
ARRAY_KINDS = ("sig", "ctx", "btn", "t")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def resolve_timeline(session: str | os.PathLike) -> Path:
    p = Path(session)
    if p.is_dir():
        p = p / TIMELINE_NAME
    if p.name != TIMELINE_NAME:
        raise QorAtlasError(f"expected a session folder or {TIMELINE_NAME}, got {p.name}")
    if not p.is_file():
        raise QorAtlasError(f"missing {p}")
    return p


def read_timeline(path: Path):
    """Stream the timeline read-only. Returns header, arrays of in rows, line numbers."""
    header = None
    rows = []
    lines = []
    with open(path, "r", encoding="utf-8") as f:
        for lineno, line in enumerate(f, start=1):
            line = line.strip()
            if not line:
                continue
            try:
                r = json.loads(line)
            except json.JSONDecodeError as e:
                raise QorAtlasError(f"{path.name}:{lineno}: invalid JSON ({e.msg})")
            t = r.get("type")
            if header is None:
                if t != "header":
                    raise QorAtlasError(f"{path.name}: first record is not a header")
                header = r
                if header.get("schema") != TIMELINE_SCHEMA:
                    raise QorAtlasError(
                        f"{path.name}: unsupported schema {header.get('schema')!r}; expected {TIMELINE_SCHEMA}")
                if header.get("device_model") != EDGE_MODEL:
                    raise QorAtlasError(
                        f"{path.name}: device_model {header.get('device_model')!r} is not supported; "
                        f"QorAtlas v1 reads DualSense Edge ({EDGE_MODEL}) sessions only",
                        EXIT_UNSUPPORTED_DEVICE)
                continue
            if t != "in":
                continue
            if r.get("device_model", EDGE_MODEL) != EDGE_MODEL:
                raise QorAtlasError(
                    f"{path.name}:{lineno}: in row device_model {r.get('device_model')!r} is not {EDGE_MODEL}",
                    EXIT_UNSUPPORTED_DEVICE)
            try:
                rows.append((r["t_us"], r["lx"], r["ly"], r["rx"], r["ry"], r["l2"], r["r2"], r["buttons"]))
            except KeyError as e:
                raise QorAtlasError(f"{path.name}:{lineno}: in row missing field {e.args[0]}")
            lines.append(lineno)
    if header is None:
        raise QorAtlasError(f"{path.name}: empty file")
    if len(rows) < 2:
        raise QorAtlasError(f"{path.name}: fewer than 2 in rows")
    arr = np.array(rows, dtype=np.int64)
    if np.any(np.diff(arr[:, 0]) < 0):
        raise QorAtlasError(f"{path.name}: in row t_us goes backwards")
    return header, arr, np.array(lines, dtype=np.int64)


def segments_from_timeline(path: Path):
    header, arr, lines = read_timeline(path)
    sticks = (arr[:, 1:5] - 128.0) / 127.5
    l2 = arr[:, 5] / 255.0
    r2 = arr[:, 6] / 255.0
    btn = arr[:, 7].astype(np.uint32)
    segs = build_segments(arr[:, 0], sticks, l2, r2, btn, lines)
    t_s = arr[:, 0] / 1e6
    stats = {
        "in_rows": int(len(arr)),
        "duration_s": round(float(t_s[-1] - t_s[0]), 2),
        "segments": len(segs),
        "grid_samples": int(sum(len(s["tg"]) for s in segs)),
    }
    return header, segs, stats


def _npy_bytes(a: np.ndarray) -> bytes:
    buf = io.BytesIO()
    np.lib.format.write_array(buf, np.ascontiguousarray(a), version=(1, 0), allow_pickle=False)
    return buf.getvalue()


def _json_bytes(obj) -> bytes:
    return (json.dumps(obj, indent=2, sort_keys=True, ensure_ascii=True) + "\n").encode("utf-8")


def _inside(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def index_session(session, out_dir, force: bool = False) -> dict:
    src = resolve_timeline(session)
    session_dir = src.parent
    session_id = session_dir.name
    out = Path(out_dir)
    if _inside(out, session_dir):
        raise QorAtlasError(f"--out {out} is inside the session folder; write sidecars to a separate folder")
    manifest_path = out / f"{session_id}.qoratlas.json"
    if manifest_path.exists() and not force:
        raise QorAtlasError(f"{manifest_path} already exists (use --force to rebuild)", EXIT_OUTPUT_EXISTS)

    sha_before = sha256_file(src)
    header, segs, stats = segments_from_timeline(src)
    if not segs:
        raise QorAtlasError(f"{session_id}: no active segment of at least {MIN_SEG_S} s")

    sig = np.concatenate([s["sig"] for s in segs], axis=0).astype("<f4")
    ctx = np.stack([np.concatenate([s["l2"] for s in segs]), np.concatenate([s["r2"] for s in segs])], axis=1).astype("<f4")
    btn = np.concatenate([s["btn"] for s in segs]).astype("<u4")
    t = np.concatenate([np.rint(s["tg"] * 1e6) for s in segs]).astype("<i8")

    arrays = {}
    blobs = {}
    offset = 0
    seg_meta = []
    for i, s in enumerate(segs):
        n = len(s["tg"])
        seg_meta.append({
            "seg": i,
            "sample_start": offset,
            "n_samples": n,
            "row_start": s["row_start"],
            "row_end": s["row_end"],
            "t_start_us": int(t[offset]),
            "t_end_us": int(t[offset + n - 1]),
        })
        offset += n
    for kind, a in (("sig", sig), ("ctx", ctx), ("btn", btn), ("t", t)):
        b = _npy_bytes(a)
        name = f"{session_id}.qoratlas.{kind}.npy"
        blobs[name] = b
        arrays[kind] = {"file": name, "dtype": a.dtype.str, "shape": list(a.shape),
                        "sha256": hashlib.sha256(b).hexdigest()}

    manifest = {
        "schema": INDEX_SCHEMA,
        "tool_version": __version__,
        "session_id": session_id,
        "source": {
            "file": TIMELINE_NAME,
            "sha256": sha_before,
            "timeline_schema": header.get("schema"),
            "device_model": header.get("device_model"),
            "clock_domain": header.get("clock_domain"),
            "analog_min_gap_us": header.get("analog_min_gap_us"),
            "in_rows": stats["in_rows"],
        },
        "grid": {"fs_hz": FS, "gap_split_s": GAP_SPLIT_S, "min_segment_s": MIN_SEG_S,
                 "sticks": "linear", "triggers_buttons": "hold_last",
                 "velocity": "central_difference_50ms"},
        "channels": CHANNELS,
        "canon_scale": [float(x) for x in CANON_SCALE],
        "segments": seg_meta,
        "arrays": arrays,
        "defaults": {"window_s": DEFAULT_WINDOW_S, "window_pre_s": 0.25, "stride_s": DEFAULT_STRIDE_S},
        "motion_gate": {"pos_rms_max": LOW_MOTION_POS_RMS, "vel_rms_max": LOW_MOTION_VEL_RMS,
                        "status": "proposed_default_not_tuned"},
        "stats": {"duration_s": stats["duration_s"], "grid_samples": stats["grid_samples"]},
    }
    out.mkdir(parents=True, exist_ok=True)
    for name, b in blobs.items():
        (out / name).write_bytes(b)
    manifest_path.write_bytes(_json_bytes(manifest))
    _update_library(out)
    sha_after = sha256_file(src)
    if sha_after != sha_before:
        raise QorAtlasError(f"{src} changed while indexing")
    return manifest


def _update_library(out: Path) -> None:
    entries = []
    for mp in sorted(out.glob("*.qoratlas.json")):
        m = json.loads(mp.read_text(encoding="utf-8"))
        if m.get("schema") != INDEX_SCHEMA:
            continue
        entries.append({"session_id": m["session_id"], "manifest": mp.name,
                        "manifest_sha256": sha256_file(mp)})
    lib = {"schema": "qoratlas.library.v0", "sessions": entries}
    (out / LIBRARY_NAME).write_bytes(_json_bytes(lib))


class LoadedIndex:
    def __init__(self, manifest, sig, ctx, btn, t):
        self.manifest = manifest
        self.session_id = manifest["session_id"]
        self.sig = sig
        self.ctx = ctx
        self.btn = btn
        self.t_us = t
        self.segments = manifest["segments"]
        scale = np.array(manifest["canon_scale"], dtype=np.float32)
        unscaled = sig.astype(np.float32) * scale[None, :]
        self.pos = unscaled[:, 0:4].astype(np.float64)
        self.vel = unscaled[:, 4:8].astype(np.float64)

    def seg_slice(self, seg_meta):
        a = seg_meta["sample_start"]
        return slice(a, a + seg_meta["n_samples"])

    def grid_s(self, seg_meta) -> np.ndarray:
        """Grid times in seconds, rebuilt exactly as np.arange did at index time."""
        sl = self.seg_slice(seg_meta)
        t0 = float(self.t_us[sl][0]) / 1e6
        return t0 + np.arange(seg_meta["n_samples"]) / FS


def load_index(library_dir, session_id: str) -> LoadedIndex:
    lib = Path(library_dir)
    mp = lib / f"{session_id}.qoratlas.json"
    if not mp.is_file():
        raise QorAtlasError(f"no index for session {session_id} in {lib}; run qoratlas index first")
    m = json.loads(mp.read_text(encoding="utf-8"))
    if m.get("schema") != INDEX_SCHEMA:
        raise QorAtlasError(f"{mp}: unsupported index schema {m.get('schema')!r}")
    loaded = {}
    for kind in ARRAY_KINDS:
        meta = m["arrays"][kind]
        p = lib / meta["file"]
        if not p.is_file():
            raise QorAtlasError(f"{mp}: missing array file {meta['file']}")
        if sha256_file(p) != meta["sha256"]:
            raise QorAtlasError(f"{p}: SHA-256 does not match the manifest; rebuild the index")
        loaded[kind] = np.load(p, allow_pickle=False)
        if list(loaded[kind].shape) != list(meta["shape"]):
            raise QorAtlasError(f"{p}: shape does not match the manifest")
    return LoadedIndex(m, loaded["sig"], loaded["ctx"], loaded["btn"], loaded["t"])


def list_library(library_dir) -> list[str]:
    lib = Path(library_dir)
    ids = []
    for mp in sorted(lib.glob("*.qoratlas.json")):
        m = json.loads(mp.read_text(encoding="utf-8"))
        if m.get("schema") == INDEX_SCHEMA:
            ids.append(m["session_id"])
    return ids
