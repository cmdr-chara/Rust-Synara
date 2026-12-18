//! Two band-pass filtered noise bursts with the Web Audio shutter envelope.
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::time::Duration;

fn shutter(rate: u32) -> Vec<f32> {
    let frames = |ms: usize| rate as usize * ms / 1000;
    let mut samples = vec![0.; frames(160)];
    let mut noise = 0xb28d437au32;
    for (offset, hz, peak, duration) in [(20, 4200., 0.16f32, 40), (90, 1700., 0.24f32, 70)] {
        let omega = std::f32::consts::TAU * hz / rate as f32;
        let alpha = omega.sin() / (2. * 1.4);
        let gain_step = (0.0001 / peak).powf(1. / frames(duration) as f32);
        let mut gain = peak;
        let (mut x1, mut x2, mut y1, mut y2) = (0., 0., 0., 0.);
        for sample in samples
            .iter_mut()
            .skip(frames(offset))
            .take(frames(duration))
        {
            noise ^= noise << 13;
            noise ^= noise >> 17;
            noise ^= noise << 5;
            let x = noise as i32 as f32 / i32::MAX as f32;
            let y = (alpha * (x - x2) + 2. * omega.cos() * y1 - (1. - alpha) * y2) / (1. + alpha);
            (x1, x2, y1, y2) = (x, x1, y, y1);
            *sample = y * gain;
            gain *= gain_step;
        }
    }
    samples
}

pub(crate) fn play() {
    std::thread::spawn(|| {
        let Some(device) = cpal::default_host().default_output_device() else {
            return;
        };
        let Ok(output) = device.default_output_config() else {
            return;
        };
        let channels = output.channels() as usize;
        let mut samples = shutter(output.sample_rate().0).into_iter();
        let (done, received) = std::sync::mpsc::sync_channel(1);
        let Ok(stream) = device.build_output_stream(
            &output.config(),
            move |data: &mut [f32], _| {
                for frame in data.chunks_exact_mut(channels) {
                    frame.fill(samples.next().unwrap_or_default());
                }
                if samples.len() == 0 {
                    let _ = done.try_send(());
                }
            },
            |_| {},
            None,
        ) else {
            return;
        };
        if stream.play().is_ok() {
            let _ = received.recv_timeout(Duration::from_secs(1));
        }
    });
}
