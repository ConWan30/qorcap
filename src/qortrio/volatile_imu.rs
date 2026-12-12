//! Fixed-window 3-second volatile RAM-only IMU ring buffer with explicit zeroization,
//! timestamp-window eviction, HID-aligned PASS gating, and an unforgeable zeroization token.
//!
//! Raw IMU samples are never persisted to disk and never serialized into JSON.

use core::fmt;
use core::sync::atomic::{compiler_fence, AtomicBool, Ordering};
use std::sync::Arc;

use super::sidecar_emitter::{CorrelationMetric, CorrelationStatus};

pub const MAX_RING_BUFFER_MS: u32 = 3_000;
pub const DEFAULT_RING_BUFFER_MS: u32 = 3_000;
pub const HID_ALIGN_WINDOW_US: i64 = 150_000;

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

/// Unforgeable proof token (private fields) that can ONLY be constructed by
/// `VolatileImuRing::finalize_and_zeroize(...)` after wiping all raw IMU slots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ZeroizedImuSummary {
    metric: CorrelationMetric,
    ring_buffer_ms: u32,
    _sealed: (),
}

impl ZeroizedImuSummary {
    pub fn metric(&self) -> &CorrelationMetric {
        &self.metric
    }

    pub const fn ring_buffer_ms(&self) -> u32 {
        self.ring_buffer_ms
    }
}

/// Volatile RAM-only fixed-capacity IMU ring buffer (`1..=3000` ms window, max `1..=3000` samples).
pub struct VolatileImuRing {
    ring_buffer_ms: u32,
    slots: Vec<ImuSample>,
    occupied: Vec<bool>,
    head: usize,
    count: usize,
    zeroized: bool,
    zeroize_observer: Option<Arc<AtomicBool>>,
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
            occupied: vec![false; cap],
            head: 0,
            count: 0,
            zeroized: false,
            zeroize_observer: None,
        })
    }

    /// Attach an atomic flag observed when `zeroize()` runs (including on `Drop`).
    pub fn set_zeroize_observer(&mut self, flag: Arc<AtomicBool>) {
        self.zeroize_observer = Some(flag);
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

    /// Push a sample into the volatile ring, enforcing BOTH:
    /// 1. timestamp-window eviction (`sample.ts_us - old.ts_us > ring_buffer_ms * 1000`), wiping evicted slots
    /// 2. fixed sample-count capacity cap (`<= ring_buffer_ms` samples)
    pub fn push(&mut self, sample: ImuSample) {
        let cap = self.slots.len();
        let max_span_us = i64::from(self.ring_buffer_ms) * 1_000;

        // Evict and wipe any occupied slot older than the rolling timestamp window.
        for i in 0..cap {
            if self.occupied[i] {
                let age = sample.ts_us.saturating_sub(self.slots[i].ts_us);
                if age > max_span_us {
                    self.slots[i] = ImuSample::default();
                    self.occupied[i] = false;
                    self.count = self.count.saturating_sub(1);
                }
            }
        }

        let was_occupied = self.occupied[self.head];
        self.slots[self.head] = sample;
        self.occupied[self.head] = true;
        self.head = (self.head + 1) % cap;
        if !was_occupied {
            self.count += 1;
        }
        self.zeroized = false;
    }

    /// Summarize the volatile IMU buffer with HID-aligned PASS gating (SHOULD-5),
    /// explicitly wipe all raw sample slots, and return an unforgeable `ZeroizedImuSummary` token (SHOULD-6).
    pub fn finalize_and_zeroize(
        &mut self,
        hid_anchor_timestamps_us: &[i64],
        offset_us: i64,
    ) -> ZeroizedImuSummary {
        let sample_count = self.count as i64;
        let metric = if self.count == 0 {
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count: 0,
                offset_us: 0,
                reason: Some(String::from("no_volatile_imu_samples")),
            }
        } else if hid_anchor_timestamps_us.is_empty() {
            CorrelationMetric {
                status: CorrelationStatus::NotScorable,
                confidence_bps: 0,
                sample_count,
                offset_us: 0,
                reason: Some(String::from("missing_hid_anchor_timestamps")),
            }
        } else {
            let mut active_samples: i64 = 0;
            let mut aligned_active_samples: i64 = 0;

            for (slot, &is_occ) in self.slots.iter().zip(self.occupied.iter()) {
                if !is_occ {
                    continue;
                }
                let gyro_l1 = i64::from(slot.gyro_x).abs()
                    + i64::from(slot.gyro_y).abs()
                    + i64::from(slot.gyro_z).abs();
                let accel_l1 = i64::from(slot.accel_x).abs()
                    + i64::from(slot.accel_y).abs()
                    + i64::from(slot.accel_z).abs();
                if gyro_l1 > 0 || accel_l1 > 0 {
                    active_samples += 1;
                    let is_aligned = hid_anchor_timestamps_us.iter().any(|&anchor| {
                        let dt = slot.ts_us.saturating_sub(anchor);
                        (0..=HID_ALIGN_WINDOW_US).contains(&dt)
                    });
                    if is_aligned {
                        aligned_active_samples += 1;
                    }
                }
            }

            if active_samples == 0 {
                CorrelationMetric {
                    status: CorrelationStatus::AbstainUncertain,
                    confidence_bps: 0,
                    sample_count,
                    offset_us,
                    reason: Some(String::from("flatline_zero_imu_energy")),
                }
            } else if aligned_active_samples == 0 {
                CorrelationMetric {
                    status: CorrelationStatus::AbstainUncertain,
                    confidence_bps: 0,
                    sample_count,
                    offset_us,
                    reason: Some(String::from("no_hid_aligned_imu_activity")),
                }
            } else {
                let bps = ((aligned_active_samples * 10_000) / active_samples).clamp(0, 10_000);
                CorrelationMetric {
                    status: CorrelationStatus::Pass,
                    confidence_bps: bps,
                    sample_count,
                    offset_us,
                    reason: None,
                }
            }
        };

        let ring_buffer_ms = self.ring_buffer_ms;
        self.zeroize();
        ZeroizedImuSummary {
            metric,
            ring_buffer_ms,
            _sealed: (),
        }
    }

    /// Explicitly overwrite all sample slots with zeros and emit a compiler fence.
    pub fn zeroize(&mut self) {
        self.slots.fill(ImuSample::default());
        self.occupied.fill(false);
        self.head = 0;
        self.count = 0;
        compiler_fence(Ordering::SeqCst);
        self.zeroized = true;
        if let Some(ref obs) = self.zeroize_observer {
            obs.store(true, Ordering::SeqCst);
        }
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
