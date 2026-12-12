//! Read-only, deterministic, float-free offline archive replay runner for saved QorCap match folders.
//!
//! Never modifies or deletes any file inside `archive_dir`; never reads live recording files.
//! Refuses pre-existing or symlinked output targets and writes via `OpenOptions::create_new` + atomic rename.
//! Emits `qortrio.sidecar.v1.json`, optional `abstain_queue.jsonl`, and `qorhub_lessons.jsonl`
//! strictly into a separate `output_dir`.

use core::fmt;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;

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
    HudEventObs, OpticalFlowObs, MAX_BPS,
};
use super::volatile_imu::{
    ImuSample, VolatileImuRing, ZeroizedImuSummary, DEFAULT_RING_BUFFER_MS, HID_ALIGN_WINDOW_US,
    MIN_ANCHOR_RESPONSE_BPS,
};

/// Pinned minimum calibration lower bound in basis points (SHOULD-3: never read from archive JSON).
pub const PINNED_MIN_LOWER_BOUND_BPS: u16 = 9_000;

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

/// Strict recursive JSON key-uniqueness checker (BLOCK-3): rejects duplicate keys at any depth.
struct DupKeyScanner<'a> {
    raw: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> DupKeyScanner<'a> {
    fn skip_ws(&mut self) {
        while let Some(&b) = self.raw.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn scan_string(&mut self) -> Result<String, ReplayError> {
        if self.raw.get(self.pos) != Some(&b'"') {
            return Err(ReplayError::CorruptReceipt);
        }
        let start = self.pos;
        self.pos += 1;
        let mut escaped = false;
        while let Some(&b) = self.raw.get(self.pos) {
            self.pos += 1;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let slice = core::str::from_utf8(&self.raw[start..self.pos])
                    .map_err(|_| ReplayError::CorruptReceipt)?;
                return serde_json::from_str::<String>(slice)
                    .map_err(|_| ReplayError::CorruptReceipt);
            }
        }
        Err(ReplayError::CorruptReceipt)
    }

    fn scan_value(&mut self) -> Result<(), ReplayError> {
        self.skip_ws();
        self.depth += 1;
        if self.depth > 64 {
            return Err(ReplayError::CorruptReceipt);
        }
        let res = match self.raw.get(self.pos) {
            Some(&b'{') => self.scan_object(),
            Some(&b'[') => self.scan_array(),
            Some(&b'"') => self.scan_string().map(|_| ()),
            Some(_) => {
                while let Some(&b) = self.raw.get(self.pos) {
                    if matches!(b, b',' | b']' | b'}' | b' ' | b'\t' | b'\n' | b'\r') {
                        break;
                    }
                    self.pos += 1;
                }
                Ok(())
            }
            None => Err(ReplayError::CorruptReceipt),
        };
        self.depth -= 1;
        res
    }

    fn scan_object(&mut self) -> Result<(), ReplayError> {
        self.pos += 1; // '{'
        self.skip_ws();
        if self.raw.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(());
        }
        let mut seen = HashSet::new();
        loop {
            self.skip_ws();
            let key = self.scan_string()?;
            if !seen.insert(key) {
                return Err(ReplayError::CorruptReceipt);
            }
            self.skip_ws();
            if self.raw.get(self.pos) != Some(&b':') {
                return Err(ReplayError::CorruptReceipt);
            }
            self.pos += 1;
            self.scan_value()?;
            self.skip_ws();
            match self.raw.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ReplayError::CorruptReceipt),
            }
        }
    }

    fn scan_array(&mut self) -> Result<(), ReplayError> {
        self.pos += 1; // '['
        self.skip_ws();
        if self.raw.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.scan_value()?;
            self.skip_ws();
            match self.raw.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    return Ok(());
                }
                _ => return Err(ReplayError::CorruptReceipt),
            }
        }
    }
}

fn parse_strict_receipt_sha256(raw: &str) -> Result<String, ReplayError> {
    if raw.starts_with('\u{feff}') || raw.contains('\r') {
        return Err(ReplayError::CorruptReceipt);
    }
    let mut scanner = DupKeyScanner {
        raw: raw.as_bytes(),
        pos: 0,
        depth: 0,
    };
    scanner.scan_value()?;
    scanner.skip_ws();
    if scanner.pos != raw.len() {
        return Err(ReplayError::CorruptReceipt);
    }
    let receipt_val: serde_json::Value =
        serde_json::from_str(raw).map_err(|_| ReplayError::CorruptReceipt)?;
    if !receipt_val.is_object() {
        return Err(ReplayError::CorruptReceipt);
    }
    crate::evidence::try_jcs_sha(&receipt_val).map_err(|_| ReplayError::CorruptReceipt)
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
    // BLOCK-1: Refuse if output_dir itself is a symlink.
    if let Ok(meta) = fs::symlink_metadata(output_dir) {
        if meta.file_type().is_symlink() {
            return Err(ReplayError::OutputOverwritesArchive);
        }
    }
    let resolved_out = resolve_nonexistent_path(output_dir)?;
    if resolved_out == canon_archive
        || resolved_out.starts_with(&canon_archive)
        || fs::symlink_metadata(resolved_out.join("receipt.json")).is_ok()
    {
        return Err(ReplayError::OutputOverwritesArchive);
    }
    // BLOCK-1: Refuse pre-existing or symlinked output target files before doing any write.
    for name in [
        "qortrio.sidecar.v1.json",
        "abstain_queue.jsonl",
        "qorhub_lessons.jsonl",
    ] {
        if fs::symlink_metadata(output_dir.join(name)).is_ok() {
            return Err(ReplayError::OutputOverwritesArchive);
        }
    }
    Ok(())
}

/// Write a new file atomically via `OpenOptions::create_new` temp file + rename (BLOCK-1).
/// Refuses if `target` already exists or is a symlink.
fn write_new_atomic(target: &Path, data: &[u8]) -> Result<(), ReplayError> {
    if fs::symlink_metadata(target).is_ok() {
        return Err(ReplayError::OutputOverwritesArchive);
    }
    let parent = target
        .parent()
        .ok_or_else(|| ReplayError::IoError(String::from("missing output parent dir")))?;
    let fname = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| ReplayError::IoError(String::from("invalid output filename")))?;
    let pid = std::process::id();
    let mut tmp_path = parent.join(format!(".{fname}.tmp.{pid}"));
    let mut seq = 0u32;
    let mut file = loop {
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(f) => break f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && seq < 16 => {
                seq += 1;
                tmp_path = parent.join(format!(".{fname}.tmp.{pid}.{seq}"));
            }
            Err(e) => return Err(ReplayError::IoError(e.to_string())),
        }
    };
    if let Err(e) = file.write_all(data).and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ReplayError::IoError(e.to_string()));
    }
    drop(file);
    if fs::symlink_metadata(target).is_ok() {
        let _ = fs::remove_file(&tmp_path);
        return Err(ReplayError::OutputOverwritesArchive);
    }
    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ReplayError::IoError(e.to_string()));
    }
    Ok(())
}

fn load_clock_sync(archive_dir: &Path) -> Result<Option<ClockSyncSummary>, ReplayError> {
    let p = archive_dir.join("clock_sync.json");
    if !p.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&p).map_err(|e| ReplayError::IoError(e.to_string()))?;
    if raw.trim().is_empty() {
        return Ok(None);
    }
    let val: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| ReplayError::StreamParseError(format!("clock_sync.json: {e}")))?;
    let warmup_u64 = val
        .get("warmup_frames_dropped")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            ReplayError::StreamParseError(String::from("missing warmup_frames_dropped"))
        })?;
    let warmup = u32::try_from(warmup_u64)
        .map_err(|_| ReplayError::StreamParseError(String::from("warmup_frames_dropped overflow")))?;
    let transport = match val.get("hid_transport").and_then(|v| v.as_str()) {
        Some("usb_0x01") => HidTransport::Usb0x01,
        Some("bt_0x31") => HidTransport::Bt0x31,
        _ => {
            return Err(ReplayError::StreamParseError(String::from(
                "invalid hid_transport",
            )))
        }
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
    let summary = compute_clock_drift_regression(&pairs, warmup, transport)
        .map_err(|e| ReplayError::StreamParseError(format!("clock_sync regression: {e}")))?;
    Ok(Some(summary))
}

fn checked_opt_i16(val: &serde_json::Value, key: &str) -> Result<i16, ReplayError> {
    match val.get(key) {
        None => Ok(0),
        Some(v) => {
            let n = v.as_i64().ok_or_else(|| {
                ReplayError::StreamParseError(format!("field {key} must be integer"))
            })?;
            i16::try_from(n)
                .map_err(|_| ReplayError::StreamParseError(format!("field {key} out of i16 range")))
        }
    }
}

fn load_inputs_and_imu(
    archive_dir: &Path,
    offset_us: i64,
    has_clock_sync: bool,
) -> Result<(CorrelationMetric, ZeroizedImuSummary, Vec<i64>), ReplayError> {
    let mut imu_ring = VolatileImuRing::new(DEFAULT_RING_BUFFER_MS)
        .map_err(|e| ReplayError::StreamParseError(e.to_string()))?;
    if !has_clock_sync {
        let imu_tok = imu_ring.finalize_and_zeroize(&[], 0);
        return Ok((
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_clock_sync_stream")),
            },
            imu_tok,
            Vec::new(),
        ));
    }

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
            .ok_or_else(|| {
                ReplayError::StreamParseError(String::from("inputs.jsonl missing ts_us"))
            })?;
        total_inputs += 1;
        // SHOULD-1: Never default hid_event to true; require explicit boolean true.
        if val.get("hid_event").and_then(|v| v.as_bool()) == Some(true) {
            hid_anchors.push(ts_us);
        }
        if val.get("gyro_x").is_some()
            || val.get("gyro_y").is_some()
            || val.get("gyro_z").is_some()
            || val.get("accel_x").is_some()
            || val.get("accel_y").is_some()
            || val.get("accel_z").is_some()
        {
            imu_ring.push(ImuSample {
                ts_us,
                gyro_x: checked_opt_i16(&val, "gyro_x")?,
                gyro_y: checked_opt_i16(&val, "gyro_y")?,
                gyro_z: checked_opt_i16(&val, "gyro_z")?,
                accel_x: checked_opt_i16(&val, "accel_x")?,
                accel_y: checked_opt_i16(&val, "accel_y")?,
                accel_z: checked_opt_i16(&val, "accel_z")?,
            });
        }
    }

    let imu_tok = imu_ring.finalize_and_zeroize(&hid_anchors, offset_us);
    // SHOULD-1: Require explicit HID events; compute confidence from actual HID event ratio.
    let hid_metric = if total_inputs == 0 {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("empty_inputs_stream")),
        }
    } else if hid_anchors.is_empty() {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: total_inputs,
            offset_us: 0,
            reason: Some(String::from("no_hid_events_in_inputs_stream")),
        }
    } else {
        let bps = (((hid_anchors.len() as i64) * 10_000) / total_inputs).clamp(0, 10_000);
        CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: bps,
            sample_count: hid_anchors.len() as i64,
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
    has_clock_sync: bool,
) -> Result<CorrelationMetric, ReplayError> {
    if !has_clock_sync {
        return Ok(CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("missing_clock_sync_stream")),
        });
    }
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
        let energy = val
            .get("energy")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("missing energy")))?;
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
        let s_i64 = val
            .get("sample_1khz")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| ReplayError::StreamParseError(String::from("missing sample_1khz")))?;
        let s = i16::try_from(s_i64)
            .map_err(|_| ReplayError::StreamParseError(String::from("sample_1khz out of i16 range")))?;
        samples.push(s);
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

fn checked_bps_u16(val: &serde_json::Value, key: &str) -> Result<u16, ReplayError> {
    let raw = val
        .get(key)
        .and_then(|v| v.as_u64())
        .ok_or_else(|| ReplayError::StreamParseError(format!("missing or invalid {key}")))?;
    let v = u16::try_from(raw)
        .map_err(|_| ReplayError::StreamParseError(format!("{key} out of u16 range")))?;
    if v > MAX_BPS {
        return Err(ReplayError::StreamParseError(format!(
            "{key} exceeds {MAX_BPS}"
        )));
    }
    Ok(v)
}

fn checked_opt_bps_u16(val: &serde_json::Value, key: &str) -> Result<Option<u16>, ReplayError> {
    match val.get(key) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(v) => {
            let raw = v
                .as_u64()
                .ok_or_else(|| ReplayError::StreamParseError(format!("invalid {key}")))?;
            let n = u16::try_from(raw)
                .map_err(|_| ReplayError::StreamParseError(format!("{key} out of u16 range")))?;
            if n > MAX_BPS {
                return Err(ReplayError::StreamParseError(format!(
                    "{key} exceeds {MAX_BPS}"
                )));
            }
            Ok(Some(n))
        }
    }
}

fn load_vision(
    archive_dir: &Path,
    has_clock_sync: bool,
) -> Result<(CorrelationMetric, CorrelationMetric, Vec<ActiveLearningEntry>), ReplayError> {
    if !has_clock_sync {
        return Ok((
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_clock_sync_stream")),
            },
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("missing_clock_sync_stream")),
            },
            Vec::new(),
        ));
    }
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
            // SHOULD-2 & SHOULD-3: Required ts_us, checked u16 bps, checked u32 motion_mag_q8.
            let ts_us = row
                .get("ts_us")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| {
                    ReplayError::StreamParseError(String::from("optical_flow missing ts_us"))
                })?;
            let confidence_bps = checked_bps_u16(row, "confidence_bps")?;
            let pass2_recrop_bps = checked_opt_bps_u16(row, "pass2_recrop_bps")?;
            let mag_u64 = row
                .get("motion_mag_q8")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| {
                    ReplayError::StreamParseError(String::from(
                        "optical_flow missing motion_mag_q8",
                    ))
                })?;
            let motion_mag_q8 = u32::try_from(mag_u64).map_err(|_| {
                ReplayError::StreamParseError(String::from("motion_mag_q8 out of u32 range"))
            })?;
            let hid_anchor_us = match row.get("hid_anchor_us") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_i64().ok_or_else(|| {
                    ReplayError::StreamParseError(String::from("invalid hid_anchor_us"))
                })?),
            };
            flow_obs.push(OpticalFlowObs {
                ts_us,
                confidence_bps,
                pass2_recrop_bps,
                motion_mag_q8,
                hid_anchor_us,
            });
        }
    }

    let mut hud_obs = Vec::new();
    if let Some(arr) = val.get("hud_events").and_then(|v| v.as_array()) {
        for row in arr {
            let ts_us = row
                .get("ts_us")
                .and_then(|v| v.as_i64())
                .ok_or_else(|| {
                    ReplayError::StreamParseError(String::from("hud_events missing ts_us"))
                })?;
            let confidence_bps = checked_bps_u16(row, "confidence_bps")?;
            let pass2_recrop_bps = checked_opt_bps_u16(row, "pass2_recrop_bps")?;
            let event_kind = row
                .get("event_kind")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    ReplayError::StreamParseError(String::from("hud_events missing event_kind"))
                })?;
            let hid_anchor_us = match row.get("hid_anchor_us") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(v.as_i64().ok_or_else(|| {
                    ReplayError::StreamParseError(String::from("invalid hid_anchor_us"))
                })?),
            };
            hud_obs.push(HudEventObs {
                ts_us,
                confidence_bps,
                pass2_recrop_bps,
                event_kind: String::from(event_kind),
                hid_anchor_us,
            });
        }
    }

    let cal_n_u64 = val
        .get("calibration_n")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cal_c_u64 = val
        .get("calibration_correct")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let calibration_n = u32::try_from(cal_n_u64)
        .map_err(|_| ReplayError::StreamParseError(String::from("calibration_n out of u32 range")))?;
    let calibration_correct = u32::try_from(cal_c_u64).map_err(|_| {
        ReplayError::StreamParseError(String::from("calibration_correct out of u32 range"))
    })?;

    // SHOULD-3: Never read pass threshold `min_lower_bound_bps` from archive JSON; use pinned constant.
    let cal = CalibrationGate {
        calibration_n,
        calibration_correct,
        min_lower_bound_bps: PINNED_MIN_LOWER_BOUND_BPS,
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
    let parent_receipt_jcs_sha256 = parse_strict_receipt_sha256(&receipt_raw)?;

    let clock_sync_opt = load_clock_sync(archive_dir)?;
    let has_clock_sync = clock_sync_opt.is_some();
    let clock_sync = clock_sync_opt.unwrap_or(ClockSyncSummary {
        warmup_frames_dropped: MIN_WARMUP_FRAMES,
        drift_ppm: 0,
        offset_us: 0,
        sample_count: 0,
        hid_transport: HidTransport::Usb0x01,
    });

    let (hid_inputs, imu_summary, hid_anchors) =
        load_inputs_and_imu(archive_dir, clock_sync.offset_us, has_clock_sync)?;
    let hdmi_audio_onset =
        load_audio_onset(archive_dir, &hid_anchors, clock_sync.offset_us, has_clock_sync)?;
    let haptics_rumble = load_haptics(archive_dir, clock_sync.offset_us)?;
    let (optical_flow, hud_events, active_learning_queue) =
        load_vision(archive_dir, has_clock_sync)?;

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
    write_new_atomic(&sidecar_path, format!("{sidecar_json}\n").as_bytes())?;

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
        write_new_atomic(&p, buf.as_bytes())?;
        Some(p)
    };

    let lessons_path = if lesson_lines.is_empty() {
        None
    } else {
        let p = output_dir.join("qorhub_lessons.jsonl");
        let mut buf = lesson_lines.join("\n");
        buf.push('\n');
        write_new_atomic(&p, buf.as_bytes())?;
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
