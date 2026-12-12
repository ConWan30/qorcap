//! Fixed-window 3-second volatile RAM-only IMU ring buffer with explicit zeroization.
//!
//! Raw IMU samples are never persisted to disk and never serialized into JSON.

use core::fmt;
use core::sync::atomic::{compiler_fence, Ordering};

use super::sidecar_emitter::{CorrelationMetric, CorrelationStatus};

pub const MAX_RING_BUFFER_MS: u32 = 3_000;
pub const DEFAULT_RING_BUFFER_MS: u32 = 3_000;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImuSample {
    pub ts_us: i64,
    pub gyro_x: i16,
    pub gyro_y: i16,
    pub gyro_z: i16,
    pub accel_x: i16,
    pub accel_y: i16,
    pub accel_z: i16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VolatileImuError {
    InvalidRingWindowMs,
}

impl VolatileImuError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::InvalidRingWindowMs => "INVALID_RING_WINDOW_MS",
        }
    }
}

impl fmt::Display for VolatileImuError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Volatile RAM-only fixed-capacity IMU ring buffer (`1..=3000` samples at 1 kHz).
pub struct VolatileImuRing {
    ring_buffer_ms: u32,
    slots: Vec<ImuSample>,
    head: usize,
    count: usize,
    zeroized: bool,
}

impl VolatileImuRing {
    pub fn new(ring_buffer_ms: u32) -> Result<Self, VolatileImuError> {
        if ring_buffer_ms == 0 || ring_buffer_ms > MAX_RING_BUFFER_MS {
            return Err(VolatileImuError::InvalidRingWindowMs);
        }
        let cap = ring_buffer_ms as usize;
        Ok(Self {
            ring_buffer_ms,
            slots: vec![ImuSample::default(); cap],
            head: 0,
            count: 0,
            zeroized: false,
        })
    }

    pub const fn ring_buffer_ms(&self) -> u32 {
        self.ring_buffer_ms
    }

    pub const fn capacity(&self) -> usize {
        self.ring_buffer_ms as usize
    }

    pub const fn len(&self) -> usize {
        self.count
    }

    pub const fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub const fn is_zeroized(&self) -> bool {
        self.zeroized
    }

    pub fn push(&mut self, sample: ImuSample) {
        let cap = self.slots.len();
        self.slots[self.head] = sample;
        self.head = (self.head + 1) % cap;
        if self.count < cap {
            self.count += 1;
        }
        self.zeroized = false;
    }

    /// Summarize the volatile IMU buffer into an integer-only correlation metric,
    /// then explicitly wipe all raw sample slots and mark `zeroized = true`.
    pub fn summarize_and_zeroize(&mut self, offset_us: i64) -> CorrelationMetric {
        let sample_count = self.count as i64;
        let metric = if self.count == 0 {
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("no_volatile_imu_samples")),
            }
        } else {
            let mut active_energy_samples: i64 = 0;
            for &s in self.slots.iter().take(self.count) {
                let gyro_l1 = i64::from(s.gyro_x).abs()
                    + i64::from(s.gyro_y).abs()
                    + i64::from(s.gyro_z).abs();
                let accel_l1 = i64::from(s.accel_x).abs()
                    + i64::from(s.accel_y).abs()
                    + i64::from(s.accel_z).abs();
                if gyro_l1 > 0 || accel_l1 > 0 {
                    active_energy_samples += 1;
                }
            }
            if active_energy_samples == 0 {
                CorrelationMetric {
                    status: CorrelationStatus::AbstainUncertain,
                    confidence_bps: 0,
                    sample_count,
                    offset_us,
                    reason: Some(String::from("flatline_zero_imu_energy")),
                }
            } else {
                let bps = ((active_energy_samples * 10_000) / sample_count).clamp(0, 10_000);
                CorrelationMetric {
                    status: CorrelationStatus::Pass,
                    confidence_bps: bps,
                    sample_count,
                    offset_us,
                    reason: None,
                }
            }
        };

        self.zeroize();
        metric
    }

    /// Explicitly overwrite all sample slots with zeros and emit a compiler fence.
    pub fn zeroize(&mut self) {
        for slot in &mut self.slots {
            *slot = ImuSample::default();
        }
        self.head = 0;
        self.count = 0;
        compiler_fence(Ordering::SeqCst);
        self.zeroized = true;
    }

    /// Inspect raw slots for verification in unit tests (zeroized slots must all be default).
    pub fn slots_are_all_zero(&self) -> bool {
        self.slots.iter().all(|s| *s == ImuSample::default())
    }
}

impl Drop for VolatileImuRing {
    fn drop(&mut self) {
        self.zeroize();
    }
}
