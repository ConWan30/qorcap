"""Apache-2.0/MIT/BSD Vision Event Sidecar Bridge for QorTrio Phase 3 Step 3.

Supports:
- OpenCV DISOpticalFlow (320x180 CPU) with pure-Python fallback in headless CI.
- Pluggable ONNX runner interface for:
  - D-FINE-N / D-FINE-S (COCO pretrain only; rejects Objects365)
  - MobileNetV4-Conv-Small (Pass-2 1:1 re-crop)
  - PP-OCRv5 / PP-OCRv6 (RapidOCR ONNX)
- Explicit license guardrail failing closed on GPL/AGPL/gated models or packages.
- Emits integer us/bps JSON observations and routes ABSTAIN_UNCERTAIN clips to a
  separate `abstain_queue.jsonl` (never mixed into LeRobot/MCAP shards).
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Protocol, Sequence

DIS_WIDTH = 320
DIS_HEIGHT = 180
MAX_BPS = 10_000

ALLOWED_LICENSES = frozenset({"Apache-2.0", "MIT", "BSD-2-Clause", "BSD-3-Clause"})
ALLOWED_MODELS = frozenset(
    {
        "dis-optical-flow",
        "d-fine-n-coco",
        "d-fine-s-coco",
        "mobilenetv4-conv-small",
        "pp-ocrv5-rapidocr",
        "pp-ocrv6-rapidocr",
    }
)
FORBIDDEN_TOKENS = (
    "ultralytics",
    "yolo",
    "dinov3",
    "objects365",
    "gpl",
    "agpl",
)


class LicensePolicyError(ValueError):
    """Raised fail-closed when a forbidden, GPL/AGPL, or gated model/package is requested."""


@dataclass(frozen=True)
class ModelSpec:
    name: str
    license_id: str
    dataset: str = "coco"
    package: str = "onnxruntime"


def validate_model_spec(spec: ModelSpec) -> None:
    """Fail closed on any forbidden package, model, dataset, or non-permissive license."""
    combined = f"{spec.name} {spec.license_id} {spec.dataset} {spec.package}".lower()
    for token in FORBIDDEN_TOKENS:
        if token in combined:
            raise LicensePolicyError(
                f"FORBIDDEN_LICENSE_OR_MODEL: token {token!r} rejected in {spec.name!r}"
            )
    if spec.license_id not in ALLOWED_LICENSES:
        raise LicensePolicyError(
            f"FORBIDDEN_LICENSE_OR_MODEL: license {spec.license_id!r} not in {sorted(ALLOWED_LICENSES)}"
        )
    if spec.name.lower() not in ALLOWED_MODELS:
        raise LicensePolicyError(
            f"FORBIDDEN_LICENSE_OR_MODEL: model {spec.name!r} is not on the Apache-2.0/MIT/BSD allowlist"
        )


def compute_dis_optical_flow_q8(
    prev_gray: Sequence[Sequence[int]],
    curr_gray: Sequence[Sequence[int]],
) -> int:
    """Compute integer Q8 mean motion magnitude on 320x180 (or synthetic) grayscale frames.

    Uses OpenCV DISOpticalFlow (CPU) when `cv2` and `numpy` are available, falling back
    to deterministic integer L1 frame-difference magnitude in headless CI.
    """
    if not prev_gray or not curr_gray or len(prev_gray) != len(curr_gray):
        raise ValueError("frames must be non-empty and match in height")
    h = len(prev_gray)
    w = len(prev_gray[0])
    if w == 0 or len(curr_gray[0]) != w:
        raise ValueError("frames must be non-empty and match in width")

    try:
        import cv2  # type: ignore
        import numpy as np  # type: ignore

        p_arr = np.asarray(prev_gray, dtype=np.uint8)
        c_arr = np.asarray(curr_gray, dtype=np.uint8)
        if p_arr.shape != (DIS_HEIGHT, DIS_WIDTH):
            p_arr = cv2.resize(p_arr, (DIS_WIDTH, DIS_HEIGHT), interpolation=cv2.INTER_AREA)
            c_arr = cv2.resize(c_arr, (DIS_WIDTH, DIS_HEIGHT), interpolation=cv2.INTER_AREA)
        dis = cv2.DISOpticalFlow_create(cv2.DISOPTICAL_FLOW_PRESET_ULTRAFAST)
        flow = dis.calc(p_arr, c_arr, None)
        mag_mean = float(np.mean(np.abs(flow[:, :, 0]) + np.abs(flow[:, :, 1])))
        return max(0, int(round(mag_mean * 256.0)))
    except Exception:
        total_diff = 0
        pixels = h * w
        for r in range(h):
            row_p = prev_gray[r]
            row_c = curr_gray[r]
            for c in range(w):
                total_diff += abs(int(row_c[c]) - int(row_p[c]))
        return (total_diff * 256) // pixels


class OnnxEventRunner(Protocol):
    """Pluggable ONNX runner interface for D-FINE-N/S, MobileNetV4, and PP-OCRv5/v6."""

    def detect_hud_events(
        self, frame_gray: Sequence[Sequence[int]], ts_us: int
    ) -> list[dict[str, Any]]:
        ...

    def recrop_pass2_bps(
        self, frame_gray: Sequence[Sequence[int]], event_kind: str
    ) -> int:
        ...


class VisionSidecarBridge:
    """Offline/CPU vision sidecar bridge emitting integer us/bps observations and abstain queue."""

    def __init__(
        self,
        *,
        detector_spec: ModelSpec,
        recrop_spec: ModelSpec,
        ocr_spec: ModelSpec,
        runner: OnnxEventRunner,
        accept_threshold_bps: int = 8_500,
        recrop_lower_bps: int = 6_500,
    ) -> None:
        validate_model_spec(detector_spec)
        validate_model_spec(recrop_spec)
        validate_model_spec(ocr_spec)
        if not (0 <= recrop_lower_bps <= accept_threshold_bps <= MAX_BPS):
            raise ValueError("invalid conformal bps thresholds")
        self.detector_spec = detector_spec
        self.recrop_spec = recrop_spec
        self.ocr_spec = ocr_spec
        self.runner = runner
        self.accept_threshold_bps = int(accept_threshold_bps)
        self.recrop_lower_bps = int(recrop_lower_bps)

    def process_frame_pair(
        self,
        *,
        prev_gray: Sequence[Sequence[int]],
        curr_gray: Sequence[Sequence[int]],
        ts_us: int,
        hid_anchor_us: int | None,
        abstain_queue_path: Path | None = None,
    ) -> dict[str, Any]:
        """Process a frame pair into integer optical_flow + hud_events JSON observations."""
        motion_q8 = compute_dis_optical_flow_q8(prev_gray, curr_gray)
        flow_bps = min(MAX_BPS, 9_200 if motion_q8 >= 256 else 4_000)
        flow_obs = {
            "ts_us": int(ts_us),
            "confidence_bps": int(flow_bps),
            "pass2_recrop_bps": None,
            "motion_mag_q8": int(motion_q8),
            "hid_anchor_us": None if hid_anchor_us is None else int(hid_anchor_us),
        }

        hud_obs_list: list[dict[str, Any]] = []
        abstained_entries: list[dict[str, Any]] = []

        raw_events = self.runner.detect_hud_events(curr_gray, int(ts_us))
        for ev in raw_events:
            kind = str(ev["event_kind"])
            p1_bps = int(ev["confidence_bps"])
            p2_bps: int | None = None
            abstain_reason: str | None = None

            if p1_bps < self.accept_threshold_bps:
                if p1_bps >= self.recrop_lower_bps:
                    p2_bps = int(self.runner.recrop_pass2_bps(curr_gray, kind))
                    if p2_bps < self.accept_threshold_bps:
                        abstain_reason = "pass2_recrop_uncertain"
                else:
                    abstain_reason = "below_conformal_threshold"

            if hid_anchor_us is None:
                abstain_reason = abstain_reason or "missing_hid_anchor"

            obs_item = {
                "ts_us": int(ts_us),
                "confidence_bps": p1_bps,
                "pass2_recrop_bps": p2_bps,
                "event_kind": kind,
                "hid_anchor_us": None if hid_anchor_us is None else int(hid_anchor_us),
            }
            hud_obs_list.append(obs_item)

            if abstain_reason is not None:
                abstained_entries.append(
                    {
                        "schema": "qortrio.abstain_queue.v1",
                        "stream": "hud_events",
                        "ts_us": int(ts_us),
                        "event_kind": kind,
                        "pass1_bps": p1_bps,
                        "pass2_recrop_bps": p2_bps,
                        "reason": abstain_reason,
                    }
                )

        if abstain_queue_path is not None and abstained_entries:
            abstain_queue_path.parent.mkdir(parents=True, exist_ok=True)
            with abstain_queue_path.open("a", encoding="utf-8", newline="\n") as fh:
                for entry in abstained_entries:
                    fh.write(json.dumps(entry, sort_keys=True, separators=(",", ":")) + "\n")

        return {
            "schema": "qortrio.vision_obs.v1",
            "optical_flow": [flow_obs],
            "hud_events": hud_obs_list,
            "abstained_count": len(abstained_entries),
        }
