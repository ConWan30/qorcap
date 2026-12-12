//! Read-only, deterministic, float-free offline archive replay runner for saved QorCap match folders.
//!
//! Never modifies or deletes any file inside `archive_dir`; never reads live recording files.
//! Emits `qortrio.sidecar.v1.json`, optional `abstain_queue.jsonl`, and `qorhub_lessons.jsonl`
//! strictly into a separate `output_dir`.

use core::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;
use sha2::{Digest, Sha256};

use super::audio_haptics::{detect_haptic_bursts_gt25hz, MIN_AUDIO_ONSET_FLOOR};
use super::clock_sync::{
    compute_clock_drift_regression, ClockSyncSummary, HidTransport, TimestampPair,
    MIN_WARMUP_FRAMES,
};
use super::sidecar_emitter::{
    emit_signed_sidecar_v1, CorrelationMetric, CorrelationStatus, SidecarEmitError, SidecarInput,
};
use super::vision_reader::{
    evaluate_vision_observations, ActiveLearningEntry, CalibrationGate, ConformalConfig,
    HudEventObs, OpticalFlowObs,
};
use super::volatile_imu::{
    ImuSample, VolatileImuRing, DEFAULT_RING_BUFFER_MS, HID_ALIGN_WINDOW_US,
    MIN_ANCHOR_RESPONSE_BPS,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReplayError {
    ArchiveNotFound,
    OutputOverwritesArchive,
    MissingReceipt,
    CorruptReceipt,
    StreamParseError(String),
    EmitError(SidecarEmitError),
    IoError(String),
}

impl ReplayError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ArchiveNotFound => "ARCHIVE_NOT_FOUND",
            Self::OutputOverwritesArchive => "OUTPUT_OVERWRITES_ARCHIVE",
            Self::MissingReceipt => "MISSING_RECEIPT",
            Self::CorruptReceipt => "CORRUPT_RECEIPT",
            Self::StreamParseError(_) => "STREAM_PARSE_ERROR",
            Self::EmitError(_) => "SIDECAR_EMIT_ERROR",
            Self::IoError(_) => "IO_ERROR",
        }
    }
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ReplayResult {
    pub parent_receipt_jcs_sha256: String,
    pub sidecar_path: PathBuf,
    pub abstain_queue_path: Option<PathBuf>,
    pub lessons_path: Option<PathBuf>,
    pub sidecar_json: String,
    pub verdict: String,
    pub lesson_count: usize,
    pub abstain_count: usize,
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 15) as usize] as char);
    }
    out
}

fn write_canonical_value(v: &serde_json::Value, out: &mut String) {
    match v {
        serde_json::Value::Null => out.push_str("null"),
        serde_json::Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        serde_json::Value::Number(n) => out.push_str(&n.to_string()),
        serde_json::Value::String(s) => {
            if let Ok(escaped) = serde_json::to_string(s) {
                out.push_str(&escaped);
            }
        }
        serde_json::Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical_value(item, out);
            }
            out.push(']');
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            out.push('{');
            for (i, (k, val)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if let Ok(ek) = serde_json::to_string(k) {
                    out.push_str(&ek);
                }
                out.push(':');
                write_canonical_value(val, out);
            }
            out.push('}');
        }
    }
}

fn canonical_jcs_sha256(val: &serde_json::Value) -> String {
    let mut buf = String::new();
    write_canonical_value(val, &mut buf);
    let digest = Sha256::digest(buf.as_bytes());
    hex_encode(&digest)
}

fn resolve_nonexistent_path(path: &Path) -> Result<PathBuf, ReplayError> {
    if path.exists() {
        return fs::canonicalize(path).map_err(|e| ReplayError::IoError(e.to_string()));
    }
    let mut missing = Vec::new();
    let mut cur = path;
    while !cur.exists() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        } else {
            break;
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => break,
        }
    }
    let mut base = if cur.exists() {
        fs::canonicalize(cur).map_err(|e| ReplayError::IoError(e.to_string()))?
    } else {
        std::env::current_dir().map_err(|e| ReplayError::IoError(e.to_string()))?
    };
    for part in missing.into_iter().rev() {
        base.push(part);
    }
    Ok(base)
}

fn ensure_safe_output_dir(archive_dir: &Path, output_dir: &Path) -> Result<(), ReplayError> {
    let canon_archive =
        fs::canonicalize(archive_dir).map_err(|_| ReplayError::ArchiveNotFound)?;
    if !canon_archive.is_dir() {
        return Err(ReplayError::ArchiveNotFound);
    }
    let resolved_out = resolve_nonexistent_path(output_dir)?;
    if resolved_out == canon_archive
        || resolved_out.starts_with(&canon_archive)
        || resolved_out.join("receipt.json").exists()
    {
        return Err(ReplayError::OutputOverwritesArchive);
    }
    Ok(())
}

fn load_clock_sync(archive_dir: &Path) -> Result<ClockSyncSummary, ReplayError> {
    let p = archive_dir.join("clock_sync.json");
    if !p.is_file() {
        return Ok(ClockSyncSummary {
            warmup_frames_dropped: MIN_WARMUP_FRAMES,
            drift_ppm: 0,
            offset_us: 0,
            sample_count: 0,
            hid_transport: HidTransport::Usb0x01,
        });
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    if raw.trim().is_empty() {
        return Ok(ClockSyncSummary {
            warmup_frames_dropped: MIN_WARMUP_FRAMES,
            drift_ppm: 0,
            offset_us: 0,
            sample_count: 0,
            hid_transport: HidTransport::Usb0x01,
        });
    }
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| ReplayError::StreamParseError(format!("clock_sync.json: {e}")))?;
    let warmup = val
        .get("warmup_frames_dropped")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| ReplayError::StreamParseError(String::from("missing warmup_frames_dropped")))?
        as u32;
    let transport = match val.get("hid_transport").and_then(|v| v.as_str()) {
        Some("usb_0x01") => HidTransport::Usb0x01,
        Some("bt_0x31") => HidTransport::Bt0x31,
        _ => return Err(ReplayError::StreamParseError(String::from("invalid hid_transport"))),
    };
    let pairs_arr = val
        .get("pairs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| ReplayError::StreamParseError(String::from("missing pairs")))?;
    let mut pairs = Vec::with_capacity(pairs_arr.len());
    for row in pairs_arr {
        let uvc_us = row
            .get("uvc_us")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("invalid uvc_us")))?;
        let hid_us = row
            .get("hid_us")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("invalid hid_us")))?;
        pairs.push(TimestampPair { uvc_us, hid_us });
    }
    compute_clock_drift_regression(&pairs, warmup, transport)
        .map_err(|e| ReplayError::StreamParseError(format!("clock_sync regression: {e}")))
}

fn load_inputs_and_imu(
    archive_dir: &Path,
    offset_us: i64,
) -> Result<(CorrelationMetric, super::volatile_imu::ZeroizedImuSummary, Vec<i64>), ReplayError> {
    let mut imu_ring = VolatileImuRing::new(DEFAULT_RING_BUFFER_MS)
        .map_err(|e| ReplayError::StreamParseError(e.to_string()))?;
    let p = archive_dir.join("inputs.jsonl");
    if !p.is_file() {
        let imu_tok = imu_ring.finalize_and_zeroize(&[], 0);
        return Ok((
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_inputs_stream")),
            },
            imu_tok,
            Vec::new(),
        ));
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    let mut hid_anchors = Vec::new();
    let mut total_inputs: i64 = 0;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| ReplayError::StreamParseError(format!("inputs.jsonl: {e}")))?;
        let ts_us = val
            .get("ts_us")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("inputs.jsonl missing ts_us")))?;
        total_inputs += 1;
        if val.get("hid_event").and_then(|v| v.as_bool()).unwrap_or(true) {
            hid_anchors.push(ts_us);
        }
        if val.get("gyro_x").is_some() || val.get("accel_z").is_some() {
            imu_ring.push(ImuSample {
                ts_us,
                gyro_x: val.get("gyro_x").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
                gyro_y: val.get("gyro_y").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
                gyro_z: val.get("gyro_z").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
                accel_x: val.get("accel_x").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
                accel_y: val.get("accel_y").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
                accel_z: val.get("accel_z").and_then(|v| v.as_i64()).unwrap_or(0) as i16,
            });
        }
    }

    let imu_tok = imu_ring.finalize_and_zeroize(&hid_anchors, offset_us);
    let hid_metric = if total_inputs == 0 {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("empty_inputs_stream")),
        }
    } else {
        CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 9_500,
            sample_count: total_inputs,
            offset_us,
            reason: None,
        }
    };
    Ok((hid_metric, imu_tok, hid_anchors))
}

fn load_audio_onset(
    archive_dir: &Path,
    hid_anchors: &[i64],
    offset_us: i64,
) -> Result<CorrelationMetric, ReplayError> {
    let p = archive_dir.join("audio_onset.jsonl");
    if !p.is_file() {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("missing_audio_onset_stream")),
        });
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    let mut onsets = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| ReplayError::StreamParseError(format!("audio_onset.jsonl: {e}")))?;
        let onset_us = val
            .get("onset_us")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("missing onset_us")))?;
        let energy = val.get("energy").and_then(|v| v.as_i64()).unwrap_or(0);
        if energy >= MIN_AUDIO_ONSET_FLOOR {
            onsets.push(onset_us);
        }
    }
    if onsets.is_empty() {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("empty_audio_onset_stream")),
        });
    }
    if hid_anchors.is_empty() {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: onsets.len() as i64,
            offset_us: 0,
            reason: Some(String::from("missing_hid_anchor_timestamps")),
        });
    }
    let mut unique_anchors = hid_anchors.to_vec();
    unique_anchors.sort_unstable();
    unique_anchors.dedup();
    let mut anchor_hit = vec![false; unique_anchors.len()];
    let mut aligned_count: i64 = 0;
    for &onset in &onsets {
        let mut matched = false;
        for (idx, &anchor) in unique_anchors.iter().enumerate() {
            let dt = onset.saturating_sub(anchor);
            if (0..=HID_ALIGN_WINDOW_US).contains(&dt) {
                anchor_hit[idx] = true;
                matched = true;
            }
        }
        if matched {
            aligned_count += 1;
        }
    }
    let resp = anchor_hit.iter().filter(|&&h| h).count() as i64;
    let resp_bps = (resp * 10_000) / (unique_anchors.len() as i64);
    if aligned_count == 0 {
        Ok(CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: onsets.len() as i64,
            offset_us,
            reason: Some(String::from("no_hid_aligned_audio_onset")),
        })
    } else if resp_bps < MIN_ANCHOR_RESPONSE_BPS {
        Ok(CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: resp_bps.clamp(0, 10_000),
            sample_count: aligned_count,
            offset_us,
            reason: Some(String::from("insufficient_hid_anchor_audio_response")),
        })
    } else {
        Ok(CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: resp_bps.min(10_000),
            sample_count: aligned_count,
            offset_us,
            reason: None,
        })
    }
}

fn load_haptics(archive_dir: &Path, offset_us: i64) -> Result<CorrelationMetric, ReplayError> {
    let p = archive_dir.join("haptics.jsonl");
    if !p.is_file() {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("missing_haptics_stream")),
        });
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    let mut samples = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value = serde_json::from_str(trimmed)
            .map_err(|e| ReplayError::StreamParseError(format!("haptics.jsonl: {e}")))?;
        let s = val
            .get("sample_1khz")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("missing sample_1khz")))?;
        samples.push(s as i16);
    }
    if samples.len() < 100 {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: samples.len() as i64,
            offset_us: 0,
            reason: Some(String::from("insufficient_haptic_samples")),
        });
    }
    let bursts = detect_haptic_bursts_gt25hz(&samples, 500);
    if bursts == 0 {
        Ok(CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: samples.len() as i64,
            offset_us,
            reason: Some(String::from("no_gt25hz_haptic_burst_detected")),
        })
    } else {
        let total_wins = (samples.len() / 100) as i64;
        let bps = (((bursts as i64) * 10_000) / total_wins).clamp(0, 10_000);
        Ok(CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: bps,
            sample_count: bursts as i64,
            offset_us,
            reason: None,
        })
    }
}

fn load_vision(
    archive_dir: &Path,
) -> Result<(CorrelationMetric, CorrelationMetric, Vec<ActiveLearningEntry>), ReplayError> {
    let p = archive_dir.join("vision_obs.json");
    if !p.is_file() {
        return Ok((
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_vision_obs_stream")),
            },
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_vision_obs_stream")),
            },
            Vec::new(),
        ));
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    if raw.trim().is_empty() {
        return Ok((
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("empty_vision_obs_stream")),
            },
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("empty_vision_obs_stream")),
            },
            Vec::new(),
        ));
    }
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| ReplayError::StreamParseError(format!("vision_obs.json: {e}")))?;

    let mut flow_obs = Vec::new();
    if let Some(arr) = val.get("optical_flow").and_then(|v| v.as_array()) {
        for row in arr {
            flow_obs.push(OpticalFlowObs {
                ts_us: row.get("ts_us").and_then(|v| v.as_i64()).unwrap_or(0),
                confidence_bps: row.get("confidence_bps").and_then(|v| v.as_u64()).unwrap_or(0)
                    as u16,
                pass2_recrop_bps: row
                    .get("pass2_recrop_bps")
                    .and_then(|v| v.as_u64())
                    .map(|x| x as u16),
                motion_mag_q8: row.get("motion_mag_q8").and_then(|v| v.as_u64()).unwrap_or(0)
                    as u32,
                hid_anchor_us: row.get("hid_anchor_us").and_then(|v| v.as_i64()),
            });
        }
    }

    let mut hud_obs = Vec::new();
    if let Some(arr) = val.get("hud_events").and_then(|v| v.as_array()) {
        for row in arr {
            hud_obs.push(HudEventObs {
                ts_us: row.get("ts_us").and_then(|v| v.as_i64()).unwrap_or(0),
                confidence_bps: row.get("confidence_bps").and_then(|v| v.as_u64()).unwrap_or(0)
                    as u16,
                pass2_recrop_bps: row
                    .get("pass2_recrop_bps")
                    .and_then(|v| v.as_u64())
                    .map(|x| x as u16),
                event_kind: String::from(
                    row.get("event_kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown"),
                ),
                hid_anchor_us: row.get("hid_anchor_us").and_then(|v| v.as_i64()),
            });
        }
    }

    let cal = CalibrationGate {
        calibration_n: val
            .get("calibration_n")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        calibration_correct: val
            .get("calibration_correct")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as u32,
        min_lower_bound_bps: val
            .get("min_lower_bound_bps")
            .and_then(|v| v.as_u64())
            .unwrap_or(9_000) as u16,
    };

    let eval = evaluate_vision_observations(&flow_obs, &hud_obs, &ConformalConfig::default(), &cal);
    Ok((eval.optical_flow, eval.hud_events, eval.active_learning_queue))
}

fn compute_overall_verdict(slots: &[&CorrelationMetric; 6]) -> &'static str {
    let mut pass = 0u8;
    let mut fail = 0u8;
    let mut abstain = 0u8;
    let mut not_scorable = 0u8;
    for s in slots {
        match s.status {
            CorrelationStatus::Pass => pass += 1,
            CorrelationStatus::Fail => fail += 1,
            CorrelationStatus::AbstainUncertain => abstain += 1,
            CorrelationStatus::NotScorable => not_scorable += 1,
        }
    }
    if fail > 0 {
        "FAIL"
    } else if abstain > 0 || pass == 0 {
        "ABSTAIN_UNCERTAIN"
    } else if not_scorable > 0 {
        "PARTIAL"
    } else {
        "PASS"
    }
}

/// Replay a saved QorCap match archive strictly read-only, emitting `qortrio.sidecar.v1.json`,
/// optional `abstain_queue.jsonl`, and `qorhub_lessons.jsonl` into `output_dir`.
pub fn replay_archive_read_only(
    archive_dir: &Path,
    output_dir: &Path,
    signing_key: &SigningKey,
) -> Result<ReplayResult, ReplayError> {
    ensure_safe_output_dir(archive_dir, output_dir)?;

    let receipt_path = archive_dir.join("receipt.json");
    if !receipt_path.is_file() {
        return Err(ReplayError::MissingReceipt);
    }
    let receipt_raw =
        fs::read_to_string(&receipt_path).map_err(|_| ReplayError::CorruptReceipt)?;
    let receipt_val: serde_json::Value =
        serde_json::from_str(&receipt_raw).map_err(|_| ReplayError::CorruptReceipt)?;
    if !receipt_val.is_object() {
        return Err(ReplayError::CorruptReceipt);
    }
    let parent_receipt_jcs_sha256 = canonical_jcs_sha256(&receipt_val);

    let clock_sync = load_clock_sync(archive_dir)?;
    let (hid_inputs, imu_summary, hid_anchors) =
        load_inputs_and_imu(archive_dir, clock_sync.offset_us)?;
    let hdmi_audio_onset = load_audio_onset(archive_dir, &hid_anchors, clock_sync.offset_us)?;
    let haptics_rumble = load_haptics(archive_dir, clock_sync.offset_us)?;
    let (optical_flow, hud_events, active_learning_queue) = load_vision(archive_dir)?;

    let slots_named: [(&str, &CorrelationMetric); 6] = [
        ("hid_inputs", &hid_inputs),
        ("imu_volatile", imu_summary.metric()),
        ("hdmi_audio_onset", &hdmi_audio_onset),
        ("haptics_rumble", &haptics_rumble),
        ("optical_flow", &optical_flow),
        ("hud_events", &hud_events),
    ];
    let verdict = compute_overall_verdict(&[
        slots_named[0].1,
        slots_named[1].1,
        slots_named[2].1,
        slots_named[3].1,
        slots_named[4].1,
        slots_named[5].1,
    ]);

    let mut lesson_lines = Vec::new();
    for (slot_name, metric) in slots_named {
        if metric.status != CorrelationStatus::Pass {
            let reason = metric.reason.as_deref().unwrap_or("unspecified");
            let row = serde_json::json!({
                "parent_receipt_jcs_sha256": parent_receipt_jcs_sha256,
                "reason": reason,
                "schema": "qortrio.lesson_candidate.v1",
                "slot": slot_name,
                "status": metric.status.as_str(),
            });
            let mut line = String::new();
            write_canonical_value(&row, &mut line);
            lesson_lines.push(line);
        }
    }

    let input = SidecarInput {
        parent_receipt_jcs_sha256: parent_receipt_jcs_sha256.clone(),
        clock_sync,
        imu_summary,
        hid_inputs,
        hdmi_audio_onset,
        haptics_rumble,
        optical_flow: Some(optical_flow),
        hud_events: Some(hud_events),
    };
    let sidecar_json =
        emit_signed_sidecar_v1(&input, signing_key).map_err(ReplayError::EmitError)?;

    fs::create_dir_all(output_dir).map_err(|e| ReplayError::IoError(e.to_string()))?;
    let sidecar_path = output_dir.join("qortrio.sidecar.v1.json");
    fs::write(&sidecar_path, format!("{sidecar_json}\n"))
        .map_err(|e| ReplayError::IoError(e.to_string()))?;

    let abstain_queue_path = if active_learning_queue.is_empty() {
        None
    } else {
        let p = output_dir.join("abstain_queue.jsonl");
        let mut buf = String::new();
        for entry in &active_learning_queue {
            let row = serde_json::json!({
                "event_kind": entry.event_kind,
                "pass1_bps": entry.pass1_bps,
                "pass2_recrop_bps": entry.pass2_recrop_bps,
                "reason": entry.reason,
                "schema": "qortrio.abstain_queue.v1",
                "stream": entry.stream,
                "ts_us": entry.ts_us,
            });
            write_canonical_value(&row, &mut buf);
            buf.push('\n');
        }
        fs::write(&p, buf).map_err(|e| ReplayError::IoError(e.to_string()))?;
        Some(p)
    };

    let lessons_path = if lesson_lines.is_empty() {
        None
    } else {
        let p = output_dir.join("qorhub_lessons.jsonl");
        let mut buf = lesson_lines.join("\n");
        buf.push('\n');
        fs::write(&p, buf).map_err(|e| ReplayError::IoError(e.to_string()))?;
        Some(p)
    };

    Ok(ReplayResult {
        parent_receipt_jcs_sha256,
        sidecar_path,
        abstain_queue_path,
        lessons_path,
        sidecar_json,
        verdict: String::from(verdict),
        lesson_count: lesson_lines.len(),
        abstain_count: active_learning_queue.len(),
    })
}
