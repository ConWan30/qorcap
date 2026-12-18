"""Read hand_timeline.v0.jsonl (read-only) and read/write qoratlas.v0 sidecars."""

from __future__ import annotations

import hashlib
import io
import json
import math
import os
import re
import stat
from pathlib import Path

import numpy as np

from . import __version__
from .core import (
    CANON_SCALE, CHANNELS, DEFAULT_STRIDE_S, DEFAULT_WINDOW_S, FS, GAP_SPLIT_S,
    LOW_MOTION_POS_RMS, LOW_MOTION_VEL_RMS, MIN_SEG_S, build_segments,
)
from .errors import (
    EXIT_BAD_INPUT, EXIT_OUTPUT_EXISTS, EXIT_SEALED_SESSION, EXIT_UNSUPPORTED_DEVICE,
    QorAtlasError,
)

TIMELINE_NAME = "hand_timeline.v0.jsonl"
TIMELINE_SCHEMA = "qorcap-hand-timeline/v0"
EDGE_MODEL = "dualsense_edge"
INDEX_SCHEMA = "qoratlas.v0"
LIBRARY_SCHEMA = "qoratlas.library.v0"
LIBRARY_NAME = "qoratlas.library.json"
ARRAY_KINDS = ("sig", "ctx", "btn", "t")
_SESSION_ID_RE = re.compile(r"^[A-Za-z0-9._-]+$")
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
EXPECTED_ARRAY_DTYPES = {
    "sig": np.dtype("<f4"),
    "ctx": np.dtype("<f4"),
    "btn": np.dtype("<u4"),
    "t": np.dtype("<i8"),
}
_TIMELINE_INT_FIELDS = ("t_us", "lx", "ly", "rx", "ry", "l2", "r2", "buttons")
_SEGMENT_INT_FIELDS = (
    "seg", "sample_start", "n_samples", "row_start", "row_end", "t_start_us", "t_end_us",
)


def _is_symlink_or_junction(path: Path) -> bool:
    if path.is_symlink():
        return True
    if hasattr(path, "is_junction") and path.is_junction():
        return True
    return False


def validate_session_id(session_id: object, label: str = "session_id") -> str:
    if not isinstance(session_id, str) or not session_id:
        raise QorAtlasError(f"{label} must be a non-empty string", EXIT_BAD_INPUT)
    if session_id == "." or ".." in session_id or "/" in session_id or "\\" in session_id:
        raise QorAtlasError(f"invalid {label} {session_id!r}: path traversal is not allowed", EXIT_BAD_INPUT)
    if not _SESSION_ID_RE.fullmatch(session_id):
        raise QorAtlasError(
            f"invalid {label} {session_id!r}: allowed characters are [A-Za-z0-9._-]",
            EXIT_BAD_INPUT,
        )
    return session_id


def _validate_basename(name: object, label: str = "filename") -> str:
    if not isinstance(name, str) or not name:
        raise QorAtlasError(f"{label} must be a non-empty string", EXIT_BAD_INPUT)
    if name == "." or ".." in name or "/" in name or "\\" in name or Path(name).name != name:
        raise QorAtlasError(
            f"invalid {label} {name!r}: must be a plain filename inside the library",
            EXIT_BAD_INPUT,
        )
    return name


def _safe_library_child(lib: Path, filename: object, label: str = "filename") -> Path:
    clean = _validate_basename(filename, label=label)
    child = lib / clean
    if _is_symlink_or_junction(child):
        raise QorAtlasError(f"{label} {clean!r} must not be a symlink", EXIT_BAD_INPUT)
    try:
        rel = child.resolve().relative_to(lib.resolve())
    except (OSError, ValueError) as e:
        raise QorAtlasError(f"{label} {clean!r} escapes library directory {lib}", EXIT_BAD_INPUT) from e
    if len(rel.parts) != 1 or rel.parts[0] != clean:
        raise QorAtlasError(f"{label} {clean!r} must resolve directly inside {lib}", EXIT_BAD_INPUT)
    return child


def _reject_json_constant(token: str) -> None:
    raise QorAtlasError(f"non-finite JSON constant {token!r} is not allowed", EXIT_BAD_INPUT)


def _parse_json_object(path: Path, label: str | None = None) -> dict:
    who = label or path.name
    try:
        text = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as e:
        raise QorAtlasError(f"cannot read {who}: {e}", EXIT_BAD_INPUT) from e
    try:
        obj = json.loads(text, parse_constant=_reject_json_constant)
    except (json.JSONDecodeError, RecursionError) as e:
        msg = e.msg if isinstance(e, json.JSONDecodeError) else str(e)
        raise QorAtlasError(f"{who}: invalid JSON ({msg})", EXIT_BAD_INPUT) from e
    if not isinstance(obj, dict):
        raise QorAtlasError(f"{who}: expected a JSON object", EXIT_BAD_INPUT)
    return obj


def _require_int_value(val: object, label: str) -> int:
    if isinstance(val, bool) or not isinstance(val, int):
        raise QorAtlasError(f"{label} must be an integer", EXIT_BAD_INPUT)
    if val < -(1 << 63) or val >= (1 << 63):
        raise QorAtlasError(f"{label} is out of int64 range", EXIT_BAD_INPUT)
    return val


def _require_finite_number(val: object, label: str) -> float:
    if isinstance(val, bool) or not isinstance(val, (int, float)) or not math.isfinite(float(val)):
        raise QorAtlasError(f"{label} must be a finite number", EXIT_BAD_INPUT)
    return float(val)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    try:
        with open(path, "rb") as f:
            for block in iter(lambda: f.read(1 << 20), b""):
                h.update(block)
    except OSError as e:
        raise QorAtlasError(f"cannot read {path}: {e}", EXIT_BAD_INPUT) from e
    return h.hexdigest()


def resolve_timeline(
    session: str | os.PathLike,
    *,
    expected_root: Path | None = None,
    expected_session_id: str | None = None,
) -> Path:
    p = Path(session)
    if _is_symlink_or_junction(p):
        raise QorAtlasError(f"refused symlink path: {p}", EXIT_SEALED_SESSION)
    if p.is_dir():
        session_dir = p
        timeline = p / TIMELINE_NAME
    else:
        timeline = p
        session_dir = p.parent
    if _is_symlink_or_junction(session_dir):
        raise QorAtlasError(f"refused symlink session directory: {session_dir}", EXIT_SEALED_SESSION)
    if _is_symlink_or_junction(timeline):
        raise QorAtlasError(f"refused symlink timeline: {timeline}", EXIT_SEALED_SESSION)
    if timeline.name != TIMELINE_NAME:
        raise QorAtlasError(f"expected a session folder or {TIMELINE_NAME}, got {timeline.name}")
    if not timeline.is_file():
        raise QorAtlasError(f"missing {timeline}")
    try:
        session_dir_real = session_dir.resolve(strict=True)
        timeline_real = timeline.resolve(strict=True)
    except OSError as e:
        raise QorAtlasError(f"cannot resolve timeline {timeline}: {e}", EXIT_BAD_INPUT) from e
    if timeline_real.parent != session_dir_real or timeline_real.name != TIMELINE_NAME:
        raise QorAtlasError(
            f"refused symlinked timeline outside {session_dir}: {timeline}",
            EXIT_SEALED_SESSION,
        )
    if expected_root is not None and expected_session_id is not None:
        try:
            root_real = expected_root.resolve(strict=True)
        except OSError as e:
            raise QorAtlasError(f"cannot resolve sessions root {expected_root}: {e}", EXIT_BAD_INPUT) from e
        if session_dir_real != root_real / expected_session_id:
            raise QorAtlasError(
                f"refused session path resolving outside {expected_root / expected_session_id}: {session_dir}",
                EXIT_SEALED_SESSION,
            )
    return timeline


def read_timeline(path: Path):
    """Stream the timeline read-only. Returns header, arrays of in rows, line numbers."""
    if _is_symlink_or_junction(path) or _is_symlink_or_junction(path.parent):
        raise QorAtlasError(f"refused symlink timeline: {path}", EXIT_SEALED_SESSION)
    try:
        if path.resolve(strict=True).parent != path.parent.resolve(strict=True):
            raise QorAtlasError(
                f"refused symlinked timeline outside {path.parent}: {path}",
                EXIT_SEALED_SESSION,
            )
    except OSError as e:
        raise QorAtlasError(f"cannot access {path}: {e}", EXIT_BAD_INPUT) from e

    header = None
    rows = []
    lines = []
    try:
        with open(path, "r", encoding="utf-8") as f:
            for lineno, line in enumerate(f, start=1):
                line = line.strip()
                if not line:
                    continue
                try:
                    r = json.loads(line, parse_constant=_reject_json_constant)
                except (json.JSONDecodeError, RecursionError) as e:
                    msg = e.msg if isinstance(e, json.JSONDecodeError) else str(e)
                    raise QorAtlasError(f"{path.name}:{lineno}: invalid JSON ({msg})") from e
                if not isinstance(r, dict):
                    raise QorAtlasError(f"{path.name}:{lineno}: JSONL record must be a JSON object")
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
                row_vals = []
                for key in _TIMELINE_INT_FIELDS:
                    if key not in r:
                        raise QorAtlasError(f"{path.name}:{lineno}: in row missing field {key}")
                    row_vals.append(_require_int_value(r[key], f"{path.name}:{lineno}: in row field {key}"))
                rows.append(tuple(row_vals))
                lines.append(lineno)
    except (OSError, UnicodeDecodeError) as e:
        raise QorAtlasError(f"cannot read {path.name}: {e}", EXIT_BAD_INPUT) from e
    if header is None:
        raise QorAtlasError(f"{path.name}: empty file")
    if len(rows) < 2:
        raise QorAtlasError(f"{path.name}: fewer than 2 in rows")
    try:
        arr = np.array(rows, dtype=np.int64)
    except (ValueError, OverflowError) as e:
        raise QorAtlasError(f"{path.name}: invalid numeric timeline rows ({e})", EXIT_BAD_INPUT) from e
    if np.any(arr[1:, 0] < arr[:-1, 0]):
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
    except (OSError, ValueError):
        return False


def validate_output_dir(
    path: Path,
    forbidden_roots: tuple[Path, ...] = (),
    *,
    label: str = "output directory",
) -> Path:
    if _is_symlink_or_junction(path) or _is_symlink_or_junction(path.parent):
        raise QorAtlasError(f"refused symlink {label}: {path}", EXIT_BAD_INPUT)
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        st = None
    except OSError as e:
        raise QorAtlasError(f"cannot inspect {label} {path}: {e}", EXIT_BAD_INPUT) from e
    if st is not None:
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise QorAtlasError(f"{label} {path} must be a regular directory", EXIT_BAD_INPUT)
    for root in forbidden_roots:
        if _inside(path, root):
            raise QorAtlasError(
                f"{label} {path} is inside session folder {root}; write outputs to a separate folder",
                EXIT_BAD_INPUT,
            )
    return path


def validate_output_file(
    path: Path,
    forbidden_roots: tuple[Path, ...] = (),
    *,
    label: str | None = None,
) -> Path:
    who = label or str(path)
    if _is_symlink_or_junction(path) or _is_symlink_or_junction(path.parent):
        raise QorAtlasError(f"refused symlink output path: {who}", EXIT_BAD_INPUT)
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        st = None
    except OSError as e:
        raise QorAtlasError(f"cannot inspect output file {who}: {e}", EXIT_BAD_INPUT) from e
    if st is not None:
        if stat.S_ISLNK(st.st_mode):
            raise QorAtlasError(f"refused symlink output file: {who}", EXIT_BAD_INPUT)
        if not stat.S_ISREG(st.st_mode):
            raise QorAtlasError(f"refused non-regular output path: {who}", EXIT_BAD_INPUT)
        if st.st_nlink > 1:
            raise QorAtlasError(f"refused hardlinked output file (nlink={st.st_nlink}): {who}", EXIT_BAD_INPUT)
    try:
        parent_real = path.parent.resolve()
        child_real = parent_real / path.name
        if path.exists():
            actual_real = path.resolve()
            if actual_real.parent != parent_real:
                raise QorAtlasError(f"refused output path resolving outside {path.parent}: {who}", EXIT_BAD_INPUT)
            child_real = actual_real
    except OSError as e:
        raise QorAtlasError(f"cannot resolve output path {who}: {e}", EXIT_BAD_INPUT) from e
    for root in forbidden_roots:
        if _inside(child_real, root):
            raise QorAtlasError(
                f"refused output file inside session folder {root}: {who}",
                EXIT_BAD_INPUT,
            )
    return path


def safe_write_bytes(path: Path, data: bytes, forbidden_roots: tuple[Path, ...] = ()) -> None:
    validate_output_file(path, forbidden_roots=forbidden_roots)
    flags = os.O_WRONLY | os.O_CREAT | getattr(os, "O_BINARY", 0) | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags, 0o644)
    except OSError as e:
        raise QorAtlasError(f"cannot write {path}: {e}", EXIT_BAD_INPUT) from e
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise QorAtlasError(f"refused non-regular output file: {path}", EXIT_BAD_INPUT)
        if st.st_nlink > 1:
            raise QorAtlasError(f"refused hardlinked output file (nlink={st.st_nlink}): {path}", EXIT_BAD_INPUT)
        os.ftruncate(fd, 0)
        view = memoryview(data)
        written = 0
        while written < len(view):
            written += os.write(fd, view[written:])
    except OSError as e:
        raise QorAtlasError(f"cannot write {path}: {e}", EXIT_BAD_INPUT) from e
    finally:
        os.close(fd)


def index_session(session, out_dir, force: bool = False) -> dict:
    src = resolve_timeline(session)
    session_dir = src.parent
    session_id = validate_session_id(session_dir.name)
    forbidden = (session_dir,)
    out = validate_output_dir(Path(out_dir), forbidden_roots=forbidden, label="--out")
    manifest_path = validate_output_file(out / f"{session_id}.qoratlas.json", forbidden_roots=forbidden)
    target_names = [f"{session_id}.qoratlas.{kind}.npy" for kind in ARRAY_KINDS]
    for name in target_names:
        validate_output_file(out / name, forbidden_roots=forbidden)
    validate_output_file(out / LIBRARY_NAME, forbidden_roots=forbidden)
    _verify_existing_library(out, replacing_session_id=session_id)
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
    validate_output_dir(out, forbidden_roots=forbidden, label="--out")
    out.mkdir(parents=True, exist_ok=True)
    for name, b in blobs.items():
        safe_write_bytes(out / name, b, forbidden_roots=forbidden)
    safe_write_bytes(manifest_path, _json_bytes(manifest), forbidden_roots=forbidden)
    _update_library(out, updated_session_id=session_id, forbidden_roots=forbidden)
    sha_after = sha256_file(src)
    if sha_after != sha_before:
        raise QorAtlasError(f"{src} changed while indexing")
    return manifest


def _verify_existing_library(out: Path, *, replacing_session_id: str | None = None) -> dict[str, dict]:
    lib_path = out / LIBRARY_NAME
    if _is_symlink_or_junction(lib_path):
        raise QorAtlasError(f"{lib_path} must not be a symlink", EXIT_BAD_INPUT)
    if not lib_path.exists():
        return {}
    existing = _load_library_index(out)
    for sid, entry in existing.items():
        if sid == replacing_session_id:
            continue
        mp = _safe_library_child(out, entry["manifest"], label="manifest")
        if not mp.is_file():
            raise QorAtlasError(f"{mp}: missing manifest listed in {LIBRARY_NAME}", EXIT_BAD_INPUT)
        if sha256_file(mp) != entry["manifest_sha256"]:
            raise QorAtlasError(
                f"{mp}: existing manifest SHA-256 does not match {LIBRARY_NAME}; refusing to rewrite library",
                EXIT_BAD_INPUT,
            )
    return existing


def _update_library(
    out: Path,
    *,
    updated_session_id: str | None = None,
    forbidden_roots: tuple[Path, ...] = (),
) -> None:
    entries_by_id = _verify_existing_library(out, replacing_session_id=updated_session_id)
    if updated_session_id is not None:
        mp = _safe_library_child(out, f"{updated_session_id}.qoratlas.json", label="manifest")
        entries_by_id[updated_session_id] = {
            "session_id": updated_session_id,
            "manifest": mp.name,
            "manifest_sha256": sha256_file(mp),
        }
    elif not entries_by_id:
        for mp in sorted(out.glob("*.qoratlas.json")):
            m = _parse_json_object(mp, label=mp.name)
            if m.get("schema") != INDEX_SCHEMA:
                continue
            sid = validate_session_id(m.get("session_id"), label=f"{mp.name}:session_id")
            entries_by_id[sid] = {"session_id": sid, "manifest": mp.name, "manifest_sha256": sha256_file(mp)}
    entries = [entries_by_id[sid] for sid in sorted(entries_by_id)]
    lib = {"schema": LIBRARY_SCHEMA, "sessions": entries}
    safe_write_bytes(out / LIBRARY_NAME, _json_bytes(lib), forbidden_roots=forbidden_roots)


def _load_library_index(lib: Path) -> dict[str, dict]:
    if _is_symlink_or_junction(lib):
        raise QorAtlasError(f"library directory {lib} must not be a symlink", EXIT_BAD_INPUT)
    lib_path = lib / LIBRARY_NAME
    if _is_symlink_or_junction(lib_path):
        raise QorAtlasError(f"{lib_path} must not be a symlink", EXIT_BAD_INPUT)
    if not lib_path.is_file():
        raise QorAtlasError(f"no library index {lib_path}; run qoratlas index first", EXIT_BAD_INPUT)
    doc = _parse_json_object(lib_path, label=LIBRARY_NAME)
    if doc.get("schema") != LIBRARY_SCHEMA:
        raise QorAtlasError(f"{lib_path}: unsupported library schema {doc.get('schema')!r}", EXIT_BAD_INPUT)
    sessions = doc.get("sessions")
    if not isinstance(sessions, list):
        raise QorAtlasError(f"{lib_path}: sessions must be a list", EXIT_BAD_INPUT)
    entries: dict[str, dict] = {}
    for idx, entry in enumerate(sessions):
        if not isinstance(entry, dict):
            raise QorAtlasError(f"{lib_path}: sessions[{idx}] must be an object", EXIT_BAD_INPUT)
        sid = validate_session_id(entry.get("session_id"), label=f"{LIBRARY_NAME}:sessions[{idx}].session_id")
        manifest_name = _validate_basename(
            entry.get("manifest"), label=f"{LIBRARY_NAME}:sessions[{idx}].manifest"
        )
        if manifest_name != f"{sid}.qoratlas.json":
            raise QorAtlasError(
                f"{lib_path}: unexpected manifest name {manifest_name!r} for session {sid!r}",
                EXIT_BAD_INPUT,
            )
        msha = entry.get("manifest_sha256")
        if not isinstance(msha, str) or not _SHA256_RE.fullmatch(msha):
            raise QorAtlasError(f"{lib_path}: invalid manifest_sha256 for {sid}", EXIT_BAD_INPUT)
        if sid in entries:
            raise QorAtlasError(f"{lib_path}: duplicate session {sid}", EXIT_BAD_INPUT)
        entries[sid] = entry
    return entries


def _validate_manifest(mp: Path, m: dict, session_id: str) -> None:
    if m.get("schema") != INDEX_SCHEMA:
        raise QorAtlasError(f"{mp}: unsupported index schema {m.get('schema')!r}", EXIT_BAD_INPUT)
    if m.get("session_id") != session_id:
        raise QorAtlasError(
            f"{mp}: manifest session_id {m.get('session_id')!r} does not match {session_id!r}",
            EXIT_BAD_INPUT,
        )
    src = m.get("source")
    if not isinstance(src, dict):
        raise QorAtlasError(f"{mp}: source must be an object", EXIT_BAD_INPUT)
    if src.get("device_model") != EDGE_MODEL:
        raise QorAtlasError(f"{mp}: unsupported source device_model {src.get('device_model')!r}", EXIT_BAD_INPUT)
    src_sha = src.get("sha256")
    if not isinstance(src_sha, str) or not _SHA256_RE.fullmatch(src_sha):
        raise QorAtlasError(f"{mp}: invalid source sha256", EXIT_BAD_INPUT)

    scale = m.get("canon_scale")
    if not isinstance(scale, list) or len(scale) != len(CANON_SCALE):
        raise QorAtlasError(f"{mp}: canon_scale must have {len(CANON_SCALE)} numbers", EXIT_BAD_INPUT)
    for idx, val in enumerate(scale):
        if _require_finite_number(val, f"{mp.name}:canon_scale[{idx}]") == 0.0:
            raise QorAtlasError(f"{mp.name}:canon_scale[{idx}] must be non-zero", EXIT_BAD_INPUT)

    segments = m.get("segments")
    if not isinstance(segments, list) or not segments:
        raise QorAtlasError(f"{mp}: segments must be a non-empty list", EXIT_BAD_INPUT)
    for idx, seg in enumerate(segments):
        if not isinstance(seg, dict):
            raise QorAtlasError(f"{mp}: segments[{idx}] must be an object", EXIT_BAD_INPUT)
        vals = {}
        for key in _SEGMENT_INT_FIELDS:
            if key not in seg:
                raise QorAtlasError(f"{mp}: segments[{idx}] missing {key}", EXIT_BAD_INPUT)
            vals[key] = _require_int_value(seg[key], f"{mp.name}:segments[{idx}].{key}")
        if vals["sample_start"] < 0 or vals["n_samples"] <= 0:
            raise QorAtlasError(f"{mp}: segments[{idx}] has invalid sample bounds", EXIT_BAD_INPUT)
        if vals["row_start"] > vals["row_end"] or vals["t_start_us"] > vals["t_end_us"]:
            raise QorAtlasError(f"{mp}: segments[{idx}] has inverted row or time bounds", EXIT_BAD_INPUT)

    arrays = m.get("arrays")
    if not isinstance(arrays, dict):
        raise QorAtlasError(f"{mp}: arrays must be an object", EXIT_BAD_INPUT)
    for kind in ARRAY_KINDS:
        meta = arrays.get(kind)
        if not isinstance(meta, dict):
            raise QorAtlasError(f"{mp}: arrays.{kind} missing or invalid", EXIT_BAD_INPUT)
        if meta.get("dtype") != EXPECTED_ARRAY_DTYPES[kind].str:
            raise QorAtlasError(
                f"{mp}: arrays.{kind}.dtype {meta.get('dtype')!r} does not match expected "
                f"{EXPECTED_ARRAY_DTYPES[kind].str!r}",
                EXIT_BAD_INPUT,
            )
        asha = meta.get("sha256")
        if not isinstance(asha, str) or not _SHA256_RE.fullmatch(asha):
            raise QorAtlasError(f"{mp}: arrays.{kind}.sha256 is invalid", EXIT_BAD_INPUT)
        shape = meta.get("shape")
        if not isinstance(shape, list) or not shape:
            raise QorAtlasError(f"{mp}: arrays.{kind}.shape must be a non-empty list", EXIT_BAD_INPUT)
        for dim_idx, dim in enumerate(shape):
            dval = _require_int_value(dim, f"{mp.name}:arrays.{kind}.shape[{dim_idx}]")
            if dval < 0:
                raise QorAtlasError(f"{mp}: arrays.{kind}.shape[{dim_idx}] must be >= 0", EXIT_BAD_INPUT)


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
    session_id = validate_session_id(session_id)
    lib = Path(library_dir)
    entries = _load_library_index(lib)
    entry = entries.get(session_id)
    if entry is None:
        raise QorAtlasError(f"no index for session {session_id} in {lib}; run qoratlas index first")
    mp = _safe_library_child(lib, entry["manifest"], label="manifest")
    if not mp.is_file():
        raise QorAtlasError(f"no index for session {session_id} in {lib}; run qoratlas index first")
    if sha256_file(mp) != entry["manifest_sha256"]:
        raise QorAtlasError(f"{mp}: manifest SHA-256 does not match {LIBRARY_NAME}; rebuild the index")
    m = _parse_json_object(mp, label=mp.name)
    _validate_manifest(mp, m, session_id)
    loaded = {}
    for kind in ARRAY_KINDS:
        meta = m["arrays"][kind]
        p = _safe_library_child(lib, meta.get("file"), label=f"arrays.{kind}.file")
        if not p.is_file():
            raise QorAtlasError(f"{mp}: missing array file {meta['file']}")
        if sha256_file(p) != meta["sha256"]:
            raise QorAtlasError(f"{p}: SHA-256 does not match the manifest; rebuild the index")
        try:
            arr = np.load(p, allow_pickle=False)
        except (ValueError, OSError, EOFError, TypeError) as e:
            raise QorAtlasError(f"{p}: invalid array file ({e})", EXIT_BAD_INPUT) from e
        if not isinstance(arr, np.ndarray):
            raise QorAtlasError(f"{p}: expected a single numpy array", EXIT_BAD_INPUT)
        if arr.dtype != EXPECTED_ARRAY_DTYPES[kind] or arr.dtype.str != meta["dtype"]:
            raise QorAtlasError(f"{p}: array dtype {arr.dtype.str!r} does not match manifest", EXIT_BAD_INPUT)
        if list(arr.shape) != list(meta["shape"]):
            raise QorAtlasError(f"{p}: shape does not match the manifest")
        if kind in ("sig", "ctx") and not bool(np.all(np.isfinite(arr))):
            raise QorAtlasError(f"{p}: array contains non-finite values", EXIT_BAD_INPUT)
        loaded[kind] = arr
    if loaded["sig"].ndim != 2 or loaded["sig"].shape[1] != 8:
        raise QorAtlasError(f"{mp}: sig array must have shape (N, 8)", EXIT_BAD_INPUT)
    n = loaded["sig"].shape[0]
    if loaded["ctx"].shape != (n, 2) or loaded["btn"].shape != (n,) or loaded["t"].shape != (n,):
        raise QorAtlasError(f"{mp}: array lengths are inconsistent across sig/ctx/btn/t", EXIT_BAD_INPUT)
    for idx, seg in enumerate(m["segments"]):
        if seg["sample_start"] + seg["n_samples"] > n:
            raise QorAtlasError(f"{mp}: segments[{idx}] exceeds array length {n}", EXIT_BAD_INPUT)
    return LoadedIndex(m, loaded["sig"], loaded["ctx"], loaded["btn"], loaded["t"])


def list_library(library_dir) -> list[str]:
    return sorted(_load_library_index(Path(library_dir)).keys())
