#![forbid(unsafe_code)]

//! Phase 3 Step 2 (Track A): float-free UVC/HID clock-drift regression,
//! volatile RAM-only 3-second IMU ring buffer with explicit zeroization,
//! 48 kHz integer audio onset + >25 Hz VCM haptic masking, and
//! `qortrio.sidecar.v1` canonical JSON emitter.

pub mod audio_haptics;
pub mod clock_sync;
pub mod sidecar_emitter;
pub mod volatile_imu;

pub use audio_haptics::{
    analyze_audio_haptics, detect_audio_onsets_48khz, detect_haptic_bursts_gt25hz,
    AudioHapticsReport,
};
pub use clock_sync::{
    compute_clock_drift_regression, parse_dualsense_report, ClockSyncError, ClockSyncSummary,
    DualSenseSample, HidTransport, TimestampPair, MAX_DRIFT_PPM, MIN_WARMUP_FRAMES,
};
pub use sidecar_emitter::{
    emit_signed_sidecar_v1, verify_emitted_sidecar_sig, CorrelationMetric, CorrelationStatus,
    SidecarEmitError, SidecarInput, SIDECAR_SCHEMA_V1, SIDECAR_SIGNING_DOMAIN,
};
pub use volatile_imu::{ImuSample, VolatileImuError, VolatileImuRing, MAX_RING_BUFFER_MS};
