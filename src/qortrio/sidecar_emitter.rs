//! Canonical float-free `qortrio.sidecar.v1` JSON emitter and Ed25519 signer
//! matching `ConWan30/qorhub` `crates/qor-verify-core/src/sidecar.rs` byte-for-byte.

use core::fmt;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use super::clock_sync::{ClockSyncSummary, MAX_DRIFT_PPM, MIN_WARMUP_FRAMES};
use super::volatile_imu::MAX_RING_BUFFER_MS;

pub const SIDECAR_SCHEMA_V1: &str = "qortrio.sidecar.v1";
pub const SIDECAR_SIGNING_DOMAIN: &[u8] = b"qortrio.sidecar.v1\n";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CorrelationStatus {
    Pass,
    Fail,
    AbstainUncertain,
    NotScorable,
}

impl CorrelationStatus {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Fail => "FAIL",
            Self::AbstainUncertain => "ABSTAIN_UNCERTAIN",
            Self::NotScorable => "NOT_SCORABLE",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CorrelationMetric {
    pub status: CorrelationStatus,
    pub confidence_bps: i64,
    pub sample_count: i64,
    pub offset_us: i64,
    pub reason: Option<String>,
}

impl CorrelationMetric {
    pub fn not_scorable_step2(reason: &str) -> Self {
        Self {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from(reason)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SidecarInput {
    pub parent_receipt_jcs_sha256: String,
    pub clock_sync: ClockSyncSummary,
    pub ring_buffer_ms: u32,
    pub imu_zeroized: bool,
    pub hid_inputs: CorrelationMetric,
    pub imu_volatile: CorrelationMetric,
    pub hdmi_audio_onset: CorrelationMetric,
    pub haptics_rumble: CorrelationMetric,
    pub optical_flow: Option<CorrelationMetric>,
    pub hud_events: Option<CorrelationMetric>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidecarEmitError {
    InvalidParentHash,
    InvalidClockSync,
    ImuNotZeroized,
    InvalidRingBufferMs,
    InvalidCorrelation,
    SignatureError,
}

impl SidecarEmitError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidParentHash => "INVALID_PARENT_HASH",
            Self::InvalidClockSync => "INVALID_CLOCK_SYNC",
            Self::ImuNotZeroized => "IMU_NOT_ZEROIZED",
            Self::InvalidRingBufferMs => "INVALID_RING_BUFFER_MS",
            Self::InvalidCorrelation => "INVALID_CORRELATION",
            Self::SignatureError => "SIGNATURE_ERROR",
        }
    }
}

impl fmt::Display for SidecarEmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

fn is_lower_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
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

fn escape_jcs_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                let n = c as usize;
                out.push_str("\\u00");
                out.push(HEX[(n >> 4) & 15] as char);
                out.push(HEX[n & 15] as char);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn validate_metric(m: &CorrelationMetric) -> Result<(), SidecarEmitError> {
    if !(0..=10_000).contains(&m.confidence_bps) || m.sample_count < 0 {
        return Err(SidecarEmitError::InvalidCorrelation);
    }
    if m.status != CorrelationStatus::Pass {
        match &m.reason {
            Some(r) if !r.trim().is_empty() => {}
            _ => return Err(SidecarEmitError::InvalidCorrelation),
        }
    }
    Ok(())
}

fn write_metric_jcs(m: &CorrelationMetric, out: &mut String) {
    // Keys in strict UTF-16 lexicographical order:
    // confidence_bps, offset_us, [reason], sample_count, status
    out.push_str("{\"confidence_bps\":");
    out.push_str(&m.confidence_bps.to_string());
    out.push_str(",\"offset_us\":");
    out.push_str(&m.offset_us.to_string());
    if let Some(ref r) = m.reason {
        out.push_str(",\"reason\":");
        escape_jcs_str(r, out);
    }
    out.push_str(",\"sample_count\":");
    out.push_str(&m.sample_count.to_string());
    out.push_str(",\"status\":");
    escape_jcs_str(m.status.as_str(), out);
    out.push('}');
}

/// Emit and sign a canonical float-free `qortrio.sidecar.v1` JSON string.
///
/// Fails closed if:
/// - `parent_receipt_jcs_sha256` is not 64-char lowercase hex
/// - `warmup_frames_dropped < 10` or `drift_ppm` outside `-5000..=5000`
/// - `ring_buffer_ms` outside `1..=3000` or `imu_zeroized` is not `true`
/// - any correlation metric violates `0..=10000` bps, `sample_count >= 0`, or missing non-empty reason on non-PASS
pub fn emit_signed_sidecar_v1(
    input: &SidecarInput,
    signing_key: &SigningKey,
) -> Result<String, SidecarEmitError> {
    if !is_lower_hex_64(&input.parent_receipt_jcs_sha256) {
        return Err(SidecarEmitError::InvalidParentHash);
    }
    if input.clock_sync.warmup_frames_dropped < MIN_WARMUP_FRAMES
        || !(-MAX_DRIFT_PPM..=MAX_DRIFT_PPM).contains(&input.clock_sync.drift_ppm)
    {
        return Err(SidecarEmitError::InvalidClockSync);
    }
    if input.ring_buffer_ms == 0 || input.ring_buffer_ms > MAX_RING_BUFFER_MS {
        return Err(SidecarEmitError::InvalidRingBufferMs);
    }
    if !input.imu_zeroized {
        return Err(SidecarEmitError::ImuNotZeroized);
    }

    let optical_flow = input.optical_flow.clone().unwrap_or_else(|| {
        CorrelationMetric::not_scorable_step2("vision_reader_not_enabled_in_step2")
    });
    let hud_events = input.hud_events.clone().unwrap_or_else(|| {
        CorrelationMetric::not_scorable_step2("vision_reader_not_enabled_in_step2")
    });

    for m in [
        &input.hid_inputs,
        &input.imu_volatile,
        &input.hdmi_audio_onset,
        &input.haptics_rumble,
        &optical_flow,
        &hud_events,
    ] {
        validate_metric(m)?;
    }

    let pub_hex = hex_encode(&signing_key.verifying_key().to_bytes());
    let key_id = format!("ed25519:{pub_hex}");

    // Top-level keys in strict JCS UTF-16 order (without "sig"):
    // clock_sync, correlations, imu_privacy, key_id, parent_receipt_jcs_sha256, schema
    let mut unsigned = String::with_capacity(512);
    unsigned.push_str("{\"clock_sync\":{\"drift_ppm\":");
    unsigned.push_str(&input.clock_sync.drift_ppm.to_string());
    unsigned.push_str(",\"hid_transport\":");
    escape_jcs_str(input.clock_sync.hid_transport.as_str(), &mut unsigned);
    unsigned.push_str(",\"warmup_frames_dropped\":");
    unsigned.push_str(&input.clock_sync.warmup_frames_dropped.to_string());
    unsigned.push_str("},\"correlations\":{\"haptics_rumble\":");
    write_metric_jcs(&input.haptics_rumble, &mut unsigned);
    unsigned.push_str(",\"hdmi_audio_onset\":");
    write_metric_jcs(&input.hdmi_audio_onset, &mut unsigned);
    unsigned.push_str(",\"hid_inputs\":");
    write_metric_jcs(&input.hid_inputs, &mut unsigned);
    unsigned.push_str(",\"hud_events\":");
    write_metric_jcs(&hud_events, &mut unsigned);
    unsigned.push_str(",\"imu_volatile\":");
    write_metric_jcs(&input.imu_volatile, &mut unsigned);
    unsigned.push_str(",\"optical_flow\":");
    write_metric_jcs(&optical_flow, &mut unsigned);
    unsigned.push_str("},\"imu_privacy\":{\"ring_buffer_ms\":");
    unsigned.push_str(&input.ring_buffer_ms.to_string());
    unsigned.push_str(",\"zeroized\":true},\"key_id\":");
    escape_jcs_str(&key_id, &mut unsigned);
    unsigned.push_str(",\"parent_receipt_jcs_sha256\":");
    escape_jcs_str(&input.parent_receipt_jcs_sha256, &mut unsigned);
    unsigned.push_str(",\"schema\":");
    escape_jcs_str(SIDECAR_SCHEMA_V1, &mut unsigned);
    unsigned.push('}');

    let mut msg = Vec::with_capacity(SIDECAR_SIGNING_DOMAIN.len() + unsigned.len());
    msg.extend_from_slice(SIDECAR_SIGNING_DOMAIN);
    msg.extend_from_slice(unsigned.as_bytes());
    let sig_hex = hex_encode(&signing_key.sign(&msg).to_bytes());

    // "sig" sorts strictly after "schema", so appending before '}' preserves canonical JCS order.
    let mut signed = unsigned;
    signed.pop();
    signed.push_str(",\"sig\":");
    escape_jcs_str(&sig_hex, &mut signed);
    signed.push('}');
    Ok(signed)
}

/// Verify an emitted canonical `qortrio.sidecar.v1` JSON string's Ed25519 signature
/// against `verifying_key` using `verify_strict` and the `qortrio.sidecar.v1\n` domain prefix.
pub fn verify_emitted_sidecar_sig(
    sidecar_json: &str,
    verifying_key: &VerifyingKey,
) -> Result<(), SidecarEmitError> {
    let val: serde_json::Value =
        serde_json::from_str(sidecar_json).map_err(|_| SidecarEmitError::SignatureError)?;
    let obj = val.as_object().ok_or(SidecarEmitError::SignatureError)?;
    let sig_hex = obj
        .get("sig")
        .and_then(|v| v.as_str())
        .ok_or(SidecarEmitError::SignatureError)?;
    if sig_hex.len() != 128
        || !sig_hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(SidecarEmitError::SignatureError);
    }
    let mut sig_bytes = [0u8; 64];
    for i in 0..64 {
        sig_bytes[i] = u8::from_str_radix(&sig_hex[i * 2..i * 2 + 2], 16)
            .map_err(|_| SidecarEmitError::SignatureError)?;
    }
    let signature = Signature::from_bytes(&sig_bytes);

    let suffix = format!(",\"sig\":\"{sig_hex}\"}}");
    let unsigned_prefix = sidecar_json
        .strip_suffix(&suffix)
        .ok_or(SidecarEmitError::SignatureError)?;
    let unsigned_jcs = format!("{unsigned_prefix}}}");

    let mut msg = Vec::with_capacity(SIDECAR_SIGNING_DOMAIN.len() + unsigned_jcs.len());
    msg.extend_from_slice(SIDECAR_SIGNING_DOMAIN);
    msg.extend_from_slice(unsigned_jcs.as_bytes());
    verifying_key
        .verify_strict(&msg, &signature)
        .map_err(|_| SidecarEmitError::SignatureError)
}
