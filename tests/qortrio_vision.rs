use ed25519_dalek::SigningKey;
use qorcap::qortrio::{
    analyze_audio_haptics, compute_clock_drift_regression, conservative_lower_bound_bps,
    emit_signed_sidecar_v1, evaluate_vision_observations, verify_emitted_sidecar_sig,
    CalibrationGate, ConformalConfig, CorrelationMetric, CorrelationStatus, HidTransport,
    HudEventObs, ImuSample, OpticalFlowObs, SidecarInput, TimestampPair, VolatileImuRing,
    MIN_CALIBRATION_SAMPLES,
};

const PARENT_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[test]
fn bcea_calibration_gate_enforces_n_ge_300_and_lower_bound() {
    assert_eq!(MIN_CALIBRATION_SAMPLES, 300);
    // Conservative 95% lower bound for 295/300 should be well above 9000 bps
    let lb = conservative_lower_bound_bps(300, 295);
    assert!((9_500..=9_833).contains(&lb), "unexpected lb={lb}");

    let cfg = ConformalConfig::default();
    let flow = vec![OpticalFlowObs {
        ts_us: 120_000,
        confidence_bps: 9_200,
        pass2_recrop_bps: None,
        motion_mag_q8: 512,
        hid_anchor_us: Some(100_000),
    }];
    let hud = vec![HudEventObs {
        ts_us: 125_000,
        confidence_bps: 9_100,
        pass2_recrop_bps: None,
        event_kind: String::from("hitmarker"),
        hid_anchor_us: Some(100_000),
    }];

    // n = 299 (< 300) must fail closed to ABSTAIN_UNCERTAIN
    let cal_low_n = CalibrationGate {
        calibration_n: 299,
        calibration_correct: 299,
        min_lower_bound_bps: 9_000,
    };
    let eval_low = evaluate_vision_observations(&flow, &hud, &cfg, &cal_low_n);
    assert_eq!(eval_low.optical_flow.status, CorrelationStatus::AbstainUncertain);
    assert_eq!(
        eval_low.optical_flow.reason.as_deref(),
        Some("insufficient_calibration_samples")
    );
    assert_eq!(eval_low.hud_events.status, CorrelationStatus::AbstainUncertain);

    // n = 300 but low accuracy (240/300 -> lb < 9000) -> ABSTAIN_UNCERTAIN
    let cal_low_acc = CalibrationGate {
        calibration_n: 300,
        calibration_correct: 240,
        min_lower_bound_bps: 9_000,
    };
    let eval_acc = evaluate_vision_observations(&flow, &hud, &cfg, &cal_low_acc);
    assert_eq!(
        eval_acc.optical_flow.reason.as_deref(),
        Some("calibration_lower_bound_below_threshold")
    );

    // n = 300 with 295/300 -> PASS on both streams
    let cal_ok = CalibrationGate {
        calibration_n: 300,
        calibration_correct: 295,
        min_lower_bound_bps: 9_000,
    };
    let eval_ok = evaluate_vision_observations(&flow, &hud, &cfg, &cal_ok);
    assert_eq!(eval_ok.optical_flow.status, CorrelationStatus::Pass);
    assert_eq!(eval_ok.hud_events.status, CorrelationStatus::Pass);
    assert!(eval_ok.active_learning_queue.is_empty());
}

#[test]
fn conformal_abstention_pass2_recrop_and_active_learning_queue() {
    let cfg = ConformalConfig::default();
    let cal = CalibrationGate {
        calibration_n: 300,
        calibration_correct: 296,
        min_lower_bound_bps: 9_000,
    };

    // Borderline Pass-1 (7200) rescued by Pass-2 1:1 re-crop (9100 >= 8500) -> PASS
    let hud_rescued = vec![HudEventObs {
        ts_us: 110_000,
        confidence_bps: 7_200,
        pass2_recrop_bps: Some(9_100),
        event_kind: String::from("killfeed"),
        hid_anchor_us: Some(100_000),
    }];
    let eval_rescued = evaluate_vision_observations(&[], &hud_rescued, &cfg, &cal);
    assert_eq!(eval_rescued.hud_events.status, CorrelationStatus::Pass);
    assert_eq!(eval_rescued.hud_events.confidence_bps, 9_100);
    assert!(eval_rescued.active_learning_queue.is_empty());

    // Borderline Pass-1 (7200) NOT rescued by Pass-2 (7900 < 8500) -> ABSTAIN_UNCERTAIN + queued
    let hud_uncertain = vec![HudEventObs {
        ts_us: 115_000,
        confidence_bps: 7_200,
        pass2_recrop_bps: Some(7_900),
        event_kind: String::from("hitmarker"),
        hid_anchor_us: Some(100_000),
    }];
    let eval_unc = evaluate_vision_observations(&[], &hud_uncertain, &cfg, &cal);
    assert_eq!(
        eval_unc.hud_events.status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        eval_unc.hud_events.reason.as_deref(),
        Some("conformal_selective_abstention")
    );
    assert_eq!(eval_unc.active_learning_queue.len(), 1);
    assert_eq!(eval_unc.active_learning_queue[0].stream, "hud_events");
    assert_eq!(
        eval_unc.active_learning_queue[0].reason,
        "pass2_recrop_uncertain"
    );
}

#[test]
fn full_six_correlation_sidecar_v1_emission_and_verification() {
    let sk = SigningKey::from_bytes(&[88u8; 32]);
    let vk = sk.verifying_key();

    let pairs: Vec<TimestampPair> = (0..15)
        .map(|i| TimestampPair {
            uvc_us: i * 1_000_000,
            hid_us: i * 1_000_000 + 100 + i * 50,
        })
        .collect();
    let clock_sync =
        compute_clock_drift_regression(&pairs, 10, HidTransport::Usb0x01).expect("sync");

    let mut imu_ring = VolatileImuRing::new(3_000).unwrap();
    imu_ring.push(ImuSample {
        ts_us: 110_000,
        gyro_x: 35,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let imu_summary = imu_ring.finalize_and_zeroize(&[100_000], clock_sync.offset_us);

    let mut pcm = vec![0i16; 48 * 2 * 5];
    pcm.extend(vec![12_000i16; 48 * 2 * 5]);
    let haptic: Vec<i16> = (0..100)
        .map(|i| if (i / 10) % 2 == 0 { 2_000 } else { -2_000 })
        .collect();
    let ah = analyze_audio_haptics(&pcm, 2, 5_000, 100_000, &[100_000], &haptic, 500, 10);

    let cal = CalibrationGate {
        calibration_n: 320,
        calibration_correct: 315,
        min_lower_bound_bps: 9_000,
    };
    let vis = evaluate_vision_observations(
        &[OpticalFlowObs {
            ts_us: 115_000,
            confidence_bps: 9_400,
            pass2_recrop_bps: None,
            motion_mag_q8: 600,
            hid_anchor_us: Some(100_000),
        }],
        &[HudEventObs {
            ts_us: 118_000,
            confidence_bps: 9_300,
            pass2_recrop_bps: None,
            event_kind: String::from("score_tick"),
            hid_anchor_us: Some(100_000),
        }],
        &ConformalConfig::default(),
        &cal,
    );

    let input = SidecarInput {
        parent_receipt_jcs_sha256: String::from(PARENT_SHA),
        clock_sync,
        imu_summary,
        hid_inputs: CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 9_900,
            sample_count: 15,
            offset_us: clock_sync.offset_us,
            reason: None,
        },
        hdmi_audio_onset: ah.hdmi_audio_onset,
        haptics_rumble: ah.haptics_rumble,
        optical_flow: Some(vis.optical_flow),
        hud_events: Some(vis.hud_events),
    };

    let sidecar_json = emit_signed_sidecar_v1(&input, &sk).expect("emit all 6 PASS");
    verify_emitted_sidecar_sig(&sidecar_json, &vk).expect("valid signature");

    let parsed: serde_json::Value = serde_json::from_str(&sidecar_json).unwrap();
    for k in [
        "hid_inputs",
        "imu_volatile",
        "hdmi_audio_onset",
        "haptics_rumble",
        "optical_flow",
        "hud_events",
    ] {
        assert_eq!(parsed["correlations"][k]["status"], "PASS", "slot {k}");
    }
}

#[test]
fn should1_and_should2_caller_thresholds_mixed_unaligned_missing_anchor_and_invalid_bps() {
    let valid_cal = CalibrationGate {
        calibration_n: 300,
        calibration_correct: 296,
        min_lower_bound_bps: 9_000,
    };
    let good_obs = HudEventObs {
        ts_us: 120_000,
        confidence_bps: 9_200,
        pass2_recrop_bps: None,
        event_kind: String::from("hitmarker"),
        hid_anchor_us: Some(100_000),
    };

    // SHOULD-1: Invalid caller thresholds fail closed
    let bad_configs = [
        ConformalConfig { accept_threshold_bps: 0, recrop_lower_bps: 0, max_hid_lag_us: 150_000 },
        ConformalConfig { accept_threshold_bps: 8_500, recrop_lower_bps: 0, max_hid_lag_us: 150_000 },
        ConformalConfig { accept_threshold_bps: 8_500, recrop_lower_bps: 6_500, max_hid_lag_us: 1_000_000 },
    ];
    for cfg in bad_configs {
        let ev = evaluate_vision_observations(&[], std::slice::from_ref(&good_obs), &cfg, &valid_cal);
        assert_eq!(ev.hud_events.status, CorrelationStatus::AbstainUncertain);
        assert_eq!(ev.hud_events.reason.as_deref(), Some("invalid_conformal_config"));
    }

    let zero_lb_cal = CalibrationGate {
        calibration_n: 300,
        calibration_correct: 296,
        min_lower_bound_bps: 0,
    };
    let ev_zlb = evaluate_vision_observations(
        &[],
        std::slice::from_ref(&good_obs),
        &ConformalConfig::default(),
        &zero_lb_cal,
    );
    assert_eq!(ev_zlb.hud_events.status, CorrelationStatus::AbstainUncertain);
    assert_eq!(
        ev_zlb.hud_events.reason.as_deref(),
        Some("invalid_calibration_parameters")
    );

    // SHOULD-2: Mixed accepted + uncertain -> ABSTAIN_UNCERTAIN (never PASS)
    let low_obs = HudEventObs {
        ts_us: 130_000,
        confidence_bps: 4_000,
        pass2_recrop_bps: None,
        event_kind: String::from("killfeed"),
        hid_anchor_us: Some(100_000),
    };
    let ev_mixed = evaluate_vision_observations(
        &[],
        &[good_obs.clone(), low_obs],
        &ConformalConfig::default(),
        &valid_cal,
    );
    assert_eq!(ev_mixed.hud_events.status, CorrelationStatus::AbstainUncertain);
    assert_eq!(ev_mixed.active_learning_queue.len(), 1);
    assert_eq!(ev_mixed.active_learning_queue[0].reason, "below_conformal_threshold");

    // SHOULD-2: Unaligned, missing anchor, and invalid bps (> 10000)
    let unaligned = HudEventObs {
        ts_us: 400_000,
        confidence_bps: 9_500,
        pass2_recrop_bps: None,
        event_kind: String::from("score"),
        hid_anchor_us: Some(100_000),
    };
    let missing_anchor = HudEventObs {
        ts_us: 120_000,
        confidence_bps: 9_500,
        pass2_recrop_bps: None,
        event_kind: String::from("score"),
        hid_anchor_us: None,
    };
    let invalid_bps = HudEventObs {
        ts_us: 120_000,
        confidence_bps: 10_001,
        pass2_recrop_bps: None,
        event_kind: String::from("score"),
        hid_anchor_us: Some(100_000),
    };
    let ev_edge = evaluate_vision_observations(
        &[],
        &[unaligned, missing_anchor, invalid_bps],
        &ConformalConfig::default(),
        &valid_cal,
    );
    assert_eq!(ev_edge.hud_events.status, CorrelationStatus::AbstainUncertain);
    let reasons: Vec<&str> = ev_edge
        .active_learning_queue
        .iter()
        .map(|e| e.reason.as_str())
        .collect();
    assert_eq!(
        reasons,
        vec![
            "unaligned_vision_event",
            "missing_hid_anchor",
            "invalid_confidence_bps",
        ]
    );
}
