use std::fs;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;
use qorcap::qortrio::{replay_archive_read_only, verify_emitted_sidecar_sig, ReplayError};

fn make_temp_dir(label: &str) -> PathBuf {
    let mut dir = std::env::temp_dir();
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    dir.push(format!("qorcap_replay_{label}_{pid}_{nanos}"));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_full_fixture_archive(dir: &Path) {
    fs::write(
        dir.join("receipt.json"),
        "{\"schema\":\"receipt.v0\",\"match_id\":\"M-001\",\"seq\":1}\n",
    )
    .unwrap();

    let pairs: Vec<serde_json::Value> = (0..15i64)
        .map(|i| serde_json::json!({"uvc_us": i * 1_000_000, "hid_us": i * 1_000_000 + 100 + i * 50}))
        .collect();
    fs::write(
        dir.join("clock_sync.json"),
        serde_json::json!({
            "warmup_frames_dropped": 10,
            "hid_transport": "usb_0x01",
            "pairs": pairs
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        dir.join("inputs.jsonl"),
        concat!(
            "{\"ts_us\":100000,\"hid_event\":true,\"gyro_x\":80,\"accel_z\":8192}\n",
            "{\"ts_us\":110000,\"hid_event\":false,\"gyro_x\":75,\"accel_z\":8192}\n"
        ),
    )
    .unwrap();

    fs::write(
        dir.join("audio_onset.jsonl"),
        "{\"onset_us\":105000,\"energy\":12000}\n",
    )
    .unwrap();

    let mut hap_lines = String::new();
    for i in 0..100 {
        let s = if (i / 10) % 2 == 0 { 2_000 } else { -2_000 };
        hap_lines.push_str(&format!("{{\"sample_1khz\":{s}}}\n"));
    }
    fs::write(dir.join("haptics.jsonl"), hap_lines).unwrap();

    fs::write(
        dir.join("vision_obs.json"),
        serde_json::json!({
            "calibration_n": 320,
            "calibration_correct": 315,
            "min_lower_bound_bps": 9000,
            "optical_flow": [
                {"ts_us": 115000, "confidence_bps": 9400, "motion_mag_q8": 600, "hid_anchor_us": 100000}
            ],
            "hud_events": [
                {"ts_us": 118000, "confidence_bps": 9300, "event_kind": "score_tick", "hid_anchor_us": 100000}
            ]
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn full_archive_replay_emits_pass_sidecar_and_leaves_archive_untouched() {
    let archive = make_temp_dir("full_in");
    let out = make_temp_dir("full_out");
    write_full_fixture_archive(&archive);

    let receipt_before = fs::read(archive.join("receipt.json")).unwrap();
    let sk = SigningKey::from_bytes(&[55u8; 32]);
    let vk = sk.verifying_key();

    let res = replay_archive_read_only(&archive, &out, &sk).expect("full replay PASS");
    assert_eq!(res.verdict, "PASS");
    assert_eq!(res.lesson_count, 0);
    assert!(res.lessons_path.is_none());
    assert!(res.abstain_queue_path.is_none());
    assert!(res.sidecar_path.is_file());

    verify_emitted_sidecar_sig(&res.sidecar_json, &vk).expect("valid signature");
    assert_eq!(fs::read(archive.join("receipt.json")).unwrap(), receipt_before);

    let _ = fs::remove_dir_all(&archive);
    let _ = fs::remove_dir_all(&out);
}

#[test]
fn partial_archive_degrades_to_partial_and_emits_qorhub_lessons() {
    let archive = make_temp_dir("partial_in");
    let out = make_temp_dir("partial_out");
    write_full_fixture_archive(&archive);
    // Remove optional audio and vision streams -> must degrade to NOT_SCORABLE, never fabricate PASS
    fs::remove_file(archive.join("audio_onset.jsonl")).unwrap();
    fs::remove_file(archive.join("vision_obs.json")).unwrap();

    let sk = SigningKey::from_bytes(&[56u8; 32]);
    let res = replay_archive_read_only(&archive, &out, &sk).expect("partial replay");
    assert_eq!(res.verdict, "PARTIAL");
    assert_eq!(res.lesson_count, 3); // hdmi_audio_onset, optical_flow, hud_events

    let parsed: serde_json::Value = serde_json::from_str(&res.sidecar_json).unwrap();
    assert_eq!(parsed["correlations"]["hdmi_audio_onset"]["status"], "NOT_SCORABLE");
    assert_eq!(parsed["correlations"]["optical_flow"]["status"], "NOT_SCORABLE");
    assert_eq!(parsed["correlations"]["hud_events"]["status"], "NOT_SCORABLE");

    let lessons_path = res.lessons_path.expect("qorhub_lessons.jsonl created");
    let lessons_raw = fs::read_to_string(&lessons_path).unwrap();
    let lines: Vec<&str> = lessons_raw.lines().collect();
    assert_eq!(lines.len(), 3);
    for forbidden in ["raw_imu_samples", "gyro_x", "accel_z"] {
        assert!(!lessons_raw.contains(forbidden));
    }
    let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(first["parent_receipt_jcs_sha256"], res.parent_receipt_jcs_sha256);
    assert_eq!(first["status"], "NOT_SCORABLE");

    let _ = fs::remove_dir_all(&archive);
    let _ = fs::remove_dir_all(&out);
}

#[test]
fn corrupt_or_missing_receipt_and_output_overwrite_fail_closed() {
    let sk = SigningKey::from_bytes(&[57u8; 32]);

    // 1. Missing receipt.json
    let missing_arch = make_temp_dir("missing_rcpt_in");
    let out1 = make_temp_dir("missing_rcpt_out");
    assert_eq!(
        replay_archive_read_only(&missing_arch, &out1, &sk),
        Err(ReplayError::MissingReceipt)
    );
    assert!(!out1.join("qortrio.sidecar.v1.json").exists());

    // 2. Corrupt receipt.json
    fs::write(missing_arch.join("receipt.json"), "{not valid json").unwrap();
    assert_eq!(
        replay_archive_read_only(&missing_arch, &out1, &sk),
        Err(ReplayError::CorruptReceipt)
    );
    assert!(!out1.join("qortrio.sidecar.v1.json").exists());

    // 3. Output dir == archive dir, inside archive dir, or containing receipt.json -> fails closed
    let valid_arch = make_temp_dir("overwrite_in");
    write_full_fixture_archive(&valid_arch);
    assert_eq!(
        replay_archive_read_only(&valid_arch, &valid_arch, &sk),
        Err(ReplayError::OutputOverwritesArchive)
    );
    assert_eq!(
        replay_archive_read_only(&valid_arch, &valid_arch.join("nested_out"), &sk),
        Err(ReplayError::OutputOverwritesArchive)
    );

    let out_with_receipt = make_temp_dir("overwrite_rcpt");
    fs::write(out_with_receipt.join("receipt.json"), "{}").unwrap();
    assert_eq!(
        replay_archive_read_only(&valid_arch, &out_with_receipt, &sk),
        Err(ReplayError::OutputOverwritesArchive)
    );

    let _ = fs::remove_dir_all(&missing_arch);
    let _ = fs::remove_dir_all(&out1);
    let _ = fs::remove_dir_all(&valid_arch);
    let _ = fs::remove_dir_all(&out_with_receipt);
}
