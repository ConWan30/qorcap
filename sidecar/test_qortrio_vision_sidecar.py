"""Offline unit tests for sidecar/qortrio_vision_sidecar.py (no GPU, no network)."""

from __future__ import annotations

import json
import sys
import tempfile
import unittest
from pathlib import Path

_SIDECAR_DIR = Path(__file__).resolve().parent
if str(_SIDECAR_DIR) not in sys.path:
    sys.path.insert(0, str(_SIDECAR_DIR))

from qortrio_vision_sidecar import (  # noqa: E402
    LicensePolicyError,
    ModelSpec,
    VisionSidecarBridge,
    compute_dis_optical_flow_q8,
    compute_dis_optical_flow_with_backend,
    validate_model_spec,
)


class _StubOnnxRunner:
    def __init__(self, events: list[dict], recrop_bps: int) -> None:
        self._events = events
        self._recrop_bps = recrop_bps

    def detect_hud_events(self, frame_gray, ts_us: int) -> list[dict]:
        return list(self._events)

    def recrop_pass2_bps(self, frame_gray, event_kind: str) -> int:
        return self._recrop_bps


def _synthetic_frame(shift_x: int, h: int = 180, w: int = 320) -> list[list[int]]:
    return [
        [220 if ((c - shift_x) // 16 + (r // 16)) % 2 == 0 else 30 for c in range(w)]
        for r in range(h)
    ]


class TestQorTrioVisionSidecar(unittest.TestCase):
    def _valid_specs(self) -> tuple[ModelSpec, ModelSpec, ModelSpec]:
        return (
            ModelSpec(name="d-fine-n-coco", license_id="Apache-2.0", dataset="coco"),
            ModelSpec(name="mobilenetv4-conv-small", license_id="Apache-2.0", dataset="imagenet"),
            ModelSpec(name="pp-ocrv5-rapidocr", license_id="Apache-2.0", dataset="ocr"),
        )

    def test_license_guardrail_rejects_forbidden_models_and_licenses(self) -> None:
        det, rec, ocr = self._valid_specs()
        validate_model_spec(det)
        validate_model_spec(rec)
        validate_model_spec(ocr)

        forbidden_cases = [
            ModelSpec(name="d-fine-s-coco", license_id="Apache-2.0", dataset="Objects 365"),
            ModelSpec(name="d-fine-s-coco", license_id="Apache-2.0", dataset="objects-365"),
            ModelSpec(name="d-fine-s-coco", license_id="Apache-2.0", dataset="obj365"),
            ModelSpec(name="d-fine-s-coco", license_id="Apache-2.0", dataset="coco\u200b"),
            ModelSpec(name="d-fine-s-coco", license_id="Apache-2.0", dataset="c\u043eco"),
            ModelSpec(name="d-fine-n-coco", license_id="Apache-2.0", package="ultra lytics"),
            ModelSpec(name="d-fine-n-coco", license_id="Apache-2.0", package="ultralytics"),
            ModelSpec(name="d-fine-n-coco", license_id="Apache-2.0", package="torch"),
            ModelSpec(name="d-fine-s-objects365", license_id="Apache-2.0", dataset="objects365"),
            ModelSpec(name="yolov8n", license_id="AGPL-3.0", package="ultralytics"),
            ModelSpec(name="dinov3-small", license_id="Apache-2.0", dataset="lvd"),
            ModelSpec(name="d-fine-n-coco", license_id="GPL-3.0", dataset="coco"),
            ModelSpec(name="unknown-model", license_id="Apache-2.0", dataset="coco"),
        ]
        for bad in forbidden_cases:
            with self.subTest(bad=bad):
                with self.assertRaises(LicensePolicyError):
                    validate_model_spec(bad)

    def test_n3_allowed_model_with_objects365_dataset_rejected(self) -> None:
        spec = ModelSpec(name="d-fine-n-coco", license_id="Apache-2.0", dataset="objects365")
        with self.assertRaises(LicensePolicyError):
            validate_model_spec(spec)

    def test_dis_optical_flow_q8_static_vs_moving_synthetic_frames(self) -> None:
        f0 = _synthetic_frame(0)
        f1 = _synthetic_frame(0)
        f2 = _synthetic_frame(4)
        mag_static, backend_static = compute_dis_optical_flow_with_backend(f0, f1)
        mag_moving, backend_moving = compute_dis_optical_flow_with_backend(f0, f2)
        self.assertEqual(mag_static, 0)
        self.assertGreater(mag_moving, 0)
        self.assertIn(backend_static, ("opencv_dis_cpu", "pure_python_l1_fallback"))
        self.assertEqual(backend_static, backend_moving)
        self.assertEqual(compute_dis_optical_flow_q8(f0, f1), 0)

    def test_bridge_rejects_always_open_recrop_gate_and_reports_backend(self) -> None:
        det, rec, ocr = self._valid_specs()
        runner = _StubOnnxRunner(events=[], recrop_bps=9_000)
        with self.assertRaises(ValueError):
            VisionSidecarBridge(
                detector_spec=det,
                recrop_spec=rec,
                ocr_spec=ocr,
                runner=runner,
                recrop_lower_bps=0,
            )
        bridge = VisionSidecarBridge(
            detector_spec=det,
            recrop_spec=rec,
            ocr_spec=ocr,
            runner=runner,
        )
        out = bridge.process_frame_pair(
            prev_gray=_synthetic_frame(0),
            curr_gray=_synthetic_frame(4),
            ts_us=100_000,
            hid_anchor_us=90_000,
        )
        self.assertIn(out["flow_backend"], ("opencv_dis_cpu", "pure_python_l1_fallback"))
        self.assertEqual(out["optical_flow"][0]["flow_backend"], out["flow_backend"])

    def test_pass2_recrop_and_abstain_queue_jsonl_isolation(self) -> None:
        det, rec, ocr = self._valid_specs()
        # Borderline Pass-1 (7200) -> Pass-2 re-crop fails (7800 < 8500) -> written to abstain_queue.jsonl
        runner = _StubOnnxRunner(
            events=[{"event_kind": "hitmarker", "confidence_bps": 7_200}],
            recrop_bps=7_800,
        )
        bridge = VisionSidecarBridge(
            detector_spec=det,
            recrop_spec=rec,
            ocr_spec=ocr,
            runner=runner,
        )
        with tempfile.TemporaryDirectory() as td:
            q_path = Path(td) / "abstain_queue.jsonl"
            out = bridge.process_frame_pair(
                prev_gray=_synthetic_frame(10),
                curr_gray=_synthetic_frame(30),
                ts_us=500_000,
                hid_anchor_us=450_000,
                abstain_queue_path=q_path,
            )
            self.assertEqual(out["schema"], "qortrio.vision_obs.v1")
            self.assertEqual(out["abstained_count"], 1)
            self.assertEqual(out["hud_events"][0]["pass2_recrop_bps"], 7_800)
            self.assertTrue(q_path.is_file())
            lines = q_path.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 1)
            row = json.loads(lines[0])
            self.assertEqual(row["reason"], "pass2_recrop_uncertain")
            self.assertEqual(row["event_kind"], "hitmarker")
            self.assertIsInstance(row["pass1_bps"], int)
            self.assertIsInstance(row["ts_us"], int)

    def test_pass2_recrop_promotes_when_above_threshold(self) -> None:
        det, rec, ocr = self._valid_specs()
        runner = _StubOnnxRunner(
            events=[{"event_kind": "killfeed", "confidence_bps": 7_500}],
            recrop_bps=9_100,
        )
        bridge = VisionSidecarBridge(
            detector_spec=det,
            recrop_spec=rec,
            ocr_spec=ocr,
            runner=runner,
        )
        with tempfile.TemporaryDirectory() as td:
            q_path = Path(td) / "abstain_queue.jsonl"
            out = bridge.process_frame_pair(
                prev_gray=_synthetic_frame(0),
                curr_gray=_synthetic_frame(20),
                ts_us=200_000,
                hid_anchor_us=180_000,
                abstain_queue_path=q_path,
            )
            self.assertEqual(out["abstained_count"], 0)
            self.assertFalse(q_path.exists())
            self.assertEqual(out["hud_events"][0]["pass2_recrop_bps"], 9_100)


if __name__ == "__main__":
    unittest.main()
