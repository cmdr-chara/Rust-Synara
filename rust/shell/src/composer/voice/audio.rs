//! Capture on the default input. Keep audio in memory and release the device
//! before starting the first transcription request.
use super::Event;
use base64::Engine;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, Sample, SampleFormat, SizedSample,
};
use serde_json::{json, Value};
use std::{
    io::Cursor,
    sync::{
        mpsc::{Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    time::Duration,
};

const RATE: u32 = 24_000;
pub(super) const CLIP: usize = 120 * RATE as usize;

struct Recorder {
    channels: usize,
    rate: u32,
    phase: u32,
    sum: f32,
    samples: Vec<i16>,
    level: f32,
    has_signal: bool,
}

impl Recorder {
    fn new(config: &cpal::StreamConfig) -> Self {
        Self {
            channels: config.channels as usize,
            rate: config.sample_rate.0,
            phase: 0,
            sum: 0.,
            samples: Vec::with_capacity(RATE as usize * 10),
            level: 0.,
            has_signal: false,
        }
    }

    // Average the input over each output sample interval, preserving fractional
    // frames across callbacks (notably for 44.1 kHz devices).
    fn capture<T: Sample>(&mut self, input: &[T])
    where
        f32: FromSample<T>,
    {
        let frames = input.chunks_exact(self.channels);
        let count = frames.len();
        let mut energy = 0.;
        for frame in frames {
            let mono =
                frame.iter().map(|x| x.to_sample::<f32>()).sum::<f32>() / self.channels as f32;
            // Some devices emit digital silence while they warm up.
            if !self.has_signal && mono == 0. {
                continue;
            }
            self.has_signal = true;
            energy += mono * mono;
            let mut left = RATE;
            while left > 0 {
                let weight = left.min(self.rate - self.phase);
                self.sum += mono * weight as f32;
                self.phase += weight;
                left -= weight;
                if self.phase == self.rate {
                    let value = (self.sum / self.rate as f32).clamp(-1., 1.);
                    self.samples.push((value * i16::MAX as f32).round() as i16);
                    self.phase = 0;
                    self.sum = 0.;
                }
            }
        }
        if count > 0 {
            let rms = (energy / count as f32).sqrt();
            self.level = self.level.max((rms * 3.2).min(1.));
        }
    }
}

fn open<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    recorder: Arc<Mutex<Recorder>>,
    events: Sender<Event>,
) -> Result<cpal::Stream, String>
where
    f32: FromSample<T>,
{
    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                if let Ok(mut recorder) = recorder.lock() {
                    recorder.capture(data);
                }
            },
            move |_| {
                let _ = events.send(Event::Done(
                    Err("The microphone stopped responding.".into()),
                ));
            },
            None,
        )
        .map_err(|_| {
            "Could not open the microphone. Check microphone access in System Settings.".into()
        })
}

pub(super) fn record(control: &Receiver<()>, events: &Sender<Event>) -> Result<Vec<i16>, String> {
    let device = cpal::default_host()
        .default_input_device()
        .ok_or("No microphone was found. Connect one and try again.")?;
    let default = device
        .default_input_config()
        .map_err(|_| "Microphone input is unavailable.")?;
    let config = default.config();
    if config.channels == 0 || config.sample_rate.0 == 0 {
        return Err("Invalid microphone configuration.".into());
    }
    let recorder = Arc::new(Mutex::new(Recorder::new(&config)));
    let stream = match default.sample_format() {
        SampleFormat::F32 => open::<f32>(&device, &config, recorder.clone(), events.clone()),
        SampleFormat::I16 => open::<i16>(&device, &config, recorder.clone(), events.clone()),
        SampleFormat::I32 => open::<i32>(&device, &config, recorder.clone(), events.clone()),
        SampleFormat::U16 => open::<u16>(&device, &config, recorder.clone(), events.clone()),
        _ => Err("Unsupported microphone sample format.".into()),
    }?;
    if control.try_recv() != Err(std::sync::mpsc::TryRecvError::Empty) {
        return Err("Cancelled".into());
    }
    stream
        .play()
        .map_err(|_| "The microphone could not start.")?;
    events.send(Event::Started).map_err(|_| "Cancelled")?;
    loop {
        match control.recv_timeout(Duration::from_millis(45)) {
            Ok(()) => break,
            Err(RecvTimeoutError::Disconnected) => return Err("Cancelled".into()),
            Err(RecvTimeoutError::Timeout) => {
                let mut input = recorder.lock().map_err(|_| "Microphone capture failed.")?;
                if input.has_signal {
                    let level = std::mem::take(&mut input.level);
                    events.send(Event::Level(level)).map_err(|_| "Cancelled")?;
                }
            }
        }
    }
    drop(stream);
    let mut input = recorder.lock().map_err(|_| "Microphone capture failed.")?;
    if input.samples.is_empty() {
        return Err("No audio was captured.".into());
    }
    Ok(std::mem::take(&mut input.samples))
}

pub(super) fn clip(samples: &[i16]) -> Result<Value, String> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut data = Vec::with_capacity(samples.len() * 2 + 44);
    let mut wav = hound::WavWriter::new(Cursor::new(&mut data), spec).map_err(|e| e.to_string())?;
    for sample in samples {
        wav.write_sample(*sample).map_err(|e| e.to_string())?;
    }
    wav.finalize().map_err(|e| e.to_string())?;
    Ok(
        json!({"provider":"codex","mimeType":"audio/wav","sampleRateHz":RATE,
        "durationMs":(samples.len()*1000).div_ceil(RATE as usize),
        "audioBase64":base64::engine::general_purpose::STANDARD.encode(data)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fractional_stereo_capture_is_continuous_and_encodes_as_mono_wav() {
        let mut recorder = Recorder::new(&cpal::StreamConfig {
            channels: 2,
            sample_rate: cpal::SampleRate(44_100),
            buffer_size: cpal::BufferSize::Default,
        });
        recorder.capture(&[0f32; 512]);
        assert!(!recorder.has_signal);
        assert!(recorder.samples.is_empty());
        let samples = [0.5f32, 0.].repeat(4410);
        for part in samples.chunks(128) {
            recorder.capture(part);
        }
        let payload = clip(&recorder.samples).unwrap();
        assert_eq!(payload["durationMs"], 100);
        let data = base64::engine::general_purpose::STANDARD
            .decode(payload["audioBase64"].as_str().unwrap())
            .unwrap();
        let mut reader = hound::WavReader::new(Cursor::new(data)).unwrap();
        assert_eq!(reader.spec().channels, 1);
        assert_eq!(reader.spec().sample_rate, 24_000);
        assert_eq!(reader.duration(), 2400);
        assert!(reader.samples::<i16>().all(|s| s.unwrap() == 8192));
    }
}
