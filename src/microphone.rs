use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use airhand_proto::media::{self, AUDIO_FRAME_MS, AUDIO_SAMPLE_RATE, AudioHeader};
use cpal::{
    FromSample, I24, Sample, SampleFormat, SizedSample, Stream, StreamConfig, U24,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

const FRAME: usize = AUDIO_SAMPLE_RATE as usize / 1_000 * AUDIO_FRAME_MS as usize;
const BITRATE: i32 = 32_000;
const COMMANDS: usize = 8;

type Output = Arc<dyn Fn(Vec<u8>) + Send + Sync>;
type Report = Arc<dyn Fn(Result<(), String>) + Send + Sync>;

enum MicrophoneCommand {
    Enabled(bool),
    Retry,
    PollError,
    StreamError(String),
    Stop,
}

const DEVICE_RETRY: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct MicrophoneSink {
    tx: mpsc::SyncSender<MicrophoneCommand>,
}

impl MicrophoneSink {
    pub fn enabled(&self, enabled: bool) {
        let _ = self.tx.send(MicrophoneCommand::Enabled(enabled));
    }
}

pub struct MicrophoneBackend {
    sink: MicrophoneSink,
    worker: Option<thread::JoinHandle<()>>,
}

impl MicrophoneBackend {
    pub fn new(output: Output, report: Report) -> anyhow::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(COMMANDS);
        let (error_tx, error_rx) = mpsc::channel();
        let worker_tx = tx.clone();
        let worker = thread::Builder::new()
            .name("airhand-microphone".into())
            .spawn(move || microphone_loop(rx, worker_tx, error_rx, error_tx, output, report))?;
        Ok(Self {
            sink: MicrophoneSink { tx },
            worker: Some(worker),
        })
    }

    pub fn sink(&self) -> MicrophoneSink {
        self.sink.clone()
    }
}

impl Drop for MicrophoneBackend {
    fn drop(&mut self) {
        let _ = self.sink.tx.send(MicrophoneCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn microphone_loop(
    rx: mpsc::Receiver<MicrophoneCommand>,
    tx: mpsc::SyncSender<MicrophoneCommand>,
    error_rx: mpsc::Receiver<String>,
    error_tx: mpsc::Sender<String>,
    output: Output,
    report: Report,
) {
    let mut enabled = false;
    let mut stream: Option<Stream> = None;
    let mut retry_at: Option<Instant> = None;
    loop {
        let command = match error_rx.try_recv() {
            Ok(error) => MicrophoneCommand::StreamError(error),
            Err(mpsc::TryRecvError::Empty) => {
                let Some(command) = receive_command(&rx, &mut retry_at) else {
                    break;
                };
                command
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
        };
        match command {
            MicrophoneCommand::Stop => break,
            MicrophoneCommand::Enabled(false) => {
                enabled = false;
                stream = None;
                retry_at = None;
            }
            MicrophoneCommand::Enabled(true) => {
                enabled = true;
                if stream.is_none() {
                    retry_at = Some(Instant::now());
                }
            }
            MicrophoneCommand::Retry if enabled && stream.is_none() => {
                match open_input(output.clone(), tx.clone(), error_tx.clone()) {
                    Ok(input) => {
                        stream = Some(input);
                        report(Ok(()));
                    }
                    Err(error) => {
                        report(Err(format!("无法打开麦克风：{error:#}")));
                        retry_at = Some(Instant::now() + DEVICE_RETRY);
                    }
                }
            }
            MicrophoneCommand::Retry => {}
            MicrophoneCommand::PollError => {}
            MicrophoneCommand::StreamError(error) if enabled && stream.is_some() => {
                stream = None;
                report(Err(format!("麦克风采集中断：{error}")));
                retry_at = Some(Instant::now() + DEVICE_RETRY);
            }
            MicrophoneCommand::StreamError(_) => {}
        }
    }
}

fn receive_command(
    rx: &mpsc::Receiver<MicrophoneCommand>,
    retry_at: &mut Option<Instant>,
) -> Option<MicrophoneCommand> {
    let now = Instant::now();
    if retry_at.is_some_and(|at| at <= now) {
        *retry_at = None;
        return Some(MicrophoneCommand::Retry);
    }
    if let Some(at) = *retry_at {
        return match rx.recv_timeout(at.saturating_duration_since(now)) {
            Ok(command) => Some(command),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                *retry_at = None;
                Some(MicrophoneCommand::Retry)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => None,
        };
    }
    rx.recv().ok()
}

fn open_input(
    output: Output,
    commands: mpsc::SyncSender<MicrophoneCommand>,
    errors: mpsc::Sender<String>,
) -> anyhow::Result<Stream> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow::anyhow!("没有默认输入设备"))?;
    let supported = device.default_input_config()?;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();
    let stream = match sample_format {
        SampleFormat::I8 => build_stream::<i8>(&device, &config, output, commands, errors)?,
        SampleFormat::I16 => build_stream::<i16>(&device, &config, output, commands, errors)?,
        SampleFormat::I24 => build_stream::<I24>(&device, &config, output, commands, errors)?,
        SampleFormat::I32 => build_stream::<i32>(&device, &config, output, commands, errors)?,
        SampleFormat::I64 => build_stream::<i64>(&device, &config, output, commands, errors)?,
        SampleFormat::U8 => build_stream::<u8>(&device, &config, output, commands, errors)?,
        SampleFormat::U16 => build_stream::<u16>(&device, &config, output, commands, errors)?,
        SampleFormat::U24 => build_stream::<U24>(&device, &config, output, commands, errors)?,
        SampleFormat::U32 => build_stream::<u32>(&device, &config, output, commands, errors)?,
        SampleFormat::U64 => build_stream::<u64>(&device, &config, output, commands, errors)?,
        SampleFormat::F32 => build_stream::<f32>(&device, &config, output, commands, errors)?,
        SampleFormat::F64 => build_stream::<f64>(&device, &config, output, commands, errors)?,
        other => anyhow::bail!("暂不支持麦克风采样格式 {other}"),
    };
    stream.play()?;
    Ok(stream)
}

fn build_stream<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    output: Output,
    commands: mpsc::SyncSender<MicrophoneCommand>,
    errors: mpsc::Sender<String>,
) -> anyhow::Result<Stream>
where
    T: SizedSample + Copy,
    f32: FromSample<T>,
{
    let channels = usize::from(config.channels);
    anyhow::ensure!(channels > 0, "输入设备报告了零声道");
    let mut encoder = MicrophoneEncoder::new(config.sample_rate)?;
    let stream = device.build_input_stream(
        *config,
        move |data: &[T], _| {
            encoder.push(data, channels, |packet| output(packet));
        },
        move |error| {
            let _ = errors.send(error.to_string());
            let _ = commands.try_send(MicrophoneCommand::PollError);
        },
        None,
    )?;
    Ok(stream)
}

struct MicrophoneEncoder {
    encoder: opus::Encoder,
    resampler: MonoResampler,
    pcm: Vec<f32>,
    encoded: Vec<u8>,
    seq: u32,
    first: bool,
    base_us: u64,
    frames: u64,
}

impl MicrophoneEncoder {
    fn new(input_rate: u32) -> anyhow::Result<Self> {
        let mut encoder = opus::Encoder::new(
            AUDIO_SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )?;
        encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
        let base_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_micros() as u64);
        Ok(Self {
            encoder,
            resampler: MonoResampler::new(input_rate),
            pcm: Vec::with_capacity(FRAME * 2),
            encoded: vec![0; media::MAX_OPUS_PACKET.min(1_500)],
            seq: 0,
            first: true,
            base_us,
            frames: 0,
        })
    }

    fn push<T>(&mut self, input: &[T], channels: usize, mut output: impl FnMut(Vec<u8>))
    where
        T: Copy,
        f32: FromSample<T>,
    {
        for frame in input.chunks_exact(channels) {
            let mono = frame.iter().copied().map(f32::from_sample).sum::<f32>() / channels as f32;
            self.resampler.push(mono, &mut self.pcm);
            while self.pcm.len() >= FRAME {
                let len = match self
                    .encoder
                    .encode_float(&self.pcm[..FRAME], &mut self.encoded)
                {
                    Ok(len) => len,
                    Err(_) => {
                        self.pcm.drain(..FRAME);
                        continue;
                    }
                };
                self.seq = self.seq.wrapping_add(1);
                let header = AudioHeader {
                    seq: self.seq,
                    start: self.first,
                    capture_us: self.base_us
                        + self.frames.saturating_mul(1_000_000) / u64::from(AUDIO_SAMPLE_RATE),
                };
                let mut packet = Vec::with_capacity(media::HEADER_LEN + len);
                packet.extend_from_slice(&header.encode());
                packet.extend_from_slice(&self.encoded[..len]);
                output(packet);
                self.first = false;
                self.frames = self.frames.saturating_add(FRAME as u64);
                self.pcm.drain(..FRAME);
            }
        }
    }
}

struct MonoResampler {
    step: f64,
    source_at: f64,
    output_at: f64,
    previous: Option<f32>,
}

impl MonoResampler {
    fn new(input_rate: u32) -> Self {
        Self {
            step: f64::from(input_rate) / f64::from(AUDIO_SAMPLE_RATE),
            source_at: 0.0,
            output_at: 0.0,
            previous: None,
        }
    }

    fn push(&mut self, sample: f32, output: &mut Vec<f32>) {
        let Some(previous) = self.previous.replace(sample) else {
            output.push(sample);
            self.output_at += self.step;
            return;
        };
        let start = self.source_at;
        self.source_at += 1.0;
        while self.output_at <= self.source_at {
            let fraction = (self.output_at - start).clamp(0.0, 1.0) as f32;
            output.push(previous + (sample - previous) * fraction);
            self.output_at += self.step;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_device_retry_preempts_queued_control_commands() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(MicrophoneCommand::Stop).unwrap();
        let mut retry_at = Some(Instant::now());
        assert!(matches!(
            receive_command(&rx, &mut retry_at),
            Some(MicrophoneCommand::Retry)
        ));
        assert!(matches!(
            receive_command(&rx, &mut retry_at),
            Some(MicrophoneCommand::Stop)
        ));
    }

    #[test]
    fn resampler_produces_the_expected_rate() {
        let mut resampler = MonoResampler::new(44_100);
        let mut output = Vec::new();
        for sample in 0..44_100 {
            resampler.push(sample as f32, &mut output);
        }
        assert!(
            (47_998..=48_002).contains(&output.len()),
            "{}",
            output.len()
        );
    }

    #[test]
    fn microphone_encoder_emits_valid_twenty_millisecond_packets() {
        let mut encoder = MicrophoneEncoder::new(AUDIO_SAMPLE_RATE).unwrap();
        let input = vec![0.1_f32; FRAME * 2];
        let mut packets = Vec::new();
        encoder.push(&input, 1, |packet| packets.push(packet));
        assert_eq!(packets.len(), 2);
        let first = AudioHeader::decode(&packets[0]).unwrap();
        let second = AudioHeader::decode(&packets[1]).unwrap();
        assert!(first.start);
        assert!(!second.start);
        assert_eq!(second.seq, first.seq.wrapping_add(1));
        assert_eq!(second.capture_us - first.capture_us, 20_000);
        assert!(!media::payload(&packets[0]).unwrap().is_empty());
    }
}
