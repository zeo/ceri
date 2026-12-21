// the sound of a page's audio contexts: voices script started, mixed on a device thread that
// pulls frames, so a busy script thread never starves the speakers

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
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
    muted: bool,
    voices: Vec<Voice>,
    // sounds with a mixer of their own, as captured media elements have
    inputs: Vec<Input>,
    ended: Vec<u32>,
    waker: Option<Waker>,
    scratch: Vec<f32>,
    // a media element's sound, which fills the frames in place of the voices
    feed: Option<Feed>,
    // dsp nodes that voices reach through their sends; one without sends of its own runs
    // over the whole mix
    graph: Option<Arc<Mutex<AudioGraph>>>,
}

impl Default for Mix {
    fn default() -> Self {
        Self {
            frames: 0,
            sample_rate: 48_000,
            running: false,
            muted: false,
            voices: Vec::new(),
            inputs: Vec::new(),
            ended: Vec::new(),
            waker: None,
            scratch: Vec::new(),
            feed: None,
            graph: None,
        }
    }
}

pub(crate) type Feed = Arc<dyn Fn(&mut [f32], usize) + Send + Sync>;

// one path a signal takes: into a graph node's input or, with none, the speakers
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Route {
    pub(crate) node: Option<usize>,
    pub(crate) gain: f32,
    // what the last block ended at, so a change glides over one block
    reached: f32,
}

impl Route {
    pub(crate) fn new(node: Option<usize>, gain: f32) -> Self {
        Self {
            node,
            gain,
            reached: gain,
        }
    }

    fn add(&mut self, block: &[f32], out: &mut [f32], channels: usize) {
        let step = (self.gain - self.reached) / (block.len() / channels).max(1) as f32;
        for (out, block) in out
            .chunks_exact_mut(channels)
            .zip(block.chunks_exact(channels))
        {
            self.reached += step;
            for (out, sample) in out.iter_mut().zip(block) {
                *out += sample * self.reached;
            }
        }
        self.reached = self.gain;
    }
}

// swaps a signal's paths, gliding when only their gains changed
fn redirect(sends: &mut Vec<Route>, mut next: Vec<Route>) {
    if sends.len() == next.len() && sends.iter().zip(&next).all(|(a, b)| a.node == b.node) {
        for (next, last) in next.iter_mut().zip(&*sends) {
            next.reached = last.reached;
        }
    }
    *sends = next;
}

struct Input {
    id: u32,
    render: AudioRender,
    sends: Vec<Route>,
}

// a buffer source playing: where it reads, how fast, and where it goes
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
    pub(crate) sends: Vec<Route>,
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
        let muted = mix.muted;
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
            if muted {
                out.fill(0.0);
            }
            return;
        }
        let base = mix.frames;
        let sample_rate = mix.sample_rate;
        let graph = mix.graph.clone();
        let mut graph = graph
            .as_ref()
            .map(|graph| graph.lock().unwrap_or_else(PoisonError::into_inner));
        if let Some(graph) = &mut graph {
            graph.clear(out.len());
        }
        let Mix {
            voices,
            inputs,
            ended,
            scratch,
            ..
        } = &mut *mix;
        scratch.resize(out.len(), 0.0);
        let mut deliver = |block: &[f32], sends: &mut [Route]| {
            for send in sends {
                match (send.node, &mut graph) {
                    (None, _) => send.add(block, out, channels),
                    (Some(node), Some(graph)) => {
                        if let Some(input) = graph.inputs.get_mut(node) {
                            send.add(block, input, channels);
                        }
                    }
                    (Some(_), None) => {}
                }
            }
        };
        let before = ended.len();
        voices.retain_mut(|voice| {
            scratch.fill(0.0);
            let sounding = voice.play(scratch, channels, base);
            deliver(scratch, &mut voice.sends);
            if !sounding {
                ended.push(voice.id);
            }
            sounding
        });
        for input in inputs {
            input.render.render(scratch, channels);
            deliver(scratch, &mut input.sends);
        }
        let finished = ended.len() > before;
        mix.frames += (out.len() / channels) as u64;
        let waker = if finished { mix.waker.clone() } else { None };
        drop(mix);
        if let Some(graph) = &mut graph {
            graph.process(out, channels, sample_rate);
        }
        if muted {
            out.fill(0.0);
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

    pub(crate) fn set_muted(&self, muted: bool) {
        self.mix().muted = muted;
    }

    pub fn is_running(&self) -> bool {
        self.mix().running
    }

    pub(crate) fn set_feed(&self, feed: Feed) {
        self.mix().feed = Some(feed);
    }

    pub(crate) fn play(&self, voice: Voice) {
        let mut mix = self.mix();
        mix.voices.retain(|playing| playing.id != voice.id);
        mix.voices.push(voice);
    }

    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    // sounds another mixer here until it is detached
    pub(crate) fn attach(&self, id: u32, render: AudioRender, sends: Vec<Route>) {
        let mut mix = self.mix();
        mix.inputs.retain(|input| input.id != id);
        mix.inputs.push(Input { id, render, sends });
    }

    pub(crate) fn detach(&self, id: u32) {
        self.mix().inputs.retain(|input| input.id != id);
    }

    // swaps the graph together with the paths into it, which name its nodes by position
    pub(crate) fn rewire(
        &self,
        graph: Option<Arc<Mutex<AudioGraph>>>,
        mut sends: impl FnMut(u32) -> Vec<Route>,
    ) {
        let mut mix = self.mix();
        mix.graph = graph;
        let Mix { voices, inputs, .. } = &mut *mix;
        let voices = voices.iter_mut().map(|voice| (voice.id, &mut voice.sends));
        let inputs = inputs.iter_mut().map(|input| (input.id, &mut input.sends));
        for (id, paths) in voices.chain(inputs) {
            redirect(paths, sends(id));
        }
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
                *sample += value;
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
                let max_slice = (rate as usize / 10).max(1);
                let mut began = Instant::now();
                let mut done = 0u64;
                let mut scratch = Vec::new();
                while !stopped.load(Ordering::Acquire) {
                    if !render.is_running() {
                        // wait for set_running(true) before anchoring the wall clock so cold startup never drops frames
                        std::thread::park_timeout(Duration::from_millis(1));
                        began = Instant::now();
                        done = 0;
                        continue;
                    }
                    std::thread::park_timeout(TICK);
                    if !render.is_running() {
                        began = Instant::now();
                        done = 0;
                        continue;
                    }
                    let due = (began.elapsed().as_secs_f64() * f64::from(rate)) as u64;
                    let mut remaining = due.saturating_sub(done) as usize;
                    while remaining > 0 && !stopped.load(Ordering::Acquire) && render.is_running() {
                        let take = remaining.min(max_slice);
                        scratch.resize(2 * take, 0.0);
                        render.render(&mut scratch, 2);
                        done += take as u64;
                        remaining -= take;
                    }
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

pub(crate) fn decode(
    bytes: Vec<u8>,
    rate: u32,
    decoder: Option<&dyn crate::video::MediaDecoder>,
) -> Option<Vec<Vec<f32>>> {
    use crate::video::{ContainerDemuxer, ContainerKind, MediaSource};

    let mime = match ContainerDemuxer::detect(&bytes) {
        Some(ContainerKind::Wav) => "audio/wav",
        Some(ContainerKind::Mp4) => "audio/mp4",
        Some(ContainerKind::Webm) => "audio/webm",
        None if bytes.starts_with(b"OggS") => "audio/ogg",
        None if bytes.starts_with(b"ID3") => "audio/mpeg",
        None if bytes.starts_with(b"fLaC") => "audio/flac",
        None => match bytes.as_slice() {
            [0xff, b, ..] if b & 0xf6 == 0xf0 => "audio/aac",
            [0xff, b, ..] if b & 0xe0 == 0xe0 => "audio/mpeg",
            _ => return None,
        },
    };
    let source = MediaSource::Bytes {
        body: bytes.into(),
        mime_type: mime.into(),
    };
    let mut reader = crate::sound::open_reader(&source, decoder).ok()?;
    let info = reader.info();
    let channels = usize::from(info.channels);
    if !(1..=32).contains(&channels) || info.rate == 0 || rate == 0 {
        return None;
    }
    // bound both the decoded recording and its resampled size before allocating
    let frames = (64 * 1024 * 1024) / channels;
    let limit = (frames as u64 * u64::from(info.rate) / u64::from(info.rate.max(rate))) as usize;
    let mut decoded = vec![Vec::new(); channels];
    while let Some(chunk) = reader.read().ok()? {
        if chunk.samples.is_empty() || !chunk.samples.len().is_multiple_of(channels) {
            return None;
        }
        let count = chunk.samples.len() / channels;
        let first = ((-chunk.time * f64::from(info.rate)).round() as usize).min(count);
        if count - first > limit - decoded[0].len() {
            return None;
        }
        for frame in chunk.samples[first * channels..].chunks_exact(channels) {
            for (channel, &sample) in decoded.iter_mut().zip(frame) {
                channel.push(sample);
            }
        }
    }
    if decoded[0].is_empty() {
        return None;
    }
    if info.rate != rate {
        for channel in &mut decoded {
            *channel = resample(channel, info.rate, rate);
        }
    }
    Some(decoded)
}

// band-limited resampling with a Blackman-windowed sinc, whose weights repeat
// once the two rates line up again
fn resample(input: &[f32], from: u32, to: u32) -> Vec<f32> {
    use std::f64::consts::PI;
    const ZEROS: f64 = 16.0;
    let (from, to) = (u64::from(from), u64::from(to));
    let ratio = to as f64 / from as f64;
    let cutoff = ratio.min(1.0);
    let reach = ZEROS / cutoff;
    let side = reach.ceil() as usize;
    let length = (input.len() as f64 * ratio).round() as usize;
    let (mut a, mut b) = (from, to);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    let kernels: Vec<Vec<f32>> = (0..(to / a).min(length as u64))
        .map(|phase| {
            let fraction = (phase * from % to) as f64 / to as f64;
            (0..=2 * side)
                .map(|tap| {
                    let x = tap as f64 - side as f64 - fraction;
                    if x.abs() > reach {
                        return 0.0;
                    }
                    let phase = PI * x * cutoff;
                    let sinc = if phase == 0.0 {
                        1.0
                    } else {
                        phase.sin() / phase
                    };
                    let w = PI * (x / reach + 1.0);
                    let window = 0.42 - 0.5 * w.cos() + 0.08 * (2.0 * w).cos();
                    (sinc * window * cutoff) as f32
                })
                .collect()
        })
        .collect();
    (0..length)
        .map(|index| {
            let kernel = &kernels[index % kernels.len()];
            let center = (index as u64 * from / to) as usize;
            let skip = side.saturating_sub(center);
            input
                .get((center + skip).saturating_sub(side)..)
                .unwrap_or_default()
                .iter()
                .zip(&kernel[skip..])
                .map(|(&sample, &weight)| f64::from(sample) * f64::from(weight))
                .sum::<f64>() as f32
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

fn ifft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    for v in im.iter_mut() {
        *v = -*v;
    }
    fft_radix2(re, im);
    let inv = 1.0 / n as f64;
    for (r, i) in re.iter_mut().zip(im.iter_mut()) {
        *r *= inv;
        *i = -*i * inv;
    }
}

pub const RENDER_QUANTUM_FRAMES: usize = 128;
const MAX_DELAY_LIMIT_SECS: f32 = 180.0;

#[derive(Clone, Debug)]
pub struct StereoPannerNode {
    current: f32,
    target: f32,
    remaining_frames: u32,
}

impl Default for StereoPannerNode {
    fn default() -> Self {
        Self::new(0.0)
    }
}

impl StereoPannerNode {
    pub fn new(pan: f32) -> Self {
        let clamped = if pan.is_finite() {
            pan.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        Self {
            current: clamped,
            target: clamped,
            remaining_frames: 0,
        }
    }

    pub fn pan(&self) -> f32 {
        self.current
    }

    pub fn target(&self) -> f32 {
        self.target
    }

    pub fn set_pan(&mut self, pan: f32) {
        if pan.is_finite() {
            let clamped = pan.clamp(-1.0, 1.0);
            self.current = clamped;
            self.target = clamped;
            self.remaining_frames = 0;
        }
    }

    pub fn ramp_to(&mut self, target: f32, frames: u32) {
        if !target.is_finite() {
            return;
        }
        let clamped = target.clamp(-1.0, 1.0);
        if frames == 0 {
            self.set_pan(clamped);
        } else {
            self.target = clamped;
            self.remaining_frames = frames;
        }
    }

    fn advance_pan(&mut self) -> f32 {
        if self.remaining_frames > 0 {
            let step = (self.target - self.current) / self.remaining_frames as f32;
            self.current = (self.current + step).clamp(-1.0, 1.0);
            self.remaining_frames -= 1;
            if self.remaining_frames == 0 {
                self.current = self.target;
            }
        }
        self.current
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize) {
        if channels < 2 || buffer.is_empty() {
            return;
        }
        // w3c equal-power stereo panning preserves center passthrough and folds opposite side
        for frame in buffer.chunks_exact_mut(channels) {
            let pan = self.advance_pan();
            let (in_l, in_r) = (f64::from(frame[0]), f64::from(frame[1]));
            if pan <= 0.0 {
                let x = f64::from(pan + 1.0);
                let (gain_r, gain_l) = (x * std::f64::consts::FRAC_PI_2).sin_cos();
                frame[0] = (in_l + in_r * gain_l) as f32;
                frame[1] = (in_r * gain_r) as f32;
            } else {
                let x = f64::from(pan);
                let (gain_r, gain_l) = (x * std::f64::consts::FRAC_PI_2).sin_cos();
                frame[0] = (in_l * gain_l) as f32;
                frame[1] = (in_r + in_l * gain_r) as f32;
            }
        }
    }

    pub fn process_mono_to_stereo(&mut self, mono: &[f32], stereo_out: &mut [f32]) {
        let frames = mono.len().min(stereo_out.len() / 2);
        for (idx, &sample) in mono.iter().take(frames).enumerate() {
            let pan = self.advance_pan();
            let x = f64::from(pan + 1.0) * 0.5;
            let (gain_r, gain_l) = (x * std::f64::consts::FRAC_PI_2).sin_cos();
            let s = f64::from(sample);
            stereo_out[idx * 2] = (s * gain_l) as f32;
            stereo_out[idx * 2 + 1] = (s * gain_r) as f32;
        }
    }
}

#[derive(Clone, Debug)]
pub struct DelayNode {
    max_delay_secs: f32,
    current_delay_secs: f32,
    target_delay_secs: f32,
    remaining_frames: u32,
    sample_rate: u32,
    channels: usize,
    // per-channel circular delay line sized to max_samples + 2 for fractional interpolation
    lines: Vec<Vec<f32>>,
    write_pos: usize,
}

impl Default for DelayNode {
    fn default() -> Self {
        Self::new(1.0, 0.0, 48_000)
    }
}

impl DelayNode {
    pub fn new(max_delay_secs: f32, delay_secs: f32, sample_rate: u32) -> Self {
        let max_delay = if max_delay_secs.is_finite() && max_delay_secs > 0.0 {
            max_delay_secs.min(MAX_DELAY_LIMIT_SECS)
        } else {
            1.0
        };
        let delay = if delay_secs.is_finite() {
            delay_secs.clamp(0.0, max_delay)
        } else {
            0.0
        };
        Self {
            max_delay_secs: max_delay,
            current_delay_secs: delay,
            target_delay_secs: delay,
            remaining_frames: 0,
            sample_rate: sample_rate.max(1),
            channels: 0,
            lines: Vec::new(),
            write_pos: 0,
        }
    }

    pub fn max_delay_secs(&self) -> f32 {
        self.max_delay_secs
    }

    pub fn delay_secs(&self) -> f32 {
        self.current_delay_secs
    }

    pub fn set_delay(&mut self, delay_secs: f32) {
        if delay_secs.is_finite() {
            let clamped = delay_secs.clamp(0.0, self.max_delay_secs);
            self.current_delay_secs = clamped;
            self.target_delay_secs = clamped;
            self.remaining_frames = 0;
        }
    }

    pub fn ramp_to(&mut self, target_delay_secs: f32, frames: u32) {
        if !target_delay_secs.is_finite() {
            return;
        }
        let clamped = target_delay_secs.clamp(0.0, self.max_delay_secs);
        if frames == 0 {
            self.set_delay(clamped);
        } else {
            self.target_delay_secs = clamped;
            self.remaining_frames = frames;
        }
    }

    pub fn reset(&mut self) {
        for line in &mut self.lines {
            line.fill(0.0);
        }
        self.write_pos = 0;
    }

    fn ensure_lines(&mut self, channels: usize, sample_rate: u32) {
        let rate = sample_rate.max(1);
        let needed = (f64::from(self.max_delay_secs) * f64::from(rate)).ceil() as usize + 2;
        let line_len = needed.max(2);
        if self.channels != channels
            || self.sample_rate != rate
            || self.lines.first().is_none_or(|line| line.len() != line_len)
        {
            self.channels = channels;
            self.sample_rate = rate;
            self.lines = vec![vec![0.0; line_len]; channels];
            self.write_pos = 0;
        }
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        self.ensure_lines(channels, sample_rate);
        let line_len = self.lines[0].len();
        let max_delay_samples = (line_len - 2) as f64;
        let rate = f64::from(self.sample_rate);
        for frame in buffer.chunks_exact_mut(channels) {
            if self.remaining_frames > 0 {
                let step = (self.target_delay_secs - self.current_delay_secs)
                    / self.remaining_frames as f32;
                self.current_delay_secs =
                    (self.current_delay_secs + step).clamp(0.0, self.max_delay_secs);
                self.remaining_frames -= 1;
                if self.remaining_frames == 0 {
                    self.current_delay_secs = self.target_delay_secs;
                }
            }
            let delay_samples =
                (f64::from(self.current_delay_secs) * rate).clamp(0.0, max_delay_samples);
            let whole = delay_samples.floor() as usize;
            let frac = (delay_samples - whole as f64) as f32;
            let write = self.write_pos;
            let read_a = (write + line_len - whole) % line_len;
            let read_b = (write + line_len - (whole + 1)) % line_len;
            for (sample, line) in frame.iter_mut().zip(self.lines.iter_mut()) {
                line[write] = *sample;
                let a = line[read_a];
                let b = line[read_b];
                *sample = a + (b - a) * frac;
            }
            self.write_pos = (write + 1) % line_len;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DynamicsCompressorParams {
    pub threshold_db: f32,
    pub knee_db: f32,
    pub ratio: f32,
    pub attack_secs: f32,
    pub release_secs: f32,
}

impl Default for DynamicsCompressorParams {
    fn default() -> Self {
        Self {
            threshold_db: -24.0,
            knee_db: 30.0,
            ratio: 12.0,
            attack_secs: 0.003,
            release_secs: 0.25,
        }
    }
}

impl DynamicsCompressorParams {
    fn clamped(self) -> Self {
        let clamp = |v: f32, lo: f32, hi: f32, fallback: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                fallback
            }
        };
        Self {
            threshold_db: clamp(self.threshold_db, -100.0, 0.0, -24.0),
            knee_db: clamp(self.knee_db, 0.0, 40.0, 30.0),
            ratio: clamp(self.ratio, 1.0, 20.0, 12.0),
            attack_secs: clamp(self.attack_secs, 0.0, 1.0, 0.003),
            release_secs: clamp(self.release_secs, 0.0, 1.0, 0.25),
        }
    }
}

#[derive(Clone, Debug)]
pub struct DynamicsCompressorNode {
    params: DynamicsCompressorParams,
    sample_rate: u32,
    attack_coeff: f64,
    release_coeff: f64,
    // smoothed gain reduction in decibels (<= 0.0)
    reduction_db: f64,
}

impl Default for DynamicsCompressorNode {
    fn default() -> Self {
        Self::new(DynamicsCompressorParams::default(), 48_000)
    }
}

impl DynamicsCompressorNode {
    pub fn new(params: DynamicsCompressorParams, sample_rate: u32) -> Self {
        let params = params.clamped();
        let rate = sample_rate.max(1);
        let (attack_coeff, release_coeff) = compressor_ballistics(params, rate);
        Self {
            params,
            sample_rate: rate,
            attack_coeff,
            release_coeff,
            reduction_db: 0.0,
        }
    }

    pub fn params(&self) -> DynamicsCompressorParams {
        self.params
    }

    pub fn set_params(&mut self, params: DynamicsCompressorParams) {
        let clamped = params.clamped();
        if self.params != clamped {
            self.params = clamped;
            let (attack, release) = compressor_ballistics(clamped, self.sample_rate);
            self.attack_coeff = attack;
            self.release_coeff = release;
        }
    }

    pub fn reduction_db(&self) -> f32 {
        self.reduction_db as f32
    }

    pub fn reset(&mut self) {
        self.reduction_db = 0.0;
    }

    pub fn static_reduction_db(&self, input_db: f32) -> f32 {
        compressor_gain_reduction_db(f64::from(input_db), self.params) as f32
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let rate = sample_rate.max(1);
        if self.sample_rate != rate {
            self.sample_rate = rate;
            let (attack, release) = compressor_ballistics(self.params, rate);
            self.attack_coeff = attack;
            self.release_coeff = release;
        }
        for frame in buffer.chunks_exact_mut(channels) {
            let mut peak = 0.0f32;
            for &sample in frame.iter() {
                let mag = sample.abs();
                if mag > peak {
                    peak = mag;
                }
            }
            let target_reduction = if peak <= 1e-10 {
                0.0
            } else {
                let level_db = 20.0 * f64::from(peak).log10();
                compressor_gain_reduction_db(level_db, self.params)
            };
            // lower reduction_db means stronger attenuation, so attack tracks downward movement
            let coeff = if target_reduction < self.reduction_db {
                self.attack_coeff
            } else {
                self.release_coeff
            };
            let next = coeff * self.reduction_db + (1.0 - coeff) * target_reduction;
            self.reduction_db = if next.abs() < 1e-12 { 0.0 } else { next };
            let gain = if self.reduction_db == 0.0 {
                1.0f32
            } else {
                10.0_f64.powf(self.reduction_db / 20.0) as f32
            };
            for sample in frame.iter_mut() {
                *sample *= gain;
            }
        }
    }
}

fn compressor_ballistics(params: DynamicsCompressorParams, sample_rate: u32) -> (f64, f64) {
    let rate = f64::from(sample_rate.max(1));
    let coeff = |secs: f32| {
        if secs <= 0.0 {
            0.0
        } else {
            (-1.0 / (f64::from(secs) * rate)).exp()
        }
    };
    (coeff(params.attack_secs), coeff(params.release_secs))
}

fn compressor_gain_reduction_db(level_db: f64, params: DynamicsCompressorParams) -> f64 {
    let threshold = f64::from(params.threshold_db);
    let knee = f64::from(params.knee_db);
    let ratio = f64::from(params.ratio).max(1.0);
    if !level_db.is_finite() || level_db <= threshold || ratio <= 1.0 {
        return 0.0;
    }
    let excess = level_db - threshold;
    if knee > 0.0 && excess < knee {
        // c1-continuous quadratic soft knee transitioning slope smoothly from 1 to 1/ratio
        ((1.0 / ratio) - 1.0) * excess * excess / (2.0 * knee)
    } else {
        let out_db = threshold + 0.5 * knee + (level_db - (threshold + 0.5 * knee)) / ratio;
        (out_db - level_db).min(0.0)
    }
}

// lock-free single-producer single-consumer sample ring backed by relaxed atomic bit slots
// synchronized via acquire/release on head and tail so audio threads never block or allocate
struct AudioRingShared {
    slots: Box<[AtomicU32]>,
    mask: usize,
    head: AtomicUsize,
    tail: AtomicUsize,
    overflows: AtomicU64,
    underruns: AtomicU64,
}

pub struct AudioRingProducer {
    shared: Arc<AudioRingShared>,
}

pub struct AudioRingConsumer {
    shared: Arc<AudioRingShared>,
}

fn new_audio_ring_buffer(min_capacity_samples: usize) -> (AudioRingProducer, AudioRingConsumer) {
    let cap = min_capacity_samples.clamp(2, 1 << 22).next_power_of_two();
    let slots = (0..cap).map(|_| AtomicU32::new(0)).collect::<Vec<_>>();
    let shared = Arc::new(AudioRingShared {
        slots: slots.into_boxed_slice(),
        mask: cap - 1,
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        overflows: AtomicU64::new(0),
        underruns: AtomicU64::new(0),
    });
    (
        AudioRingProducer {
            shared: shared.clone(),
        },
        AudioRingConsumer { shared },
    )
}

impl AudioRingProducer {
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    pub fn available_write(&self) -> usize {
        let head = self.shared.head.load(Ordering::Acquire);
        let tail = self.shared.tail.load(Ordering::Relaxed);
        self.capacity().saturating_sub(tail.wrapping_sub(head))
    }

    pub fn overflows(&self) -> u64 {
        self.shared.overflows.load(Ordering::Relaxed)
    }

    pub fn push_slice(&mut self, samples: &[f32]) -> usize {
        let head = self.shared.head.load(Ordering::Acquire);
        let tail = self.shared.tail.load(Ordering::Relaxed);
        let free = self.capacity().saturating_sub(tail.wrapping_sub(head));
        let count = samples.len().min(free);
        if count < samples.len() {
            self.shared
                .overflows
                .fetch_add((samples.len() - count) as u64, Ordering::Relaxed);
        }
        let mask = self.shared.mask;
        for (i, &sample) in samples.iter().take(count).enumerate() {
            self.shared.slots[tail.wrapping_add(i) & mask]
                .store(sample.to_bits(), Ordering::Relaxed);
        }
        self.shared
            .tail
            .store(tail.wrapping_add(count), Ordering::Release);
        count
    }
}

impl AudioRingConsumer {
    pub fn capacity(&self) -> usize {
        self.shared.slots.len()
    }

    pub fn available_read(&self) -> usize {
        let tail = self.shared.tail.load(Ordering::Acquire);
        let head = self.shared.head.load(Ordering::Relaxed);
        tail.wrapping_sub(head)
    }

    pub fn underruns(&self) -> u64 {
        self.shared.underruns.load(Ordering::Relaxed)
    }

    pub fn pop_slice(&mut self, out: &mut [f32]) -> usize {
        let tail = self.shared.tail.load(Ordering::Acquire);
        let head = self.shared.head.load(Ordering::Relaxed);
        let available = tail.wrapping_sub(head);
        let count = out.len().min(available);
        if count < out.len() {
            self.shared
                .underruns
                .fetch_add((out.len() - count) as u64, Ordering::Relaxed);
        }
        let mask = self.shared.mask;
        for (i, slot) in out.iter_mut().take(count).enumerate() {
            let bits = self.shared.slots[head.wrapping_add(i) & mask].load(Ordering::Relaxed);
            *slot = f32::from_bits(bits);
        }
        self.shared
            .head
            .store(head.wrapping_add(count), Ordering::Release);
        count
    }

    pub fn mix_add_interleaved(&mut self, out: &mut [f32], gain: f32) -> usize {
        let tail = self.shared.tail.load(Ordering::Acquire);
        let head = self.shared.head.load(Ordering::Relaxed);
        let available = tail.wrapping_sub(head);
        let count = out.len().min(available);
        if count < out.len() {
            self.shared
                .underruns
                .fetch_add((out.len() - count) as u64, Ordering::Relaxed);
        }
        let mask = self.shared.mask;
        let g = if gain.is_finite() { gain } else { 0.0 };
        for (i, slot) in out.iter_mut().take(count).enumerate() {
            let bits = self.shared.slots[head.wrapping_add(i) & mask].load(Ordering::Relaxed);
            *slot += f32::from_bits(bits) * g;
        }
        self.shared
            .head
            .store(head.wrapping_add(count), Ordering::Release);
        count
    }
}

pub trait AudioWorkletProcessor: Send {
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]], sample_rate: u32) -> bool;
}

// processes arbitrary host callbacks in w3c 128-frame planar render quanta without steady-state
// allocations and optionally streams output to a lock-free ring tap
pub struct AudioWorkletNode {
    processor: Box<dyn AudioWorkletProcessor>,
    active: bool,
    channels: usize,
    in_planes: Vec<[f32; RENDER_QUANTUM_FRAMES]>,
    out_planes: Vec<[f32; RENDER_QUANTUM_FRAMES]>,
    in_fill: usize,
    out_ready: Vec<f32>,
    out_read_pos: usize,
    tap: Option<AudioRingProducer>,
}

impl AudioWorkletNode {
    pub fn new(processor: Box<dyn AudioWorkletProcessor>) -> Self {
        Self {
            processor,
            active: true,
            channels: 0,
            in_planes: Vec::new(),
            out_planes: Vec::new(),
            in_fill: 0,
            out_ready: Vec::new(),
            out_read_pos: 0,
            tap: None,
        }
    }

    pub fn with_output_tap(mut self, tap: AudioRingProducer) -> Self {
        self.tap = Some(tap);
        self
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    fn ensure_channels(&mut self, channels: usize) {
        if self.channels != channels {
            self.channels = channels;
            self.in_planes = vec![[0.0; RENDER_QUANTUM_FRAMES]; channels];
            self.out_planes = vec![[0.0; RENDER_QUANTUM_FRAMES]; channels];
            self.in_fill = 0;
            self.out_ready.clear();
            self.out_read_pos = 0;
        }
    }

    fn run_quantum(&mut self, sample_rate: u32) {
        for plane in &mut self.out_planes {
            plane.fill(0.0);
        }
        let in_refs: Vec<&[f32]> = self.in_planes.iter().map(|p| p.as_slice()).collect();
        let mut out_refs: Vec<&mut [f32]> = self
            .out_planes
            .iter_mut()
            .map(|p| p.as_mut_slice())
            .collect();
        self.active = self.processor.process(&in_refs, &mut out_refs, sample_rate);
        if self.out_read_pos >= self.out_ready.len() {
            self.out_ready.clear();
            self.out_read_pos = 0;
        }
        let start = self.out_ready.len();
        self.out_ready
            .reserve(RENDER_QUANTUM_FRAMES * self.channels);
        for frame in 0..RENDER_QUANTUM_FRAMES {
            for ch in 0..self.channels {
                self.out_ready.push(self.out_planes[ch][frame]);
            }
        }
        if let Some(tap) = self.tap.as_mut() {
            tap.push_slice(&self.out_ready[start..]);
        }
    }

    fn run_quantum_in_place(&mut self, block: &mut [f32], channels: usize, sample_rate: u32) {
        for (frame_idx, frame) in block.chunks_exact(channels).enumerate() {
            for (ch, &sample) in frame.iter().enumerate() {
                self.in_planes[ch][frame_idx] = sample;
            }
        }
        for plane in &mut self.out_planes {
            plane.fill(0.0);
        }
        let in_refs: Vec<&[f32]> = self.in_planes.iter().map(|p| p.as_slice()).collect();
        let mut out_refs: Vec<&mut [f32]> = self
            .out_planes
            .iter_mut()
            .map(|p| p.as_mut_slice())
            .collect();
        self.active = self.processor.process(&in_refs, &mut out_refs, sample_rate);
        for (frame_idx, frame) in block.chunks_exact_mut(channels).enumerate() {
            for (ch, slot) in frame.iter_mut().enumerate() {
                *slot = self.out_planes[ch][frame_idx];
            }
        }
        if let Some(tap) = self.tap.as_mut() {
            tap.push_slice(block);
        }
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        if !self.active && self.out_read_pos >= self.out_ready.len() {
            return;
        }
        self.ensure_channels(channels);
        let rate = sample_rate.max(1);
        let quantum_samples = RENDER_QUANTUM_FRAMES * channels;
        // zero-latency fast path when host callbacks align to 128-frame w3c render quanta
        if self.active
            && self.in_fill == 0
            && self.out_read_pos >= self.out_ready.len()
            && buffer.len().is_multiple_of(quantum_samples)
        {
            for block in buffer.chunks_exact_mut(quantum_samples) {
                if !self.active {
                    break;
                }
                self.run_quantum_in_place(block, channels, rate);
            }
            return;
        }
        for frame in buffer.chunks_exact_mut(channels) {
            if self.active {
                for (ch, &sample) in frame.iter().enumerate() {
                    self.in_planes[ch][self.in_fill] = sample;
                }
                self.in_fill += 1;
                if self.in_fill == RENDER_QUANTUM_FRAMES {
                    self.in_fill = 0;
                    self.run_quantum(rate);
                }
            }
            if self.out_read_pos + channels <= self.out_ready.len() {
                frame.copy_from_slice(
                    &self.out_ready[self.out_read_pos..self.out_read_pos + channels],
                );
                self.out_read_pos += channels;
            } else if self.active {
                frame.fill(0.0);
            }
        }
        if self.out_read_pos >= self.out_ready.len() {
            self.out_ready.clear();
            self.out_read_pos = 0;
        } else if self.out_read_pos > RENDER_QUANTUM_FRAMES * channels * 2 {
            self.out_ready.drain(..self.out_read_pos);
            self.out_read_pos = 0;
        }
    }
}

struct WorkletTrack {
    consumer: AudioRingConsumer,
    gain: f32,
    muted: bool,
}

#[derive(Default)]
pub struct AudioWorkletMixer {
    tracks: Vec<WorkletTrack>,
}

impl AudioWorkletMixer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_track(&mut self, consumer: AudioRingConsumer, gain: f32) -> usize {
        let idx = self.tracks.len();
        self.tracks.push(WorkletTrack {
            consumer,
            gain: if gain.is_finite() { gain } else { 1.0 },
            muted: false,
        });
        idx
    }

    pub fn set_track_gain(&mut self, index: usize, gain: f32) {
        if let Some(track) = self.tracks.get_mut(index)
            && gain.is_finite()
        {
            track.gain = gain;
        }
    }

    pub fn set_track_muted(&mut self, index: usize, muted: bool) {
        if let Some(track) = self.tracks.get_mut(index) {
            track.muted = muted;
        }
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    pub fn total_underruns(&self) -> u64 {
        self.tracks.iter().map(|t| t.consumer.underruns()).sum()
    }

    pub fn mix_interleaved(&mut self, buffer: &mut [f32], channels: usize) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let aligned = (buffer.len() / channels) * channels;
        let out = &mut buffer[..aligned];
        for track in &mut self.tracks {
            if track.muted {
                // drain muted track so its ring never stalls the producer thread
                let mut skip = track.consumer.available_read().min(aligned);
                let mut discard = [0.0f32; 256];
                while skip > 0 {
                    let step = skip.min(discard.len());
                    let read = track.consumer.pop_slice(&mut discard[..step]);
                    if read == 0 {
                        break;
                    }
                    skip -= read;
                }
            } else {
                track.consumer.mix_add_interleaved(out, track.gain);
            }
        }
    }
}

const CONVOLVER_BLOCK_SIZE: usize = RENDER_QUANTUM_FRAMES;
const CONVOLVER_FFT_SIZE: usize = CONVOLVER_BLOCK_SIZE * 2;
const CONVOLVER_GAIN_CALIBRATION: f64 = 0.00125;
const CONVOLVER_GAIN_CALIBRATION_SAMPLE_RATE: f64 = 44_100.0;
const CONVOLVER_MIN_POWER: f64 = 0.000125;

#[derive(Clone, Debug)]
struct PartitionedConvolverChannel {
    ir_time0: Vec<f64>,
    ir_parts_re: Vec<f64>,
    ir_parts_im: Vec<f64>,
    num_parts: usize,
    fdl_re: Vec<f64>,
    fdl_im: Vec<f64>,
    fdl_head: usize,
    overlap: Vec<f64>,
    past_tail: Vec<f64>,
    in_buf: Vec<f64>,
    in_fill: usize,
    fft_re: Vec<f64>,
    fft_im: Vec<f64>,
    acc_re: Vec<f64>,
    acc_im: Vec<f64>,
}

impl PartitionedConvolverChannel {
    fn from_ir(ir: &[f32], scale: f64) -> Self {
        let num_parts = ir.len().div_ceil(CONVOLVER_BLOCK_SIZE);
        let ir_time0: Vec<f64> = ir
            .iter()
            .take(CONVOLVER_BLOCK_SIZE)
            .map(|&s| {
                if s.is_finite() {
                    f64::from(s) * scale
                } else {
                    0.0
                }
            })
            .collect();
        let mut ir_parts_re = vec![0.0f64; num_parts * CONVOLVER_FFT_SIZE];
        let mut ir_parts_im = vec![0.0f64; num_parts * CONVOLVER_FFT_SIZE];
        let mut tmp_re = vec![0.0f64; CONVOLVER_FFT_SIZE];
        let mut tmp_im = vec![0.0f64; CONVOLVER_FFT_SIZE];
        for p in 0..num_parts {
            tmp_re.fill(0.0);
            tmp_im.fill(0.0);
            let start = p * CONVOLVER_BLOCK_SIZE;
            let end = (start + CONVOLVER_BLOCK_SIZE).min(ir.len());
            for (dst, &s) in tmp_re.iter_mut().zip(&ir[start..end]) {
                *dst = if s.is_finite() {
                    f64::from(s) * scale
                } else {
                    0.0
                };
            }
            fft_radix2(&mut tmp_re, &mut tmp_im);
            let base = p * CONVOLVER_FFT_SIZE;
            ir_parts_re[base..base + CONVOLVER_FFT_SIZE].copy_from_slice(&tmp_re);
            ir_parts_im[base..base + CONVOLVER_FFT_SIZE].copy_from_slice(&tmp_im);
        }
        Self {
            ir_time0,
            ir_parts_re,
            ir_parts_im,
            num_parts,
            fdl_re: vec![0.0; num_parts * CONVOLVER_FFT_SIZE],
            fdl_im: vec![0.0; num_parts * CONVOLVER_FFT_SIZE],
            fdl_head: 0,
            overlap: vec![0.0; CONVOLVER_BLOCK_SIZE],
            past_tail: vec![0.0; CONVOLVER_BLOCK_SIZE],
            in_buf: vec![0.0; CONVOLVER_BLOCK_SIZE],
            in_fill: 0,
            fft_re: vec![0.0; CONVOLVER_FFT_SIZE],
            fft_im: vec![0.0; CONVOLVER_FFT_SIZE],
            acc_re: vec![0.0; CONVOLVER_FFT_SIZE],
            acc_im: vec![0.0; CONVOLVER_FFT_SIZE],
        }
    }

    fn reset(&mut self) {
        self.fdl_re.fill(0.0);
        self.fdl_im.fill(0.0);
        self.fdl_head = 0;
        self.overlap.fill(0.0);
        self.past_tail.fill(0.0);
        self.in_buf.fill(0.0);
        self.in_fill = 0;
    }

    fn accumulate_partitions(&mut self, start_part: usize) {
        self.acc_re.fill(0.0);
        self.acc_im.fill(0.0);
        for p in start_part..self.num_parts {
            let slot = (self.fdl_head + self.num_parts - p) % self.num_parts;
            let f_base = slot * CONVOLVER_FFT_SIZE;
            let h_base = p * CONVOLVER_FFT_SIZE;
            let xr = &self.fdl_re[f_base..f_base + CONVOLVER_FFT_SIZE];
            let xi = &self.fdl_im[f_base..f_base + CONVOLVER_FFT_SIZE];
            let hr = &self.ir_parts_re[h_base..h_base + CONVOLVER_FFT_SIZE];
            let hi = &self.ir_parts_im[h_base..h_base + CONVOLVER_FFT_SIZE];
            for k in 0..CONVOLVER_FFT_SIZE {
                self.acc_re[k] += xr[k] * hr[k] - xi[k] * hi[k];
                self.acc_im[k] += xr[k] * hi[k] + xi[k] * hr[k];
            }
        }
        ifft_radix2(&mut self.acc_re, &mut self.acc_im);
    }

    fn commit_input_block_and_fft(&mut self) {
        self.fft_re[..CONVOLVER_BLOCK_SIZE].copy_from_slice(&self.in_buf);
        self.fft_re[CONVOLVER_BLOCK_SIZE..].fill(0.0);
        self.fft_im.fill(0.0);
        fft_radix2(&mut self.fft_re, &mut self.fft_im);
        let dst_base = self.fdl_head * CONVOLVER_FFT_SIZE;
        self.fdl_re[dst_base..dst_base + CONVOLVER_FFT_SIZE].copy_from_slice(&self.fft_re);
        self.fdl_im[dst_base..dst_base + CONVOLVER_FFT_SIZE].copy_from_slice(&self.fft_im);
        self.accumulate_partitions(0);
        self.overlap
            .copy_from_slice(&self.acc_re[CONVOLVER_BLOCK_SIZE..CONVOLVER_FFT_SIZE]);
        self.fdl_head = (self.fdl_head + 1) % self.num_parts;
        self.in_fill = 0;
    }

    fn process_block(&mut self, input: &[f32], output: &mut [f32], accumulate: bool) {
        let len = input.len().min(output.len());
        if self.num_parts == 0 {
            if !accumulate {
                output[..len].fill(0.0);
            }
            return;
        }
        let mut pos = 0usize;
        while pos < len {
            let rem = len - pos;
            if self.in_fill == 0 && rem >= CONVOLVER_BLOCK_SIZE {
                // aligned quantum fast path runs one forward fft, partition mac, and one inverse fft
                for i in 0..CONVOLVER_BLOCK_SIZE {
                    let s = input[pos + i];
                    self.fft_re[i] = if s.is_finite() { f64::from(s) } else { 0.0 };
                }
                self.fft_re[CONVOLVER_BLOCK_SIZE..].fill(0.0);
                self.fft_im.fill(0.0);
                fft_radix2(&mut self.fft_re, &mut self.fft_im);
                let dst_base = self.fdl_head * CONVOLVER_FFT_SIZE;
                self.fdl_re[dst_base..dst_base + CONVOLVER_FFT_SIZE].copy_from_slice(&self.fft_re);
                self.fdl_im[dst_base..dst_base + CONVOLVER_FFT_SIZE].copy_from_slice(&self.fft_im);
                self.accumulate_partitions(0);
                for i in 0..CONVOLVER_BLOCK_SIZE {
                    let y = (self.acc_re[i] + self.overlap[i]) as f32;
                    if accumulate {
                        output[pos + i] += y;
                    } else {
                        output[pos + i] = y;
                    }
                    self.overlap[i] = self.acc_re[CONVOLVER_BLOCK_SIZE + i];
                }
                self.fdl_head = (self.fdl_head + 1) % self.num_parts;
                pos += CONVOLVER_BLOCK_SIZE;
                continue;
            }
            if self.in_fill == 0 {
                if self.num_parts > 1 {
                    self.accumulate_partitions(1);
                    for i in 0..CONVOLVER_BLOCK_SIZE {
                        self.past_tail[i] = self.overlap[i] + self.acc_re[i];
                    }
                } else {
                    self.past_tail.copy_from_slice(&self.overlap);
                }
            }
            let take = rem.min(CONVOLVER_BLOCK_SIZE - self.in_fill);
            let h0_len = self.ir_time0.len();
            for step in 0..take {
                let k = self.in_fill;
                let s = input[pos + step];
                self.in_buf[k] = if s.is_finite() { f64::from(s) } else { 0.0 };
                let taps = (k + 1).min(h0_len);
                let mut direct = 0.0f64;
                for r in 0..taps {
                    direct += self.in_buf[k - r] * self.ir_time0[r];
                }
                let y = (self.past_tail[k] + direct) as f32;
                if accumulate {
                    output[pos + step] += y;
                } else {
                    output[pos + step] = y;
                }
                self.in_fill += 1;
            }
            pos += take;
            if self.in_fill == CONVOLVER_BLOCK_SIZE {
                self.commit_input_block_and_fft();
            }
        }
    }
}

fn convolver_normalization_scale(channels: &[Vec<f32>], sample_rate: u32) -> f64 {
    let num_channels = channels.len();
    let length = channels.first().map_or(0, Vec::len);
    if num_channels == 0 || length == 0 {
        return 1.0;
    }
    let mut power = 0.0f64;
    for ch in channels {
        let mut ch_power = 0.0f64;
        for &s in ch {
            let v = f64::from(s);
            ch_power += v * v;
        }
        power += ch_power;
    }
    let mut rms = (power / (num_channels * length) as f64).sqrt();
    if !rms.is_finite() || rms < CONVOLVER_MIN_POWER {
        rms = CONVOLVER_MIN_POWER;
    }
    let mut scale = (1.0 / rms) * CONVOLVER_GAIN_CALIBRATION;
    if sample_rate > 0 {
        scale *= CONVOLVER_GAIN_CALIBRATION_SAMPLE_RATE / f64::from(sample_rate);
    }
    if num_channels == 4 {
        scale *= 0.5;
    }
    scale
}

#[derive(Clone, Debug)]
pub struct ConvolverNode {
    normalize: bool,
    ir_channels: Vec<Vec<f32>>,
    ir_sample_rate: u32,
    scale: f64,
    convolvers: Vec<PartitionedConvolverChannel>,
    scratch_in_l: Vec<f32>,
    scratch_in_r: Vec<f32>,
    scratch_out_l: Vec<f32>,
    scratch_out_r: Vec<f32>,
}

impl Default for ConvolverNode {
    fn default() -> Self {
        Self::new()
    }
}

impl ConvolverNode {
    pub fn new() -> Self {
        Self {
            normalize: true,
            ir_channels: Vec::new(),
            ir_sample_rate: 48_000,
            scale: 1.0,
            convolvers: Vec::new(),
            scratch_in_l: Vec::new(),
            scratch_in_r: Vec::new(),
            scratch_out_l: Vec::new(),
            scratch_out_r: Vec::new(),
        }
    }

    pub fn set_impulse_response(
        &mut self,
        channels: Vec<Vec<f32>>,
        sample_rate: u32,
    ) -> Result<(), String> {
        if !matches!(channels.len(), 1 | 2 | 4) {
            return Err(format!(
                "convolver impulse response must have 1, 2, or 4 channels, got {}",
                channels.len()
            ));
        }
        if sample_rate == 0 {
            return Err("convolver impulse response sample_rate must be non-zero".to_string());
        }
        let len = channels[0].len();
        if len == 0 || channels.iter().any(|c| c.len() != len) {
            return Err(
                "convolver impulse response channels must have equal non-zero length".into(),
            );
        }
        self.ir_channels = channels;
        self.ir_sample_rate = sample_rate;
        self.rebuild_convolvers();
        Ok(())
    }

    pub fn clear_impulse_response(&mut self) {
        self.ir_channels.clear();
        self.convolvers.clear();
        self.scale = 1.0;
    }

    pub fn set_normalize(&mut self, normalize: bool) {
        if self.normalize != normalize {
            self.normalize = normalize;
            if !self.ir_channels.is_empty() {
                self.rebuild_convolvers();
            }
        }
    }

    pub fn normalize(&self) -> bool {
        self.normalize
    }

    pub fn normalization_scale(&self) -> f32 {
        self.scale as f32
    }

    pub fn ir_channel_count(&self) -> usize {
        self.ir_channels.len()
    }

    pub fn reset(&mut self) {
        for conv in &mut self.convolvers {
            conv.reset();
        }
    }

    fn rebuild_convolvers(&mut self) {
        self.scale = if self.normalize {
            convolver_normalization_scale(&self.ir_channels, self.ir_sample_rate)
        } else {
            1.0
        };
        self.convolvers.clear();
        match self.ir_channels.len() {
            1 => {
                // duplicate mono kernel state so stereo l/r inputs never share delay history
                self.convolvers.push(PartitionedConvolverChannel::from_ir(
                    &self.ir_channels[0],
                    self.scale,
                ));
                self.convolvers.push(PartitionedConvolverChannel::from_ir(
                    &self.ir_channels[0],
                    self.scale,
                ));
            }
            2 => {
                self.convolvers.push(PartitionedConvolverChannel::from_ir(
                    &self.ir_channels[0],
                    self.scale,
                ));
                self.convolvers.push(PartitionedConvolverChannel::from_ir(
                    &self.ir_channels[1],
                    self.scale,
                ));
            }
            4 => {
                for ch in &self.ir_channels {
                    self.convolvers
                        .push(PartitionedConvolverChannel::from_ir(ch, self.scale));
                }
            }
            _ => {}
        }
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let frames = buffer.len() / channels;
        if frames == 0 {
            return;
        }
        if self.convolvers.is_empty() {
            buffer.fill(0.0);
            return;
        }
        self.scratch_in_l.resize(frames, 0.0);
        self.scratch_out_l.resize(frames, 0.0);
        if channels == 1 {
            self.scratch_in_l.copy_from_slice(&buffer[..frames]);
            match self.ir_channels.len() {
                1 | 2 => {
                    self.convolvers[0].process_block(
                        &self.scratch_in_l,
                        &mut self.scratch_out_l,
                        false,
                    );
                    buffer[..frames].copy_from_slice(&self.scratch_out_l);
                }
                4 => {
                    // 4-channel true-stereo matrix on mono input sums l->l and r->l paths equally
                    self.scratch_out_r.resize(frames, 0.0);
                    self.convolvers[0].process_block(
                        &self.scratch_in_l,
                        &mut self.scratch_out_l,
                        false,
                    );
                    self.convolvers[2].process_block(
                        &self.scratch_in_l,
                        &mut self.scratch_out_l,
                        true,
                    );
                    self.convolvers[1].process_block(
                        &self.scratch_in_l,
                        &mut self.scratch_out_r,
                        false,
                    );
                    self.convolvers[3].process_block(
                        &self.scratch_in_l,
                        &mut self.scratch_out_r,
                        true,
                    );
                    for (dst, (&l, &r)) in buffer
                        .iter_mut()
                        .take(frames)
                        .zip(self.scratch_out_l.iter().zip(&self.scratch_out_r))
                    {
                        *dst = 0.5 * (l + r);
                    }
                }
                _ => buffer.fill(0.0),
            }
            return;
        }

        self.scratch_in_r.resize(frames, 0.0);
        self.scratch_out_r.resize(frames, 0.0);
        for f in 0..frames {
            self.scratch_in_l[f] = buffer[f * channels];
            self.scratch_in_r[f] = buffer[f * channels + 1];
        }
        match self.ir_channels.len() {
            1 | 2 => {
                self.convolvers[0].process_block(
                    &self.scratch_in_l,
                    &mut self.scratch_out_l,
                    false,
                );
                self.convolvers[1].process_block(
                    &self.scratch_in_r,
                    &mut self.scratch_out_r,
                    false,
                );
            }
            4 => {
                // true-stereo 2x2 matrix: out_l = in_l*ir0 + in_r*ir2, out_r = in_l*ir1 + in_r*ir3
                self.convolvers[0].process_block(
                    &self.scratch_in_l,
                    &mut self.scratch_out_l,
                    false,
                );
                self.convolvers[2].process_block(&self.scratch_in_r, &mut self.scratch_out_l, true);
                self.convolvers[1].process_block(
                    &self.scratch_in_l,
                    &mut self.scratch_out_r,
                    false,
                );
                self.convolvers[3].process_block(&self.scratch_in_r, &mut self.scratch_out_r, true);
            }
            _ => {
                self.scratch_out_l.fill(0.0);
                self.scratch_out_r.fill(0.0);
            }
        }
        for f in 0..frames {
            let base = f * channels;
            buffer[base] = self.scratch_out_l[f];
            buffer[base + 1] = self.scratch_out_r[f];
            for ch in 2..channels {
                buffer[base + ch] = 0.0;
            }
        }
    }
}

const HALF_BAND_TAPS: usize = 63;
const HALF_BAND_CENTER: usize = HALF_BAND_TAPS / 2;

fn half_band_taps() -> &'static [f64; HALF_BAND_TAPS] {
    static TAPS: std::sync::OnceLock<[f64; HALF_BAND_TAPS]> = std::sync::OnceLock::new();
    TAPS.get_or_init(|| {
        let mut h = [0.0f64; HALF_BAND_TAPS];
        let denom = (HALF_BAND_TAPS - 1) as f64;
        let mut odd_n_sum = 0.0f64;
        for (k, tap) in h.iter_mut().enumerate() {
            let n = k as isize - HALF_BAND_CENTER as isize;
            if n == 0 {
                *tap = 0.5;
            } else if n % 2 != 0 {
                let nf = n as f64;
                let sinc = (std::f64::consts::FRAC_PI_2 * nf).sin() / (std::f64::consts::PI * nf);
                let phase = std::f64::consts::TAU * (k as f64) / denom;
                let win = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
                *tap = sinc * win;
                odd_n_sum += *tap;
            }
        }
        // normalize odd-n branch to 0.5 so both 2x polyphase subfilters hold exact unity dc gain
        let fix = 0.5 / odd_n_sum;
        for (k, tap) in h.iter_mut().enumerate() {
            let n = k as isize - HALF_BAND_CENTER as isize;
            if n != 0 && n % 2 != 0 {
                *tap *= fix;
            }
        }
        h
    })
}

#[derive(Clone, Debug)]
struct HalfBandFir {
    ring: [f64; 64],
    pos: usize,
}

impl Default for HalfBandFir {
    fn default() -> Self {
        Self {
            ring: [0.0; 64],
            pos: 0,
        }
    }
}

impl HalfBandFir {
    fn reset(&mut self) {
        self.ring.fill(0.0);
        self.pos = 0;
    }

    fn push(&mut self, sample: f64) {
        self.ring[self.pos] = sample;
        self.pos = (self.pos + 1) & 63;
    }

    fn convolve(&self, taps: &[f64; HALF_BAND_TAPS]) -> f64 {
        let mut sum = 0.0f64;
        for (k, &tap) in taps.iter().enumerate() {
            if tap != 0.0 {
                let idx = self.pos.wrapping_sub(1 + k) & 63;
                sum += tap * self.ring[idx];
            }
        }
        sum
    }

    fn upsample_2x(&mut self, x: f64, taps: &[f64; HALF_BAND_TAPS]) -> [f64; 2] {
        self.push(2.0 * x);
        let y0 = self.convolve(taps);
        self.push(0.0);
        let y1 = self.convolve(taps);
        [y0, y1]
    }

    fn downsample_2x(&mut self, pair: [f64; 2], taps: &[f64; HALF_BAND_TAPS]) -> f64 {
        self.push(pair[0]);
        self.push(pair[1]);
        self.convolve(taps)
    }
}

#[derive(Clone, Debug, Default)]
struct WaveShaperChannelState {
    up1: HalfBandFir,
    up2: HalfBandFir,
    down2: HalfBandFir,
    down1: HalfBandFir,
}

impl WaveShaperChannelState {
    fn reset(&mut self) {
        self.up1.reset();
        self.up2.reset();
        self.down2.reset();
        self.down1.reset();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WaveShaperOversample {
    #[default]
    None,
    X2,
    X4,
}

#[derive(Clone, Debug, Default)]
pub struct WaveShaperNode {
    curve: Option<Vec<f32>>,
    oversample: WaveShaperOversample,
    states: Vec<WaveShaperChannelState>,
}

impl WaveShaperNode {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_curve(&mut self, curve: Option<Vec<f32>>) -> Result<(), String> {
        if let Some(ref c) = curve
            && c.len() < 2
        {
            return Err("waveshaper curve must have at least 2 entries".to_string());
        }
        self.curve = curve;
        Ok(())
    }

    pub fn curve(&self) -> Option<&[f32]> {
        self.curve.as_deref()
    }

    pub fn set_oversample(&mut self, oversample: WaveShaperOversample) {
        if self.oversample != oversample {
            self.oversample = oversample;
            self.reset();
        }
    }

    pub fn oversample(&self) -> WaveShaperOversample {
        self.oversample
    }

    pub fn reset(&mut self) {
        for state in &mut self.states {
            state.reset();
        }
    }

    fn eval_curve(curve: &[f32], x: f64) -> f64 {
        let last = (curve.len() - 1) as f64;
        let x = if x.is_finite() { x } else { 0.0 };
        let v = last * 0.5 * (x + 1.0);
        if v <= 0.0 {
            f64::from(curve[0])
        } else if v >= last {
            f64::from(curve[curve.len() - 1])
        } else {
            let k = v.floor() as usize;
            let frac = v - k as f64;
            let a = f64::from(curve[k]);
            let b = f64::from(curve[k + 1]);
            a + (b - a) * frac
        }
    }

    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize) {
        let Some(ref curve) = self.curve else {
            return;
        };
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let frames = buffer.len() / channels;
        if self.oversample == WaveShaperOversample::None {
            for sample in &mut buffer[..frames * channels] {
                *sample = Self::eval_curve(curve, f64::from(*sample)) as f32;
            }
            return;
        }
        if self.states.len() < channels {
            self.states
                .resize_with(channels, WaveShaperChannelState::default);
        }
        let taps = half_band_taps();
        match self.oversample {
            WaveShaperOversample::None => {}
            WaveShaperOversample::X2 => {
                for f in 0..frames {
                    let base = f * channels;
                    for ch in 0..channels {
                        let st = &mut self.states[ch];
                        let x = f64::from(buffer[base + ch]);
                        let up = st.up1.upsample_2x(x, taps);
                        let shaped = [
                            Self::eval_curve(curve, up[0]),
                            Self::eval_curve(curve, up[1]),
                        ];
                        buffer[base + ch] = st.down1.downsample_2x(shaped, taps) as f32;
                    }
                }
            }
            WaveShaperOversample::X4 => {
                for f in 0..frames {
                    let base = f * channels;
                    for ch in 0..channels {
                        let st = &mut self.states[ch];
                        let x = f64::from(buffer[base + ch]);
                        let u2 = st.up1.upsample_2x(x, taps);
                        let u4a = st.up2.upsample_2x(u2[0], taps);
                        let s4a = [
                            Self::eval_curve(curve, u4a[0]),
                            Self::eval_curve(curve, u4a[1]),
                        ];
                        let d2a = st.down2.downsample_2x(s4a, taps);
                        let u4b = st.up2.upsample_2x(u2[1], taps);
                        let s4b = [
                            Self::eval_curve(curve, u4b[0]),
                            Self::eval_curve(curve, u4b[1]),
                        ];
                        let d2b = st.down2.downsample_2x(s4b, taps);
                        buffer[base + ch] = st.down1.downsample_2x([d2a, d2b], taps) as f32;
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AudioDeviceDirection {
    Input,
    Output,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioDeviceDescriptor {
    pub id: String,
    pub name: String,
    pub direction: AudioDeviceDirection,
    pub sample_rate: u32,
    pub channels: u16,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioDeviceHotplugEvent {
    Added(AudioDeviceDescriptor),
    Removed {
        id: String,
        direction: AudioDeviceDirection,
    },
    DefaultChanged {
        id: Option<String>,
        direction: AudioDeviceDirection,
    },
    FormatChanged {
        id: String,
        direction: AudioDeviceDirection,
        sample_rate: u32,
        channels: u16,
    },
}

type HotplugListener = Arc<dyn Fn(&AudioDeviceHotplugEvent) + Send + Sync>;

#[derive(Default)]
struct DeviceRegistryState {
    devices: Vec<AudioDeviceDescriptor>,
    next_token: u64,
    listeners: Vec<(u64, HotplugListener)>,
}

// tracks live input/output audio endpoints and emits deterministic hotplug diffs
#[derive(Clone, Default)]
pub struct AudioDeviceRegistry {
    state: Arc<Mutex<DeviceRegistryState>>,
}

impl AudioDeviceRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, DeviceRegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn devices(&self, direction: Option<AudioDeviceDirection>) -> Vec<AudioDeviceDescriptor> {
        let state = self.lock();
        state
            .devices
            .iter()
            .filter(|d| direction.is_none_or(|dir| d.direction == dir))
            .cloned()
            .collect()
    }

    pub fn default_device(&self, direction: AudioDeviceDirection) -> Option<AudioDeviceDescriptor> {
        let state = self.lock();
        state
            .devices
            .iter()
            .find(|d| d.direction == direction && d.is_default)
            .or_else(|| state.devices.iter().find(|d| d.direction == direction))
            .cloned()
    }

    pub fn subscribe(
        &self,
        listener: impl Fn(&AudioDeviceHotplugEvent) + Send + Sync + 'static,
    ) -> u64 {
        let mut state = self.lock();
        state.next_token = state.next_token.wrapping_add(1).max(1);
        let token = state.next_token;
        state.listeners.push((token, Arc::new(listener)));
        token
    }

    pub fn unsubscribe(&self, token: u64) -> bool {
        let mut state = self.lock();
        let before = state.listeners.len();
        state.listeners.retain(|(id, _)| *id != token);
        state.listeners.len() != before
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn reconcile_devices(
        &self,
        snapshot: Vec<AudioDeviceDescriptor>,
    ) -> Vec<AudioDeviceHotplugEvent> {
        let (events, callbacks) = {
            let mut state = self.lock();
            let mut events = Vec::new();
            let default_for = |list: &[AudioDeviceDescriptor], dir: AudioDeviceDirection| {
                list.iter()
                    .find(|d| d.direction == dir && d.is_default)
                    .or_else(|| list.iter().find(|d| d.direction == dir))
                    .map(|d| d.id.clone())
            };
            let prev_in_def = default_for(&state.devices, AudioDeviceDirection::Input);
            let prev_out_def = default_for(&state.devices, AudioDeviceDirection::Output);

            for old in &state.devices {
                if !snapshot
                    .iter()
                    .any(|cur| cur.id == old.id && cur.direction == old.direction)
                {
                    events.push(AudioDeviceHotplugEvent::Removed {
                        id: old.id.clone(),
                        direction: old.direction,
                    });
                }
            }
            for cur in &snapshot {
                if let Some(old) = state
                    .devices
                    .iter()
                    .find(|o| o.id == cur.id && o.direction == cur.direction)
                {
                    if old.sample_rate != cur.sample_rate || old.channels != cur.channels {
                        events.push(AudioDeviceHotplugEvent::FormatChanged {
                            id: cur.id.clone(),
                            direction: cur.direction,
                            sample_rate: cur.sample_rate,
                            channels: cur.channels,
                        });
                    }
                } else {
                    events.push(AudioDeviceHotplugEvent::Added(cur.clone()));
                }
            }
            let next_in_def = default_for(&snapshot, AudioDeviceDirection::Input);
            let next_out_def = default_for(&snapshot, AudioDeviceDirection::Output);
            if prev_in_def != next_in_def {
                events.push(AudioDeviceHotplugEvent::DefaultChanged {
                    id: next_in_def,
                    direction: AudioDeviceDirection::Input,
                });
            }
            if prev_out_def != next_out_def {
                events.push(AudioDeviceHotplugEvent::DefaultChanged {
                    id: next_out_def,
                    direction: AudioDeviceDirection::Output,
                });
            }
            state.devices = snapshot;
            let callbacks: Vec<HotplugListener> =
                state.listeners.iter().map(|(_, cb)| cb.clone()).collect();
            (events, callbacks)
        };
        for event in &events {
            for cb in &callbacks {
                cb(event);
            }
        }
        events
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioCaptureConfig {
    pub device_id: Option<String>,
    pub sample_rate: u32,
    pub channels: u16,
    pub ring_capacity_frames: usize,
    pub gain: f32,
    pub muted: bool,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            sample_rate: 48_000,
            channels: 2,
            ring_capacity_frames: 4096,
            gain: 1.0,
            muted: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioCaptureTelemetry {
    pub frames_captured: u64,
    pub frames_read: u64,
    pub overflow_samples: u64,
    pub underrun_samples: u64,
    pub peak_level: f32,
    pub rms_level: f32,
    pub hotplug_rebinds: u64,
    pub active: bool,
}

struct CaptureSharedStats {
    frames_captured: AtomicU64,
    frames_read: AtomicU64,
    peak_bits: AtomicU32,
    rms_bits: AtomicU32,
    hotplug_rebinds: AtomicU64,
    active: AtomicBool,
}

impl Default for CaptureSharedStats {
    fn default() -> Self {
        Self {
            frames_captured: AtomicU64::new(0),
            frames_read: AtomicU64::new(0),
            peak_bits: AtomicU32::new(0.0f32.to_bits()),
            rms_bits: AtomicU32::new(0.0f32.to_bits()),
            hotplug_rebinds: AtomicU64::new(0),
            active: AtomicBool::new(true),
        }
    }
}

// real-time producer side of host audio capture writing interleaved pcm into a lock-free ring
pub struct AudioCaptureFeed {
    producer: AudioRingProducer,
    channels: usize,
    stats: Arc<CaptureSharedStats>,
}

impl AudioCaptureFeed {
    pub fn push_interleaved(&mut self, samples: &[f32]) -> usize {
        if self.channels == 0 || samples.is_empty() {
            return 0;
        }
        let aligned = (samples.len() / self.channels) * self.channels;
        if aligned == 0 {
            return 0;
        }
        let slice = &samples[..aligned];
        let mut peak = 0.0f32;
        let mut sum_sq = 0.0f64;
        for &s in slice {
            let v = if s.is_finite() { s } else { 0.0 };
            let mag = v.abs();
            if mag > peak {
                peak = mag;
            }
            sum_sq += f64::from(v) * f64::from(v);
        }
        let rms = (sum_sq / slice.len() as f64).sqrt() as f32;
        self.stats
            .peak_bits
            .store(peak.to_bits(), Ordering::Relaxed);
        self.stats.rms_bits.store(rms.to_bits(), Ordering::Relaxed);
        let written = self.producer.push_slice(slice);
        self.stats
            .frames_captured
            .fetch_add((written / self.channels) as u64, Ordering::Relaxed);
        written
    }

    pub fn overflows(&self) -> u64 {
        self.producer.overflows()
    }

    pub fn set_active(&self, active: bool) {
        self.stats.active.store(active, Ordering::Release);
    }
}

// host microphone / loopback capture stream backed by a lock-free spsc sample ring
pub struct HostAudioCapture {
    config: AudioCaptureConfig,
    consumer: AudioRingConsumer,
    stats: Arc<CaptureSharedStats>,
}

impl HostAudioCapture {
    pub fn open(config: AudioCaptureConfig) -> Result<(Self, AudioCaptureFeed), String> {
        if !(8_000..=384_000).contains(&config.sample_rate) {
            return Err(format!(
                "audio capture sample_rate {} outside 8000..=384000",
                config.sample_rate
            ));
        }
        if !(1..=8).contains(&config.channels) {
            return Err(format!(
                "audio capture channels {} outside 1..=8",
                config.channels
            ));
        }
        let channels = usize::from(config.channels);
        let cap_samples = config
            .ring_capacity_frames
            .max(RENDER_QUANTUM_FRAMES)
            .checked_mul(channels)
            .ok_or_else(|| "audio capture ring capacity overflow".to_string())?;
        let (producer, consumer) = new_audio_ring_buffer(cap_samples);
        let stats = Arc::new(CaptureSharedStats::default());
        let feed = AudioCaptureFeed {
            producer,
            channels,
            stats: stats.clone(),
        };
        let capture = Self {
            config,
            consumer,
            stats,
        };
        Ok((capture, feed))
    }

    pub fn config(&self) -> &AudioCaptureConfig {
        &self.config
    }

    pub fn set_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.config.gain = gain;
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.config.muted = muted;
    }

    pub fn available_frames(&self) -> usize {
        self.consumer.available_read() / usize::from(self.config.channels).max(1)
    }

    pub fn read_interleaved(&mut self, out: &mut [f32]) -> usize {
        let channels = usize::from(self.config.channels).max(1);
        let aligned = (out.len() / channels) * channels;
        if aligned == 0 {
            return 0;
        }
        let target = &mut out[..aligned];
        let read = self.consumer.pop_slice(target);
        if read < aligned {
            target[read..].fill(0.0);
        }
        if self.config.muted {
            target[..read].fill(0.0);
        } else if (self.config.gain - 1.0).abs() > f32::EPSILON {
            let g = self.config.gain;
            for sample in &mut target[..read] {
                *sample *= g;
            }
        }
        let frames = read / channels;
        self.stats
            .frames_read
            .fetch_add(frames as u64, Ordering::Relaxed);
        frames
    }

    pub fn handle_hotplug(&mut self, event: &AudioDeviceHotplugEvent) -> bool {
        match event {
            AudioDeviceHotplugEvent::Removed {
                id,
                direction: AudioDeviceDirection::Input,
            } => {
                if self.config.device_id.as_deref() == Some(id.as_str()) {
                    // fall back to system default input when a pinned capture device disconnects
                    self.config.device_id = None;
                    self.stats.hotplug_rebinds.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                false
            }
            AudioDeviceHotplugEvent::DefaultChanged {
                id,
                direction: AudioDeviceDirection::Input,
            } => {
                if self.config.device_id.is_none() {
                    self.stats.active.store(id.is_some(), Ordering::Release);
                    self.stats.hotplug_rebinds.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                false
            }
            AudioDeviceHotplugEvent::FormatChanged {
                id,
                direction: AudioDeviceDirection::Input,
                sample_rate,
                channels,
            } => {
                let matches = self.config.device_id.as_deref().is_none_or(|d| d == id);
                if matches && (8_000..=384_000).contains(sample_rate) && (1..=8).contains(channels)
                {
                    self.config.sample_rate = *sample_rate;
                    self.config.channels = *channels;
                    self.stats.hotplug_rebinds.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    pub fn telemetry(&self) -> AudioCaptureTelemetry {
        AudioCaptureTelemetry {
            frames_captured: self.stats.frames_captured.load(Ordering::Relaxed),
            frames_read: self.stats.frames_read.load(Ordering::Relaxed),
            overflow_samples: self.consumer.shared.overflows.load(Ordering::Relaxed),
            underrun_samples: self.consumer.underruns(),
            peak_level: f32::from_bits(self.stats.peak_bits.load(Ordering::Relaxed)),
            rms_level: f32::from_bits(self.stats.rms_bits.load(Ordering::Relaxed)),
            hotplug_rebinds: self.stats.hotplug_rebinds.load(Ordering::Relaxed),
            active: self.stats.active.load(Ordering::Acquire),
        }
    }

    pub fn into_consumer(self) -> AudioRingConsumer {
        self.consumer
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DriftControlConfig {
    pub nominal_in_rate: f64,
    pub nominal_out_rate: f64,
    pub channels: usize,
    pub target_fill_frames: usize,
    pub max_drift_ppm: f64,
    pub kp: f64,
    pub ki: f64,
}

impl DriftControlConfig {
    pub fn new(nominal_in_rate: u32, nominal_out_rate: u32, channels: usize) -> Self {
        Self {
            nominal_in_rate: f64::from(nominal_in_rate.max(1)),
            nominal_out_rate: f64::from(nominal_out_rate.max(1)),
            channels: channels.clamp(1, 8),
            target_fill_frames: 512,
            max_drift_ppm: 5_000.0,
            kp: 40_000.0,
            ki: 250.0,
        }
    }
}

// fractional cubic hermite resampler with bounded pi clock-drift control for audio worklets
pub struct DriftSafeResampler {
    config: DriftControlConfig,
    nominal_ratio: f64,
    drift_ppm: f64,
    integral_err: f64,
    phase: f64,
    // buffered input frames stored as interleaved samples with a 2-frame lookbehind prefix
    queue: Vec<f32>,
    read_frame: usize,
    primed: bool,
    underruns: u64,
}

impl DriftSafeResampler {
    pub fn new(config: DriftControlConfig) -> Result<Self, String> {
        if !config.nominal_in_rate.is_finite()
            || !config.nominal_out_rate.is_finite()
            || config.nominal_in_rate <= 0.0
            || config.nominal_out_rate <= 0.0
        {
            return Err("resampler rates must be finite and positive".to_string());
        }
        if !(1..=8).contains(&config.channels) {
            return Err(format!(
                "resampler channels {} outside 1..=8",
                config.channels
            ));
        }
        let channels = config.channels;
        let nominal_ratio = config.nominal_in_rate / config.nominal_out_rate;
        let mut queue = Vec::with_capacity(config.target_fill_frames.max(256) * 4 * channels);
        // seed 1 lookbehind frame so index 1 aligns with input frame 0 for 4-point hermite taps
        queue.resize(channels, 0.0);
        Ok(Self {
            config,
            nominal_ratio,
            drift_ppm: 0.0,
            integral_err: 0.0,
            phase: 0.0,
            queue,
            read_frame: 1,
            primed: false,
            underruns: 0,
        })
    }

    pub fn channels(&self) -> usize {
        self.config.channels
    }

    pub fn buffered_frames(&self) -> usize {
        let total = self.queue.len() / self.config.channels;
        total.saturating_sub(self.read_frame)
    }

    pub fn drift_ppm(&self) -> f64 {
        self.drift_ppm
    }

    pub fn effective_ratio(&self) -> f64 {
        self.nominal_ratio * (1.0 + self.drift_ppm * 1e-6)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns
    }

    pub fn push_input_interleaved(&mut self, samples: &[f32]) {
        let ch = self.config.channels;
        let aligned = (samples.len() / ch) * ch;
        if aligned == 0 {
            return;
        }
        if !self.primed {
            // seed lookbehind frame with first incoming sample to avoid startup step impulse
            self.queue[..ch].copy_from_slice(&samples[..ch]);
            self.primed = true;
        }
        self.queue.extend_from_slice(&samples[..aligned]);
    }

    // adjusts fractional step ratio via bounded pi feedback so asynchronous clocks stay locked
    pub fn update_drift_control(&mut self) -> f64 {
        let target = self.config.target_fill_frames.max(16) as f64;
        let fill = self.buffered_frames() as f64;
        let err = ((fill - target) / target).clamp(-2.0, 2.0);
        let limit = self.config.max_drift_ppm.clamp(0.0, 50_000.0);
        if limit == 0.0 {
            self.drift_ppm = 0.0;
            return self.nominal_ratio;
        }
        let max_integral = if self.config.ki > 0.0 {
            limit / self.config.ki
        } else {
            0.0
        };
        self.integral_err = (self.integral_err + err).clamp(-max_integral, max_integral);
        self.drift_ppm =
            (self.config.kp * err + self.config.ki * self.integral_err).clamp(-limit, limit);
        self.effective_ratio()
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn process_output_interleaved(&mut self, out: &mut [f32]) -> usize {
        let ch = self.config.channels;
        let out_frames = out.len() / ch;
        if out_frames == 0 {
            return 0;
        }
        let step = self.effective_ratio();
        let total_frames = self.queue.len() / ch;
        let mut produced = 0usize;
        for f in 0..out_frames {
            let whole = self.phase.floor() as usize;
            let idx = self.read_frame + whole;
            // catmull-rom requires frames idx-1, idx, idx+1, idx+2
            if idx + 2 >= total_frames {
                self.underruns = self.underruns.saturating_add((out_frames - f) as u64);
                out[f * ch..out_frames * ch].fill(0.0);
                break;
            }
            let t = (self.phase - whole as f64) as f32;
            let t2 = t * t;
            let t3 = t2 * t;
            let b0 = (idx - 1) * ch;
            let b1 = idx * ch;
            let b2 = (idx + 1) * ch;
            let b3 = (idx + 2) * ch;
            let out_base = f * ch;
            for c in 0..ch {
                let p0 = self.queue[b0 + c];
                let p1 = self.queue[b1 + c];
                let p2 = self.queue[b2 + c];
                let p3 = self.queue[b3 + c];
                let a0 = -0.5 * p0 + 1.5 * p1 - 1.5 * p2 + 0.5 * p3;
                let a1 = p0 - 2.5 * p1 + 2.0 * p2 - 0.5 * p3;
                let a2 = -0.5 * p0 + 0.5 * p2;
                let a3 = p1;
                out[out_base + c] = ((a0 * t3) + (a1 * t2) + (a2 * t) + a3).clamp(-4.0, 4.0);
            }
            self.phase += step;
            produced += 1;
        }
        let advance = self.phase.floor() as usize;
        if advance > 0 {
            self.read_frame += advance;
            self.phase -= advance as f64;
        }
        // compact consumed prefix while keeping 1 frame before read_frame for cubic lookbehind
        if self.read_frame > 1024 {
            let drop_frames = self.read_frame - 1;
            self.queue.drain(..drop_frames * ch);
            self.read_frame = 1;
        }
        produced
    }
}

// bridges an asynchronous ring-buffered capture or worklet feed into an audio graph with drift-safe resampling
pub struct ResampledWorkletBridge {
    consumer: AudioRingConsumer,
    resampler: DriftSafeResampler,
    worklet: Option<AudioWorkletNode>,
    gain: f32,
    pull_scratch: Vec<f32>,
    mix_scratch: Vec<f32>,
}

impl ResampledWorkletBridge {
    pub fn new(
        consumer: AudioRingConsumer,
        drift_config: DriftControlConfig,
        worklet: Option<AudioWorkletNode>,
    ) -> Result<Self, String> {
        let resampler = DriftSafeResampler::new(drift_config)?;
        Ok(Self {
            consumer,
            resampler,
            worklet,
            gain: 1.0,
            pull_scratch: vec![0.0; 2048],
            mix_scratch: Vec::new(),
        })
    }

    pub fn set_gain(&mut self, gain: f32) {
        if gain.is_finite() {
            self.gain = gain;
        }
    }

    pub fn resampler(&self) -> &DriftSafeResampler {
        &self.resampler
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn process_interleaved(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        let in_ch = self.resampler.channels();
        let mut avail = self.consumer.available_read();
        while avail >= in_ch {
            let chunk = avail.min(self.pull_scratch.len() - (self.pull_scratch.len() % in_ch));
            let take = (chunk / in_ch) * in_ch;
            if take == 0 {
                break;
            }
            let read = self.consumer.pop_slice(&mut self.pull_scratch[..take]);
            if read == 0 {
                break;
            }
            self.resampler
                .push_input_interleaved(&self.pull_scratch[..read]);
            avail = self.consumer.available_read();
        }

        let frames = buffer.len() / channels;
        let needed = frames * in_ch;
        self.mix_scratch.resize(needed, 0.0);
        self.resampler
            .process_output_interleaved(&mut self.mix_scratch[..needed]);
        // update drift feedback on post-consumption resting fill so target_fill_frames stays centered
        self.resampler.update_drift_control();
        if let Some(worklet) = self.worklet.as_mut() {
            worklet.process_interleaved(&mut self.mix_scratch[..needed], in_ch, sample_rate);
        }
        let g = self.gain;
        for f in 0..frames {
            let dst_base = f * channels;
            let src_base = f * in_ch;
            for c in 0..channels {
                let sample = match (in_ch, channels) {
                    (1, _) => self.mix_scratch[src_base],
                    (2, 1) => 0.5 * (self.mix_scratch[src_base] + self.mix_scratch[src_base + 1]),
                    _ if c < in_ch => self.mix_scratch[src_base + c],
                    _ => 0.0,
                };
                buffer[dst_base + c] += sample * g;
            }
        }
    }
}

pub enum AudioGraphNode {
    Gain(GainStage),
    Biquad(BiquadFilter),
    Analyser(Arc<Mutex<AnalyserTap>>),
    Delay(DelayNode),
    StereoPanner(StereoPannerNode),
    DynamicsCompressor(DynamicsCompressorNode),
    Convolver(ConvolverNode),
    WaveShaper(WaveShaperNode),
    Worklet(AudioWorkletNode),
    WorkletMixer(AudioWorkletMixer),
    ResampledWorkletBridge(ResampledWorkletBridge),
}

impl AudioGraphNode {
    fn process(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        match self {
            AudioGraphNode::Gain(stage) => stage.process_interleaved(buffer, channels),
            AudioGraphNode::Biquad(filter) => {
                filter.process_interleaved(buffer, channels, sample_rate)
            }
            AudioGraphNode::Analyser(tap) => {
                tap.lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_interleaved(buffer, channels);
            }
            AudioGraphNode::Delay(delay) => {
                delay.process_interleaved(buffer, channels, sample_rate)
            }
            AudioGraphNode::StereoPanner(panner) => panner.process_interleaved(buffer, channels),
            AudioGraphNode::DynamicsCompressor(comp) => {
                comp.process_interleaved(buffer, channels, sample_rate)
            }
            AudioGraphNode::Convolver(conv) => conv.process_interleaved(buffer, channels),
            AudioGraphNode::WaveShaper(shaper) => shaper.process_interleaved(buffer, channels),
            AudioGraphNode::Worklet(worklet) => {
                worklet.process_interleaved(buffer, channels, sample_rate)
            }
            AudioGraphNode::WorkletMixer(mixer) => mixer.mix_interleaved(buffer, channels),
            AudioGraphNode::ResampledWorkletBridge(bridge) => {
                bridge.process_interleaved(buffer, channels, sample_rate)
            }
        }
    }
}

#[derive(Default)]
pub struct AudioGraph {
    nodes: Vec<AudioGraphNode>,
    // where each node's output goes, always to later nodes; without any the nodes are a chain
    sends: Vec<Vec<Route>>,
    inputs: Vec<Vec<f32>>,
    master_gain: GainStage,
}

impl AudioGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ring_buffer(min_capacity_samples: usize) -> (AudioRingProducer, AudioRingConsumer) {
        new_audio_ring_buffer(min_capacity_samples)
    }

    pub fn device_registry() -> AudioDeviceRegistry {
        AudioDeviceRegistry::new()
    }

    pub fn open_capture(
        config: AudioCaptureConfig,
    ) -> Result<(HostAudioCapture, AudioCaptureFeed), String> {
        HostAudioCapture::open(config)
    }

    pub fn push_resampled_worklet_bridge(&mut self, bridge: ResampledWorkletBridge) -> usize {
        let idx = self.nodes.len();
        self.nodes
            .push(AudioGraphNode::ResampledWorkletBridge(bridge));
        idx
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

    pub fn push_delay(&mut self, delay: DelayNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Delay(delay));
        idx
    }

    pub fn push_panner(&mut self, panner: StereoPannerNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::StereoPanner(panner));
        idx
    }

    pub fn push_compressor(&mut self, compressor: DynamicsCompressorNode) -> usize {
        let idx = self.nodes.len();
        self.nodes
            .push(AudioGraphNode::DynamicsCompressor(compressor));
        idx
    }

    pub fn push_convolver(&mut self, convolver: ConvolverNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Convolver(convolver));
        idx
    }

    pub fn push_wave_shaper(&mut self, shaper: WaveShaperNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::WaveShaper(shaper));
        idx
    }

    pub fn push_worklet(&mut self, worklet: AudioWorkletNode) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::Worklet(worklet));
        idx
    }

    pub fn push_worklet_mixer(&mut self, mixer: AudioWorkletMixer) -> usize {
        let idx = self.nodes.len();
        self.nodes.push(AudioGraphNode::WorkletMixer(mixer));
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

    pub(crate) fn set_sends(&mut self, sends: Vec<Vec<Route>>) {
        self.sends.resize_with(sends.len(), Vec::new);
        for (paths, next) in self.sends.iter_mut().zip(sends) {
            redirect(paths, next);
        }
    }

    // silences the nodes' inputs for the next block
    fn clear(&mut self, samples: usize) {
        self.inputs.resize_with(self.sends.len(), Vec::new);
        for input in &mut self.inputs {
            input.clear();
            input.resize(samples, 0.0);
        }
    }

    pub fn process(&mut self, buffer: &mut [f32], channels: usize, sample_rate: u32) {
        if channels == 0 || buffer.is_empty() {
            return;
        }
        if self.sends.is_empty() {
            for node in &mut self.nodes {
                node.process(buffer, channels, sample_rate);
            }
        } else {
            for (index, (node, sends)) in self.nodes.iter_mut().zip(&mut self.sends).enumerate() {
                let (inputs, later) = self.inputs.split_at_mut(index + 1);
                let Some(input) = inputs.last_mut() else {
                    continue;
                };
                node.process(input, channels, sample_rate);
                for send in sends {
                    match send.node {
                        None => send.add(input, buffer, channels),
                        Some(next) => {
                            if let Some(next) = next
                                .checked_sub(index + 1)
                                .and_then(|next| later.get_mut(next))
                            {
                                send.add(input, next, channels);
                            }
                        }
                    }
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
        let decoded = decode(wav(1, 16, 2, 48_000, &pcm), 48_000, None).expect("pcm should decode");
        assert_eq!(decoded, [vec![0.0, 0.5], vec![-1.0, 32767.0 / 32768.0]]);
        let float: Vec<u8> = [0.25f32, -0.75]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let decoded =
            decode(wav(3, 32, 1, 8_000, &float), 8_000, None).expect("float should decode");
        assert_eq!(decoded, [vec![0.25, -0.75]]);
        let one_second: Vec<u8> = (0..44_100)
            .flat_map(|n| {
                ((n as f32 * 440.0 * std::f32::consts::TAU / 44_100.0).sin() * 0.5).to_le_bytes()
            })
            .collect();
        let decoded = decode(wav(3, 32, 1, 44_100, &one_second), 48_000, None)
            .expect("resampled should decode");
        let channel = &decoded[0];
        assert_eq!(channel.len(), 48_000);
        let expected = |n: usize| (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.5;
        assert!((1000..47_000).all(|n| (channel[n] - expected(n)).abs() < 0.002));
        assert!(decode(b"RIFF\0\0\0\0WAVEdata\0\0\0\0".to_vec(), 48_000, None).is_none());
        assert!(decode(b"ID3\x04 not a wave file".to_vec(), 48_000, None).is_none());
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
            sends: vec![Route::new(None, 0.5)],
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
            sends: vec![Route::new(None, 1.0)],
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
            sends: vec![Route::new(None, 1.0)],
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

    #[test]
    fn stereo_panner_follows_w3c_equal_power_curves_and_ramps() {
        // center stereo pan passes channels through unchanged
        let mut center = StereoPannerNode::new(0.0);
        let mut buf = vec![0.8f32, -0.4, 0.25, 0.75];
        center.process_interleaved(&mut buf, 2);
        assert!((buf[0] - 0.8).abs() < 1e-6);
        assert!((buf[1] + 0.4).abs() < 1e-6);
        assert!((buf[2] - 0.25).abs() < 1e-6);
        assert!((buf[3] - 0.75).abs() < 1e-6);

        // hard left folds right into left and mutes right; hard right folds left into right
        let mut left = StereoPannerNode::new(-1.0);
        let mut lbuf = vec![0.3f32, 0.5];
        left.process_interleaved(&mut lbuf, 2);
        assert!((lbuf[0] - 0.8).abs() < 1e-6);
        assert!(lbuf[1].abs() < 1e-6);

        let mut right = StereoPannerNode::new(1.0);
        let mut rbuf = vec![0.3f32, 0.5];
        right.process_interleaved(&mut rbuf, 2);
        assert!(rbuf[0].abs() < 1e-6);
        assert!((rbuf[1] - 0.8).abs() < 1e-6);

        // mono-to-stereo equal power holds l^2 + r^2 == 1 at every pan angle
        for pan in [-1.0f32, -0.5, 0.0, 0.5, 1.0] {
            let mut p = StereoPannerNode::new(pan);
            let mut stereo = [0.0f32; 2];
            p.process_mono_to_stereo(&[1.0], &mut stereo);
            let power = stereo[0] * stereo[0] + stereo[1] * stereo[1];
            assert!(
                (power - 1.0).abs() < 1e-5,
                "pan={pan} broke equal power: {stereo:?} power={power}"
            );
        }

        // smooth linear pan ramp lands accurately on target
        let mut ramped = StereoPannerNode::new(-1.0);
        ramped.ramp_to(1.0, 10);
        let mut ramp_buf = [1.0f32, 0.0].repeat(10);
        ramped.process_interleaved(&mut ramp_buf, 2);
        assert!((ramped.pan() - 1.0).abs() < 1e-6);
        assert!(ramp_buf[18].abs() < 1e-5 && (ramp_buf[19] - 1.0).abs() < 1e-5);
    }

    #[test]
    fn delay_node_handles_integer_fractional_and_ramped_delays() {
        let rate = 1000u32;
        // 5 ms delay at 1000 hz = exactly 5 samples
        let mut delay = DelayNode::new(0.1, 0.005, rate);
        let mut impulse = vec![0.0f32; 16 * 2];
        impulse[0] = 1.0;
        impulse[1] = -0.5;
        delay.process_interleaved(&mut impulse, 2, rate);
        for frame in 0..16 {
            let expected = if frame == 5 { (1.0, -0.5) } else { (0.0, 0.0) };
            assert!(
                (impulse[frame * 2] - expected.0).abs() < 1e-6
                    && (impulse[frame * 2 + 1] - expected.1).abs() < 1e-6,
                "frame {frame} mismatch: {:?}",
                &impulse[frame * 2..frame * 2 + 2]
            );
        }

        // 2.5-sample fractional delay linearly interpolates across samples 2 and 3
        delay.reset();
        delay.set_delay(0.0025);
        let mut frac = vec![0.0f32; 8];
        frac[0] = 1.0;
        delay.process_interleaved(&mut frac, 1, rate);
        assert!((frac[2] - 0.5).abs() < 1e-5 && (frac[3] - 0.5).abs() < 1e-5);

        // ramping delay time clamps cleanly to max_delay_secs
        delay.ramp_to(5.0, 4);
        let mut ramp = vec![0.0f32; 4];
        delay.process_interleaved(&mut ramp, 1, rate);
        assert!((delay.delay_secs() - delay.max_delay_secs()).abs() < 1e-6);
    }

    #[test]
    fn dynamics_compressor_attenuates_peaks_with_soft_knee_and_recovers() {
        let rate = 48_000u32;
        let params = DynamicsCompressorParams {
            threshold_db: -20.0,
            knee_db: 12.0,
            ratio: 8.0,
            attack_secs: 0.002,
            release_secs: 0.05,
        };
        let mut comp = DynamicsCompressorNode::new(params, rate);

        // static curve: unity below threshold, smooth soft knee, stronger reduction above knee
        assert_eq!(comp.static_reduction_db(-30.0), 0.0);
        let mid_knee = comp.static_reduction_db(-14.0);
        let above_knee = comp.static_reduction_db(0.0);
        assert!(mid_knee < 0.0 && above_knee < mid_knee - 5.0);

        // quiet signal below -20 db passes untouched with zero gain reduction
        let mut quiet: Vec<f32> = sine_interleaved(440.0, rate, 2048, 2)
            .into_iter()
            .map(|s| s * 0.05)
            .collect();
        let quiet_in_rms = rms_of(&quiet);
        comp.process_interleaved(&mut quiet, 2, rate);
        let quiet_out_rms = rms_of(&quiet);
        assert!((quiet_out_rms - quiet_in_rms).abs() < 1e-4);
        assert!(comp.reduction_db().abs() < 1e-3);

        // loud full-scale tone engages compression and reports negative reduction_db
        let mut loud = sine_interleaved(440.0, rate, 4096, 2);
        let loud_in_rms = rms_of(&loud[4096..]);
        comp.process_interleaved(&mut loud, 2, rate);
        let loud_out_rms = rms_of(&loud[4096..]);
        assert!(
            loud_out_rms < loud_in_rms * 0.55,
            "expected loud compression, in={loud_in_rms} out={loud_out_rms}"
        );
        assert!(comp.reduction_db() < -6.0, "got {}", comp.reduction_db());

        // silence tail releases gain reduction back toward 0 db
        let mut silence = vec![0.0f32; 24_000 * 2];
        comp.process_interleaved(&mut silence, 2, rate);
        assert!(
            comp.reduction_db() > -0.5,
            "expected release recovery near 0 db, got {}",
            comp.reduction_db()
        );
    }

    #[test]
    fn lock_free_ring_buffer_worklet_processor_and_mixer_stream_without_loss() {
        struct InvertAndScale {
            scale: f32,
            quanta_seen: usize,
            retire_after: usize,
        }
        impl AudioWorkletProcessor for InvertAndScale {
            fn process(
                &mut self,
                inputs: &[&[f32]],
                outputs: &mut [&mut [f32]],
                _sample_rate: u32,
            ) -> bool {
                self.quanta_seen += 1;
                for (inp, out) in inputs.iter().zip(outputs.iter_mut()) {
                    assert_eq!(inp.len(), RENDER_QUANTUM_FRAMES);
                    assert_eq!(out.len(), RENDER_QUANTUM_FRAMES);
                    for (dst, &src) in out.iter_mut().zip(inp.iter()) {
                        *dst = -src * self.scale;
                    }
                }
                self.quanta_seen < self.retire_after
            }
        }

        // concurrent cross-thread lock-free spsc transfer verifies zero sample corruption
        let (mut tx, mut rx) = AudioGraph::ring_buffer(256);
        let total_samples = 16_384usize;
        let producer = std::thread::spawn(move || {
            let mut sent = 0usize;
            while sent < total_samples {
                let batch: Vec<f32> = (sent..(sent + 19).min(total_samples))
                    .map(|i| i as f32 * 0.25)
                    .collect();
                let mut off = 0;
                while off < batch.len() {
                    let pushed = tx.push_slice(&batch[off..]);
                    if pushed == 0 {
                        std::thread::yield_now();
                    } else {
                        off += pushed;
                    }
                }
                sent += batch.len();
            }
        });
        let mut received = Vec::with_capacity(total_samples);
        let mut chunk = [0.0f32; 37];
        while received.len() < total_samples {
            let n = rx.pop_slice(&mut chunk);
            if n == 0 {
                std::thread::yield_now();
            } else {
                received.extend_from_slice(&chunk[..n]);
            }
        }
        producer.join().expect("producer thread");
        assert_eq!(received.len(), total_samples);
        assert!((received[0] - 0.0).abs() < 1e-6);
        assert!((received[1234] - 1234.0 * 0.25).abs() < 1e-6);
        assert!((received[total_samples - 1] - (total_samples - 1) as f32 * 0.25).abs() < 1e-6);

        // aligned 128-frame host blocks process in-place with zero latency
        let mut aligned_worklet = AudioWorkletNode::new(Box::new(InvertAndScale {
            scale: 0.5,
            quanta_seen: 0,
            retire_after: 2,
        }));
        let mut aligned_block = vec![0.4f32; RENDER_QUANTUM_FRAMES * 2 * 2];
        aligned_worklet.process_interleaved(&mut aligned_block, 2, 48_000);
        assert!(aligned_block.iter().all(|&s| (s + 0.2).abs() < 1e-5));
        assert!(!aligned_worklet.is_active());

        // audioworklet node processes non-128 host blocks cleanly and taps output lock-free
        let (tap_tx, mut tap_rx) = AudioGraph::ring_buffer(2048);
        let mut worklet = AudioWorkletNode::new(Box::new(InvertAndScale {
            scale: 0.5,
            quanta_seen: 0,
            retire_after: 4,
        }))
        .with_output_tap(tap_tx);

        // feed 512 stereo frames across awkward chunk sizes (60, 100, 150, 202)
        let mut produced = Vec::new();
        for frames in [60usize, 100, 150, 202] {
            let mut block = vec![0.4f32; frames * 2];
            worklet.process_interleaved(&mut block, 2, 48_000);
            produced.extend_from_slice(&block);
        }
        assert!(
            !worklet.is_active(),
            "processor should retire after 4 quanta"
        );
        let mut tapped = vec![0.0f32; 4 * RENDER_QUANTUM_FRAMES * 2];
        assert_eq!(tap_rx.pop_slice(&mut tapped), tapped.len());
        assert!(tapped.iter().all(|&s| (s + 0.2).abs() < 1e-5));
        // once the initial 128-frame latency clears, inline output matches -0.2
        assert!(produced[256..].iter().all(|&s| (s + 0.2).abs() < 1e-5));

        // worklet mixer blends multiple lock-free feeds and tracks underruns & mute drain
        let (mut p1, c1) = AudioGraph::ring_buffer(256);
        let (mut p2, c2) = AudioGraph::ring_buffer(256);
        assert_eq!(p1.push_slice(&[0.5f32; 16]), 16);
        assert_eq!(p2.push_slice(&[0.25f32; 8]), 8);
        let mut mixer = AudioWorkletMixer::new();
        let t1 = mixer.add_track(c1, 1.0);
        let t2 = mixer.add_track(c2, 2.0);
        assert_eq!(mixer.track_count(), 2);
        let mut mix_out = vec![0.0f32; 16];
        mixer.mix_interleaved(&mut mix_out, 2);
        // first 8 samples have track 1 (0.5) + track 2 (0.25 * 2.0) = 1.0; last 8 have track 1 only
        assert!(mix_out[..8].iter().all(|&s| (s - 1.0).abs() < 1e-6));
        assert!(mix_out[8..].iter().all(|&s| (s - 0.5).abs() < 1e-6));
        assert_eq!(mixer.total_underruns(), 8);
        mixer.set_track_muted(t1, true);
        mixer.set_track_gain(t2, 0.5);
        assert_eq!(p1.push_slice(&[1.0f32; 8]), 8);
        assert_eq!(p2.push_slice(&[0.4f32; 8]), 8);
        let mut mix2 = vec![0.0f32; 8];
        mixer.mix_interleaved(&mut mix2, 2);
        assert!(mix2.iter().all(|&s| (s - 0.2).abs() < 1e-6));
        assert_eq!(p1.available_write(), p1.capacity());
    }

    #[test]
    fn audio_render_full_dsp_chain_delay_panner_compressor_and_worklet_mixer() {
        let rate = 48_000u32;
        let frames = 2048usize;
        let render = AudioRender::default();
        render.set_sample_rate(rate);
        render.set_running(true);

        let voice_buf: Arc<[f32]> = (0..frames)
            .map(|n| (n as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.9)
            .collect();
        render.play(Voice {
            id: 10,
            channels: vec![voice_buf],
            start: 0,
            stop: None,
            position: 0.0,
            end: frames as f64,
            looped: None,
            step: 1.0,
            sends: vec![Route::new(None, 1.0)],
        });

        let (mut worklet_tx, worklet_rx) = AudioGraph::ring_buffer(frames * 2);
        assert_eq!(worklet_tx.push_slice(&vec![0.1f32; frames * 2]), frames * 2);
        let mut mixer = AudioWorkletMixer::new();
        mixer.add_track(worklet_rx, 0.5);

        let mut graph = AudioGraph::new();
        graph.push_delay(DelayNode::new(0.1, 0.002, rate));
        graph.push_panner(StereoPannerNode::new(1.0));
        graph.push_worklet_mixer(mixer);
        graph.push_compressor(DynamicsCompressorNode::new(
            DynamicsCompressorParams {
                threshold_db: -18.0,
                knee_db: 12.0,
                ratio: 8.0,
                attack_secs: 0.002,
                release_secs: 0.1,
            },
            rate,
        ));
        let graph = Arc::new(Mutex::new(graph));
        render.set_graph(Some(graph.clone()));

        let mut out = vec![0.0f32; frames * 2];
        render.render(&mut out, 2);

        // right channel carries hard-panned voice + worklet bed; left channel has only worklet bed
        let left_tail: Vec<f32> = out[512 * 2..].iter().step_by(2).copied().collect();
        let right_tail: Vec<f32> = out[512 * 2 + 1..].iter().step_by(2).copied().collect();
        assert!(rms_of(&right_tail) > rms_of(&left_tail) * 3.0);
        let guard = graph.lock().unwrap();
        let AudioGraphNode::DynamicsCompressor(comp) = &guard.nodes()[3] else {
            panic!("expected compressor node");
        };
        assert!(comp.reduction_db() < -3.0, "got {}", comp.reduction_db());
    }

    fn direct_fir_convolve(x: &[f32], h: &[f32]) -> Vec<f32> {
        let mut out = vec![0.0f32; x.len()];
        for n in 0..x.len() {
            let mut acc = 0.0f64;
            let taps = (n + 1).min(h.len());
            for k in 0..taps {
                acc += f64::from(x[n - k]) * f64::from(h[k]);
            }
            out[n] = acc as f32;
        }
        out
    }

    #[test]
    fn convolver_partitioned_fft_matches_direct_fir_and_supports_w3c_normalization_and_true_stereo()
    {
        // multi-partition impulse response (400 samples > 3 * 128)
        let ir: Vec<f32> = (0..400)
            .map(|k| (-0.015 * k as f32).exp() * (k as f32 * 0.27).cos())
            .collect();
        let input: Vec<f32> = (0..700)
            .map(|n| (n as f32 * 0.13).sin() * 0.7 + (n as f32 * 0.41).cos() * 0.3)
            .collect();
        let expected = direct_fir_convolve(&input, &ir);

        // test both aligned quantum processing and odd-sized streaming chunks (37 samples)
        for chunk in [128usize, 37, 1, 255] {
            let mut conv = ConvolverNode::new();
            conv.set_normalize(false);
            conv.set_impulse_response(vec![ir.clone()], 48_000)
                .expect("mono ir");
            let mut out = input.clone();
            for slice in out.chunks_mut(chunk) {
                conv.process_interleaved(slice, 1);
            }
            let max_err = out
                .iter()
                .zip(&expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(
                max_err < 1e-4,
                "convolver chunk={chunk} max_err={max_err} exceeded 1e-4"
            );
        }

        // w3c normalization scale matches formula and clamps silent irs via min power
        let mut norm_conv = ConvolverNode::new();
        assert!(norm_conv.normalize());
        norm_conv
            .set_impulse_response(vec![vec![0.5; 441]], 44_100)
            .expect("const ir");
        // rms = 0.5 => scale = (1 / 0.5) * 0.00125 = 0.0025
        assert!((norm_conv.normalization_scale() - 0.0025).abs() < 1e-6);
        norm_conv
            .set_impulse_response(vec![vec![0.0; 128]], 44_100)
            .expect("silent ir");
        // clamped rms = 0.000125 => scale = 0.00125 / 0.000125 = 10.0
        assert!((norm_conv.normalization_scale() - 10.0).abs() < 1e-5);
        assert!(
            norm_conv
                .set_impulse_response(vec![vec![1.0]; 3], 48_000)
                .is_err()
        );

        // 4-channel true-stereo matrix: out_l = in_l*ir0 + in_r*ir2, out_r = in_l*ir1 + in_r*ir3
        let mut quad = ConvolverNode::new();
        quad.set_normalize(false);
        let ir0 = vec![1.0, 0.0, 0.0, 0.0];
        let ir1 = vec![0.0, 0.5, 0.0, 0.0];
        let ir2 = vec![0.0, 0.0, 0.25, 0.0];
        let ir3 = vec![0.0, 0.0, 0.0, 0.75];
        quad.set_impulse_response(vec![ir0, ir1, ir2, ir3], 48_000)
            .expect("4ch ir");
        let mut stereo = vec![
            1.0, 2.0, // frame 0
            0.0, 0.0, // frame 1
            0.0, 0.0, // frame 2
            0.0, 0.0, // frame 3
        ];
        quad.process_interleaved(&mut stereo, 2);
        // frame 0: l = 1*1 = 1, r = 0
        // frame 1: l = 0, r = 1*0.5 = 0.5
        // frame 2: l = 2*0.25 = 0.5, r = 0
        // frame 3: l = 0, r = 2*0.75 = 1.5
        let want = [1.0f32, 0.0, 0.0, 0.5, 0.5, 0.0, 0.0, 1.5];
        for (i, (&got, &exp)) in stereo.iter().zip(&want).enumerate() {
            assert!(
                (got - exp).abs() < 1e-5,
                "4ch true-stereo idx={i} got={got} want={exp}"
            );
        }
    }

    #[test]
    fn wave_shaper_curve_interpolation_and_oversampling_suppress_aliasing_in_audio_graph() {
        let mut shaper = WaveShaperNode::new();
        assert!(shaper.set_curve(Some(vec![0.0])).is_err());
        shaper
            .set_curve(Some(vec![-1.0, 0.0, 1.0]))
            .expect("linear curve");
        let mut test_pts = vec![-1.5f32, -1.0, -0.5, 0.0, 0.5, 1.0, 1.5];
        shaper.process_interleaved(&mut test_pts, 1);
        let want_pts = [-1.0f32, -1.0, -0.5, 0.0, 0.5, 1.0, 1.0];
        for (got, want) in test_pts.iter().zip(&want_pts) {
            assert!((got - want).abs() < 1e-6, "got={got} want={want}");
        }

        // cubic shaper on 10 khz sine at 48 khz produces 30 khz harmonic that aliases to 18 khz
        // without oversampling; 2x and 4x half-band oversampling filter it before decimation
        let rate = 48_000u32;
        let frames = 2048usize;
        let curve_len = 2049usize;
        let cubic_curve: Vec<f32> = (0..curve_len)
            .map(|i| {
                let x = 2.0 * (i as f32 / (curve_len - 1) as f32) - 1.0;
                x * x * x
            })
            .collect();

        let alias_mag_at_18khz = |mode: WaveShaperOversample| -> f64 {
            let mut graph = AudioGraph::new();
            let mut ws = WaveShaperNode::new();
            ws.set_curve(Some(cubic_curve.clone())).expect("cubic");
            ws.set_oversample(mode);
            graph.push_wave_shaper(ws);
            let mut sig = sine_interleaved(10_000.0, rate, frames, 1);
            graph.process(&mut sig, 1, rate);
            // measure discrete fourier component at 18 khz over settled second half
            let slice = &sig[512..];
            let mut re = 0.0f64;
            let mut im = 0.0f64;
            for (n, &s) in slice.iter().enumerate() {
                let angle = std::f64::consts::TAU * 18_000.0 * n as f64 / f64::from(rate);
                re += f64::from(s) * angle.cos();
                im -= f64::from(s) * angle.sin();
            }
            (re * re + im * im).sqrt() / slice.len() as f64
        };

        let mag_none = alias_mag_at_18khz(WaveShaperOversample::None);
        let mag_2x = alias_mag_at_18khz(WaveShaperOversample::X2);
        let mag_4x = alias_mag_at_18khz(WaveShaperOversample::X4);
        assert!(
            mag_none > 0.1,
            "expected strong 18 khz alias without oversampling, got {mag_none}"
        );
        assert!(
            mag_2x < mag_none * 0.01 && mag_4x < mag_none * 0.01,
            "expected >40 db alias suppression, got none={mag_none} x2={mag_2x} x4={mag_4x}"
        );

        // unity dc preservation across 2x and 4x half-band filters
        for mode in [WaveShaperOversample::X2, WaveShaperOversample::X4] {
            let mut dc_shaper = WaveShaperNode::new();
            dc_shaper
                .set_curve(Some(vec![-1.0, 0.0, 1.0]))
                .expect("identity");
            dc_shaper.set_oversample(mode);
            let mut dc = vec![0.75f32; 256];
            dc_shaper.process_interleaved(&mut dc, 1);
            assert!(
                (dc[255] - 0.75).abs() < 1e-4,
                "mode={mode:?} dc settled to {}",
                dc[255]
            );
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[test]
    fn host_audio_capture_hotplug_registry_and_level_metering() {
        assert!(
            AudioGraph::open_capture(AudioCaptureConfig {
                sample_rate: 0,
                ..AudioCaptureConfig::default()
            })
            .is_err()
        );
        assert!(
            AudioGraph::open_capture(AudioCaptureConfig {
                channels: 0,
                ..AudioCaptureConfig::default()
            })
            .is_err()
        );

        let (mut capture, mut feed) = AudioGraph::open_capture(AudioCaptureConfig {
            device_id: Some("mic-usb".to_string()),
            sample_rate: 48_000,
            channels: 2,
            ring_capacity_frames: 256,
            gain: 0.5,
            muted: false,
        })
        .expect("open capture");

        let tone = sine_interleaved(1000.0, 48_000, 128, 2);
        let pushed = feed.push_interleaved(&tone);
        assert_eq!(pushed, 256);
        assert_eq!(capture.available_frames(), 128);
        let stats = capture.telemetry();
        assert_eq!(stats.frames_captured, 128);
        assert!(stats.active);
        assert!((stats.peak_level - 1.0).abs() < 0.02);
        assert!((stats.rms_level - std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02);

        let mut out = vec![0.0f32; 256];
        assert_eq!(capture.read_interleaved(&mut out), 128);
        for (got, orig) in out.iter().zip(&tone) {
            assert!((got - orig * 0.5).abs() < 1e-5);
        }

        // mute zeroes output while advancing the ring
        capture.set_muted(true);
        feed.push_interleaved(&tone);
        out.fill(9.0);
        assert_eq!(capture.read_interleaved(&mut out), 128);
        assert!(out.iter().all(|&s| s == 0.0));
        capture.set_muted(false);

        // hotplug registry diffs added, format-changed, default-changed, and removed devices
        let registry = AudioGraph::device_registry();
        let seen = Arc::new(Mutex::new(Vec::<AudioDeviceHotplugEvent>::new()));
        let seen_cb = seen.clone();
        let token = registry.subscribe(move |ev| {
            seen_cb.lock().unwrap().push(ev.clone());
        });

        let mic_a = AudioDeviceDescriptor {
            id: "mic-builtin".into(),
            name: "Built-in Mic".into(),
            direction: AudioDeviceDirection::Input,
            sample_rate: 48_000,
            channels: 2,
            is_default: true,
        };
        let mic_usb = AudioDeviceDescriptor {
            id: "mic-usb".into(),
            name: "USB Mic".into(),
            direction: AudioDeviceDirection::Input,
            sample_rate: 48_000,
            channels: 2,
            is_default: false,
        };
        let ev1 = registry.reconcile_devices(vec![mic_a.clone(), mic_usb.clone()]);
        assert_eq!(ev1.len(), 3);
        assert_eq!(
            registry
                .default_device(AudioDeviceDirection::Input)
                .map(|d| d.id),
            Some("mic-builtin".into())
        );

        // format change on pinned usb mic updates capture config
        let mic_usb_44 = AudioDeviceDescriptor {
            sample_rate: 44_100,
            channels: 1,
            ..mic_usb.clone()
        };
        let ev2 = registry.reconcile_devices(vec![mic_a.clone(), mic_usb_44]);
        assert!(ev2.iter().any(|e| matches!(
            e,
            AudioDeviceHotplugEvent::FormatChanged {
                id,
                sample_rate: 44_100,
                channels: 1,
                ..
            } if id == "mic-usb"
        )));
        for ev in &ev2 {
            capture.handle_hotplug(ev);
        }
        assert_eq!(capture.config().sample_rate, 44_100);
        assert_eq!(capture.config().channels, 1);

        // removing pinned usb mic rebinds capture to follow system default
        let ev3 = registry.reconcile_devices(vec![mic_a]);
        for ev in &ev3 {
            capture.handle_hotplug(ev);
        }
        assert_eq!(capture.config().device_id, None);
        assert!(capture.telemetry().hotplug_rebinds >= 2);
        assert!(registry.unsubscribe(token));
        let before_unsub = seen.lock().unwrap().len();
        let ev4 = registry.reconcile_devices(Vec::new());
        assert_eq!(seen.lock().unwrap().len(), before_unsub);
        for ev in &ev4 {
            capture.handle_hotplug(ev);
        }
        assert!(!capture.telemetry().active);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    #[test]
    fn audio_worklet_drift_safe_resampling_locks_clock_skew_and_preserves_tone() {
        // verify 44.1 khz -> 48 khz cubic hermite tone fidelity with fixed nominal ratio
        let mut fixed_cfg = DriftControlConfig::new(44_100, 48_000, 1);
        fixed_cfg.max_drift_ppm = 0.0;
        let mut fixed = DriftSafeResampler::new(fixed_cfg).expect("resampler");
        let src_tone = sine_interleaved(440.0, 44_100, 4_410, 1);
        fixed.push_input_interleaved(&src_tone);
        let mut resampled = vec![0.0f32; 4_096];
        let got_frames = fixed.process_output_interleaved(&mut resampled);
        assert_eq!(got_frames, 4_096);
        assert_eq!(fixed.underruns(), 0);
        // compare settled interior against analytic 440 hz at 48 khz
        let mut max_err = 0.0f32;
        for (n, &s) in resampled.iter().enumerate().skip(128).take(3_500) {
            let expected = (n as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin();
            let err = (s - expected).abs();
            if err > max_err {
                max_err = err;
            }
        }
        assert!(
            max_err < 0.005,
            "44.1->48 khz hermite resampling error too large: {max_err}"
        );

        // sustained +800 ppm and -800 ppm clock drift through audio graph + 128-frame worklet
        struct GainWorklet(f32);
        impl AudioWorkletProcessor for GainWorklet {
            fn process(
                &mut self,
                inputs: &[&[f32]],
                outputs: &mut [&mut [f32]],
                _sample_rate: u32,
            ) -> bool {
                for (inp, out) in inputs.iter().zip(outputs.iter_mut()) {
                    for (dst, &src) in out.iter_mut().zip(inp.iter()) {
                        *dst = src * self.0;
                    }
                }
                true
            }
        }

        for drift_ppm in [800.0_f64, -800.0_f64] {
            let (mut prod, cons) = AudioGraph::ring_buffer(8_192);
            let mut cfg = DriftControlConfig::new(48_000, 48_000, 2);
            cfg.target_fill_frames = 512;
            cfg.max_drift_ppm = 5_000.0;
            let worklet = AudioWorkletNode::new(Box::new(GainWorklet(0.5)));
            let bridge = ResampledWorkletBridge::new(cons, cfg, Some(worklet)).expect("bridge");
            let mut graph = AudioGraph::new();
            let node_idx = graph.push_resampled_worklet_bridge(bridge);

            // prefill ring to target latency
            let mut phase_in = 0usize;
            let make_chunk = |start: usize, frames: usize| -> Vec<f32> {
                let mut v = Vec::with_capacity(frames * 2);
                for n in 0..frames {
                    let s = ((start + n) as f32 * 500.0 * std::f32::consts::TAU / 48_000.0).sin();
                    v.push(s);
                    v.push(s);
                }
                v
            };
            let prefill = make_chunk(phase_in, 512);
            phase_in += 512;
            assert_eq!(prod.push_slice(&prefill), 1024);

            // simulate 600 quanta (~1.6 seconds) where producer clock runs at 1 + drift_ppm*1e-6
            let mut frac_prod = 0.0f64;
            let prod_per_quantum = 128.0 * (1.0 + drift_ppm * 1e-6);
            let mut block = vec![0.0f32; 128 * 2];
            for _ in 0..600 {
                frac_prod += prod_per_quantum;
                let produce_frames = frac_prod.floor() as usize;
                frac_prod -= produce_frames as f64;
                let chunk = make_chunk(phase_in, produce_frames);
                phase_in += produce_frames;
                let pushed = prod.push_slice(&chunk);
                assert_eq!(pushed, chunk.len(), "drift={drift_ppm} ring overflow");
                block.fill(0.0);
                graph.process(&mut block, 2, 48_000);
            }
            assert_eq!(prod.overflows(), 0);
            let AudioGraphNode::ResampledWorkletBridge(ref b) = graph.nodes()[node_idx] else {
                unreachable!()
            };
            assert_eq!(b.resampler().underruns(), 0, "drift={drift_ppm} underrun");
            let final_fill = b.resampler().buffered_frames();
            assert!(
                (384..=640).contains(&final_fill),
                "drift={drift_ppm} fill diverged to {final_fill}"
            );
            let tracked = b.resampler().drift_ppm();
            assert!(
                (tracked - drift_ppm).abs() < 150.0,
                "drift={drift_ppm} controller tracked {tracked}"
            );
            // output retains half-amplitude sine energy from the worklet processor
            let out_rms = rms_of(&block);
            assert!(
                (out_rms - 0.5 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.08,
                "drift={drift_ppm} unexpected output rms {out_rms}"
            );
        }
    }
}
