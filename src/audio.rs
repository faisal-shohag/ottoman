//! Microphone in (16 kHz mono PCM16, 100 ms chunks) and speaker out (24 kHz mono PCM16 from Gemini) with cpal.
//! cpal streams are not `Send`, so one thread owns them and takes commands.
//!
//! With echo cancellation (`aec`, the default) the mic stays open while Ottoman speaks, so the user can talk over it
//! and Gemini stops to listen. Without it (turned off, or the Windows DSP is missing) the mic is gated while Ottoman
//! speaks (half duplex): otherwise the model hears itself and interrupts its own replies.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

pub const IN_RATE: u32 = 16_000;
pub const OUT_RATE: u32 = 24_000;
const CHUNK: usize = 1600; // 100 ms at 16 kHz

enum Job {
    /// Start the mic; `bool`: try echo cancellation first.
    MicOn(tokio::sync::mpsc::UnboundedSender<Vec<i16>>, mpsc::Sender<Result<(), String>>, bool),
    MicOff,
}

/// Echo-cancelled capture on its own thread (the DSP is a COM object that stays on the thread that made it), until
/// `stop`. Reports once on `ready` whether it started.
fn aec_loop(tx: tokio::sync::mpsc::UnboundedSender<Vec<i16>>, levels: Arc<Levels>, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<(), String>>) {
    // SAFETY: COM for this thread only.
    let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED) };
    let mut aec = match crate::aec::Aec::new() {
        Ok(a) => a,
        Err(e) => return drop(ready.send(Err(e))),
    };
    let _ = ready.send(Ok(()));
    let mut chunk: Vec<i16> = vec![];
    while !stop.load(Ordering::SeqCst) {
        thread::sleep(Duration::from_millis(10));
        let samples = match aec.read() {
            Ok(s) => s,
            Err(e) => return tracing::warn!("{e}"),
        };
        if samples.is_empty() {
            continue;
        }
        let f: Vec<f32> = samples.iter().map(|s| *s as f32 / 32768.0).collect();
        levels.mic.store(level(&f).to_bits(), Ordering::Relaxed);
        chunk.extend(samples);
        while chunk.len() >= CHUNK {
            if tx.send(chunk.drain(..CHUNK).collect()).is_err() {
                return;
            }
        }
    }
}

#[derive(Default)]
struct Out {
    queue: VecDeque<f32>,
    rate: u32,
    /// When the speaker last had sound, for the mic gate.
    last_sound: Option<Instant>,
}

/// Loudness 0..1 of a block of samples (RMS, boosted so speech fills the range), for the orb's ripples.
pub fn level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    (rms * 6.0).min(1.0)
}

/// Latest loudness of the mic and of Ottoman's voice (f32 bits), read by the orb.
#[derive(Default)]
struct Levels {
    mic: AtomicU32,
    speaker: AtomicU32,
}

#[derive(Clone)]
pub struct Audio {
    levels: Arc<Levels>,
    jobs: mpsc::Sender<Job>,
    out: Arc<Mutex<Out>>,
    mic_on: Arc<AtomicBool>,
    /// Speech is dropped instead of played (the benchmark runs unattended).
    muted: bool,
}

/// Linear resampling of mono samples; good enough for speech.
pub fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || input.is_empty() {
        return input.to_vec();
    }
    let n = ((input.len() as u64 * to as u64) / from as u64).max(1) as usize;
    let step = from as f64 / to as f64;
    (0..n)
        .map(|i| {
            let pos = i as f64 * step;
            let j = pos as usize;
            let f = (pos - j as f64) as f32;
            let a = input[j.min(input.len() - 1)];
            let b = input[(j + 1).min(input.len() - 1)];
            a + (b - a) * f
        })
        .collect()
}

pub fn to_i16(s: f32) -> i16 {
    (s.clamp(-1.0, 1.0) * 32767.0) as i16
}

impl Audio {
    pub fn start() -> Self {
        let (jobs, rx) = mpsc::channel::<Job>();
        let out: Arc<Mutex<Out>> = Arc::default();
        let mic_on = Arc::new(AtomicBool::new(false));
        let levels: Arc<Levels> = Arc::default();
        let (lv_out, lv_in) = (levels.clone(), levels.clone());
        let o = out.clone();
        let gate_out = out.clone();
        thread::spawn(move || {
            let host = cpal::default_host();
            // Speaker stream lives for the whole run; it plays silence when the queue is empty.
            let _speaker = host.default_output_device().and_then(|d| {
                let cfg = d.default_output_config().ok()?;
                let channels = cfg.channels() as usize;
                o.lock().unwrap().rate = cfg.sample_rate().0;
                let q = o.clone();
                let stream = d
                    .build_output_stream(
                        &cfg.into(),
                        move |data: &mut [f32], _| {
                            let mut out = q.lock().unwrap();
                            let had = !out.queue.is_empty();
                            let mut played = Vec::with_capacity(data.len() / channels.max(1));
                            for frame in data.chunks_mut(channels) {
                                let s = out.queue.pop_front().unwrap_or(0.0);
                                frame.iter_mut().for_each(|x| *x = s);
                                played.push(s);
                            }
                            lv_out.speaker.store(level(&played).to_bits(), Ordering::Relaxed);
                            if had {
                                out.last_sound = Some(Instant::now());
                            }
                        },
                        |e| tracing::warn!("speaker error: {e}"),
                        None,
                    )
                    .ok()?;
                stream.play().ok()?;
                Some(stream)
            });
            if _speaker.is_none() {
                tracing::error!("No speaker available; Ottoman will not be heard.");
            }
            let mut mic: Option<cpal::Stream> = None;
            let mut aec_stop: Option<Arc<AtomicBool>> = None;
            for job in rx {
                drop(mic.take());
                if let Some(s) = aec_stop.take() {
                    s.store(true, Ordering::SeqCst);
                }
                match job {
                    Job::MicOff => {}
                    Job::MicOn(tx, done, echo) => {
                        if echo {
                            let stop = Arc::new(AtomicBool::new(false));
                            let (ready_tx, ready_rx) = mpsc::channel();
                            let (t, lv, st) = (tx.clone(), lv_in.clone(), stop.clone());
                            thread::spawn(move || aec_loop(t, lv, st, ready_tx));
                            match ready_rx.recv_timeout(Duration::from_secs(3)) {
                                Ok(Ok(())) => {
                                    aec_stop = Some(stop);
                                    let _ = done.send(Ok(()));
                                    continue;
                                }
                                Ok(Err(e)) => tracing::warn!("{e}; muting the mic while Ottoman speaks instead"),
                                Err(_) => {
                                    stop.store(true, Ordering::SeqCst);
                                    tracing::warn!("Echo cancellation did not start; muting the mic while Ottoman speaks instead");
                                }
                            }
                        }
                        let r = (|| {
                            let d = host.default_input_device().ok_or("No microphone found.")?;
                            let cfg = d.default_input_config().map_err(|e| format!("Microphone unavailable: {e}"))?;
                            let (rate, channels) = (cfg.sample_rate().0, cfg.channels() as usize);
                            let mut pending: Vec<f32> = vec![];
                            let mut chunk: Vec<i16> = vec![];
                            let gate = gate_out.clone();
                            let lv = lv_in.clone();
                            let stream = d
                                .build_input_stream(
                                    &cfg.into(),
                                    move |data: &[f32], _| {
                                        // Half duplex: drop the mic while Ottoman is speaking (and a moment after).
                                        let speaking = {
                                            let o = gate.lock().unwrap();
                                            !o.queue.is_empty() || o.last_sound.is_some_and(|t| t.elapsed() < Duration::from_millis(300))
                                        };
                                        let start = pending.len();
                                        pending.extend(data.chunks(channels).map(|f| f.iter().sum::<f32>() / channels as f32));
                                        lv.mic.store(level(&pending[start..]).to_bits(), Ordering::Relaxed);
                                        // Resample in ~10 ms blocks to keep the ratio exact.
                                        let block = (rate / 100) as usize;
                                        while pending.len() >= block {
                                            let part: Vec<f32> = pending.drain(..block).collect();
                                            for s in resample(&part, rate, IN_RATE) {
                                                chunk.push(if speaking { 0 } else { to_i16(s) });
                                            }
                                        }
                                        while chunk.len() >= CHUNK {
                                            let c: Vec<i16> = chunk.drain(..CHUNK).collect();
                                            let _ = tx.send(c);
                                        }
                                    },
                                    |e| tracing::warn!("mic error: {e}"),
                                    None,
                                )
                                .map_err(|e| format!("Microphone unavailable: {e}"))?;
                            stream.play().map_err(|e| format!("Microphone unavailable: {e}"))?;
                            mic = Some(stream);
                            Ok::<_, String>(())
                        })();
                        let _ = done.send(r);
                    }
                }
            }
        });
        Self { levels, jobs, out, mic_on, muted: false }
    }

    /// Starts the mic, echo-cancelled when `echo_cancel` and Windows allows it; chunks of 1600 samples (100 ms at
    /// 16 kHz) arrive on the returned channel.
    pub fn mic_on(&self, echo_cancel: bool) -> Result<tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>, String> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (done, wait) = mpsc::channel();
        self.jobs.send(Job::MicOn(tx, done, echo_cancel)).map_err(|_| "Audio stopped.")?;
        wait.recv_timeout(Duration::from_secs(5)).map_err(|_| "Microphone did not start.")??;
        self.mic_on.store(true, Ordering::SeqCst);
        Ok(rx)
    }

    /// Loudness 0..1 of the mic (0 while it is off) and of Ottoman's voice.
    pub fn levels(&self) -> (f32, f32) {
        let mic = if self.mic_active() { f32::from_bits(self.levels.mic.load(Ordering::Relaxed)) } else { 0.0 };
        (mic, f32::from_bits(self.levels.speaker.load(Ordering::Relaxed)))
    }

    pub fn mic_off(&self) {
        self.mic_on.store(false, Ordering::SeqCst);
        let _ = self.jobs.send(Job::MicOff);
    }

    pub fn mic_active(&self) -> bool {
        self.mic_on.load(Ordering::SeqCst)
    }

    /// The same audio, but speech is never played.
    pub fn silent(self) -> Self {
        Self { muted: true, ..self }
    }

    /// Queues 24 kHz PCM16 little-endian audio from Gemini.
    pub fn play(&self, pcm: &[u8]) {
        if self.muted {
            return;
        }
        let samples: Vec<f32> = pcm.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes(*b) as f32 / 32768.0).collect();
        let mut o = self.out.lock().unwrap();
        let rate = if o.rate == 0 { OUT_RATE } else { o.rate };
        let r = resample(&samples, OUT_RATE, rate);
        o.queue.extend(r);
    }

    /// Drops queued speech (the user interrupted, or Stop).
    pub fn flush(&self) {
        self.out.lock().unwrap().queue.clear();
    }
}

/// PCM16 little-endian bytes of samples.
pub fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_length_and_shape() {
        let input: Vec<f32> = (0..480).map(|i| i as f32 / 480.0).collect();
        let out = resample(&input, 48_000, 16_000);
        assert_eq!(out.len(), 160);
        assert!(out.windows(2).all(|w| w[1] >= w[0]));
        assert_eq!(resample(&input, 16_000, 16_000).len(), 480);
        assert_eq!(to_i16(2.0), 32767);
        assert_eq!(pcm_bytes(&[1, -1]), vec![1, 0, 255, 255]);
        assert_eq!(level(&[]), 0.0);
        assert!(level(&[0.01; 100]) < level(&[0.1; 100]) && level(&[1.0; 10]) == 1.0);
    }
}
