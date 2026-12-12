//! Deterministic float-free Vision Event Reader, Conformal Selective Abstention,
//! Pass-2 1:1 re-crop escalation, Active-Learning queue separation, and
//! live-multiplayer BCEA calibration gate (`n >= 300`, integer conservative 95% lower bound).

use super::sidecar_emitter::{CorrelationMetric, CorrelationStatus};
use super::volatile_imu::HID_ALIGN_WINDOW_US;

pub const MIN_CALIBRATION_SAMPLES: u32 = 300;
pub const MAX_BPS: u16 = 10_000;
/// Maximum allowed caller-configured HID lag window (500 ms = 500_000 us, SHOULD-1).
pub const MAX_ALLOWED_HID_LAG_US: i64 = 500_000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpticalFlowObs {
    pub ts_us: i64,
    pub confidence_bps: u16,
    pub pass2_recrop_bps: Option<u16>,
    pub motion_mag_q8: u32,
    pub hid_anchor_us: Option<i64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HudEventObs {
    pub ts_us: i64,
    pub confidence_bps: u16,
    pub pass2_recrop_bps: Option<u16>,
    pub event_kind: String,
    pub hid_anchor_us: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConformalConfig {
    pub accept_threshold_bps: u16,
    pub recrop_lower_bps: u16,
    pub max_hid_lag_us: i64,
}

impl Default for ConformalConfig {
    fn default() -> Self {
        Self {
            accept_threshold_bps: 8_500,
            recrop_lower_bps: 6_500,
            max_hid_lag_us: HID_ALIGN_WINDOW_US,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CalibrationGate {
    pub calibration_n: u32,
    pub calibration_correct: u32,
    pub min_lower_bound_bps: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveLearningEntry {
    pub stream: String,
    pub ts_us: i64,
    pub event_kind: String,
    pub pass1_bps: u16,
    pub pass2_recrop_bps: Option<u16>,
    pub reason: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisionEvaluation {
    pub optical_flow: CorrelationMetric,
    pub hud_events: CorrelationMetric,
    pub active_learning_queue: Vec<ActiveLearningEntry>,
    pub calibration_lower_bound_bps: u16,
}

fn isqrt_u128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x0 = n >> 1;
    let mut x1 = (x0 + n / x0) >> 1;
    while x1 < x0 {
        x0 = x1;
        x1 = (x0 + n / x0) >> 1;
    }
    x0
}

/// Deterministic float-free conservative 95% continuity-corrected Wilson lower bound
/// in basis points (`0..=10000`, `z = 1.96`, `-0.5/n` continuity correction) (SHOULD-3).
/// Strictly conservative without claiming exact Clopper-Pearson beta-quantile inversion.
pub fn conservative_lower_bound_bps(n: u32, correct: u32) -> u16 {
    if n == 0 || correct == 0 || correct > n {
        return 0;
    }
    // Scale = 10_000 (basis points). z^2 = 3.8416 = 38416 / 10000.
    // Let S = 10_000, z2_num = 38_416, z2_den = 10_000.
    let n128 = u128::from(n);
    let k128 = u128::from(correct);
    let z2_num: u128 = 38_416;
    let z2_den: u128 = 10_000;

    // denom_scaled = n * z2_den + z2_num
    let denom = n128 * z2_den + z2_num;
    // center_num = (k * z2_den + z2_num / 2) * 10_000
    let center_num = (k128 * z2_den + (z2_num / 2)) * 10_000;
    let center_bps = center_num / denom;

    // margin = z * sqrt(k*(n-k)/n + z^2/4) / (n + z^2)
    // Scale inside sqrt by (z2_den^2 * 10_000^2):
    // term1 = z2_num * k * (n - k) * z2_den / n (use ceil for conservative bound)
    // term2 = z2_num * z2_num / 4
    let prod = z2_num * k128 * (n128 - k128) * z2_den;
    let term1 = prod.div_ceil(n128);
    let term2 = (z2_num * z2_num) / 4;
    let rad = (term1 + term2) * 100_000_000; // * 10_000^2
    let margin_num = isqrt_u128(rad) + 1; // +1 for conservative rounding
    let margin_bps = margin_num.div_ceil(denom);

    // Continuity correction: 5_000 / n (0.5 / n in bps, rounded up)
    let cont_bps = 5_000u128.div_ceil(n128);

    let lb = center_bps
        .saturating_sub(margin_bps)
        .saturating_sub(cont_bps)
        .min(u128::from(MAX_BPS));
    lb as u16
}

fn validate_conformal_config(config: &ConformalConfig) -> Result<(), &'static str> {
    if config.accept_threshold_bps == 0
        || config.accept_threshold_bps > MAX_BPS
        || config.recrop_lower_bps == 0
        || config.recrop_lower_bps > config.accept_threshold_bps
        || config.max_hid_lag_us <= 0
        || config.max_hid_lag_us > MAX_ALLOWED_HID_LAG_US
    {
        return Err("invalid_conformal_config");
    }
    Ok(())
}

fn check_calibration_gate(cal: &CalibrationGate) -> Result<u16, &'static str> {
    if cal.calibration_n < MIN_CALIBRATION_SAMPLES {
        return Err("insufficient_calibration_samples");
    }
    if cal.calibration_correct > cal.calibration_n
        || cal.min_lower_bound_bps == 0
        || cal.min_lower_bound_bps > MAX_BPS
    {
        return Err("invalid_calibration_parameters");
    }
    let lb = conservative_lower_bound_bps(cal.calibration_n, cal.calibration_correct);
    if lb < cal.min_lower_bound_bps {
        return Err("calibration_lower_bound_below_threshold");
    }
    Ok(lb)
}

enum ObsDecision {
    Accepted { effective_bps: u16, lag_us: i64 },
    Uncertain { reason: &'static str },
}

fn decide_single_obs(
    ts_us: i64,
    confidence_bps: u16,
    pass2_recrop_bps: Option<u16>,
    hid_anchor_us: Option<i64>,
    config: &ConformalConfig,
) -> ObsDecision {
    if confidence_bps > MAX_BPS {
        return ObsDecision::Uncertain {
            reason: "invalid_confidence_bps",
        };
    }
    let Some(anchor) = hid_anchor_us else {
        return ObsDecision::Uncertain {
            reason: "missing_hid_anchor",
        };
    };
    let lag_us = ts_us.saturating_sub(anchor);
    if !(0..=config.max_hid_lag_us).contains(&lag_us) {
        return ObsDecision::Uncertain {
            reason: "unaligned_vision_event",
        };
    }

    if confidence_bps >= config.accept_threshold_bps {
        return ObsDecision::Accepted {
            effective_bps: confidence_bps,
            lag_us,
        };
    }
    if confidence_bps >= config.recrop_lower_bps {
        if let Some(p2) = pass2_recrop_bps {
            if p2 <= MAX_BPS && p2 >= config.accept_threshold_bps {
                return ObsDecision::Accepted {
                    effective_bps: p2,
                    lag_us,
                };
            }
        }
        return ObsDecision::Uncertain {
            reason: "pass2_recrop_uncertain",
        };
    }
    ObsDecision::Uncertain {
        reason: "below_conformal_threshold",
    }
}

fn finalize_stream_metric(
    total: usize,
    accepted_count: usize,
    uncertain_count: usize,
    sum_effective_bps: u64,
    sum_lag_us: i128,
    empty_reason: &'static str,
    cal_result: Result<u16, &'static str>,
) -> CorrelationMetric {
    if total == 0 {
        return CorrelationMetric {
            status: CorrelationStatus::NotScorable,
            confidence_bps: 0,
            sample_count: 0,
            offset_us: 0,
            reason: Some(String::from(empty_reason)),
        };
    }
    if let Err(cal_reason) = cal_result {
        return CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: 0,
            sample_count: total as i64,
            offset_us: 0,
            reason: Some(String::from(cal_reason)),
        };
    }
    // Conformal selective abstention: never silently promote uncertain events to PASS.
    if uncertain_count > 0 || accepted_count == 0 {
        return CorrelationMetric {
            status: CorrelationStatus::AbstainUncertain,
            confidence_bps: if accepted_count > 0 {
                (sum_effective_bps / (accepted_count as u64)).min(u64::from(MAX_BPS)) as i64
            } else {
                0
            },
            sample_count: total as i64,
            offset_us: if accepted_count > 0 {
                (sum_lag_us / (accepted_count as i128)) as i64
            } else {
                0
            },
            reason: Some(String::from("conformal_selective_abstention")),
        };
    }

    let mean_bps = (sum_effective_bps / (accepted_count as u64)).min(u64::from(MAX_BPS)) as i64;
    let mean_lag = (sum_lag_us / (accepted_count as i128)) as i64;
    CorrelationMetric {
        status: CorrelationStatus::Pass,
        confidence_bps: mean_bps,
        sample_count: accepted_count as i64,
        offset_us: mean_lag,
        reason: None,
    }
}

/// Evaluate `optical_flow` and `hud_events` observations under conformal selective abstention,
/// Pass-2 1:1 re-crop escalation, and the BCEA calibration gate (`n >= 300`).
pub fn evaluate_vision_observations(
    flow_obs: &[OpticalFlowObs],
    hud_obs: &[HudEventObs],
    config: &ConformalConfig,
    cal: &CalibrationGate,
) -> VisionEvaluation {
    let gate_result = validate_conformal_config(config).and_then(|()| check_calibration_gate(cal));
    let cal_lb = gate_result.unwrap_or(0);
    let mut active_learning_queue = Vec::new();

    let mut flow_acc = 0usize;
    let mut flow_unc = 0usize;
    let mut flow_bps_sum = 0u64;
    let mut flow_lag_sum = 0i128;

    for obs in flow_obs {
        match decide_single_obs(
            obs.ts_us,
            obs.confidence_bps,
            obs.pass2_recrop_bps,
            obs.hid_anchor_us,
            config,
        ) {
            ObsDecision::Accepted {
                effective_bps,
                lag_us,
            } => {
                flow_acc += 1;
                flow_bps_sum += u64::from(effective_bps);
                flow_lag_sum += i128::from(lag_us);
            }
            ObsDecision::Uncertain { reason } => {
                flow_unc += 1;
                active_learning_queue.push(ActiveLearningEntry {
                    stream: String::from("optical_flow"),
                    ts_us: obs.ts_us,
                    event_kind: String::from("optical_flow_motion"),
                    pass1_bps: obs.confidence_bps,
                    pass2_recrop_bps: obs.pass2_recrop_bps,
                    reason: String::from(reason),
                });
            }
        }
    }

    let mut hud_acc = 0usize;
    let mut hud_unc = 0usize;
    let mut hud_bps_sum = 0u64;
    let mut hud_lag_sum = 0i128;

    for obs in hud_obs {
        match decide_single_obs(
            obs.ts_us,
            obs.confidence_bps,
            obs.pass2_recrop_bps,
            obs.hid_anchor_us,
            config,
        ) {
            ObsDecision::Accepted {
                effective_bps,
                lag_us,
            } => {
                hud_acc += 1;
                hud_bps_sum += u64::from(effective_bps);
                hud_lag_sum += i128::from(lag_us);
            }
            ObsDecision::Uncertain { reason } => {
                hud_unc += 1;
                active_learning_queue.push(ActiveLearningEntry {
                    stream: String::from("hud_events"),
                    ts_us: obs.ts_us,
                    event_kind: obs.event_kind.clone(),
                    pass1_bps: obs.confidence_bps,
                    pass2_recrop_bps: obs.pass2_recrop_bps,
                    reason: String::from(reason),
                });
            }
        }
    }

    let optical_flow = finalize_stream_metric(
        flow_obs.len(),
        flow_acc,
        flow_unc,
        flow_bps_sum,
        flow_lag_sum,
        "no_optical_flow_observations",
        gate_result,
    );
    let hud_events = finalize_stream_metric(
        hud_obs.len(),
        hud_acc,
        hud_unc,
        hud_bps_sum,
        hud_lag_sum,
        "no_hud_event_observations",
        gate_result,
    );

    VisionEvaluation {
        optical_flow,
        hud_events,
        active_learning_queue,
        calibration_lower_bound_bps: cal_lb,
    }
}
