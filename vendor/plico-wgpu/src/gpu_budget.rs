//! Deterministic sample accounting for adapter-specific regression tests.
#[derive(Debug, Clone, Copy)]
pub struct GpuFrameBudget {
    pub warmup: usize,
    pub samples: usize,
    pub max_p95_ms: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct GpuFrameReport {
    pub median_ms: f64,
    pub p95_ms: f64,
    pub peak_ms: f64,
}

impl GpuFrameBudget {
    /// Drive a fixed workload. The callback submits and waits for one frame,
    /// then returns a fresh Renderer::take_gpu_frame_ms reading.
    #[track_caller]
    pub fn check(self, mut frame: impl FnMut(usize) -> Option<f64>) -> GpuFrameReport {
        assert!(self.samples > 0 && self.max_p95_ms.is_finite() && self.max_p95_ms > 0.);
        let mut times = Vec::with_capacity(self.samples);
        for i in 0..self.warmup + self.samples {
            let ms = frame(i).unwrap_or_else(|| panic!("missing GPU timestamp for frame {i}"));
            assert!(ms.is_finite() && ms >= 0., "invalid GPU time at frame {i}");
            if i >= self.warmup {
                times.push(ms);
            }
        }
        times.sort_unstable_by(f64::total_cmp);
        let percentile = |p: usize| times[(p * self.samples).div_ceil(100) - 1];
        let report = GpuFrameReport {
            median_ms: percentile(50),
            p95_ms: percentile(95),
            peak_ms: percentile(100),
        };
        assert!(
            report.p95_ms > 0. && report.p95_ms <= self.max_p95_ms,
            "GPU p95 outside (0, {}] ms: {report:?}",
            self.max_p95_ms
        );
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const LIMIT: GpuFrameBudget = GpuFrameBudget {
        warmup: 2,
        samples: 20,
        max_p95_ms: 8.,
    };
    #[test]
    fn excludes_warmup_and_uses_nearest_rank() {
        let report = LIMIT.check(|i| {
            Some(if i < 2 {
                200.
            } else if i == 21 {
                50.
            } else {
                4.
            })
        });
        assert_eq!(report.p95_ms, 4.);
        assert_eq!(report.peak_ms, 50.);
    }
    #[test]
    #[should_panic(expected = "GPU p95 outside")]
    fn catches_slow_tail() {
        LIMIT.check(|i| Some(if i >= 20 { 10. } else { 4. }));
    }
    #[test]
    #[should_panic(expected = "missing GPU timestamp")]
    fn rejects_missing_samples() {
        LIMIT.check(|i| (i != 7).then_some(2.));
    }
}
