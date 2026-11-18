use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use airhand_proto::media::{self, AUDIO_CHANNELS, AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE, AudioHeader};
use cpal::{
    FromSample, I24, OutputCallbackInfo, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    U24,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::avsync::AudioClock;

const CHANNELS: usize = AUDIO_CHANNELS as usize;
const FRAME: usize = AUDIO_SAMPLE_RATE as usize / 1_000 * AUDIO_FRAME_MS as usize;
const INITIAL_TARGET_MS: f64 = 60.;
const MIN_TARGET_MS: f64 = 40.;
const MAX_TARGET_MS: f64 = 400.;
const UNDERRUN_STEP_MS: f64 = 20.;
const DECREASE_STEP_MS: f64 = 5.;
const LATE_MARGIN_MS: f64 = 30.;
const MAX_LATE_MS: f64 = 250.;
const BASE_LEAK_MS_PER_S: f64 = 10.;
const LATE_WINDOWS: usize = 30;
const CALM_MS: usize = 20_000;
const WINDOW_MS: usize = 2_000;
const SLACK_MS: usize = 25;
const SKIP_EXCESS_MS: usize = 150;
const DEADBAND_MS: f64 = 10.;
const MAX_QUEUE: usize = AUDIO_SAMPLE_RATE as usize * 2;
const MAX_CONCEAL: u32 = 3;
const COMMANDS: usize = 64;

type Report = Arc<dyn Fn(Result<(), String>) + Send + Sync>;
type Clock = Arc<dyn Fn(AudioClock) + Send + Sync>;

enum AudioCommand {
    Packet { data: Vec<u8>, arrived: Instant },
    Enabled(bool),
    ExtraDelay(u32),
    Reset,
    Retry,
    PollError,
    StreamError(String),
    Stop,
}

const DEVICE_RETRY: Duration = Duration::from_secs(2);

struct StreamErrors {
    tx: mpsc::Sender<String>,
    rx: mpsc::Receiver<String>,
}

#[derive(Clone)]
pub struct AudioSink {
    tx: mpsc::SyncSender<AudioCommand>,
    played_frames: Arc<AtomicU64>,
    target_ms: Arc<AtomicU64>,
}

impl AudioSink {
    pub fn packet(&self, packet: Vec<u8>) {
        let _ = self.tx.try_send(AudioCommand::Packet {
            data: packet,
            arrived: Instant::now(),
        });
    }

    pub fn enabled(&self, enabled: bool) {
        let _ = self.tx.send(AudioCommand::Enabled(enabled));
    }

    pub fn reset(&self) {
        self.played_frames.store(0, Ordering::Release);
        let _ = self.tx.try_send(AudioCommand::Reset);
    }

    pub fn extra_delay(&self, milliseconds: u32) {
        let _ = self.tx.try_send(AudioCommand::ExtraDelay(milliseconds));
    }

    pub fn played_frames(&self) -> u64 {
        self.played_frames.load(Ordering::Acquire)
    }

    pub fn target_ms(&self) -> u32 {
        self.target_ms.load(Ordering::Acquire) as u32
    }
}

pub struct AudioBackend {
    sink: AudioSink,
    worker: Option<thread::JoinHandle<()>>,
}

impl AudioBackend {
    pub fn new(report: Report, clock: Clock) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(COMMANDS);
        let (error_tx, error_rx) = mpsc::channel();
        let errors = StreamErrors {
            tx: error_tx,
            rx: error_rx,
        };
        let played_frames = Arc::new(AtomicU64::new(0));
        let target_ms = Arc::new(AtomicU64::new(INITIAL_TARGET_MS as u64));
        let worker_frames = played_frames.clone();
        let worker_target = target_ms.clone();
        let worker_tx = tx.clone();
        let worker = thread::Builder::new()
            .name("airhand-audio".into())
            .spawn(move || {
                audio_loop(
                    rx,
                    worker_tx,
                    errors,
                    report,
                    clock,
                    worker_frames,
                    worker_target,
                )
            })?;
        Ok(Self {
            sink: AudioSink {
                tx,
                played_frames,
                target_ms,
            },
            worker: Some(worker),
        })
    }

    pub fn sink(&self) -> AudioSink {
        self.sink.clone()
    }
}

impl Drop for AudioBackend {
    fn drop(&mut self) {
        let _ = self.sink.tx.send(AudioCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn audio_loop(
    rx: mpsc::Receiver<AudioCommand>,
    tx: mpsc::SyncSender<AudioCommand>,
    errors: StreamErrors,
    report: Report,
    clock: Clock,
    played_frames: Arc<AtomicU64>,
    target_ms: Arc<AtomicU64>,
) {
    let playout = match Playout::new() {
        Ok(playout) => Arc::new(Mutex::new(playout)),
        Err(error) => {
            report(Err(format!("Opus 解码器不可用：{error}")));
            return;
        }
    };
    let mut enabled = false;
    let mut stream: Option<Stream> = None;
    let mut retry_at: Option<Instant> = None;
    loop {
        let command = match errors.rx.try_recv() {
            Ok(error) => AudioCommand::StreamError(error),
            Err(mpsc::TryRecvError::Empty) => {
                let Some(command) = receive_command(&rx, &mut retry_at) else {
                    break;
                };
                command
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
        };
        match command {
            AudioCommand::Stop => break,
            AudioCommand::Reset => {
                let mut playout = playout.lock().unwrap();
                playout.reset();
                target_ms.store(playout.target_ms().round() as u64, Ordering::Release);
            }
            AudioCommand::ExtraDelay(milliseconds) => {
                playout.lock().unwrap().set_extra_delay(milliseconds);
            }
            AudioCommand::Enabled(on) => {
                enabled = on;
                let target = {
                    let mut playout = playout.lock().unwrap();
                    playout.reset();
                    playout.target_ms().round() as u64
                };
                target_ms.store(target, Ordering::Release);
                if !on {
                    stream = None;
                    retry_at = None;
                    report(Ok(()));
                } else if stream.is_none() {
                    retry_at = Some(Instant::now());
                }
            }
            AudioCommand::Retry if enabled && stream.is_none() => {
                match open_output(
                    playout.clone(),
                    tx.clone(),
                    errors.tx.clone(),
                    clock.clone(),
                    played_frames.clone(),
                ) {
                    Ok(output) => {
                        let target = {
                            let mut playout = playout.lock().unwrap();
                            playout.reset();
                            playout.target_ms().round() as u64
                        };
                        target_ms.store(target, Ordering::Release);
                        stream = Some(output);
                        report(Ok(()));
                    }
                    Err(error) => {
                        report(Err(format!("无法打开声音输出：{error:#}")));
                        retry_at = Some(Instant::now() + DEVICE_RETRY);
                    }
                }
            }
            AudioCommand::Retry => {}
            AudioCommand::PollError => {}
            AudioCommand::StreamError(error) if enabled && stream.is_some() => {
                stream = None;
                report(Err(format!("声音输出中断：{error}")));
                retry_at = Some(Instant::now() + DEVICE_RETRY);
            }
            AudioCommand::StreamError(_) => {}
            AudioCommand::Packet { data, arrived } if enabled => {
                let target = {
                    let mut playout = playout.lock().unwrap();
                    playout.push_at(&data, arrived);
                    playout.target_ms().round() as u64
                };
                target_ms.store(target, Ordering::Release);
            }
            AudioCommand::Packet { .. } => {}
        }
    }
}

fn receive_command(
    rx: &mpsc::Receiver<AudioCommand>,
    retry_at: &mut Option<Instant>,
) -> Option<AudioCommand> {
    let now = Instant::now();
    if retry_at.is_some_and(|at| at <= now) {
        *retry_at = None;
        return Some(AudioCommand::Retry);
    }
    if let Some(at) = *retry_at {
        return match rx.recv_timeout(at.saturating_duration_since(now)) {
            Ok(command) => Some(command),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                *retry_at = None;
                Some(AudioCommand::Retry)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
    }
    rx.recv().ok()
}

fn open_output(
    playout: Arc<Mutex<Playout>>,
    commands: mpsc::SyncSender<AudioCommand>,
    errors: mpsc::Sender<String>,
    clock: Clock,
    played_frames: Arc<AtomicU64>,
) -> anyhow::Result<Stream> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| anyhow::anyhow!("没有默认输出设备"))?;
    let supported = device.default_output_config()?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let stream = match sample_format {
        SampleFormat::I8 => build_stream::<i8>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::I16 => build_stream::<i16>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::I24 => build_stream::<I24>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::I32 => build_stream::<i32>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::I64 => build_stream::<i64>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::U8 => build_stream::<u8>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::U16 => build_stream::<u16>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::U24 => build_stream::<U24>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::U32 => build_stream::<u32>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::U64 => build_stream::<u64>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::F32 => build_stream::<f32>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        SampleFormat::F64 => build_stream::<f64>(
            &device,
            &config,
            playout,
            commands,
            errors,
            clock,
            played_frames,
        )?,
        other => anyhow::bail!("暂不支持输出采样格式 {other}"),
    };
    stream.play()?;
    Ok(stream)
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    playout: Arc<Mutex<Playout>>,
    commands: mpsc::SyncSender<AudioCommand>,
    errors: mpsc::Sender<String>,
    clock: Clock,
    played_frames: Arc<AtomicU64>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let channels = usize::from(config.channels);
    let rate = config.sample_rate;
    let mut renderer = Renderer::new(playout, rate, clock, played_frames);
    device.build_output_stream(
        *config,
        move |data: &mut [T], info| renderer.fill(data, channels, info),
        move |error| {
            // The diagnostic uses an unbounded control channel. The bounded media
            // queue is only a wake-up; when it is full the worker is already active.
            let _ = errors.send(error.to_string());
            let _ = commands.try_send(AudioCommand::PollError);
        },
        None,
    )
}

struct Renderer {
    playout: Arc<Mutex<Playout>>,
    step: f64,
    pos: f64,
    previous: TimedFrame,
    current: TimedFrame,
    clock: Clock,
    frames_since_clock: u32,
    output_rate: u32,
    played_frames: Arc<AtomicU64>,
}

impl Renderer {
    fn new(
        playout: Arc<Mutex<Playout>>,
        output_rate: u32,
        clock: Clock,
        played_frames: Arc<AtomicU64>,
    ) -> Self {
        Self {
            playout,
            step: AUDIO_SAMPLE_RATE as f64 / f64::from(output_rate),
            pos: 1.0,
            previous: TimedFrame::silence(),
            current: TimedFrame::silence(),
            clock,
            frames_since_clock: output_rate,
            output_rate,
            played_frames,
        }
    }

    fn fill<T: Sample + FromSample<f32>>(
        &mut self,
        output: &mut [T],
        channels: usize,
        info: &OutputCallbackInfo,
    ) {
        let Ok(mut playout) = self.playout.try_lock() else {
            output.fill(T::EQUILIBRIUM);
            return;
        };
        let timestamp = info.timestamp();
        let playback_delay = timestamp.playback.duration_since(timestamp.callback);
        let playback = Instant::now() + playback_delay;
        let applied_ms = playout.extra_ms;
        let adaptive_step = self.step * playout.playback_rate();
        let mut reported = false;
        for (index, frame) in output.chunks_mut(channels).enumerate() {
            while self.pos >= 1.0 {
                self.previous = self.current;
                self.current = playout.next_stereo();
                self.pos -= 1.0;
            }
            let at = self.pos as f32;
            let left = self.previous.samples[0]
                + (self.current.samples[0] - self.previous.samples[0]) * at;
            let right = self.previous.samples[1]
                + (self.current.samples[1] - self.previous.samples[1]) * at;
            if !reported
                && self.frames_since_clock >= self.output_rate / 10
                && let (Some(previous), Some(current)) =
                    (self.previous.host_us, self.current.host_us)
            {
                let host_us = previous + (current - previous) * f64::from(at);
                (self.clock)(AudioClock {
                    host_us,
                    local: playback
                        + Duration::from_secs_f64(index as f64 / f64::from(self.output_rate)),
                    applied_ms,
                });
                self.frames_since_clock = 0;
                reported = true;
            }
            self.pos += adaptive_step;
            if channels == 1 {
                frame[0] = T::from_sample((left + right) * 0.5);
            } else {
                frame[0] = T::from_sample(left);
                frame[1] = T::from_sample(right);
                for sample in &mut frame[2..] {
                    *sample = T::EQUILIBRIUM;
                }
            }
        }
        self.frames_since_clock = self
            .frames_since_clock
            .saturating_add((output.len() / channels) as u32);
        self.played_frames
            .fetch_add((output.len() / channels) as u64, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
struct TimedFrame {
    samples: [f32; 2],
    host_us: Option<f64>,
}

impl TimedFrame {
    const fn silence() -> Self {
        Self {
            samples: [0.; 2],
            host_us: None,
        }
    }
}

struct Playout {
    decoder: opus::Decoder,
    queue: VecDeque<TimedFrame>,
    last: Option<u32>,
    buffering: bool,
    starved: bool,
    pcm: Vec<f32>,
    extra_ms: u32,
    target_frames: usize,
    calm_frames: usize,
    window_left: usize,
    window_low: usize,
    late_origin: Instant,
    late_base_ms: Option<f64>,
    late_at_ms: f64,
    late_now_ms: f64,
    late_windows: [f64; LATE_WINDOWS],
    late_index: usize,
    underruns: u64,
    skips: u64,
}

impl Playout {
    fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: opus::Decoder::new(AUDIO_SAMPLE_RATE, opus::Channels::Stereo)?,
            queue: VecDeque::with_capacity(MAX_QUEUE + FRAME),
            last: None,
            buffering: true,
            starved: false,
            pcm: vec![0.0; AUDIO_SAMPLE_RATE as usize / 1_000 * 120 * CHANNELS],
            extra_ms: 0,
            target_frames: frames_for_ms(INITIAL_TARGET_MS),
            calm_frames: 0,
            window_left: frames_for_ms(WINDOW_MS as f64),
            window_low: usize::MAX,
            late_origin: Instant::now(),
            late_base_ms: None,
            late_at_ms: 0.,
            late_now_ms: 0.,
            late_windows: [0.; LATE_WINDOWS],
            late_index: 0,
            underruns: 0,
            skips: 0,
        })
    }

    fn reset(&mut self) {
        self.reset_stream();
        self.target_frames = frames_for_ms(INITIAL_TARGET_MS);
        self.calm_frames = 0;
        self.window_left = frames_for_ms(WINDOW_MS as f64);
        self.window_low = usize::MAX;
        self.late_origin = Instant::now();
        self.late_base_ms = None;
        self.late_at_ms = 0.;
        self.late_now_ms = 0.;
        self.late_windows.fill(0.);
        self.late_index = 0;
        self.underruns = 0;
        self.skips = 0;
    }

    fn reset_stream(&mut self) {
        self.queue.clear();
        self.last = None;
        self.buffering = true;
        self.starved = false;
        let _ = self.decoder.reset_state();
    }

    fn set_extra_delay(&mut self, milliseconds: u32) {
        let milliseconds = milliseconds.min(300);
        let old_frames = self.extra_frames();
        self.extra_ms = milliseconds;
        let new_frames = self.extra_frames();
        if new_frames > old_frames {
            self.buffering = true;
        } else if old_frames > new_frames {
            let drop = (old_frames - new_frames).min(self.queue.len());
            self.queue.drain(..drop);
        }
    }

    fn extra_frames(&self) -> usize {
        self.extra_ms as usize * AUDIO_SAMPLE_RATE as usize / 1_000
    }

    fn target(&self) -> usize {
        self.target_frames + self.extra_frames()
    }

    fn target_ms(&self) -> f64 {
        self.target_frames as f64 * 1_000. / f64::from(AUDIO_SAMPLE_RATE)
    }

    #[cfg(test)]
    fn push(&mut self, packet: &[u8]) {
        self.push_at(packet, Instant::now());
    }

    fn push_at(&mut self, packet: &[u8], arrived: Instant) {
        let (Some(header), Some(opus)) = (AudioHeader::decode(packet), media::payload(packet))
        else {
            return;
        };
        if header.start {
            self.reset_stream();
        } else {
            if self.starved {
                self.starved = false;
                self.target_frames = (self.target_frames + frames_for_ms(UNDERRUN_STEP_MS))
                    .min(frames_for_ms(MAX_TARGET_MS));
                self.underruns = self.underruns.saturating_add(1);
                self.calm_frames = 0;
            }
        }
        self.measure_lateness(arrived, header.capture_us);
        if !header.start
            && let Some(last) = self.last
        {
            let lost = header.seq.wrapping_sub(last).wrapping_sub(1);
            if (1..=MAX_CONCEAL).contains(&lost) {
                for missing in (1..=lost).rev() {
                    self.decode(
                        &[],
                        header
                            .capture_us
                            .saturating_sub(u64::from(missing) * u64::from(AUDIO_FRAME_MS) * 1_000),
                    );
                }
            }
        }
        self.decode(opus, header.capture_us);
        self.last = Some(header.seq);
        if self.queue.len() > MAX_QUEUE {
            let extra = self.queue.len() - self.target().min(MAX_QUEUE);
            self.queue.drain(..extra);
        }
    }

    fn measure_lateness(&mut self, arrived: Instant, capture_us: u64) {
        let now_ms = arrived
            .saturating_duration_since(self.late_origin)
            .as_secs_f64()
            * 1_000.;
        let delay_ms = now_ms - capture_us as f64 / 1_000.;
        if self.late_base_ms.is_some() {
            self.late_base_ms = self.late_base_ms.map(|base| {
                base + (now_ms - self.late_at_ms).max(0.) * BASE_LEAK_MS_PER_S / 1_000.
            });
        }
        self.late_at_ms = now_ms;
        if self.late_base_ms.is_none_or(|base| delay_ms < base) {
            self.late_base_ms = Some(delay_ms);
            return;
        }
        let late_ms = delay_ms - self.late_base_ms.unwrap_or(delay_ms);
        if late_ms > MAX_LATE_MS {
            self.late_base_ms = Some(delay_ms);
            return;
        }
        self.late_now_ms = self.late_now_ms.max(late_ms);
        let wanted = frames_for_ms((late_ms + LATE_MARGIN_MS).min(MAX_TARGET_MS));
        if wanted > self.target_frames {
            self.target_frames = wanted;
            if self.queue.len() < self.target() {
                self.buffering = true;
            }
        }
    }

    fn decode(&mut self, data: &[u8], capture_us: u64) {
        let output = if data.is_empty() {
            &mut self.pcm[..FRAME * CHANNELS]
        } else {
            &mut self.pcm
        };
        if let Ok(samples_per_channel) = self.decoder.decode_float(data, output, false) {
            self.queue.extend(
                self.pcm[..samples_per_channel * CHANNELS]
                    .as_chunks::<CHANNELS>()
                    .0
                    .iter()
                    .enumerate()
                    .map(|(index, samples)| TimedFrame {
                        samples: *samples,
                        host_us: Some(
                            capture_us as f64
                                + index as f64 * 1_000_000.0 / f64::from(AUDIO_SAMPLE_RATE),
                        ),
                    }),
            );
        }
    }

    fn next_stereo(&mut self) -> TimedFrame {
        if self.buffering {
            if self.queue.len() < self.target() {
                return TimedFrame::silence();
            }
            self.buffering = false;
        }
        if self.queue.len() > self.target() + frames_for_ms(SKIP_EXCESS_MS as f64) {
            let drop = self.queue.len() - self.target();
            self.queue.drain(..drop);
            self.skips = self.skips.saturating_add(1);
        }
        self.window_low = self.window_low.min(self.queue.len());
        if let Some(frame) = self.queue.pop_front() {
            self.calm_frames = self.calm_frames.saturating_add(1);
            self.adapt_after_frame();
            frame
        } else {
            self.buffering = true;
            self.starved = true;
            self.window_low = 0;
            self.adapt_after_frame();
            TimedFrame::silence()
        }
    }

    fn playback_rate(&self) -> f64 {
        let error_ms = (self.queue.len() as f64 - self.target() as f64) * 1_000.
            / f64::from(AUDIO_SAMPLE_RATE);
        if error_ms > DEADBAND_MS {
            1. + ((error_ms - DEADBAND_MS) / 2_000.).min(0.02)
        } else if error_ms < -DEADBAND_MS {
            1. - ((-error_ms - DEADBAND_MS) / 2_000.).min(0.01)
        } else {
            1.
        }
    }

    fn adapt_after_frame(&mut self) {
        self.window_left = self.window_left.saturating_sub(1);
        if self.window_left != 0 {
            return;
        }
        self.window_left = frames_for_ms(WINDOW_MS as f64);
        self.finish_adaptation_window();
    }

    fn finish_adaptation_window(&mut self) {
        let recent_late = self
            .late_windows
            .iter()
            .copied()
            .fold(self.late_now_ms, f64::max);
        let floor =
            frames_for_ms(MIN_TARGET_MS.max((recent_late + LATE_MARGIN_MS).min(MAX_TARGET_MS)));
        self.late_windows[self.late_index] = self.late_now_ms;
        self.late_index = (self.late_index + 1) % LATE_WINDOWS;
        self.late_now_ms = 0.;
        let low = std::mem::replace(&mut self.window_low, usize::MAX);
        if !self.buffering
            && self.calm_frames >= frames_for_ms(CALM_MS as f64)
            && low > frames_for_ms(SLACK_MS as f64) + self.extra_frames()
            && self.target_frames > floor
        {
            self.target_frames = self
                .target_frames
                .saturating_sub(frames_for_ms(DECREASE_STEP_MS))
                .max(floor);
        }
    }
}

fn frames_for_ms(milliseconds: f64) -> usize {
    (milliseconds * f64::from(AUDIO_SAMPLE_RATE) / 1_000.).round() as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_pcm_roundtrip<T>()
    where
        T: Sample + FromSample<f32> + Copy,
        f32: FromSample<T>,
    {
        let silence = f32::from_sample(T::from_sample(0.0));
        let positive = f32::from_sample(T::from_sample(0.5));
        let negative = f32::from_sample(T::from_sample(-0.5));
        assert!(silence.abs() < 0.000_001);
        assert!(positive > 0.49);
        assert!(negative < -0.49);
    }

    #[test]
    fn every_supported_pcm_format_preserves_silence_and_polarity() {
        assert_pcm_roundtrip::<i8>();
        assert_pcm_roundtrip::<i16>();
        assert_pcm_roundtrip::<I24>();
        assert_pcm_roundtrip::<i32>();
        assert_pcm_roundtrip::<i64>();
        assert_pcm_roundtrip::<u8>();
        assert_pcm_roundtrip::<u16>();
        assert_pcm_roundtrip::<U24>();
        assert_pcm_roundtrip::<u32>();
        assert_pcm_roundtrip::<u64>();
        assert_pcm_roundtrip::<f32>();
        assert_pcm_roundtrip::<f64>();
    }

    #[test]
    fn due_device_retry_preempts_queued_media_commands() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(AudioCommand::Stop).unwrap();
        let mut retry_at = Some(Instant::now());
        assert!(matches!(
            receive_command(&rx, &mut retry_at),
            Some(AudioCommand::Retry)
        ));
        assert!(matches!(
            receive_command(&rx, &mut retry_at),
            Some(AudioCommand::Stop)
        ));
    }

    #[test]
    fn empty_playout_buffers_silence() {
        let mut playout = Playout::new().unwrap();
        assert_eq!(playout.next_stereo().samples, [0.0; 2]);
    }

    #[test]
    fn output_resampler_step_matches_device_rate() {
        let playout = Arc::new(Mutex::new(Playout::new().unwrap()));
        let frames = Arc::new(AtomicU64::new(0));
        let mut renderer = Renderer::new(playout, 44_100, Arc::new(|_| {}), frames.clone());
        assert!((renderer.step - 48_000.0 / 44_100.0).abs() < f64::EPSILON);
        let mut output = vec![0.0_f32; 256 * 2];
        renderer.fill(
            &mut output,
            2,
            &OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
                callback: cpal::StreamInstant::ZERO,
                playback: cpal::StreamInstant::ZERO,
            }),
        );
        assert_eq!(frames.load(Ordering::Acquire), 256);
    }

    #[test]
    fn opus_packets_decode_into_stereo_playout() {
        let mut encoder = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .unwrap();
        let mut playout = Playout::new().unwrap();
        let mut encoded = vec![0_u8; 4_000];
        let mut phase = 0.0_f32;
        for seq in 1..=4 {
            let mut pcm = vec![0.0_f32; FRAME * CHANNELS];
            for sample in pcm.as_chunks_mut::<2>().0 {
                let value = phase.sin() * 0.25;
                phase += 440.0 * std::f32::consts::TAU / AUDIO_SAMPLE_RATE as f32;
                sample.copy_from_slice(&[value, value]);
            }
            let len = encoder.encode_float(&pcm, &mut encoded).unwrap();
            let header = AudioHeader {
                seq,
                start: seq == 1,
                capture_us: u64::from(seq) * 20_000,
            };
            let packet = media::frame(&header.encode(), &[&encoded[..len]]);
            playout.push(&packet[4..]);
        }
        assert!(playout.queue.len() >= frames_for_ms(INITIAL_TARGET_MS));
        assert!((0..FRAME).any(|_| playout.next_stereo().samples[0].abs() > 0.001));
    }

    #[test]
    fn decoded_frames_retain_the_remote_capture_clock() {
        let mut encoder = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Stereo,
            opus::Application::Audio,
        )
        .unwrap();
        let pcm = vec![0.1_f32; FRAME * CHANNELS];
        let mut encoded = vec![0_u8; 4_000];
        let len = encoder.encode_float(&pcm, &mut encoded).unwrap();
        let header = AudioHeader {
            seq: 1,
            start: true,
            capture_us: 7_000_000,
        };
        let packet = media::frame(&header.encode(), &[&encoded[..len]]);
        let mut playout = Playout::new().unwrap();
        playout.push(&packet[4..]);
        let first = *playout.queue.front().unwrap();
        assert_eq!(first.host_us, Some(7_000_000.));
    }

    #[test]
    fn extra_delay_changes_the_playout_target_and_is_bounded() {
        let mut playout = Playout::new().unwrap();
        playout.set_extra_delay(120);
        assert_eq!(playout.extra_ms, 120);
        assert_eq!(playout.target(), frames_for_ms(INITIAL_TARGET_MS) + 5_760);
        playout.set_extra_delay(10_000);
        assert_eq!(playout.extra_ms, 300);
    }

    #[test]
    fn late_packets_raise_the_target_before_an_underrun() {
        let mut playout = Playout::new().unwrap();
        let origin = playout.late_origin;
        playout.measure_lateness(origin + Duration::from_millis(5), 7_000_000);
        playout.measure_lateness(origin + Duration::from_millis(125), 7_020_000);

        let target_ms = playout.target_frames as f64 * 1_000. / f64::from(AUDIO_SAMPLE_RATE);
        assert!(
            (120. ..=140.).contains(&target_ms),
            "100 ms of batch lateness should produce a modest safety margin, got {target_ms} ms"
        );
        assert_eq!(playout.underruns, 0, "adaptation happens before starvation");
    }

    #[test]
    fn recent_lateness_remains_the_recovery_floor_for_about_a_minute() {
        let mut playout = Playout::new().unwrap();
        let origin = playout.late_origin;
        playout.measure_lateness(origin + Duration::from_millis(5), 7_000_000);
        playout.measure_lateness(origin + Duration::from_millis(125), 7_020_000);
        let learned = playout.target_frames;
        playout.target_frames = frames_for_ms(130.);
        playout.buffering = false;
        playout.calm_frames = frames_for_ms(CALM_MS as f64);

        for _ in 0..=LATE_WINDOWS {
            playout.window_low = frames_for_ms(300.);
            playout.finish_adaptation_window();
        }
        assert!(
            playout.target_frames >= learned,
            "the remembered late packet must remain the decrease floor"
        );

        playout.window_low = frames_for_ms(300.);
        playout.finish_adaptation_window();
        assert!(
            playout.target_frames < learned,
            "the floor may fall after all thirty two-second windows expire"
        );
    }

    #[test]
    fn a_long_disconnect_rebases_lateness_instead_of_creating_huge_delay() {
        let mut playout = Playout::new().unwrap();
        let origin = playout.late_origin;
        playout.measure_lateness(origin + Duration::from_millis(5), 7_000_000);
        playout.measure_lateness(origin + Duration::from_millis(1_025), 7_020_000);
        playout.measure_lateness(origin + Duration::from_millis(1_045), 7_040_000);

        assert_eq!(playout.target_frames, frames_for_ms(INITIAL_TARGET_MS));
        assert_eq!(playout.late_now_ms, 0.);
    }

    #[test]
    fn slow_clock_drift_is_absorbed_by_the_lateness_baseline() {
        for capture_step_us in [19_900_u64, 20_100] {
            let mut playout = Playout::new().unwrap();
            let origin = playout.late_origin;
            for packet in 0..3_000_u64 {
                playout.measure_lateness(
                    origin + Duration::from_millis(packet * 20 + 5),
                    7_000_000 + packet * capture_step_us,
                );
            }
            assert_eq!(
                playout.target_frames,
                frames_for_ms(INITIAL_TARGET_MS),
                "capture step {capture_step_us} µs should not look like network jitter"
            );
        }
    }
}
