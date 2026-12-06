// the sound of a page's audio contexts: voices script started, mixed on a device thread that
// pulls frames, so a busy script thread never starves the speakers

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::bridge::Waker;

// the speakers a context plays through; dropping the output closes them
pub trait AudioDevice {
    // a rate of none takes the device's own; frames come from render as the device asks
    fn open(
        &self,
        sample_rate: Option<u32>,
        render: AudioRender,
    ) -> Result<Box<dyn AudioOutput>, String>;
}

pub trait AudioOutput {
    fn sample_rate(&self) -> u32;
}

#[derive(Clone, Default)]
pub struct AudioRender(Arc<Mutex<Mix>>);

struct Mix {
    // frames rendered while running, the context's clock
    frames: u64,
    sample_rate: u32,
    running: bool,
    voices: Vec<Voice>,
    ended: Vec<u32>,
    waker: Option<Waker>,
    // a media element's sound, which fills the frames in place of the voices
    feed: Option<Feed>,
    // optional post-mix dsp chain for gain, biquad filtering, and spectrum analysis
    graph: Option<Arc<Mutex<AudioGraph>>>,
}

impl Default for Mix {
    fn default() -> Self {
        Self {
            frames: 0,
            sample_rate: 48_000,
            running: false,
            voices: Vec::new(),
            ended: Vec::new(),
            waker: None,
            feed: None,
            graph: None,
        }
    }
}

pub(crate) type Feed = Arc<dyn Fn(&mut [f32], usize) + Send + Sync>;

// a buffer source playing: where it reads, how fast, and how loud it reaches the speakers
pub(crate) struct Voice {
    pub(crate) id: u32,
    pub(crate) channels: Vec<Arc<[f32]>>,
    // the context frame it starts sounding at, and the one it is cut at
    pub(crate) start: u64,
    pub(crate) stop: Option<u64>,
    // in buffer frames: the next one read, the one it ends before, and a looped stretch
    pub(crate) position: f64,
    pub(crate) end: f64,
    pub(crate) looped: Option<(f64, f64)>,
    // buffer frames per context frame
    pub(crate) step: f64,
    pub(crate) gain: f32,
}

impl AudioRender {
    fn mix(&self) -> MutexGuard<'_, Mix> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    // fills interleaved frames for the device; a suspended context gives silence and stands still
    pub fn render(&self, out: &mut [f32], channels: usize) {
        out.fill(0.0);
        if channels == 0 {
            return;
        }
        let mut mix = self.mix();
        if !mix.running {
            return;
        }
        if let Some(feed) = mix.feed.clone() {
            let graph = mix.graph.clone();
            let sample_rate = mix.sample_rate;
            drop(mix);
            feed(out, channels);
            if let Some(graph) = graph {
                graph
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .process(out, channels, sample_rate);
            }
            return;
        }
        let base = mix.frames;
        let sample_rate = mix.sample_rate;
        let graph = mix.graph.clone();
        let Mix { voices, ended, .. } = &mut *mix;
        let before = ended.len();
        voices.retain_mut(|voice| {
            let sounding = voice.play(out, channels, base);
            if !sounding {
                ended.push(voice.id);
            }
            sounding
        });
        let finished = ended.len() > before;
        mix.frames += (out.len() / channels) as u64;
        let waker = if finished { mix.waker.clone() } else { None };
        drop(mix);
        if let Some(graph) = graph {
            graph
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .process(out, channels, sample_rate);
        }
        if let Some(waker) = waker {
            waker();
        }
    }

    pub fn set_sample_rate(&self, sample_rate: u32) {
        self.mix().sample_rate = sample_rate.max(1);
    }

    pub fn set_graph(&self, graph: Option<Arc<Mutex<AudioGraph>>>) {
        self.mix().graph = graph;
    }

    pub fn graph(&self) -> Option<Arc<Mutex<AudioGraph>>> {
        self.mix().graph.clone()
    }

    pub(crate) fn set_waker(&self, waker: Option<Waker>) {
        self.mix().waker = waker;
    }

    pub(crate) fn frames(&self) -> u64 {
        self.mix().frames
    }

    pub(crate) fn set_running(&self, running: bool) {
        self.mix().running = running;
    }

    pub(crate) fn set_feed(&self, feed: Feed) {
        self.mix().feed = Some(feed);
    }

    pub(crate) fn play(&self, voice: Voice) {
        let mut mix = self.mix();
        mix.voices.retain(|playing| playing.id != voice.id);
        mix.voices.push(voice);
    }

    pub(crate) fn update(&self, id: u32, change: impl FnOnce(&mut Voice)) {
        if let Some(voice) = self.mix().voices.iter_mut().find(|voice| voice.id == id) {
            change(voice);
        }
    }

    pub(crate) fn take_ended(&self) -> Vec<u32> {
        std::mem::take(&mut self.mix().ended)
    }

    // ends every voice at once, as closing the context does
    pub(crate) fn silence(&self) -> Vec<u32> {
        let mut mix = self.mix();
        let mut ended = std::mem::take(&mut mix.ended);
        ended.extend(mix.voices.drain(..).map(|voice| voice.id));
        ended
    }
}

impl Voice {
    // adds this voice's frames from the context frame base on; false once it has finished
    fn play(&mut self, out: &mut [f32], channels: usize, base: u64) -> bool {
        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let now = base + index as u64;
            if now < self.start {
                continue;
            }
            if self.stop.is_some_and(|stop| now >= stop) {
                return false;
            }
            match self.looped {
                Some((from, to)) => {
                    let span = to - from;
                    if self.position >= to {
                        self.position = from + (self.position - to) % span;
                    } else if self.position < from && self.step < 0.0 {
                        self.position = to - (from - self.position) % span;
                    }
                }
                None if self.position >= self.end || self.position < 0.0 => return false,
                None => {}
            }
            let whole = self.position.floor();
            let at = whole as usize;
            let fraction = (self.position - whole) as f32;
            let read = |data: &[f32]| {
                let here = data.get(at).copied().unwrap_or(0.0);
                let next = data.get(at + 1).copied().unwrap_or(0.0);
                here + (next - here) * fraction
            };
            let sources = self.channels.len();
            for (channel, sample) in frame.iter_mut().enumerate() {
                // mono spreads to every speaker, stereo folds into one, the rest map in order
                let value = match (sources, channels) {
                    (1, _) => read(&self.channels[0]),
                    (2, 1) => 0.5 * (read(&self.channels[0]) + read(&self.channels[1])),
                    _ if channel < sources => read(&self.channels[channel]),
                    _ => 0.0,
                };
                *sample += value * self.gain;
            }
            self.position += self.step;
        }
        true
    }
}

// keeps time for a context with no speakers to pull its frames
pub(crate) struct Clock {
    rate: u32,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

const TICK: Duration = Duration::from_millis(10);

impl Clock {
    pub(crate) fn start(rate: u32, render: AudioRender) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ceri-audio-clock".to_string())
            .spawn(move || {
                let began = Instant::now();
                let mut done = 0u64;
                let mut scratch = Vec::new();
                while !stopped.load(Ordering::Acquire) {
                    std::thread::park_timeout(TICK);
                    let due = (began.elapsed().as_secs_f64() * f64::from(rate)) as u64;
                    scratch.resize(2 * (due - done) as usize, 0.0);
                    render.render(&mut scratch, 2);
                    done = due;
                }
            })
            .ok();
        Self { rate, stop, thread }
    }
}

impl AudioOutput for Clock {
    fn sample_rate(&self) -> u32 {
        self.rate
    }
}

impl Drop for Clock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

// a WAVE fmt chunk's layout: frames interleave channels samples of width bytes each
#[derive(Clone, Copy)]
pub(crate) struct WaveFormat {
    pub(crate) channels: usize,
    pub(crate) rate: u32,
    pub(crate) width: usize,
    pub(crate) sample: fn(&[u8]) -> f32,
}

// integer or float PCM, the formats a WAVE file plays without a codec
pub(crate) fn wave_format(format: &[u8]) -> Option<WaveFormat> {
    let field = |at: usize| Some(u16::from_le_bytes(*format.get(at..)?.first_chunk::<2>()?));
    let mut tag = field(0)?;
    let channels = usize::from(field(2)?);
    let rate = u32::from_le_bytes(*format.get(4..)?.first_chunk::<4>()?);
    let bits = field(14)?;
    // an extensible header carries the real format at the start of its subformat guid
    if tag == 0xfffe {
        tag = field(24)?;
    }
    let width = usize::from(bits.div_ceil(8));
    if channels == 0 || rate == 0 || width == 0 {
        return None;
    }
    let sample: fn(&[u8]) -> f32 = match (tag, bits) {
        (1, 8) => |b| (f32::from(b[0]) - 128.0) / 128.0,
        (1, 16) => |b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0,
        (1, 24) => |b| (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
        (1, 32) => |b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
        (3, 32) => |b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        (3, 64) => |b| f64::from_le_bytes(b[..8].try_into().unwrap_or_default()) as f32,
        _ => return None,
    };
    Some(WaveFormat {
        channels,
        rate,
        width,
        sample,
    })
}

// reads a RIFF WAVE file of integer or float PCM into one sample list per channel at rate
pub(crate) fn decode(bytes: &[u8], rate: u32) -> Option<Vec<Vec<f32>>> {
    let body = bytes
        .strip_prefix(b"RIFF")?
        .get(4..)?
        .strip_prefix(b"WAVE")?;
    let mut chunks = body;
    let mut format = None;
    let mut data = None;
    while let Some((id, rest)) = chunks.split_first_chunk::<4>() {
        let (size, rest) = rest.split_first_chunk::<4>()?;
        let size = u32::from_le_bytes(*size) as usize;
        // a writer that never came back to fill in the size leaves the data running to the end
        let content = rest.get(..size).unwrap_or(rest);
        match id {
            b"fmt " => format = Some(content),
            b"data" => data = Some(content),
            _ => {}
        }
        chunks = rest.get(size + (size & 1)..).unwrap_or_default();
    }
    let WaveFormat {
        channels,
        rate: source_rate,
        width,
        sample,
    } = wave_format(format?)?;
    let mut decoded = vec![Vec::new(); channels];
    for frame in data?.chunks_exact(width * channels) {
        for (channel, bytes) in decoded.iter_mut().zip(frame.chunks_exact(width)) {
            channel.push(sample(bytes));
        }
    }
    if source_rate != rate {
        for channel in &mut decoded {
            *channel = resample(channel, source_rate, rate);
        }
    }
    Some(decoded)
}

// band-limited resampling with a Blackman-windowed sinc
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    const ZEROS: f64 = 16.0;
    let ratio = f64::from(to) / f64::from(from);
    let cutoff = ratio.min(1.0);
    let reach = ZEROS / cutoff;
    let length = (input.len() as f64 * ratio).round() as usize;
    (0..length)
        .map(|index| {
            let center = index as f64 / ratio;
            let first = (center - reach).ceil().max(0.0) as usize;
            let last = ((center + reach).floor() as usize).min(input.len().saturating_sub(1));
            let mut sum = 0.0;
            for (offset, &sample) in input
                .get(first..=last)
                .unwrap_or_default()
                .iter()
                .enumerate()
            {
                let x = (first + offset) as f64 - center;
                let phase = std::f64::consts::PI * x * cutoff;
                let sinc = if phase == 0.0 {
                    1.0
                } else {
                    phase.sin() / phase
                };
                let w = std::f64::consts::PI * (x / reach + 1.0);
                let window = 0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos();
                sum += f64::from(sample) * sinc * window * cutoff;
            }
            sum as f32
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BiquadFilterType {
    #[default]
    Lowpass,
    Highpass,
    Bandpass,
    Notch,
    Peaking,
    Lowshelf,
    Highshelf,
    Allpass,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BiquadParams {
    pub filter_type: BiquadFilterType,
    pub frequency: f32,
    pub q: f32,
    pub gain_db: f32,
    pub detune_cents: f32,
}

impl Default for BiquadParams {
    fn default() -> Self {
        Self {
            filter_type: BiquadFilterType::Lowpass,
            frequency: 350.0,
            q: 1.0,
            gain_db: 0.0,
            detune_cents: 0.0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct BiquadFilter {
    params: BiquadParams,
    sample_rate: u32,
    // normalized direct-form ii transposed coefficients [b0, b1, b2, a1, a2]
    coeffs: [f64; 5],
    state: Vec<[f64; 2]>,
}

impl BiquadFilter {
    pub fn new(params: BiquadParams, sample_rate: u32) -> Self {
        let rate = sample_rate.max(1);
        Self {
            params,
            sample_rate: rate,
            coeffs: compute_biquad_coefficients(params, rate),
            state: Vec::new(),
        }
    }

    pub fn params(&self) -> BiquadParams {
        self.params
    }

    pub fn set_params(&mut self, params: BiquadParams) {
        if self.params != params {
            self.params = params;
            self.coeffs = compute_biquad_coefficients(params, self.sample_rate);
        }
    }

    pub fn reset(&mut self) {
        self.state.fill([0.0, 0.0]);
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let rate = sample_rate.max(1);
        if self.sample_rate != rate {
            self.sample_rate = rate;
            self.coeffs = compute_biquad_coefficients(self.params, rate);
        }
        if self.state.len() != channels {
            self.state.resize(channels, [0.0, 0.0]);
        }
        let [b0, b1, b2, a1, a2] = self.coeffs;
        for frame in buffer.chunks_exact_mut(channels) {
            for (sample, z) in frame.iter_mut().zip(self.state.iter_mut()) {
                let x = f64::from(*sample);
                let y = b0 * x + z[0];
                let next_z1 = b1 * x - a1 * y + z[1];
                let next_z2 = b2 * x - a2 * y;
                // flush subnormals so quiet tails never trigger x86 denormal stalls
                z[0] = if next_z1.abs() < 1e-24 { 0.0 } else { next_z1 };
                z[1] = if next_z2.abs() < 1e-24 { 0.0 } else { next_z2 };
                *sample = y as f32;
            }
        }
    }

    pub fn frequency_response(&self, frequencies: &[f32], sample_rate: u32) -> Vec<(f32, f32)> {
        let rate = f64::from(sample_rate.max(1));
        let [b0, b1, b2, a1, a2] = compute_biquad_coefficients(self.params, sample_rate.max(1));
        frequencies
            .iter()
            .map(|&freq| {
                let w = std::f64::consts::TAU * f64::from(freq.max(0.0)) / rate;
                let (s1, c1) = w.sin_cos();
                let (s2, c2) = (2.0 * w).sin_cos();
                let num_re = b0 + b1 * c1 + b2 * c2;
                let num_im = -(b1 * s1 + b2 * s2);
                let den_re = 1.0 + a1 * c1 + a2 * c2;
                let den_im = -(a1 * s1 + a2 * s2);
                let den_norm = (den_re * den_re + den_im * den_im).max(1e-30);
                let re = (num_re * den_re + num_im * den_im) / den_norm;
                let im = (num_im * den_re - num_re * den_im) / den_norm;
                (re.hypot(im) as f32, im.atan2(re) as f32)
            })
            .collect()
    }
}

fn compute_biquad_coefficients(params: BiquadParams, sample_rate: u32) -> [f64; 5] {
    let fs = f64::from(sample_rate.max(1));
    let nyquist = fs * 0.5;
    let f0 = f64::from(params.frequency) * 2.0_f64.powf(f64::from(params.detune_cents) / 1200.0);
    if !f0.is_finite() {
        return [1.0, 0.0, 0.0, 0.0, 0.0];
    }
    match params.filter_type {
        BiquadFilterType::Lowpass if f0 <= 0.0 => return [0.0, 0.0, 0.0, 0.0, 0.0],
        BiquadFilterType::Lowpass if f0 >= nyquist => return [1.0, 0.0, 0.0, 0.0, 0.0],
        BiquadFilterType::Highpass if f0 <= 0.0 => return [1.0, 0.0, 0.0, 0.0, 0.0],
        BiquadFilterType::Highpass if f0 >= nyquist => return [0.0, 0.0, 0.0, 0.0, 0.0],
        _ => {}
    }
    let clamped = f0.clamp(nyquist * 1e-6, nyquist * (1.0 - 1e-6));
    let w0 = std::f64::consts::TAU * clamped / fs;
    let (sin_w, cos_w) = w0.sin_cos();
    let q = f64::from(params.q);
    let gain_db = f64::from(params.gain_db).clamp(-60.0, 60.0);
    let amp = 10.0_f64.powf(gain_db / 40.0);

    let (b0, b1, b2, a0, a1, a2) = match params.filter_type {
        BiquadFilterType::Lowpass => {
            let alpha = sin_w / (2.0 * 10.0_f64.powf(q.clamp(-40.0, 40.0) / 20.0));
            let one_minus_cos = 1.0 - cos_w;
            (
                one_minus_cos * 0.5,
                one_minus_cos,
                one_minus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            )
        }
        BiquadFilterType::Highpass => {
            let alpha = sin_w / (2.0 * 10.0_f64.powf(q.clamp(-40.0, 40.0) / 20.0));
            let one_plus_cos = 1.0 + cos_w;
            (
                one_plus_cos * 0.5,
                -one_plus_cos,
                one_plus_cos * 0.5,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            )
        }
        BiquadFilterType::Bandpass => {
            let alpha = sin_w / (2.0 * q.max(1e-6));
            (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos_w, 1.0 - alpha)
        }
        BiquadFilterType::Notch => {
            let alpha = sin_w / (2.0 * q.max(1e-6));
            (
                1.0,
                -2.0 * cos_w,
                1.0,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            )
        }
        BiquadFilterType::Peaking => {
            let alpha = sin_w / (2.0 * q.max(1e-6));
            (
                1.0 + alpha * amp,
                -2.0 * cos_w,
                1.0 - alpha * amp,
                1.0 + alpha / amp,
                -2.0 * cos_w,
                1.0 - alpha / amp,
            )
        }
        BiquadFilterType::Lowshelf => {
            let two_sqrt_a_alpha = (2.0 * amp).sqrt() * sin_w;
            (
                amp * ((amp + 1.0) - (amp - 1.0) * cos_w + two_sqrt_a_alpha),
                2.0 * amp * ((amp - 1.0) - (amp + 1.0) * cos_w),
                amp * ((amp + 1.0) - (amp - 1.0) * cos_w - two_sqrt_a_alpha),
                (amp + 1.0) + (amp - 1.0) * cos_w + two_sqrt_a_alpha,
                -2.0 * ((amp - 1.0) + (amp + 1.0) * cos_w),
                (amp + 1.0) + (amp - 1.0) * cos_w - two_sqrt_a_alpha,
            )
        }
        BiquadFilterType::Highshelf => {
            let two_sqrt_a_alpha = (2.0 * amp).sqrt() * sin_w;
            (
                amp * ((amp + 1.0) + (amp - 1.0) * cos_w + two_sqrt_a_alpha),
                -2.0 * amp * ((amp - 1.0) + (amp + 1.0) * cos_w),
                amp * ((amp + 1.0) + (amp - 1.0) * cos_w - two_sqrt_a_alpha),
                (amp + 1.0) - (amp - 1.0) * cos_w + two_sqrt_a_alpha,
                2.0 * ((amp - 1.0) - (amp + 1.0) * cos_w),
                (amp + 1.0) - (amp - 1.0) * cos_w - two_sqrt_a_alpha,
            )
        }
        BiquadFilterType::Allpass => {
            let alpha = sin_w / (2.0 * q.max(1e-6));
            (
                1.0 - alpha,
                -2.0 * cos_w,
                1.0 + alpha,
                1.0 + alpha,
                -2.0 * cos_w,
                1.0 - alpha,
            )
        }
    };
    let inv = 1.0 / a0;
    [b0 * inv, b1 * inv, b2 * inv, a1 * inv, a2 * inv]
}

#[derive(Clone, Debug)]
pub struct GainStage {
    current: f32,
    target: f32,
    remaining_frames: u32,
}

impl Default for GainStage {
    fn default() -> Self {
        Self::new(1.0)
    }
}

impl GainStage {
    pub fn new(gain: f32) -> Self {
        let g = if gain.is_finite() { gain } else { 1.0 };
        Self {
            current: g,
            target: g,
            remaining_frames: 0,
        }
    }

    pub fn gain(&self) -> f32 {
        self.current
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn set_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.current = gain;
            self.target = gain;
            self.remaining_frames = 0;
        }
    }

    pub fn ramp_to(&mut self, target: f32, frames: u32) {
        if !target.is_finite() {
            return;
        }
        if frames == 0 {
            self.set_gain(target);
        } else {
            self.target = target;
            self.remaining_frames = frames;
        }
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        if self.remaining_frames == 0 {
            if (self.current - 1.0).abs() <= f32::EPSILON {
                return;
            }
            for sample in buffer.iter_mut() {
                *sample *= self.current;
            }
            return;
        }
        for frame in buffer.chunks_exact_mut(channels) {
            if self.remaining_frames > 0 {
                let step = (self.target - self.current) / self.remaining_frames as f32;
                self.current += step;
                self.remaining_frames -= 1;
                if self.remaining_frames == 0 {
                    self.current = self.target;
                }
            }
            for sample in frame.iter_mut() {
                *sample *= self.current;
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AnalyserTap {
    fft_size: usize,
    min_decibels: f32,
    max_decibels: f32,
    smoothing_time_constant: f32,
    ring: Vec<f32>,
    write_pos: usize,
    smoothed: Vec<f32>,
}

impl Default for AnalyserTap {
    fn default() -> Self {
        Self::new(2048)
    }
}

impl AnalyserTap {
    pub fn new(fft_size: usize) -> Self {
        let clamped = normalize_fft_size(fft_size);
        Self {
            fft_size: clamped,
            min_decibels: -100.0,
            max_decibels: -30.0,
            smoothing_time_constant: 0.8,
            ring: vec![0.0; clamped],
            write_pos: 0,
            smoothed: vec![0.0; clamped / 2],
        }
    }

    pub fn fft_size(&self) -> usize {
        self.fft_size
    }

    pub fn frequency_bin_count(&self) -> usize {
        self.fft_size / 2
    }

    pub fn set_fft_size(&mut self, fft_size: usize) {
        let next = normalize_fft_size(fft_size);
        if next != self.fft_size {
            self.fft_size = next;
            self.ring = vec![0.0; next];
            self.write_pos = 0;
            self.smoothed = vec![0.0; next / 2];
        }
    }

    pub fn set_smoothing_time_constant(&mut self, smoothing: f32) {
        if smoothing.is_finite() {
            self.smoothing_time_constant = smoothing.clamp(0.0, 1.0);
        }
    }

    pub fn set_decibel_range(&mut self, min_db: f32, max_db: f32) {
        if min_db.is_finite() && max_db.is_finite() && max_db > min_db {
            self.min_decibels = min_db;
            self.max_decibels = max_db;
        }
    }

    pub fn push_interleaved(&mut self, buffer: &[f32], channels: usize) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let inv_ch = 1.0 / channels as f32;
        for frame in buffer.chunks_exact(channels) {
            let mono = frame.iter().copied().sum::<f32>() * inv_ch;
            self.ring[self.write_pos] = mono;
            self.write_pos = (self.write_pos + 1) % self.fft_size;
        }
    }

    pub fn get_float_time_domain_data(&self, out: &mut [f32]) {
        let count = out.len().min(self.fft_size);
        let start = (self.write_pos + self.fft_size - count) % self.fft_size;
        for (i, slot) in out.iter_mut().take(count).enumerate() {
            *slot = self.ring[(start + i) % self.fft_size];
        }
    }

    pub fn get_byte_time_domain_data(&self, out: &mut [u8]) {
        let count = out.len().min(self.fft_size);
        let start = (self.write_pos + self.fft_size - count) % self.fft_size;
        for (i, slot) in out.iter_mut().take(count).enumerate() {
            let sample = self.ring[(start + i) % self.fft_size];
            let scaled = (128.0 * (1.0 + sample)).floor();
            *slot = scaled.clamp(0.0, 255.0) as u8;
        }
    }

    pub fn get_float_frequency_data(&mut self, out: &mut [f32]) {
        let n = self.fft_size;
        let bins = n / 2;
        let mut re = vec![0.0f64; n];
        let mut im = vec![0.0f64; n];
        let denom = n as f64;
        for (i, slot) in re.iter_mut().enumerate() {
            let sample = f64::from(self.ring[(self.write_pos + i) % n]);
            let phase = std::f64::consts::TAU * i as f64 / denom;
            // w3c web audio blackman window with alpha = 0.16
            let window = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
            *slot = sample * window;
        }
        fft_radix2(&mut re, &mut im);
        let smooth = f64::from(self.smoothing_time_constant);
        let inv_n = 1.0 / denom;
        let count = out.len().min(bins);
        for k in 0..bins {
            let mag = re[k].hypot(im[k]) * inv_n;
            let blended = smooth * f64::from(self.smoothed[k]) + (1.0 - smooth) * mag;
            self.smoothed[k] = blended as f32;
            if k < count {
                out[k] = if blended <= 0.0 {
                    f32::NEG_INFINITY
                } else {
                    (20.0 * blended.log10()) as f32
                };
            }
        }
    }

    pub fn get_byte_frequency_data(&mut self, out: &mut [u8]) {
        let count = out.len().min(self.frequency_bin_count());
        let mut db = vec![f32::NEG_INFINITY; count];
        self.get_float_frequency_data(&mut db);
        let range = (self.max_decibels - self.min_decibels).max(f32::EPSILON);
        for (slot, val) in out.iter_mut().take(count).zip(db) {
            let norm = ((val - self.min_decibels) / range).clamp(0.0, 1.0);
            *slot = (norm * 255.0).round() as u8;
        }
    }

    pub fn rms(&self) -> f32 {
        let sum_sq: f64 = self
            .ring
            .iter()
            .map(|&s| {
                let v = f64::from(s);
                v * v
            })
            .sum();
        (sum_sq / self.ring.len() as f64).sqrt() as f32
    }
}

fn normalize_fft_size(requested: usize) -> usize {
    let clamped = requested.clamp(32, 32_768);
    clamped.next_power_of_two().min(32_768)
}

fn fft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -std::f64::consts::TAU / len as f64;
        let (w_len_im, w_len_re) = angle.sin_cos();
        for start in (0..n).step_by(len) {
            let mut w_re = 1.0;
            let mut w_im = 0.0;
            for k in 0..half {
                let u_re = re[start + k];
                let u_im = im[start + k];
                let v_re = re[start + k + half] * w_re - im[start + k + half] * w_im;
                let v_im = re[start + k + half] * w_im + im[start + k + half] * w_re;
                re[start + k] = u_re + v_re;
                im[start + k] = u_im + v_im;
                re[start + k + half] = u_re - v_re;
                im[start + k + half] = u_im - v_im;
                let next_re = w_re * w_len_re - w_im * w_len_im;
                let next_im = w_re * w_len_im + w_im * w_len_re;
                w_re = next_re;
                w_im = next_im;
            }
        }
        len <<= 1;
    }
}

pub enum AudioGraphNode {
    Gain(GainStage),
    Biquad(BiquadFilter),
    Analyser(Arc<Mutex<AnalyserTap>>),
}

#[derive(Default)]
pub struct AudioGraph {
    nodes: Vec<AudioGraphNode>,
    master_gain: GainStage,
}

impl AudioGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_gain(&mut self, gain: GainStage) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Gain(gain));
        idx
    }

    pub fn push_biquad(&mut self, filter: BiquadFilter) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Biquad(filter));
        idx
    }

    pub fn push_analyser(&mut self, tap: Arc<Mutex<AnalyserTap>>) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Analyser(tap));
        idx
    }

    pub fn set_master_gain(&mut self, gain: f32) {
        self.master_gain.set_gain(gain);
    }

    pub fn ramp_master_gain(&mut self, target: f32, frames: u32) {
        self.master_gain.ramp_to(target, frames);
    }

    pub fn nodes(&self) -> &[AudioGraphNode] {
        &self.nodes
    }

    pub fn nodes_mut(&mut self) -> &mut [AudioGraphNode] {
        &mut self.nodes
    }

    pub fn process(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        for node in &mut self.nodes {
            match node {
                AudioGraphNode::Gain(stage) => stage.process_interleaved(buffer, channels),
                AudioGraphNode::Biquad(filter) => {
                    filter.process_interleaved(buffer, channels, sample_rate)
                }
                AudioGraphNode::Analyser(tap) => {
                    tap.lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push_interleaved(buffer, channels);
                }
            }
        }
        self.master_gain.process_interleaved(buffer, channels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(tag: u16, bits: u16, channels: u16, rate: u32, data: &[u8]) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0".to_vec();
        let block = channels * bits / 8;
        bytes.extend(tag.to_le_bytes());
        bytes.extend(channels.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * u32::from(block)).to_le_bytes());
        bytes.extend(block.to_le_bytes());
        bytes.extend(bits.to_le_bytes());
        bytes.extend(b"LIST\x03\0\0\0abc\0");
        bytes.extend(b"data");
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(data);
        bytes
    }

    #[test]
    fn wave_files_decode_to_float_channels_at_the_context_rate() {
        let pcm: Vec<u8> = [0i16, -32768, 16384, 32767]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let decoded = decode(&wav(1, 16, 2, 48_000, &pcm), 48_000).expect("pcm should decode");
        assert_eq!(decoded, [vec![0.0, 0.5], vec![-1.0, 32767.0 / 32768.0]]);
        let float: Vec<u8> = [0.25f32, -0.75]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let decoded = decode(&wav(3, 32, 1, 8_000, &float), 8_000).expect("float should decode");
        assert_eq!(decoded, [vec![0.25, -0.75]]);
        let one_second: Vec<u8> = (0..44_100)
            .flat_map(|n| {
                ((n as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5).to_le_bytes()
            })
            .collect();
        let decoded =
            decode(&wav(3, 32, 1, 44_100, &one_second), 48_000).expect("resampled should decode");
        let channel = &decoded[0];
        assert_eq!(channel.len(), 48_000);
        let expected = |n: usize| (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
        assert!((1000..47_000).all(|n| (channel[n] - expected(n)).abs() < 0.002));
        assert!(decode(b"RIFF\0\0\0\0WAVEdata\0\0\0\0", 48_000).is_none());
        assert!(decode(b"ID3\x04 not a wave file", 48_000).is_none());
    }

    #[test]
    fn voices_mix_from_their_start_frame_at_their_rate_and_gain_until_they_end() {
        let render = AudioRender::default();
        render.set_running(true);
        let ramp: Arc<[f32]> = (0..8).map(|n| n as f32).collect();
        render.play(Voice {
            id: 7,
            channels: vec![ramp],
            start: 2,
            stop: None,
            position: 1.0,
            end: 8.0,
            looped: None,
            step: 1.5,
            gain: 0.5,
        });
        let mut out = vec![0.0; 12];
        render.render(&mut out, 2);
        assert_eq!(
            out,
            [
                0.0, 0.0, 0.0, 0.0, 0.5, 0.5, 1.25, 1.25, 2.0, 2.0, 2.75, 2.75
            ]
        );
        assert!(render.take_ended().is_empty());
        render.render(&mut out, 1);
        assert_eq!(&out[..2], [3.5, 0.0]);
        assert_eq!(render.take_ended(), [7]);
        assert_eq!(render.frames(), 18);
        render.set_running(false);
        render.render(&mut out, 2);
        assert_eq!(render.frames(), 18);
    }

    fn sine_interleaved(
        freq_hz: f32,
        sample_rate: u32,
        frames: usize,
        channels: usize,
    ) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * channels);
        for n in 0..frames {
            let v = (n as f32 * freq_hz * std::f32::consts::TAU / sample_rate as f32).sin();
            for _ in 0..channels {
                out.push(v);
            }
        }
        out
    }

    fn rms_of(samples: &[f32]) -> f32 {
        let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        (sum_sq / samples.len().max(1) as f64).sqrt() as f32
    }

    #[test]
    fn biquad_lowpass_highpass_and_all_filter_types_match_response_contracts() {
        let rate = 48_000u32;
        let frames = 4096;

        // lowpass at 1 khz passes 200 hz and heavily attenuates 6 khz
        let mut low = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Lowpass,
                frequency: 1000.0,
                q: -3.01,
                gain_db: 0.0,
                detune_cents: 0.0,
            },
            rate,
        );
        let mut pass_buf = sine_interleaved(200.0, rate, frames, 2);
        low.process_interleaved(&mut pass_buf, 2, rate);
        let pass_rms = rms_of(&pass_buf[frames..]);
        low.reset();
        let mut stop_buf = sine_interleaved(6000.0, rate, frames, 2);
        low.process_interleaved(&mut stop_buf, 2, rate);
        let stop_rms = rms_of(&stop_buf[frames..]);
        assert!(
            pass_rms > 0.65 && stop_rms < 0.05,
            "lowpass expected pass > 0.65 and stop < 0.05, got pass={pass_rms} stop={stop_rms}"
        );

        // highpass at 1 khz attenuates 200 hz and passes 6 khz
        let mut high = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Highpass,
                frequency: 1000.0,
                q: -3.01,
                gain_db: 0.0,
                detune_cents: 0.0,
            },
            rate,
        );
        let mut hp_stop = sine_interleaved(200.0, rate, frames, 2);
        high.process_interleaved(&mut hp_stop, 2, rate);
        let hp_stop_rms = rms_of(&hp_stop[frames..]);
        high.reset();
        let mut hp_pass = sine_interleaved(6000.0, rate, frames, 2);
        high.process_interleaved(&mut hp_pass, 2, rate);
        let hp_pass_rms = rms_of(&hp_pass[frames..]);
        assert!(
            hp_pass_rms > 0.65 && hp_stop_rms < 0.06,
            "highpass expected pass > 0.65 and stop < 0.06, got pass={hp_pass_rms} stop={hp_stop_rms}"
        );

        // analytic response checks for bandpass, notch, peaking, lowshelf, highshelf, and allpass
        let bp = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Bandpass,
                frequency: 1000.0,
                q: 2.0,
                ..BiquadParams::default()
            },
            rate,
        );
        let bp_resp = bp.frequency_response(&[100.0, 1000.0, 10_000.0], rate);
        assert!(bp_resp[1].0 > 0.99 && bp_resp[0].0 < 0.15 && bp_resp[2].0 < 0.15);

        let notch = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Notch,
                frequency: 1000.0,
                q: 4.0,
                ..BiquadParams::default()
            },
            rate,
        );
        let notch_resp = notch.frequency_response(&[100.0, 1000.0, 8000.0], rate);
        assert!(notch_resp[1].0 < 0.01 && notch_resp[0].0 > 0.95 && notch_resp[2].0 > 0.95);

        let peak = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Peaking,
                frequency: 1000.0,
                q: 2.0,
                gain_db: 6.0,
                detune_cents: 0.0,
            },
            rate,
        );
        let peak_resp = peak.frequency_response(&[50.0, 1000.0, 15_000.0], rate);
        assert!((peak_resp[1].0 - 1.995).abs() < 0.03 && (peak_resp[0].0 - 1.0).abs() < 0.05);

        let lowshelf = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Lowshelf,
                frequency: 500.0,
                q: 1.0,
                gain_db: 6.0,
                detune_cents: 0.0,
            },
            rate,
        );
        let ls_resp = lowshelf.frequency_response(&[50.0, 10_000.0], rate);
        assert!(ls_resp[0].0 > 1.9 && (ls_resp[1].0 - 1.0).abs() < 0.05);

        let highshelf = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Highshelf,
                frequency: 2000.0,
                q: 1.0,
                gain_db: -6.0,
                detune_cents: 0.0,
            },
            rate,
        );
        let hs_resp = highshelf.frequency_response(&[100.0, 16_000.0], rate);
        assert!((hs_resp[0].0 - 1.0).abs() < 0.05 && hs_resp[1].0 < 0.55);

        let allpass = BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Allpass,
                frequency: 1000.0,
                q: 1.0,
                ..BiquadParams::default()
            },
            rate,
        );
        for (mag, _) in allpass.frequency_response(&[100.0, 1000.0, 8000.0], rate) {
            assert!((mag - 1.0).abs() < 1e-4, "allpass magnitude drifted: {mag}");
        }
    }

    #[test]
    fn analyser_tap_fft_identifies_peak_frequency_bin_and_time_domain_rms() {
        let rate = 48_000u32;
        let fft_size = 1024usize;
        // 1500 hz aligns exactly with bin 32 (32 * 48000 / 1024 = 1500)
        let tone = sine_interleaved(1500.0, rate, fft_size * 2, 2);
        let mut tap = AnalyserTap::new(fft_size);
        tap.set_smoothing_time_constant(0.0);
        tap.push_interleaved(&tone, 2);

        let rms = tap.rms();
        assert!(
            (rms - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.01,
            "expected sine rms near 0.707, got {rms}"
        );

        let mut time_bytes = vec![0u8; fft_size];
        tap.get_byte_time_domain_data(&mut time_bytes);
        assert!(time_bytes.iter().copied().max().unwrap() > 250);
        assert!(time_bytes.iter().copied().min().unwrap() < 5);

        let mut spectrum = vec![0.0f32; tap.frequency_bin_count()];
        tap.get_float_frequency_data(&mut spectrum);
        let (peak_bin, peak_db) = spectrum
            .iter()
            .copied()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .expect("non-empty spectrum");
        assert_eq!(peak_bin, 32, "expected 1500 hz tone peak at bin 32");
        assert!(peak_db > -20.0, "expected strong peak db, got {peak_db}");
        assert!(
            spectrum[200] < peak_db - 45.0,
            "expected clean noise floor far from peak, got {}",
            spectrum[200]
        );

        let mut byte_freq = vec![0u8; tap.frequency_bin_count()];
        tap.get_byte_frequency_data(&mut byte_freq);
        assert_eq!(byte_freq[32], 255);
        assert_eq!(byte_freq[200], 0);
    }

    #[test]
    fn audio_render_graph_mixes_voices_through_gain_biquad_and_analyser() {
        let rate = 48_000u32;
        let frames = 4096usize;
        let render = AudioRender::default();
        render.set_sample_rate(rate);
        render.set_running(true);

        // mix a 375 hz tone (bin 8) and a 6000 hz tone (bin 128) at unity gain
        let low_tone: Arc<[f32]> = (0..frames)
            .map(|n| (n as f32 * 375.0 * std::f32::consts::TAU / rate as f32).sin())
            .collect();
        let high_tone: Arc<[f32]> = (0..frames)
            .map(|n| (n as f32 * 6000.0 * std::f32::consts::TAU / rate as f32).sin())
            .collect();
        render.play(Voice {
            id: 1,
            channels: vec![low_tone],
            start: 0,
            stop: None,
            position: 0.0,
            end: frames as f64,
            looped: None,
            step: 1.0,
            gain: 1.0,
        });
        render.play(Voice {
            id: 2,
            channels: vec![high_tone],
            start: 0,
            stop: None,
            position: 0.0,
            end: frames as f64,
            looped: None,
            step: 1.0,
            gain: 1.0,
        });

        let analyser = Arc::new(Mutex::new(AnalyserTap::new(1024)));
        analyser.lock().unwrap().set_smoothing_time_constant(0.0);
        let mut graph = AudioGraph::new();
        let mut stage = GainStage::new(0.25);
        stage.ramp_to(0.5, 256);
        graph.push_gain(stage);
        graph.push_biquad(BiquadFilter::new(
            BiquadParams {
                filter_type: BiquadFilterType::Lowpass,
                frequency: 1200.0,
                q: -3.01,
                gain_db: 0.0,
                detune_cents: 0.0,
            },
            rate,
        ));
        graph.push_analyser(analyser.clone());
        graph.set_master_gain(0.8);
        render.set_graph(Some(Arc::new(Mutex::new(graph))));

        let mut out = vec![0.0f32; frames * 2];
        render.render(&mut out, 2);

        let mut spectrum = vec![0.0f32; 512];
        analyser
            .lock()
            .unwrap()
            .get_float_frequency_data(&mut spectrum);
        // 375 hz = bin 8 (retained), 6000 hz = bin 128 (attenuated > 24 db by 1.2 khz lowpass)
        assert!(
            spectrum[8] > spectrum[128] + 24.0,
            "expected lowpass to keep bin 8 ({}) far above bin 128 ({})",
            spectrum[8],
            spectrum[128]
        );
        // master gain (0.8) applied after analyser tap reduces output rms vs pre-master tap
        let tap_rms = analyser.lock().unwrap().rms();
        let tail_rms = rms_of(&out[(frames - 1024) * 2..]);
        assert!(
            (tail_rms / tap_rms - 0.8).abs() < 0.05,
            "expected master gain ratio ~0.8, got tail={tail_rms} tap={tap_rms}"
        );
    }
}
