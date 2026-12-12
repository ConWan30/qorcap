//! Float-free UVC/HID clock-drift linear regression and DualSense USB/BT report parser.

use core::fmt;

pub const MIN_WARMUP_FRAMES: u32 = 10;
pub const MIN_REGRESSION_SAMPLES: usize = 2;
pub const MAX_DRIFT_PPM: i64 = 5_000;

/// Minimum payload sizes for DualSense input reports.
/// USB report 0x01: report_id(1) + sticks/triggers/buttons(15) + gyro(6) + accel(6) -> >= 28 bytes (standard 64).
/// Bluetooth report 0x31: report_id(1) + bt_header(1) + sticks/triggers/buttons(15) + gyro(6) + accel(6) -> >= 29 bytes (standard 78).
pub const USB_0X01_MIN_LEN: usize = 28;
pub const BT_0X31_MIN_LEN: usize = 29;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HidTransport {
    Usb0x01,
    Bt0x31,
}

impl HidTransport {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Usb0x01 => "usb_0x01",
            Self::Bt0x31 => "bt_0x31",
        }
    }

    pub const fn report_id(&self) -> u8 {
        match self {
            Self::Usb0x01 => 0x01,
            Self::Bt0x31 => 0x31,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TimestampPair {
    pub uvc_us: i64,
    pub hid_us: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockSyncSummary {
    pub warmup_frames_dropped: u32,
    pub drift_ppm: i64,
    pub offset_us: i64,
    pub sample_count: usize,
    pub hid_transport: HidTransport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DualSenseSample {
    pub transport: HidTransport,
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,
    pub buttons: u32,
    pub gyro_x: i16,
    pub gyro_y: i16,
    pub gyro_z: i16,
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockSyncError {
    WarmupTooSmall,
    InsufficientSamples,
    ZeroVariance,
    DriftOutOfBounds,
    ArithmeticOverflow,
    InvalidReportId,
    ReportTooShort,
}

impl ClockSyncError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::WarmupTooSmall => "WARMUP_TOO_SMALL",
            Self::InsufficientSamples => "INSUFFICIENT_SAMPLES",
            Self::ZeroVariance => "ZERO_VARIANCE",
            Self::DriftOutOfBounds => "DRIFT_OUT_OF_BOUNDS",
            Self::ArithmeticOverflow => "ARITHMETIC_OVERFLOW",
            Self::InvalidReportId => "INVALID_REPORT_ID",
            Self::ReportTooShort => "REPORT_TOO_SHORT",
        }
    }
}

impl fmt::Display for ClockSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Drop the first `warmup_frames_dropped` frames (`>= 10` required) and compute
/// integer-only (`i128`) ordinary least-squares drift (`drift_ppm`) and intercept (`offset_us`)
/// of `(hid_us - uvc_us)` against `uvc_us`.
pub fn compute_clock_drift_regression(
    samples: &[TimestampPair],
    warmup_frames_dropped: u32,
    hid_transport: HidTransport,
) -> Result<ClockSyncSummary, ClockSyncError> {
    if warmup_frames_dropped < MIN_WARMUP_FRAMES {
        return Err(ClockSyncError::WarmupTooSmall);
    }
    let drop_n = warmup_frames_dropped as usize;
    if samples.len() <= drop_n {
        return Err(ClockSyncError::InsufficientSamples);
    }
    let active = &samples[drop_n..];
    if active.len() < MIN_REGRESSION_SAMPLES {
        return Err(ClockSyncError::InsufficientSamples);
    }

    // Shift x by x0 to keep i128 sums compact and exact.
    let x0 = i128::from(active[0].uvc_us);
    let n = active.len() as i128;

    let mut sum_x: i128 = 0;
    let mut sum_y: i128 = 0;
    let mut sum_xx: i128 = 0;
    let mut sum_xy: i128 = 0;

    for pair in active {
        let x = i128::from(pair.uvc_us)
            .checked_sub(x0)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        let y = i128::from(pair.hid_us)
            .checked_sub(i128::from(pair.uvc_us))
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        sum_x = sum_x
            .checked_add(x)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        sum_y = sum_y
            .checked_add(y)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        let xx = x
            .checked_mul(x)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        sum_xx = sum_xx
            .checked_add(xx)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        let xy = x
            .checked_mul(y)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
        sum_xy = sum_xy
            .checked_add(xy)
            .ok_or(ClockSyncError::ArithmeticOverflow)?;
    }

    let denom = n
        .checked_mul(sum_xx)
        .and_then(|v| v.checked_sub(sum_x.checked_mul(sum_x)?))
        .ok_or(ClockSyncError::ArithmeticOverflow)?;
    if denom == 0 {
        return Err(ClockSyncError::ZeroVariance);
    }

    let num = n
        .checked_mul(sum_xy)
        .and_then(|v| v.checked_sub(sum_x.checked_mul(sum_y)?))
        .ok_or(ClockSyncError::ArithmeticOverflow)?;

    // slope_ppm = round(num * 1_000_000 / denom)
    let scaled_num = num
        .checked_mul(1_000_000)
        .ok_or(ClockSyncError::ArithmeticOverflow)?;
    let drift_ppm_128 = rounded_div_i128(scaled_num, denom)?;
    let drift_ppm = i64::try_from(drift_ppm_128).map_err(|_| ClockSyncError::DriftOutOfBounds)?;
    if !(-MAX_DRIFT_PPM..=MAX_DRIFT_PPM).contains(&drift_ppm) {
        return Err(ClockSyncError::DriftOutOfBounds);
    }

    // Intercept at x = 0 (first post-warmup frame): (sum_y * denom - num * sum_x) / (n * denom)
    let intercept_num = sum_y
        .checked_mul(denom)
        .and_then(|v| v.checked_sub(num.checked_mul(sum_x)?))
        .ok_or(ClockSyncError::ArithmeticOverflow)?;
    let intercept_den = n
        .checked_mul(denom)
        .ok_or(ClockSyncError::ArithmeticOverflow)?;
    let offset_us_128 = rounded_div_i128(intercept_num, intercept_den)?;
    let offset_us = i64::try_from(offset_us_128).map_err(|_| ClockSyncError::ArithmeticOverflow)?;

    Ok(ClockSyncSummary {
        warmup_frames_dropped,
        drift_ppm,
        offset_us,
        sample_count: active.len(),
        hid_transport,
    })
}

fn rounded_div_i128(num: i128, den: i128) -> Result<i128, ClockSyncError> {
    if den == 0 {
        return Err(ClockSyncError::ZeroVariance);
    }
    let (n, d) = if den < 0 {
        (
            num.checked_neg().ok_or(ClockSyncError::ArithmeticOverflow)?,
            den.checked_neg().ok_or(ClockSyncError::ArithmeticOverflow)?,
        )
    } else {
        (num, den)
    };
    let half = d / 2;
    let adjusted = if n >= 0 {
        n.checked_add(half)
            .ok_or(ClockSyncError::ArithmeticOverflow)?
    } else {
        n.checked_sub(half)
            .ok_or(ClockSyncError::ArithmeticOverflow)?
    };
    Ok(adjusted / d)
}

/// Parse a DualSense USB (`0x01`) or Bluetooth (`0x31`) raw HID report into integer
/// sticks, triggers, buttons, gyro, and accel values.
pub fn parse_dualsense_report(
    report: &[u8],
    transport: HidTransport,
) -> Result<DualSenseSample, ClockSyncError> {
    if report.is_empty() {
        return Err(ClockSyncError::ReportTooShort);
    }
    let (expected_id, min_len, base) = match transport {
        HidTransport::Usb0x01 => (0x01u8, USB_0X01_MIN_LEN, 1usize),
        HidTransport::Bt0x31 => (0x31u8, BT_0X31_MIN_LEN, 2usize),
    };
    if report[0] != expected_id {
        return Err(ClockSyncError::InvalidReportId);
    }
    if report.len() < min_len {
        return Err(ClockSyncError::ReportTooShort);
    }

    // DualSense payload layout relative to `base`:
    // +0..+4: lx, ly, rx, ry
    // +4..+6: l2, r2
    // +7..+10: buttons (3 bytes: dpad/face, shoulders/options, ps/touch/mute)
    // +15..+21: gyro x, y, z (3 x i16 LE)
    // +21..+27: accel x, y, z (3 x i16 LE)
    let lx = report[base];
    let ly = report[base + 1];
    let rx = report[base + 2];
    let ry = report[base + 3];
    let l2 = report[base + 4];
    let r2 = report[base + 5];
    let buttons = u32::from(report[base + 7])
        | (u32::from(report[base + 8]) << 8)
        | (u32::from(report[base + 9]) << 16);

    let gyro_x = i16::from_le_bytes([report[base + 15], report[base + 16]]);
    let gyro_y = i16::from_le_bytes([report[base + 17], report[base + 18]]);
    let gyro_z = i16::from_le_bytes([report[base + 19], report[base + 20]]);

    let accel_x = i16::from_le_bytes([report[base + 21], report[base + 22]]);
    let accel_y = i16::from_le_bytes([report[base + 23], report[base + 24]]);
    let accel_z = i16::from_le_bytes([report[base + 25], report[base + 26]]);

    Ok(DualSenseSample {
        transport,
        lx,
        ly,
        rx,
        ry,
        l2,
        r2,
        buttons,
        gyro_x,
        gyro_y,
        gyro_z,
        accel_x,
        accel_y,
        accel_z,
    })
}
