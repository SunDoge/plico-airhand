use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

const DISPLAY_MS: f64 = 8.0;
const MAX_VIDEO_DELAY_MS: f64 = 500.0;
const MAX_EXTRA_MS: f64 = 300.0;
const WINDOW_MS: f64 = 3_000.0;
const UPDATE_MS: f64 = 2_000.0;
const RAISE_MS: f64 = 15.0;
const LOWER_MS: f64 = 30.0;
const SNAP_MS: f64 = 40.0;

#[derive(Clone, Copy, Debug)]
pub struct AudioClock {
    pub host_us: f64,
    pub local: Instant,
    pub applied_ms: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AvSyncStats {
    pub skew_ms: Option<f32>,
    pub video_delay_ms: f32,
    pub extra_audio_ms: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct VideoTiming {
    pub due: Instant,
    pub extra_audio_ms: Option<u32>,
}

pub struct AvSync {
    inner: Mutex<State>,
}

struct State {
    origin: Instant,
    enabled: bool,
    audio: Option<f64>,
    audio_base: Option<f64>,
    video: VecDeque<VideoSample>,
    last_update_ms: f64,
    delay_avg_ms: f64,
    extra_ms: u32,
}

#[derive(Clone, Copy)]
struct VideoSample {
    at_ms: f64,
    offset_ms: f64,
}

impl AvSync {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(State::new(Instant::now())),
        }
    }

    pub fn set_enabled(&self, enabled: bool) -> Option<u32> {
        let mut state = self.inner.lock().unwrap();
        state.enabled = enabled;
        if !enabled && state.extra_ms != 0 {
            state.extra_ms = 0;
            return Some(0);
        }
        None
    }

    pub fn reset(&self) -> Option<u32> {
        let mut state = self.inner.lock().unwrap();
        let clear_extra = state.extra_ms != 0;
        let enabled = state.enabled;
        *state = State::new(Instant::now());
        state.enabled = enabled;
        clear_extra.then_some(0)
    }

    pub fn on_audio_clock(&self, clock: AudioClock) {
        let mut state = self.inner.lock().unwrap();
        let local_ms = state.local_ms(clock.local);
        let offset = local_ms - clock.host_us / 1_000.0;
        state.audio = Some(match state.audio {
            None => offset,
            Some(current) if (offset - current).abs() > SNAP_MS => offset,
            Some(current) => current + (offset - current) * 0.1,
        });
        state.audio_base = state.audio.map(|audio| audio - f64::from(clock.applied_ms));
    }

    pub fn video_timing(&self, host_us: u64, arrival: Instant, decode_ms: f64) -> VideoTiming {
        let mut state = self.inner.lock().unwrap();
        let arrival_ms = state.local_ms(arrival);
        let host_ms = host_us as f64 / 1_000.0;
        state.video.push_back(VideoSample {
            at_ms: arrival_ms,
            offset_ms: arrival_ms + decode_ms + DISPLAY_MS - host_ms,
        });
        while state
            .video
            .front()
            .is_some_and(|sample| sample.at_ms < arrival_ms - WINDOW_MS)
        {
            state.video.pop_front();
        }
        while state.video.len() > 600 {
            state.video.pop_front();
        }

        let mut due_ms = arrival_ms;
        if state.enabled
            && let Some(audio) = state.audio
        {
            // The decoder runs immediately on its own thread. `due` is when
            // the decoded frame should be handed to the renderer; the
            // average display scanout delay is removed here.
            due_ms = host_ms + audio - DISPLAY_MS;
            due_ms = due_ms.clamp(arrival_ms, arrival_ms + MAX_VIDEO_DELAY_MS);
        }
        state.delay_avg_ms += (due_ms - arrival_ms - state.delay_avg_ms) * 0.1;
        let extra_audio_ms = state.update_extra(arrival_ms);
        VideoTiming {
            due: arrival + Duration::from_secs_f64((due_ms - arrival_ms).max(0.0) / 1_000.0),
            extra_audio_ms,
        }
    }

    pub fn stats(&self) -> AvSyncStats {
        let state = self.inner.lock().unwrap();
        let skew_ms = state.audio_base.and_then(|audio| {
            (!state.video.is_empty()).then(|| {
                (audio - percentile(state.video.iter().map(|sample| sample.offset_ms), 0.5)) as f32
            })
        });
        AvSyncStats {
            skew_ms,
            video_delay_ms: state.delay_avg_ms.max(0.0) as f32,
            extra_audio_ms: state.extra_ms,
        }
    }
}

impl State {
    fn new(origin: Instant) -> Self {
        Self {
            origin,
            enabled: false,
            audio: None,
            audio_base: None,
            video: VecDeque::new(),
            last_update_ms: f64::NEG_INFINITY,
            delay_avg_ms: 0.0,
            extra_ms: 0,
        }
    }

    fn local_ms(&self, instant: Instant) -> f64 {
        if instant >= self.origin {
            instant.duration_since(self.origin).as_secs_f64() * 1_000.0
        } else {
            -self.origin.duration_since(instant).as_secs_f64() * 1_000.0
        }
    }

    fn update_extra(&mut self, now_ms: f64) -> Option<u32> {
        let mut next = self.extra_ms;
        if !self.enabled {
            next = 0;
        } else if let Some(audio_base) = self.audio_base
            && now_ms - self.last_update_ms >= UPDATE_MS
            && self.video.len() >= 10
        {
            let video = percentile(self.video.iter().map(|sample| sample.offset_ms), 0.9);
            let wanted = (video - audio_base).clamp(0.0, MAX_EXTRA_MS);
            if wanted > f64::from(self.extra_ms) + RAISE_MS {
                next = (wanted + 5.0).round() as u32;
            } else if wanted < f64::from(self.extra_ms) - LOWER_MS {
                next = if wanted > 0.0 {
                    (wanted + 5.0).round() as u32
                } else {
                    0
                };
            }
        }
        if next == self.extra_ms {
            return None;
        }
        self.last_update_ms = now_ms;
        self.extra_ms = next;
        Some(next)
    }
}

fn percentile(values: impl Iterator<Item = f64>, fraction: f64) -> f64 {
    let mut values = values.collect::<Vec<_>>();
    values.sort_by(f64::total_cmp);
    let index = ((values.len() as f64 * fraction).floor() as usize).min(values.len() - 1);
    values[index]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_video_to_the_audio_clock() {
        let sync = AvSync::new();
        let origin = sync.inner.lock().unwrap().origin;
        sync.set_enabled(true);
        sync.on_audio_clock(AudioClock {
            host_us: 1_000_000.,
            local: origin + Duration::from_millis(1_120),
            applied_ms: 0,
        });
        let arrival = origin + Duration::from_millis(2_040);
        let timing = sync.video_timing(2_000_000, arrival, 4.0);
        let delay = timing.due.duration_since(arrival).as_secs_f64() * 1_000.0;
        assert!((delay - 72.0).abs() < 0.01, "{delay}");
    }

    #[test]
    fn persistently_slow_video_adds_bounded_audio_delay() {
        let sync = AvSync::new();
        let origin = sync.inner.lock().unwrap().origin;
        sync.set_enabled(true);
        sync.on_audio_clock(AudioClock {
            host_us: 0.,
            local: origin + Duration::from_millis(50),
            applied_ms: 0,
        });
        let mut changed = None;
        for index in 0..12_u64 {
            let host_ms = index * 100;
            let arrival = origin + Duration::from_millis(host_ms + 180);
            changed = sync
                .video_timing(host_ms * 1_000, arrival, 12.0)
                .extra_audio_ms
                .or(changed);
        }
        assert_eq!(changed, Some(155));
        assert_eq!(sync.stats().extra_audio_ms, 155);
    }

    #[test]
    fn disabling_sync_removes_extra_audio_delay() {
        let sync = AvSync::new();
        sync.inner.lock().unwrap().extra_ms = 90;
        assert_eq!(sync.set_enabled(false), Some(0));
        assert_eq!(sync.stats().extra_audio_ms, 0);
    }
}
