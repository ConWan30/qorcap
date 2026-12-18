import hashlib
import json
import shutil
from pathlib import Path

import numpy as np
import pytest

from qoratlas import cli
from qoratlas.core import sakoe_chiba_dtw
from qoratlas.evaluate import SPENT_SESSIONS, guard_sessions
from qoratlas.errors import QorAtlasError
from synth import write_session


def sha(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def run(argv):
    return cli.main(argv)


def build_lib(tmp_path):
    a = write_session(tmp_path / "src", "sessA", seed=1, idle_gap_s=2.0)
    b = write_session(tmp_path / "src", "sessB", seed=2)
    lib = tmp_path / "lib"
    assert run(["index", str(a), "--out", str(lib)]) == 0
    assert run(["index", str(b), "--out", str(lib)]) == 0
    return a, b, lib


def test_index_schema_and_arrays(tmp_path):
    a, b, lib = build_lib(tmp_path)
    m = json.loads((lib / "sessA.qoratlas.json").read_text())
    assert m["schema"] == "qoratlas.v0"
    assert m["source"]["device_model"] == "dualsense_edge"
    assert m["source"]["sha256"] == sha(a / "hand_timeline.v0.jsonl")
    assert m["channels"] == ["lx", "ly", "rx", "ry", "vlx", "vly", "vrx", "vry"]
    assert len(m["segments"]) == 2  # split on the 2 s idle gap
    sig = np.load(lib / "sessA.qoratlas.sig.npy")
    ctx = np.load(lib / "sessA.qoratlas.ctx.npy")
    btn = np.load(lib / "sessA.qoratlas.btn.npy")
    t = np.load(lib / "sessA.qoratlas.t.npy")
    n = sum(s["n_samples"] for s in m["segments"])
    assert sig.shape == (n, 8) and sig.dtype == np.dtype("<f4")
    assert ctx.shape == (n, 2) and ctx.dtype == np.dtype("<f4")
    assert btn.shape == (n,) and btn.dtype == np.dtype("<u4")
    assert t.shape == (n,) and t.dtype == np.dtype("<i8")
    for kind, arr_file in (("sig", "sig"), ("ctx", "ctx"), ("btn", "btn"), ("t", "t")):
        assert m["arrays"][kind]["sha256"] == sha(lib / f"sessA.qoratlas.{arr_file}.npy")
    lib_doc = json.loads((lib / "qoratlas.library.json").read_text())
    assert [s["session_id"] for s in lib_doc["sessions"]] == ["sessA", "sessB"]


def test_index_is_deterministic_and_detects_array_change(tmp_path):
    a = write_session(tmp_path / "src", "sessA")
    for name in ("l1", "l2"):
        assert run(["index", str(a), "--out", str(tmp_path / name)]) == 0
    for suffix in (".qoratlas.json", ".qoratlas.sig.npy", ".qoratlas.ctx.npy", ".qoratlas.btn.npy", ".qoratlas.t.npy"):
        assert (tmp_path / "l1" / f"sessA{suffix}").read_bytes() == (tmp_path / "l2" / f"sessA{suffix}").read_bytes()
    p = tmp_path / "l1" / "sessA.qoratlas.sig.npy"
    data = bytearray(p.read_bytes())
    data[-1] ^= 0x01
    p.write_bytes(bytes(data))
    assert run(["inspect", "sessA", "--library", str(tmp_path / "l1")]) == 2


def test_rejects_non_edge_device(tmp_path):
    d = write_session(tmp_path / "src", "regular", device_model="dualsense")
    out = tmp_path / "lib"
    assert run(["index", str(d), "--out", str(out)]) == 3
    assert not (out / "regular.qoratlas.json").exists()


def test_rejects_wrong_schema_and_missing_file(tmp_path):
    d = write_session(tmp_path / "src", "wrong")
    p = d / "hand_timeline.v0.jsonl"
    lines = p.read_text().splitlines()
    h = json.loads(lines[0]); h["schema"] = "something-else"; lines[0] = json.dumps(h)
    p.write_text("\n".join(lines) + "\n")
    assert run(["index", str(d), "--out", str(tmp_path / "lib")]) == 2
    assert run(["index", str(tmp_path / "nope"), "--out", str(tmp_path / "lib")]) == 2


def test_output_inside_session_refused_and_existing_output(tmp_path):
    a = write_session(tmp_path / "src", "sessA")
    assert run(["index", str(a), "--out", str(a / "atlas")]) == 2
    assert not (a / "atlas").exists()
    lib = tmp_path / "lib"
    assert run(["index", str(a), "--out", str(lib)]) == 0
    assert run(["index", str(a), "--out", str(lib)]) == 4
    assert run(["index", str(a), "--out", str(lib), "--force"]) == 0


def test_source_sha256_unchanged_by_index_query_inspect(tmp_path):
    a, b, lib = build_lib(tmp_path)
    before = {p: sha(p / "hand_timeline.v0.jsonl") for p in (a, b)}
    names_before = sorted(x.name for x in a.iterdir())
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib), "--save"]) == 0
    assert run(["inspect", "sessB", "--library", str(lib), "--at", "3.0", "--source", str(b)]) == 0
    assert run(["index", str(a), "--out", str(lib), "--force"]) == 0
    assert {p: sha(p / "hand_timeline.v0.jsonl") for p in (a, b)} == before
    assert sorted(x.name for x in a.iterdir()) == names_before


def test_query_output_schema_trace_and_determinism(tmp_path, capsys):
    a, b, lib = build_lib(tmp_path)
    args = ["query", "--from", "sessA", "--at", "3.0", "--library", str(lib), "--json", "--save"]
    capsys.readouterr()
    assert run(args) == 0
    first = capsys.readouterr().out
    assert run(args) == 0
    second = capsys.readouterr().out
    assert first == second
    doc = json.loads(first)
    assert doc["schema"] == "qoratlas.query.v0"
    assert doc["query"]["axes"] == "both" and doc["query"]["stride_s"] == 0.20
    assert 1 <= len(doc["hits"]) <= 5
    for h in doc["hits"]:
        assert h["session_id"] == "sessB"  # default scope cross
        assert h["t_end_us"] > h["t_start_us"]
        assert h["source_rows"][0] <= h["source_rows"][1]
        assert h["source_sha256"] == sha(b / "hand_timeline.v0.jsonl")
        assert h["dtw_distance"] is not None
    saved = list((lib / "queries").glob("*.qoratlas.query.json"))
    assert len(saved) == 1
    anchors = [h["anchor_s"] for h in doc["hits"]]
    for i in range(len(anchors)):
        for j in range(i + 1, len(anchors)):
            assert abs(anchors[i] - anchors[j]) >= 1.5


def test_axis_modes_and_prefilters_run(tmp_path, capsys):
    a, b, lib = build_lib(tmp_path)
    capsys.readouterr()
    for axes in ("aim", "move", "both"):
        for pf in ("none", "ads", "fire", "ads_fire"):
            assert run(["query", "--from", "sessA", "--at", "5.0", "--library", str(lib),
                        "--axes", axes, "--prefilter", pf, "--json"]) == 0
            json.loads(capsys.readouterr().out)
    assert run(["query", "--from", "sessA", "--at", "5.0", "--library", str(lib), "--button", "circle", "--rerank", "none"]) == 0
    assert run(["query", "--from", "sessA", "--at", "5.0", "--library", str(lib), "--button", "nope"]) == 2
    assert run(["query", "--from", "sessA", "--at", "5.0", "--library", str(lib), "--window", "1.5"]) == 2


def test_query_in_gap_exit_5(tmp_path):
    a = write_session(tmp_path / "src", "sessA", idle_gap_s=3.0)
    lib = tmp_path / "lib"
    assert run(["index", str(a), "--out", str(lib)]) == 0
    m = json.loads((lib / "sessA.qoratlas.json").read_text())
    gap_t = (m["segments"][0]["t_end_us"] + m["segments"][1]["t_start_us"]) / 2e6
    assert run(["query", "--from", "sessA", "--at", str(gap_t), "--library", str(lib)]) == 5


def test_low_motion_gate_skips_still_windows(tmp_path, capsys):
    a = write_session(tmp_path / "src", "moving", seed=1)
    s = write_session(tmp_path / "src", "still", still=True)
    lib = tmp_path / "lib"
    assert run(["index", str(a), "--out", str(lib)]) == 0
    assert run(["index", str(s), "--out", str(lib)]) == 0
    capsys.readouterr()
    assert run(["query", "--from", "moving", "--at", "4.0", "--library", str(lib), "--sessions", "still", "--json"]) == 0
    gated = json.loads(capsys.readouterr().out)
    assert gated["hits"] == []
    assert gated["low_motion_skipped"] > 0
    assert run(["query", "--from", "moving", "--at", "4.0", "--library", str(lib), "--sessions", "still",
                "--json", "--include-low-motion"]) == 0
    ungated = json.loads(capsys.readouterr().out)
    assert len(ungated["hits"]) > 0
    assert ungated["low_motion_skipped"] == 0
    capsys.readouterr()
    assert run(["inspect", "still", "--library", str(lib), "--at", "4.0"]) == 0
    info = json.loads(capsys.readouterr().out)
    assert info["window"]["both"]["low_motion"] is True
    # a still query moment is flagged
    capsys.readouterr()
    assert run(["query", "--from", "still", "--at", "4.0", "--library", str(lib), "--sessions", "moving", "--json"]) == 0
    assert json.loads(capsys.readouterr().out)["query_low_motion"] is True


def test_eval_refuses_non_spent_sessions_before_opening(tmp_path, monkeypatch):
    opened = []
    real_open = open

    def spy_open(file, *a, **k):
        opened.append(str(file))
        return real_open(file, *a, **k)

    monkeypatch.setattr("builtins.open", spy_open)
    rc = run(["eval", "--sessions-root", str(tmp_path / "does-not-exist"),
              "--sessions", "20261121-124027,20261121-999999", "--out", str(tmp_path / "out")])
    assert rc == 6
    assert not any("does-not-exist" in p for p in opened)
    assert not (tmp_path / "out").exists()
    with pytest.raises(QorAtlasError) as e:
        guard_sessions(["20261121-104657"])
    assert e.value.code == 6
    guard_sessions(list(SPENT_SESSIONS))


def _brute_dtw(a, b, band):
    n, m = len(a), len(b)
    best = {}

    def rec(i, j):
        if i == n and j == m:
            return 0.0
        if i >= n or j >= m or abs((i + 1) - (j + 1)) > band:
            return float("inf")
        c = float(np.sum((a[i] - b[j]) ** 2))
        return c + min(rec(i + 1, j + 1), rec(i + 1, j), rec(i, j + 1))
    return (rec(0, 0) / n) ** 0.5


def test_dtw_matches_bruteforce():
    rng = np.random.default_rng(0)
    a = rng.normal(size=(7, 3))
    b = rng.normal(size=(7, 3))
    assert sakoe_chiba_dtw(a, b, band=2) == pytest.approx(_brute_dtw(a, b, 2), rel=1e-9)
    assert sakoe_chiba_dtw(a, a, band=2) == pytest.approx(0.0)


def _update_lib_entry_sha(lib: Path, session_id: str) -> None:
    lib_path = lib / "qoratlas.library.json"
    lib_doc = json.loads(lib_path.read_text(encoding="utf-8"))
    for entry in lib_doc["sessions"]:
        if entry["session_id"] == session_id:
            entry["manifest_sha256"] = sha(lib / entry["manifest"])
    lib_path.write_text(json.dumps(lib_doc, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")


def _link_or_mock(monkeypatch_ctx, link: Path, target: Path, is_dir: bool) -> None:
    try:
        link.symlink_to(target, target_is_directory=is_dir)
    except OSError:
        if is_dir:
            shutil.copytree(target, link)
        else:
            shutil.copyfile(target, link)
        real_is_symlink = Path.is_symlink

        def spy_is_symlink(self):
            if self == link:
                return True
            return real_is_symlink(self)

        monkeypatch_ctx.setattr(Path, "is_symlink", spy_is_symlink)


def test_eval_refuses_symlinked_spent_session_dir_and_timeline(tmp_path, monkeypatch):
    root_a = tmp_path / "root_a"
    write_session(root_a, "20261121-112923", seed=1)
    unspent_a = write_session(root_a, "20261121-999999", seed=3)
    out_a = tmp_path / "out_a"
    with monkeypatch.context() as mp:
        _link_or_mock(mp, root_a / "20261121-124027", unspent_a, is_dir=True)
        assert run(["eval", "--sessions-root", str(root_a), "--out", str(out_a)]) == 6
    assert not out_a.exists()

    root_b = tmp_path / "root_b"
    sess_b = root_b / "20261121-124027"
    sess_b.mkdir(parents=True, exist_ok=True)
    write_session(root_b, "20261121-112923", seed=2)
    unspent_b = write_session(root_b, "20261121-999999", seed=4)
    out_b = tmp_path / "out_b"
    out_idx = tmp_path / "idx_b"
    with monkeypatch.context() as mp:
        _link_or_mock(
            mp,
            sess_b / "hand_timeline.v0.jsonl",
            unspent_b / "hand_timeline.v0.jsonl",
            is_dir=False,
        )
        assert run(["eval", "--sessions-root", str(root_b), "--out", str(out_b)]) == 6
        assert run(["index", str(sess_b), "--out", str(out_idx)]) == 6
    assert not out_b.exists()
    assert not out_idx.exists()


def test_eval_rejects_out_inside_session_before_mkdir(tmp_path):
    root = tmp_path / "spent"
    s0 = write_session(root, SPENT_SESSIONS[0], seed=1)
    s1 = write_session(root, SPENT_SESSIONS[1], seed=2)
    before_s0 = sorted(p.name for p in s0.iterdir())
    before_s1 = sorted(p.name for p in s1.iterdir())
    out = s0 / "evout"
    assert run(["eval", "--sessions-root", str(root), "--out", str(out)]) == 2
    assert not out.exists()
    assert sorted(p.name for p in s0.iterdir()) == before_s0
    assert sorted(p.name for p in s1.iterdir()) == before_s1


def test_malformed_timeline_inputs_exit_2_cleanly(tmp_path, capsys):
    header = json.dumps({
        "type": "header", "schema": "qorcap-hand-timeline/v0", "device_model": "dualsense_edge",
        "transport": "usb-hid", "analog_min_gap_us": 4000,
        "clock_domain": "qorcap-engine-instant-us", "t_us": 0,
    })
    good_row = json.dumps({
        "type": "in", "t_us": 300000, "lx": 128, "ly": 128, "rx": 128, "ry": 128,
        "l2": 0, "r2": 0, "buttons": 0, "device_model": "dualsense_edge",
    })
    bad_lines = [
        ("nan_stick", '{"type": "in", "t_us": 305000, "lx": NaN, "ly": 128, "rx": 128, "ry": 128, "l2": 0, "r2": 0, "buttons": 0}'),
        ("inf_stick", '{"type": "in", "t_us": 305000, "lx": 128, "ly": Infinity, "rx": 128, "ry": 128, "l2": 0, "r2": 0, "buttons": 0}'),
        ("str_stick", json.dumps({"type": "in", "t_us": 305000, "lx": 128, "ly": 128, "rx": "bad", "ry": 128, "l2": 0, "r2": 0, "buttons": 0})),
        ("null_stick", json.dumps({"type": "in", "t_us": 305000, "lx": 128, "ly": 128, "rx": 128, "ry": None, "l2": 0, "r2": 0, "buttons": 0})),
        ("non_object", "[1, 2, 3]"),
    ]
    capsys.readouterr()
    for name, bad_line in bad_lines:
        sess = tmp_path / "src" / name
        sess.mkdir(parents=True, exist_ok=True)
        (sess / "hand_timeline.v0.jsonl").write_text(
            "\n".join([header, good_row, bad_line]) + "\n", encoding="utf-8", newline="\n"
        )
        out = tmp_path / "lib" / name
        assert run(["index", str(sess), "--out", str(out)]) == 2
        assert not out.exists()
        assert "qoratlas:" in capsys.readouterr().err


def test_malformed_manifest_object_npy_and_stride_nan_exit_2(tmp_path):
    _, _, lib = build_lib(tmp_path)
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib), "--stride", "nan"]) == 2
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib), "--stride", "inf"]) == 2
    assert run(["query", "--from", "sessA", "--at", "nan", "--library", str(lib)]) == 2
    assert run(["inspect", "sessA", "--library", str(lib), "--at", "nan"]) == 2

    # Object-dtype .npy with matching hashes must be refused cleanly on load.
    sig_path = lib / "sessA.qoratlas.sig.npy"
    np.save(sig_path, np.array(["obj"], dtype=object), allow_pickle=True)
    m_path = lib / "sessA.qoratlas.json"
    m = json.loads(m_path.read_text(encoding="utf-8"))
    m["arrays"]["sig"]["sha256"] = sha(sig_path)
    m_path.write_text(json.dumps(m, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")
    _update_lib_entry_sha(lib, "sessA")
    assert run(["inspect", "sessA", "--library", str(lib)]) == 2
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib)]) == 2

    # Incomplete manifest (missing arrays) and truncated JSON must exit 2 cleanly.
    del m["arrays"]
    m_path.write_text(json.dumps(m, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")
    _update_lib_entry_sha(lib, "sessA")
    assert run(["inspect", "sessA", "--library", str(lib)]) == 2

    (lib / "sessB.qoratlas.json").write_text("{corrupt", encoding="utf-8", newline="\n")
    assert run(["inspect", "sessB", "--library", str(lib)]) == 2


def test_manifest_sha256_mismatch_rejected_on_query_and_inspect(tmp_path):
    _, _, lib = build_lib(tmp_path)
    mp = lib / "sessB.qoratlas.json"
    m = json.loads(mp.read_text(encoding="utf-8"))
    m["segments"][0]["row_start"] += 5
    mp.write_text(json.dumps(m, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")
    assert run(["inspect", "sessB", "--library", str(lib)]) == 2
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib)]) == 2


def test_path_traversal_blocked_in_session_ids_and_array_filenames(tmp_path, capsys):
    _, _, lib = build_lib(tmp_path)
    outside = tmp_path / "outside"
    outside.mkdir(parents=True, exist_ok=True)
    evil_npy = outside / "evil.npy"
    shutil.copyfile(lib / "sessA.qoratlas.sig.npy", evil_npy)
    shutil.copyfile(lib / "sessA.qoratlas.json", outside / "evil.qoratlas.json")

    assert run(["inspect", "../outside/evil", "--library", str(lib)]) == 2
    assert run(["query", "--from", "../outside/evil", "--at", "3.0", "--library", str(lib)]) == 2
    assert run(["query", "--from", "sessA", "--at", "3.0", "--sessions", "../outside/evil", "--library", str(lib)]) == 2

    mp = lib / "sessA.qoratlas.json"
    m = json.loads(mp.read_text(encoding="utf-8"))
    m["arrays"]["sig"]["file"] = "../outside/evil.npy"
    m["arrays"]["sig"]["sha256"] = sha(evil_npy)
    mp.write_text(json.dumps(m, indent=2, sort_keys=True) + "\n", encoding="utf-8", newline="\n")
    _update_lib_entry_sha(lib, "sessA")
    capsys.readouterr()
    assert run(["inspect", "sessA", "--library", str(lib)]) == 2
    err = capsys.readouterr().err
    assert "arrays.sig.file" in err
    assert "plain filename" in err
    assert run(["query", "--from", "sessA", "--at", "3.0", "--library", str(lib)]) == 2
