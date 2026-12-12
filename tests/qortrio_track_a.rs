use ed25519_dalek::{Signer, SigningKey};
use qorcap::qortrio::{
    analyze_audio_haptics, compute_clock_drift_regression, detect_audio_onsets_48khz,
    detect_haptic_bursts_gt25hz, emit_signed_sidecar_v1, parse_dualsense_report,
    verify_emitted_sidecar_sig, ClockSyncError, CorrelationMetric, CorrelationStatus, HidTransport,
    ImuSample, SidecarEmitError, SidecarInput, TimestampPair, VolatileImuError, VolatileImuRing,
    SIDECAR_SCHEMA_V1,
};

const PARENT_SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn make_linear_pairs(count: usize, drift_ppm: i64, offset_us: i64) -> Vec<TimestampPair> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        // 16_000 us per frame (~62.5 fps); exact integer drift_ppm * dt / 1_000_000
        let uvc_us = (i as i64) * 1_000_000; // 1 s spacing -> exact ppm in us!
        let hid_us = uvc_us + offset_us + (i as i64) * drift_ppm;
        out.push(TimestampPair { uvc_us, hid_us });
    }
    out
}

#[test]
fn clock_sync_warmup_and_drift_regression_accuracy_and_bounds() {
    let pairs = make_linear_pairs(20, 250, 1_500);

    // Warmup < 10 must fail closed
    assert_eq!(
        compute_clock_drift_regression(&pairs, 9, HidTransport::Usb0x01),
        Err(ClockSyncError::WarmupTooSmall)
    );

    // Warmup == 10 succeeds with exact integer drift (+250 ppm) and post-warmup intercept
    let summary =
        compute_clock_drift_regression(&pairs, 10, HidTransport::Usb0x01).expect("valid sync");
    assert_eq!(summary.warmup_frames_dropped, 10);
    assert_eq!(summary.drift_ppm, 250);
    assert_eq!(summary.offset_us, 1_500 + 10 * 250);
    assert_eq!(summary.sample_count, 10);

    // Negative drift within bounds (-5000 ppm) accepted; +5000 accepted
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

    // +/- 5001 ppm rejected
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

    // Zero variance (identical UVC timestamps) rejected
    let flat = vec![TimestampPair { uvc_us: 1000, hid_us: 1050 }; 15];
    assert_eq!(
        compute_clock_drift_regression(&flat, 10, HidTransport::Usb0x01),
        Err(ClockSyncError::ZeroVariance)
    );

    // Insufficient post-warmup samples rejected
    assert_eq!(
        compute_clock_drift_regression(&pairs[..11], 10, HidTransport::Usb0x01),
        Err(ClockSyncError::InsufficientSamples)
    );
}

#[test]
fn dualsense_usb_0x01_and_bt_0x31_report_parsing_and_rejection() {
    // Build USB 0x01 report (64 bytes, base offset = 1)
    let mut usb = vec![0u8; 64];
    usb[0] = 0x01;
    usb[1] = 0x80; // lx
    usb[2] = 0x7f; // ly
    usb[3] = 0x90; // rx
    usb[4] = 0x60; // ry
    usb[5] = 0x11; // l2
    usb[6] = 0x22; // r2
    usb[8] = 0x04; // buttons byte 0
    usb[9] = 0x02; // buttons byte 1
    usb[10] = 0x01; // buttons byte 2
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
    assert_eq!(parsed_usb.gyro_y, 456);
    assert_eq!(parsed_usb.gyro_z, -789);
    assert_eq!(parsed_usb.accel_z, 8192);

    // Build BT 0x31 report (78 bytes, base offset = 2)
    let mut bt = vec![0u8; 78];
    bt[0] = 0x31;
    bt[1] = 0x02; // bt header byte
    bt[2..29].copy_from_slice(&usb[1..28]);

    let parsed_bt = parse_dualsense_report(&bt, HidTransport::Bt0x31).expect("bt 0x31");
    assert_eq!(parsed_bt.lx, parsed_usb.lx);
    assert_eq!(parsed_bt.gyro_x, parsed_usb.gyro_x);
    assert_eq!(parsed_bt.accel_z, parsed_usb.accel_z);

    // Wrong report ID rejected
    assert_eq!(
        parse_dualsense_report(&usb, HidTransport::Bt0x31),
        Err(ClockSyncError::InvalidReportId)
    );
    assert_eq!(
        parse_dualsense_report(&bt, HidTransport::Usb0x01),
        Err(ClockSyncError::InvalidReportId)
    );

    // Truncated reports rejected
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
fn volatile_imu_ring_capacity_and_post_flush_zeroization() {
    assert_eq!(
        VolatileImuRing::new(0).err(),
        Some(VolatileImuError::InvalidRingWindowMs)
    );
    assert_eq!(
        VolatileImuRing::new(3_001).err(),
        Some(VolatileImuError::InvalidRingWindowMs)
    );

    let mut ring = VolatileImuRing::new(3_000).expect("3000 ms ring");
    assert_eq!(ring.capacity(), 3_000);
    assert!(!ring.is_zeroized());

    // Push 3500 samples (> capacity) -> caps at 3000 (fixed 3-second rolling window)
    for i in 0..3_500i64 {
        ring.push(ImuSample {
            ts_us: i * 1_000,
            gyro_x: 15,
            gyro_y: -10,
            gyro_z: 5,
            accel_x: 0,
            accel_y: 0,
            accel_z: 8192,
        });
    }
    assert_eq!(ring.len(), 3_000);
    assert!(!ring.slots_are_all_zero());

    let metric = ring.summarize_and_zeroize(42);
    assert_eq!(metric.status, CorrelationStatus::Pass);
    assert_eq!(metric.confidence_bps, 10_000);
    assert_eq!(metric.sample_count, 3_000);
    assert!(ring.is_zeroized());
    assert!(ring.is_empty());
    assert!(ring.slots_are_all_zero());
}

#[test]
fn audio_onset_48khz_and_gt25hz_haptic_masking() {
    // 48 kHz stereo: 5 ms silence, then 5 ms loud burst
    let mut pcm = vec![0i16; 48 * 2 * 5];
    pcm.extend(vec![12_000i16; 48 * 2 * 5]);
    let onsets = detect_audio_onsets_48khz(&pcm, 2, 5_000, 100_000);
    assert_eq!(onsets, vec![105_000]);

    // Low-frequency 5 Hz signal at 1 kHz (200 ms = 1 full cycle = 2 crossings -> 10/s <= 50/s)
    // Must NOT trigger >25 Hz haptic burst detection.
    let low_freq: Vec<i16> = (0..200)
        .map(|i| if (i / 100) % 2 == 0 { 2_000 } else { -2_000 })
        .collect();
    assert_eq!(detect_haptic_bursts_gt25hz(&low_freq, 500), 0);

    // High-frequency 50 Hz square wave at 1 kHz (flips every 10 samples -> 100 crossings/s > 50/s)
    let high_freq: Vec<i16> = (0..200)
        .map(|i| if (i / 10) % 2 == 0 { 2_000 } else { -2_000 })
        .collect();
    assert_eq!(detect_haptic_bursts_gt25hz(&high_freq, 500), 2);

    let report = analyze_audio_haptics(&pcm, 2, 5_000, 100_000, &high_freq, 500, 25);
    assert_eq!(report.hdmi_audio_onset.status, CorrelationStatus::Pass);
    assert_eq!(report.haptics_rumble.status, CorrelationStatus::Pass);
}

#[test]
fn sidecar_v1_emission_signature_and_privacy_invariants() {
    let sk = SigningKey::from_bytes(&[42u8; 32]);
    let vk = sk.verifying_key();

    let clock_sync = compute_clock_drift_regression(
        &make_linear_pairs(15, 120, 50),
        10,
        HidTransport::Usb0x01,
    )
    .unwrap();

    let mut ring = VolatileImuRing::new(3_000).unwrap();
    ring.push(ImuSample {
        ts_us: 1_000,
        gyro_x: 20,
        gyro_y: 0,
        gyro_z: 0,
        accel_x: 0,
        accel_y: 0,
        accel_z: 8192,
    });
    let imu_metric = ring.summarize_and_zeroize(clock_sync.offset_us);

    let input = SidecarInput {
        parent_receipt_jcs_sha256: String::from(PARENT_SHA),
        clock_sync,
        ring_buffer_ms: ring.ring_buffer_ms(),
        imu_zeroized: ring.is_zeroized(),
        hid_inputs: CorrelationMetric {
            status: CorrelationStatus::Pass,
            confidence_bps: 9_800,
            sample_count: 15,
            offset_us: clock_sync.offset_us,
            reason: None,
        },
        imu_volatile: imu_metric,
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

    // Unzeroized IMU must fail closed
    let mut unzeroized_input = input.clone();
    unzeroized_input.imu_zeroized = false;
    assert_eq!(
        emit_signed_sidecar_v1(&unzeroized_input, &sk),
        Err(SidecarEmitError::ImuNotZeroized)
    );

    let json_str = emit_signed_sidecar_v1(&input, &sk).expect("emit signed sidecar");
    verify_emitted_sidecar_sig(&json_str, &vk).expect("valid domain-prefixed signature");

    // Zero raw IMU arrays anywhere in emitted JSON
    for forbidden in [
        "raw_imu_samples",
        "imu_samples",
        "gyro_samples",
        "accel_samples",
    ] {
        assert!(!json_str.contains(forbidden), "found forbidden field {forbidden}");
    }

    // Parse and verify schema, Step 2 NOT_SCORABLE defaults, and zeroized:true
    let parsed: serde_json::Value = serde_json::from_str(&json_str).expect("valid json");
    assert_eq!(parsed["schema"], SIDECAR_SCHEMA_V1);
    assert_eq!(parsed["imu_privacy"]["zeroized"], true);
    assert_eq!(parsed["correlations"]["optical_flow"]["status"], "NOT_SCORABLE");
    assert_eq!(parsed["correlations"]["hud_events"]["status"], "NOT_SCORABLE");

    // Tampered signature rejected
    let mut tampered = json_str.clone();
    let sig_pos = tampered.rfind("\"sig\":\"").unwrap() + 7;
    let repl = if &tampered[sig_pos..sig_pos + 1] == "0" { "1" } else { "0" };
    tampered.replace_range(sig_pos..sig_pos + 1, repl);
    assert_eq!(
        verify_emitted_sidecar_sig(&tampered, &vk),
        Err(SidecarEmitError::SignatureError)
    );

    // Signature WITHOUT domain prefix must be rejected by verify_emitted_sidecar_sig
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
