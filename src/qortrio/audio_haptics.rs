//! Integer-only 48 kHz HDMI audio onset detector and >25 Hz VCM haptic-masking band check
//! with HID-aligned PASS gating (SHOULD-5).

use super::sidecar_emitter::{CorrelationMetric, CorrelationStatus};
use super::volatile_imu::{HID_ALIGN_WINDOW_US, MIN_ANCHOR_RESPONSE_BPS};

pub const AUDIO_SAMPLE_RATE_HZ: i64 = 48_000;
/// 1 ms window at 48 kHz = 48 samples per channel.
pub const WINDOW_SAMPLES_48KHZ: usize = 48;
/// Explicit minimum PCM L1 energy floor (BLOCK-1): ±1 LSB resting audio noise can never pass.
pub const MIN_AUDIO_ONSET_FLOOR: i64 = 256;
/// Minimum zero-crossing rate for >25 Hz VCM haptic band:
/// 25 Hz sine crosses zero 50 times per second -> strictly > 50 crossings/sec.
pub const MIN_HAPTIC_ZCR_PER_SEC: i64 = 50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AudioHapticsReport {
    pub audio_onsets_us: Vec<i64>,
    pub aligned_audio_onsets_us: Vec<i64>,
    pub haptic_burst_windows: usize,
    pub hdmi_audio_onset: CorrelationMetric,
    pub haptics_rumble: CorrelationMetric,
}

/// Detect sharp audio energy onsets in 48 kHz interleaved mono/stereo PCM (`i16`) using
/// integer-only 1 ms sliding window L1 energy comparisons.
pub fn detect_audio_onsets_48khz(
    pcm_samples: &[i16],
    channels: usize,
    energy_threshold: i64,
    start_ts_us: i64,
) -> Vec<i64> {
    if channels == 0 || pcm_samples.is_empty() || energy_threshold <= 0 {
        return Vec::new();
    }
    let frames = pcm_samples.len() / channels;
    if frames < WINDOW_SAMPLES_48KHZ {
        return Vec::new();
    }

    let mut onsets = Vec::new();
    let mut prev_energy: i64 = 0;
    let total_windows = frames / WINDOW_SAMPLES_48KHZ;

    for w in 0..total_windows {
        let frame_start = w * WINDOW_SAMPLES_48KHZ;
        let sample_start = frame_start * channels;
        let sample_end = (frame_start + WINDOW_SAMPLES_48KHZ) * channels;
        let mut energy: i64 = 0;
        for &s in &pcm_samples[sample_start..sample_end] {
            energy += i64::from(s).abs();
        }
        let avg_energy = energy / ((WINDOW_SAMPLES_48KHZ * channels) as i64);
        if avg_energy >= energy_threshold && prev_energy < energy_threshold {
            let onset_us = start_ts_us + (w as i64) * 1_000;
            onsets.push(onset_us);
        }
        prev_energy = avg_energy;
    }
    onsets
}

/// Integer-only >25 Hz VCM haptic-masking band check over 1 kHz signed actuator/IMU samples.
/// Counts 100 ms windows (`100` samples) where mean L1 amplitude >= `amp_threshold` AND
/// zero-crossing rate strictly > 25 Hz (`zcr * 10 > 50`), separating >25 Hz VCM rumble
/// from <=25 Hz low-frequency hand motion.
pub fn detect_haptic_bursts_gt25hz(signal_1khz: &[i16], amp_threshold: i64) -> usize {
    const WIN_100MS: usize = 100;
    if signal_1khz.len() < WIN_100MS || amp_threshold <= 0 {
        return 0;
    }
    let mut burst_windows = 0usize;
    for chunk in signal_1khz.as_chunks::<WIN_100MS>().0 {
        let mut sum_abs: i64 = 0;
        let mut zcr: i64 = 0;
        for i in 0..chunk.len() {
            sum_abs += i64::from(chunk[i]).abs();
            if i > 0 {
                let a = i64::from(chunk[i - 1]);
                let b = i64::from(chunk[i]);
                if (a > 0 && b < 0) || (a < 0 && b > 0) {
                    zcr += 1;
                }
            }
        }
        let mean_amp = sum_abs / (WIN_100MS as i64);
        if mean_amp >= amp_threshold && (zcr * 10) > MIN_HAPTIC_ZCR_PER_SEC {
            burst_windows += 1;
        }
    }
    burst_windows
}

/// Compute integer-only `hdmi_audio_onset` (gated on HID anchor alignment, SHOULD-5)
/// and `haptics_rumble` correlation metrics.
#[allow(clippy::too_many_arguments)]
pub fn analyze_audio_haptics(
    pcm_48khz: &[i16],
    channels: usize,
    audio_threshold: i64,
    start_ts_us: i64,
    hid_anchor_timestamps_us: &[i64],
    haptic_signal_1khz: &[i16],
    haptic_amp_threshold: i64,
    offset_us: i64,
) -> AudioHapticsReport {
    // N2: Deduplicate HID anchors so repeated identical timestamps cannot inflate response fraction.
    let mut unique_anchors = hid_anchor_timestamps_us.to_vec();
    unique_anchors.sort_unstable();
    unique_anchors.dedup();

    let effective_audio_threshold = audio_threshold.max(MIN_AUDIO_ONSET_FLOOR);
    let audio_onsets_us =
        detect_audio_onsets_48khz(pcm_48khz, channels, effective_audio_threshold, start_ts_us);
    let mut anchor_hit = vec![false; unique_anchors.len()];
    let mut aligned_audio_onsets_us = Vec::new();
    for &onset_us in &audio_onsets_us {
        let mut matched_any = false;
        for (idx, &anchor) in unique_anchors.iter().enumerate() {
            let dt = onset_us.saturating_sub(anchor);
            if (0..=HID_ALIGN_WINDOW_US).contains(&dt) {
                anchor_hit[idx] = true;
                matched_any = true;
            }
        }
        if matched_any {
            aligned_audio_onsets_us.push(onset_us);
        }
    }
    let responding_anchors = anchor_hit.iter().filter(|&&h| h).count() as i64;
    let anchor_response_bps = if unique_anchors.is_empty() {
        0
    } else {
        (responding_anchors * 10_000) / (unique_anchors.len() as i64)
    };
    let haptic_burst_windows = detect_haptic_bursts_gt25hz(haptic_signal_1khz, haptic_amp_threshold);

    let hdmi_audio_onset = if pcm_48khz.is_empty() || channels == 0 {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from("no_hdmi_audio_samples")),
        }
    } else if hid_anchor_timestamps_us.is_empty() {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: (pcm_48khz.len() / channels) as i64,
            offset_us: 0,
            reason: Some(String::from("missing_hid_anchor_timestamps")),
        }
    } else if audio_threshold < MIN_AUDIO_ONSET_FLOOR {
        CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: (pcm_48khz.len() / channels) as i64,
            offset_us,
            reason: Some(String::from("audio_threshold_below_noise_floor")),
        }
    } else if audio_onsets_us.is_empty() {
        CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: (pcm_48khz.len() / channels) as i64,
            offset_us,
            reason: Some(String::from("no_audio_onset_detected")),
        }
    } else if aligned_audio_onsets_us.is_empty() {
        CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: audio_onsets_us.len() as i64,
            offset_us,
            reason: Some(String::from("no_hid_aligned_audio_onset")),
        }
    } else if anchor_response_bps < MIN_ANCHOR_RESPONSE_BPS {
        CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: anchor_response_bps.clamp(0, 10_000),
            sample_count: aligned_audio_onsets_us.len() as i64,
            offset_us,
            reason: Some(String::from("insufficient_hid_anchor_audio_response")),
        }
    } else {
        let bps = anchor_response_bps.min(10_000);
        CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: bps,
            sample_count: aligned_audio_onsets_us.len() as i64,
            offset_us,
            reason: None,
        }
    };

    let haptics_rumble = if haptic_signal_1khz.len() < 100 {
        CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: haptic_signal_1khz.len() as i64,
            offset_us: 0,
            reason: Some(String::from("insufficient_haptic_samples")),
        }
    } else if haptic_burst_windows == 0 {
        CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: haptic_signal_1khz.len() as i64,
            offset_us,
            reason: Some(String::from("no_gt25hz_haptic_burst_detected")),
        }
    } else {
        let total_wins = (haptic_signal_1khz.len() / 100) as i64;
        let bps = (((haptic_burst_windows as i64) * 10_000) / total_wins).clamp(0, 10_000);
        CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: bps,
            sample_count: haptic_burst_windows as i64,
            offset_us,
            reason: None,
        }
    };

    AudioHapticsReport {
        audio_onsets_us,
        aligned_audio_onsets_us,
        haptic_burst_windows,
        hdmi_audio_onset,
        haptics_rumble,
    }
}
