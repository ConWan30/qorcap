use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use ed25519_dalek::{Signer, SigningKey};
use qorcap::qortrio::{
    analyze_audio_haptics, compute_clock_drift_regression, detect_audio_onsets_48khz,
    detect_haptic_bursts_gt25hz, emit_signed_sidecar_v1, parse_dualsense_report,
    verify_emitted_sidecar_sig, ClockSyncError, CorrelationMetric, CorrelationStatus, HidTransport,
    ImuSample, SidecarEmitError, SidecarInput, TimestampPair, VolatileImuError, VolatileImuRing,
    SIDECAR_SCHEMA_V1, SIDECAR_SIGNING_DOMAIN,
};

const PARENT_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn make_linear_pairs(count: usize, drift_ppm: i64, offset_us: i64) -> Vec<TimestampPair> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let uvc_us = (i as i64) * 1_000_000;
        let hid_us = uvc_us + offset_us + (i as i64) * drift_ppm;
        out.push(TimestampPair { uvc_us, hid_us });
    }
    out
}

#[test]
fn clock_sync_warmup_and_drift_regression_accuracy_and_bounds() {
    let pairs = make_linear_pairs(20, 250, 1_500);

    assert_eq!(
        compute_clock_drift_regression(&pairs, 9, HidTransport::Usb0x01),
        Err(ClockSyncError::WarmupTooSmall)
    );

    let summary =
        compute_clock_drift_regression(&pairs, 10, HidTransport::Usb0x01).expect("valid sync");
    assert_eq!(summary.warmup_frames_dropped, 10);
    assert_eq!(summary.drift_ppm, 250);
    assert_eq!(summary.offset_us, 1_500 + 10 * 250);
    assert_eq!(summary.sample_count, 10);

    let ok_neg = compute_clock_drift_regression(
        &make_linear_pairs(15, -5_000, -100),
        10,
        HidTransport::Bt0x31,
    )
    .expect("-5000 ppm allowed");
    assert_eq!(ok_neg.drift_ppm, -5_000);

    let ok_pos = compute_clock_drift_regression(
        &make_linear_pairs(15, 5_000, 100),
        10,
        HidTransport::Usb0x01,
    )
    .expect("+5000 ppm allowed");
    assert_eq!(ok_pos.drift_ppm, 5_000);

    assert_eq!(
        compute_clock_drift_regression(
            &make_linear_pairs(15, 5_001, 0),
            10,
            HidTransport::Usb0x01
        ),
        Err(ClockSyncError::DriftOutOfBounds)
    );
    assert_eq!(
        compute_clock_drift_regression(
            &make_linear_pairs(15, -5_001, 0),
            10,
            HidTransport::Bt0x31
        ),
        Err(ClockSyncError::DriftOutOfBounds)
    );

    let flat = vec![
        TimestampPair {
            uvc_us: 1000,
            hid_us: 1050
        };
        15
    ];
    assert_eq!(
        compute_clock_drift_regression(&flat, 10, HidTransport::Usb0x01),
        Err(ClockSyncError::ZeroVariance)
    );
    assert_eq!(
        compute_clock_drift_regression(&pairs[..11], 10, HidTransport::Usb0x01),
        Err(ClockSyncError::InsufficientSamples)
    );
}

#[test]
fn dualsense_usb_0x01_and_bt_0x31_report_parsing_and_rejection() {
    let mut usb = vec![0u8; 64];
    usb[0] = 0x01;
    usb[1] = 0x80;
    usb[2] = 0x7f;
    usb[3] = 0x90;
    usb[4] = 0x60;
    usb[5] = 0x11;
    usb[6] = 0x22;
    usb[8] = 0x04;
    usb[9] = 0x02;
    usb[10] = 0x01;
    usb[16..18].copy_from_slice(&(-123i16).to_le_bytes());
    usb[18..20].copy_from_slice(&(456i16).to_le_bytes());
    usb[20..22].copy_from_slice(&(-789i16).to_le_bytes());
    usb[22..24].copy_from_slice(&(1000i16).to_le_bytes());
    usb[24..26].copy_from_slice(&(-2000i16).to_le_bytes());
    usb[26..28].copy_from_slice(&(8192i16).to_le_bytes());

    let parsed_usb = parse_dualsense_report(&usb, HidTransport::Usb0x01).expect("usb 0x01");
    assert_eq!(parsed_usb.lx, 0x80);
    assert_eq!(parsed_usb.r2, 0x22);
    assert_eq!(parsed_usb.buttons, 0x0001_0204);
    assert_eq!(parsed_usb.gyro_x, -123);
    assert_eq!(parsed_usb.accel_z, 8192);

    let mut bt = vec![0u8; 78];
    bt[0] = 0x31;
    bt[1] = 0x02;
    bt[2..29].copy_from_slice(&usb[1..28]);
    let parsed_bt = parse_dualsense_report(&bt, HidTransport::Bt0x31).expect("bt 0x31");
    assert_eq!(parsed_bt.gyro_x, parsed_usb.gyro_x);

    assert_eq!(
        parse_dualsense_report(&usb, HidTransport::Bt0x31),
        Err(ClockSyncError::InvalidReportId)
    );
    assert_eq!(
        parse_dualsense_report(&bt, HidTransport::Usb0x01),
        Err(ClockSyncError::InvalidReportId)
    );
    assert_eq!(
        parse_dualsense_report(&usb[..27], HidTransport::Usb0x01),
        Err(ClockSyncError::ReportTooShort)
    );
    assert_eq!(
        parse_dualsense_report(&bt[..28], HidTransport::Bt0x31),
        Err(ClockSyncError::ReportTooShort)
    );
}

#[test]
fn volatile_imu_ring_capacity_timestamp_eviction_hid_gating_and_drop_wipe() {
    assert_eq!(
        VolatileImuRing::new(0).err(),
        Some(VolatileImuError::InvalidRingWindowMs)
    );
    assert_eq!(
        VolatileImuRing::new(3_001).err(),
        Some(VolatileImuError::InvalidRingWindowMs)
    );

    // SHOULD-6: Timestamp-window eviction (ring_buffer_ms=100 -> 100_000 us window)
    let mut ts_ring = VolatileImuRing::new(100).expect("100 ms ring");
    ts_ring.push(ImuSample {
        ts_us: 10_000,
        gyro_x: 50,
        ..ImuSample::default()
    });
    assert_eq!(ts_ring.len(), 1);
    // Push at ts_us = 200_000 (age = 190_000 > 100_000) -> old sample evicted & wiped
    ts_ring.push(ImuSample {
        ts_us: 200_000,
        gyro_x: 60,
        ..ImuSample::default()
    });
    assert_eq!(ts_ring.len(), 1);

    // SHOULD-5: Resting noise without HID anchors -> NOT_SCORABLE (never PASS)
    let no_anchor_tok = ts_ring.finalize_and_zeroize(&[], 0);
    assert_eq!(no_anchor_tok.metric().status, CorrelationStatus::NotScorable);
    assert!(ts_ring.is_zeroized());
    assert!(ts_ring.slots_are_all_zero());

    // SHOULD-5: Active IMU outside HID alignment window -> ABSTAIN_UNCERTAIN (never PASS)
    let mut unaligned_ring = VolatileImuRing::new(3_000).unwrap();
    unaligned_ring.push(ImuSample {
        ts_us: 500_000,
        gyro_x: 50,
        ..ImuSample::default()
    });
    let unaligned_tok = unaligned_ring.finalize_and_zeroize(&[100_000], 10);
    assert_eq!(
        unaligned_tok.metric().status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        unaligned_tok.metric().reason.as_deref(),
        Some("no_hid_aligned_imu_activity")
    );

    // BLOCK-1: Resting ±1 LSB noise + 1 HID anchor -> ABSTAIN_UNCERTAIN (never PASS)
    let mut resting_ring = VolatileImuRing::new(3_000).unwrap();
    for i in 0..20i64 {
        resting_ring.push(ImuSample {
            ts_us: 100_000 + i * 1_000,
            gyro_x: 1,
            gyro_y: -1,
            gyro_z: 1,
            accel_x: 0,
            accel_y: 0,
            accel_z: 8192,
        });
    }
    let resting_tok = resting_ring.finalize_and_zeroize(&[100_000], 5);
    assert_eq!(resting_tok.metric().status, CorrelationStatus::AbstainUncertain);
    assert_eq!(
        resting_tok.metric().reason.as_deref(),
        Some("imu_below_noise_floor")
    );

    // BLOCK-1: 1/3000 aligned outlier sample -> ABSTAIN_UNCERTAIN (never PASS)
    let mut outlier_ring = VolatileImuRing::new(3_000).unwrap();
    for i in 0..2_999i64 {
        outlier_ring.push(ImuSample {
            ts_us: 100_000 + i * 1_000,
            gyro_x: 1,
            accel_z: 8192,
            ..ImuSample::default()
        });
    }
    outlier_ring.push(ImuSample {
        ts_us: 105_000,
        gyro_x: 120,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let outlier_tok = outlier_ring.finalize_and_zeroize(&[100_000], 5);
    assert_eq!(outlier_tok.metric().status, CorrelationStatus::AbstainUncertain);
    assert_eq!(
        outlier_tok.metric().reason.as_deref(),
        Some("insufficient_imu_response_density")
    );

    // BLOCK-1: Low HID anchor response rate (1 of 3 anchors responds) -> ABSTAIN_UNCERTAIN
    let mut low_rate_ring = VolatileImuRing::new(3_000).unwrap();
    low_rate_ring.push(ImuSample {
        ts_us: 105_000,
        gyro_x: 80,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let low_rate_tok = low_rate_ring.finalize_and_zeroize(&[100_000, 400_000, 700_000], 5);
    assert_eq!(low_rate_tok.metric().status, CorrelationStatus::AbstainUncertain);
    assert_eq!(
        low_rate_tok.metric().reason.as_deref(),
        Some("insufficient_hid_anchor_response_rate")
    );

    // N1: 300 aligned all-zero accel samples (0,0,0) with an anchor must NOT return PASS
    let mut zero_accel_ring = VolatileImuRing::new(3_000).unwrap();
    for i in 0..300i64 {
        zero_accel_ring.push(ImuSample {
            ts_us: 100_000 + i * 100,
            gyro_x: 0,
            gyro_y: 0,
            gyro_z: 0,
            accel_x: 0,
            accel_y: 0,
            accel_z: 0,
        });
    }
    let zero_accel_tok = zero_accel_ring.finalize_and_zeroize(&[100_000], 5);
    assert_eq!(
        zero_accel_tok.metric().status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        zero_accel_tok.metric().reason.as_deref(),
        Some("imu_below_noise_floor")
    );

    // N2: Duplicate HID anchors cannot inflate 1/3 response fraction into PASS on IMU
    let mut dup_anchor_ring = VolatileImuRing::new(3_000).unwrap();
    dup_anchor_ring.push(ImuSample {
        ts_us: 105_000,
        gyro_x: 80,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let dup_anchor_tok = dup_anchor_ring.finalize_and_zeroize(
        &[100_000, 100_000, 100_000, 400_000, 700_000],
        5,
    );
    assert_eq!(
        dup_anchor_tok.metric().status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        dup_anchor_tok.metric().reason.as_deref(),
        Some("insufficient_hid_anchor_response_rate")
    );

    // Aligned above-floor IMU inside 0..=150_000 us window -> PASS + zeroized
    let mut ok_ring = VolatileImuRing::new(3_000).unwrap();
    ok_ring.push(ImuSample {
        ts_us: 120_000,
        gyro_x: 60,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let ok_tok = ok_ring.finalize_and_zeroize(&[100_000], 20);
    assert_eq!(ok_tok.metric().status, CorrelationStatus::Pass);
    assert_eq!(ok_tok.metric().confidence_bps, 10_000);
    assert!(ok_ring.is_zeroized());
    assert!(ok_ring.slots_are_all_zero());

    // SHOULD-3: Drop wipe runs zeroize()
    let wiped_flag = Arc::new(AtomicBool::new(false));
    {
        let mut drop_ring = VolatileImuRing::new(100).unwrap();
        drop_ring.set_zeroize_observer(Arc::clone(&wiped_flag));
        drop_ring.push(ImuSample {
            ts_us: 1_000,
            gyro_x: 99,
            ..ImuSample::default()
        });
        assert!(!wiped_flag.load(Ordering::SeqCst));
    }
    assert!(wiped_flag.load(Ordering::SeqCst));
}

#[test]
fn audio_onset_hid_alignment_and_exact_25hz_haptic_cutoff() {
    let mut pcm = vec![0i16; 48 * 2 * 5];
    pcm.extend(vec![12_000i16; 48 * 2 * 5]);
    let onsets = detect_audio_onsets_48khz(&pcm, 2, 5_000, 100_000);
    assert_eq!(onsets, vec![105_000]);

    // SHOULD-4: Exact 25 Hz cutoff boundary in 100 ms (100 samples at 1 kHz):
    // 5 zero-crossings in 100 ms = 50 crossings/sec = exact 25 Hz -> NOT > 25 Hz (returns 0).
    let exact_25hz: Vec<i16> = (0..100)
        .map(|i| if (i / 17) % 2 == 0 { 2_000 } else { -2_000 })
        .collect();
    assert_eq!(detect_haptic_bursts_gt25hz(&exact_25hz, 500), 0);

    // 6+ zero-crossings in 100 ms (>= 60 crossings/sec = >= 30 Hz) -> strictly > 25 Hz (returns 1).
    let above_25hz: Vec<i16> = (0..100)
        .map(|i| if (i / 14) % 2 == 0 { 2_000 } else { -2_000 })
        .collect();
    assert_eq!(detect_haptic_bursts_gt25hz(&above_25hz, 500), 1);

    // SHOULD-5: Missing HID anchor -> NOT_SCORABLE
    let no_hid = analyze_audio_haptics(&pcm, 2, 5_000, 100_000, &[], &above_25hz, 500, 25);
    assert_eq!(no_hid.hdmi_audio_onset.status, CorrelationStatus::NotScorable);

    // SHOULD-5: Unaligned HID anchor (onset at 105_000, anchor at 500_000) -> ABSTAIN_UNCERTAIN
    let unaligned =
        analyze_audio_haptics(&pcm, 2, 5_000, 100_000, &[500_000], &above_25hz, 500, 25);
    assert_eq!(
        unaligned.hdmi_audio_onset.status,
        CorrelationStatus::AbstainUncertain
    );

    // BLOCK-1: ±1 LSB audio noise (threshold below noise floor) -> ABSTAIN_UNCERTAIN (never PASS)
    let mut noisy_pcm = vec![0i16; 48 * 2 * 5];
    noisy_pcm.extend(vec![1i16; 48 * 2 * 5]);
    let below_floor =
        analyze_audio_haptics(&noisy_pcm, 2, 1, 100_000, &[100_000], &above_25hz, 500, 25);
    assert_eq!(
        below_floor.hdmi_audio_onset.status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        below_floor.hdmi_audio_onset.reason.as_deref(),
        Some("audio_threshold_below_noise_floor")
    );

    // BLOCK-1: Low HID anchor response rate (1 of 3 anchors has onset) -> ABSTAIN_UNCERTAIN
    let low_audio_rate = analyze_audio_haptics(
        &pcm,
        2,
        5_000,
        100_000,
        &[100_000, 400_000, 700_000],
        &above_25hz,
        500,
        25,
    );
    assert_eq!(
        low_audio_rate.hdmi_audio_onset.status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        low_audio_rate.hdmi_audio_onset.reason.as_deref(),
        Some("insufficient_hid_anchor_audio_response")
    );

    // N2: Duplicate HID anchors cannot inflate 1/3 response fraction into PASS on audio
    let dup_audio_rate = analyze_audio_haptics(
        &pcm,
        2,
        5_000,
        100_000,
        &[100_000, 100_000, 100_000, 400_000, 700_000],
        &above_25hz,
        500,
        25,
    );
    assert_eq!(
        dup_audio_rate.hdmi_audio_onset.status,
        CorrelationStatus::AbstainUncertain
    );
    assert_eq!(
        dup_audio_rate.hdmi_audio_onset.reason.as_deref(),
        Some("insufficient_hid_anchor_audio_response")
    );

    // Aligned HID anchor (anchor 100_000 -> onset 105_000 is +5_000 us <= 150_000 us) -> PASS
    let aligned =
        analyze_audio_haptics(&pcm, 2, 5_000, 100_000, &[100_000], &above_25hz, 500, 25);
    assert_eq!(aligned.hdmi_audio_onset.status, CorrelationStatus::Pass);
    assert_eq!(aligned.haptics_rumble.status, CorrelationStatus::Pass);
}

#[test]
fn sidecar_v1_emission_should1_to_should6_validation_gates() {
    assert_eq!(SIDECAR_SIGNING_DOMAIN, b"qortrio.sidecar.v1\n");

    let sk = SigningKey::from_bytes(&[42u8; 32]);
    let vk = sk.verifying_key();
    let expected_pub_hex: String = vk.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let expected_kid = format!("ed25519:{expected_pub_hex}");

    let clock_sync =
        compute_clock_drift_regression(&make_linear_pairs(15, 120, 50), 10, HidTransport::Usb0x01)
            .unwrap();
    let mut ring = VolatileImuRing::new(3_000).unwrap();
    ring.push(ImuSample {
        ts_us: 105_000,
        gyro_x: 60,
        accel_z: 8192,
        ..ImuSample::default()
    });
    let imu_summary = ring.finalize_and_zeroize(&[100_000], clock_sync.offset_us);

    let base_input = SidecarInput {
        parent_receipt_jcs_sha256: String::from(PARENT_SHA),
        clock_sync,
        imu_summary,
        hid_inputs: CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 9_800,
            sample_count: 15,
            offset_us: clock_sync.offset_us,
            reason: None,
        },
        hdmi_audio_onset: CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 9_000,
            sample_count: 3,
            offset_us: 25,
            reason: None,
        },
        haptics_rumble: CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 10_000,
            sample_count: 2,
            offset_us: 25,
            reason: None,
        },
        optical_flow: None,
        hud_events: None,
    };

    let json_str = emit_signed_sidecar_v1(&base_input, &sk).expect("emit signed sidecar");
    verify_emitted_sidecar_sig(&json_str, &vk).expect("valid domain-prefixed signature");

    let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid json");
    assert_eq!(parsed["schema"], SIDECAR_SCHEMA_V1);
    assert_eq!(parsed["key_id"], expected_kid);
    assert_eq!(parsed["imu_privacy"]["zeroized"], true);

    // SHOULD-2: Emitter-side validation gates
    let mut bad_parent = base_input.clone();
    bad_parent.parent_receipt_jcs_sha256 = String::from("BAD_PARENT");
    assert_eq!(
        emit_signed_sidecar_v1(&bad_parent, &sk),
        Err(SidecarEmitError::InvalidParentHash)
    );

    let mut bad_warmup = base_input.clone();
    bad_warmup.clock_sync.warmup_frames_dropped = 9;
    assert_eq!(
        emit_signed_sidecar_v1(&bad_warmup, &sk),
        Err(SidecarEmitError::InvalidClockSync)
    );

    let mut bad_drift = base_input.clone();
    bad_drift.clock_sync.drift_ppm = 5_001;
    assert_eq!(
        emit_signed_sidecar_v1(&bad_drift, &sk),
        Err(SidecarEmitError::InvalidClockSync)
    );

    let mut bad_bps = base_input.clone();
    bad_bps.hid_inputs.confidence_bps = 10_001;
    assert_eq!(
        emit_signed_sidecar_v1(&bad_bps, &sk),
        Err(SidecarEmitError::InvalidCorrelation)
    );

    let mut neg_samples = base_input.clone();
    neg_samples.hid_inputs.sample_count = -1;
    assert_eq!(
        emit_signed_sidecar_v1(&neg_samples, &sk),
        Err(SidecarEmitError::InvalidCorrelation)
    );

    let mut missing_reason = base_input.clone();
    missing_reason.optical_flow = Some(CorrelationMetric {
        status: CorrelationStatus::AbstainUncertain,
        confidence_bps: 0,
        sample_count: 1,
        offset_us: 0,
        reason: Some(String::from("   ")),
    });
    assert_eq!(
        emit_signed_sidecar_v1(&missing_reason, &sk),
        Err(SidecarEmitError::InvalidCorrelation)
    );

    // Control-char escaping in reason produces valid JSON
    let mut ctrl_reason = base_input.clone();
    ctrl_reason.optical_flow = Some(CorrelationMetric {
        status: CorrelationStatus::NotScorable,
        confidence_bps: 0,
        sample_count: 0,
        offset_us: 0,
        reason: Some(String::from("line1\n\t\"quoted\"")),
    });
    let escaped_json = emit_signed_sidecar_v1(&ctrl_reason, &sk).expect("control char escaped");
    verify_emitted_sidecar_sig(&escaped_json, &vk).expect("escaped sig valid");

    // Signature without domain prefix rejected
    let sig_hex = parsed["sig"].as_str().unwrap();
    let suffix = format!(",\"sig\":\"{sig_hex}\"}}");
    let unsigned_jcs = format!("{}}}", json_str.strip_suffix(&suffix).unwrap());
    let raw_sig_hex: String = sk
        .sign(unsigned_jcs.as_bytes())
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let no_domain_json = format!(
        "{},\"sig\":\"{raw_sig_hex}\"}}",
        unsigned_jcs.strip_suffix('}').unwrap()
    );
    assert_eq!(
        verify_emitted_sidecar_sig(&no_domain_json, &vk),
        Err(SidecarEmitError::SignatureError)
    );
}
