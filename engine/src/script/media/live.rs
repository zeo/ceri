// a media element showing a MediaStream through srcObject: the pictures are what the captured
// canvas shows now, the sound is what the stream's tapes heard last, and neither can seek

use super::*;
use crate::audio::AudioOutput;
use crate::script::mediarecorder::{Pictures, StreamSources};
use crate::web_audio::Heard;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(super) struct Live {
    pub(super) stream: ObjectHandle,
    // the load task ran, so the stream may open once it has a track
    pub(super) delivered: bool,
    // some track is live
    pub(super) going: bool,
    // the frame is a black one, for a disabled track or a canvas the page must not read
    blank: bool,
    sounds: Vec<(Heard, u32)>,
    speaker: Option<Speaker>,
}

struct Speaker {
    mix: Arc<Mutex<Mix>>,
    // dropping it stops the thread that pulls the mix
    _output: Box<dyn AudioOutput>,
}

struct Mix {
    voices: Vec<Voice>,
    rate: u32,
    gain: f32,
}

pub(in crate::script) struct Voice {
    heard: Heard,
    rate: u32,
    at: u64,
    queue: VecDeque<f32>,
    // how far the next output frame lies past the first queued one
    phase: f64,
    primed: bool,
}

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Voice {
    pub(in crate::script) fn new(heard: &Heard, rate: u32) -> Self {
        Self {
            heard: heard.clone(),
            rate,
            at: lock(heard).end(),
            queue: VecDeque::new(),
            phase: 0.0,
            primed: false,
        }
    }

    pub(in crate::script) fn add_to(
        &mut self,
        out: &mut [f32],
        channels: usize,
        rate: u32,
        gain: f32,
    ) {
        {
            let tape = lock(&self.heard);
            let mut fresh = vec![0.0; (tape.end() - self.at) as usize];
            self.at = tape.read(self.at, &mut fresh);
            self.queue.extend(fresh);
        }
        let step = f64::from(self.rate) / f64::from(rate);
        let frames = out.len() / channels;
        let end = self.phase + frames as f64 * step;
        let need = end.ceil() as usize + 1;
        let queued = self.queue.len() / 2;
        // the two devices pull in bursts of their own, so a little is kept in hand
        let cushion = self.rate as usize / 25;
        self.primed = queued >= need && (self.primed || queued >= need + cushion);
        if !self.primed {
            return;
        }
        for (index, frame) in out.chunks_exact_mut(channels).enumerate() {
            let at = self.phase + index as f64 * step;
            let (first, part) = (at as usize * 2, at.fract() as f32);
            let side = |side: usize| {
                let (here, next) = (self.queue[first + side], self.queue[first + side + 2]);
                (here + (next - here) * part) * gain
            };
            match frame {
                [mono] => *mono += f32::midpoint(side(0), side(1)),
                [left, right, ..] => {
                    *left += side(0);
                    *right += side(1);
                }
                [] => {}
            }
        }
        let mut used = end as usize;
        self.phase = end.fract();
        if queued - used > need + 5 * cushion {
            used = queued - need - cushion;
        }
        self.queue.drain(..used * 2);
    }
}

impl Live {
    pub(super) fn new(stream: ObjectHandle) -> Self {
        Self {
            stream,
            delivered: false,
            going: false,
            blank: false,
            sounds: Vec::new(),
            speaker: None,
        }
    }

    pub(super) fn close_output(&mut self) {
        self.speaker = None;
    }

    // the speakers are open while the element plays a stream with sound
    pub(super) fn follow(
        &mut self,
        playing: bool,
        gain: f32,
        open: impl FnOnce(u32, &AudioRender) -> Box<dyn AudioOutput>,
    ) {
        let Some(&(_, rate)) = self.sounds.first().filter(|_| playing) else {
            self.speaker = None;
            return;
        };
        let speaker = self.speaker.get_or_insert_with(|| {
            let mix = Arc::new(Mutex::new(Mix {
                voices: Vec::new(),
                rate,
                gain,
            }));
            let render = AudioRender::default();
            let pulled = mix.clone();
            render.set_feed(Arc::new(move |out, channels| {
                let mut mix = lock(&pulled);
                let Mix { voices, rate, gain } = &mut *mix;
                for voice in voices {
                    voice.add_to(out, channels, *rate, *gain);
                }
            }));
            render.set_running(true);
            let output = open(rate, &render);
            render.set_sample_rate(output.sample_rate());
            lock(&mix).rate = output.sample_rate().max(1);
            Speaker {
                mix,
                _output: output,
            }
        });
        let mut mix = lock(&speaker.mix);
        mix.gain = gain;
        mix.voices.retain(|voice| {
            self.sounds
                .iter()
                .any(|(heard, _)| Arc::ptr_eq(heard, &voice.heard))
        });
        for (heard, rate) in &self.sounds {
            if !mix
                .voices
                .iter()
                .any(|voice| Arc::ptr_eq(heard, &voice.heard))
            {
                mix.voices.push(Voice::new(heard, *rate));
            }
        }
    }
}

fn black(width: u32, height: u32) -> Arc<Image> {
    let mut image = Image::new(width, height);
    image.pixels.fill(crate::Color {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 255,
    });
    Arc::new(image)
}

impl ScriptRuntime {
    // whether the element shows a stream, whatever its src says
    pub(in crate::script) fn plays_stream(&self, node: NodeId) -> bool {
        self.media
            .elements
            .get(&node)
            .is_some_and(|element| element.live.is_some())
    }

    // the stream's picture when it differs from the one held, and whether it is a black one
    fn next_live_picture(
        &self,
        node: NodeId,
        pictures: &Pictures,
        enabled: bool,
    ) -> Option<(Arc<Image>, bool)> {
        let element = &self.media.elements[&node];
        let held = element.frame.as_ref().map(Picture::image);
        let shown = match pictures {
            _ if !enabled => None,
            Pictures::Canvas(canvas) => (!self.taints_canvas(*canvas))
                .then(|| self.present_canvas(*canvas))
                .flatten(),
            Pictures::Camera { pictures, .. } => pictures.latest(),
        };
        if let Some(image) = shown {
            return held
                .is_none_or(|held| !Arc::ptr_eq(&held, &image))
                .then_some((image, false));
        }
        let (width, height) = match pictures {
            Pictures::Canvas(canvas) => canvas::canvas_size(&self.document.borrow(), *canvas),
            Pictures::Camera { size, .. } => *size,
        };
        let same = element.live.as_ref().is_some_and(|live| live.blank)
            && held.is_some_and(|held| (held.width, held.height) == (width, height));
        (!same).then(|| (black(width, height), true))
    }

    // what the stream brought since the last look
    pub(super) fn advance_live(
        &mut self,
        node: NodeId,
        connected: bool,
        autoplay: bool,
    ) -> Advance {
        let now = self.clock;
        let is_video = self
            .document
            .borrow()
            .element(node)
            .is_some_and(|element| element.name == "video");
        let element = self.media.elements.get_mut(&node).expect("a live element");
        let mut step = element.advance(now, connected, autoplay, false);
        let live = element.live.as_ref().expect("a live element");
        if step.removed || !live.delivered {
            return step;
        }
        let stream = live.stream.clone();
        let first = element.ready == HAVE_NOTHING;
        let paused = element.paused;
        let StreamSources {
            tracks,
            pictures,
            going,
            shown,
            sounds,
        } = self.stream_sources(&stream);
        // a camera takes a while to send its first picture
        let dark = matches!(&shown, Some((Pictures::Camera { pictures, .. }, true)) if pictures.latest().is_none());
        if first && (!tracks || is_video && dark) {
            return step;
        }
        let picture = shown
            .filter(|_| is_video && (first || !paused))
            .and_then(|(pictures, enabled)| self.next_live_picture(node, &pictures, enabled));
        let element = self.media.elements.get_mut(&node).expect("a live element");
        let live = element.live.as_mut().expect("a live element");
        live.sounds = sounds;
        let was_going = std::mem::replace(&mut live.going, going);
        if first {
            // a stream whose pictures ended before it was taken up has this size in Chromium
            let side = if pictures { 2 } else { 0 };
            element.info = Some(MediaInfo {
                duration: f64::INFINITY,
                width: side,
                height: side,
            });
            step.cues.push(Cue::Event("durationchange"));
        } else if was_going != going {
            element.network = if going {
                NETWORK_LOADING
            } else {
                step.cues
                    .extend([Cue::Event("progress"), Cue::Event("suspend")]);
                NETWORK_IDLE
            };
        }
        let info = element.info.as_mut().expect("set when the stream opened");
        let mut resized = first && is_video;
        if let Some((image, blank)) = picture {
            live.blank = blank;
            resized |= (info.width, info.height) != (image.width, image.height);
            (info.width, info.height) = (image.width, image.height);
            element.frame = Some(Picture::from_image(image));
            element.presented += 1;
            step.frames += 1;
        } else if !pictures && element.frame.take().is_some() {
            (info.width, info.height) = (0, 0);
            step.frames += 1;
        }
        if resized {
            step.cues.push(Cue::Event("resize"));
        }
        if first {
            element.ready = HAVE_ENOUGH_DATA;
            element.loaded_data = true;
            step.cues.extend([
                Cue::Event("loadedmetadata"),
                Cue::Event("loadeddata"),
                Cue::Event("canplay"),
            ]);
            if !element.paused {
                step.cues.push(Cue::Playing);
            } else if autoplay && element.can_autoplay {
                element.paused = false;
                step.cues.extend([Cue::Event("play"), Cue::Playing]);
            }
            step.cues.push(Cue::Event("canplaythrough"));
        }
        element.settle_clock(now);
        element.frame_time = element.current_time(now);
        if element.anchor.is_some() && now.saturating_sub(element.reported) >= TIME_UPDATE_INTERVAL
        {
            element.reported = now;
            step.cues.push(Cue::Event("timeupdate"));
        }
        step
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r##"
        const c = document.createElement('canvas');
        c.width = 20; c.height = 10;
        const x = c.getContext('2d');
        const paint = colour => { x.fillStyle = colour; x.fillRect(0, 0, c.width, c.height); };
        paint('#ff0000');
        const s = c.captureStream();
        const v = document.createElement('video');
        v.muted = true;
        const seen = [];
        for (const name of ['abort', 'emptied', 'loadstart', 'durationchange', 'resize', 'loadedmetadata',
            'loadeddata', 'canplay', 'canplaythrough', 'play', 'playing', 'pause', 'suspend', 'ratechange',
            'seeking', 'ended', 'error']) v.addEventListener(name, () => seen.push(name));
        const flush = () => console.log(seen.splice(0).join(' '));
        const pixel = () => {
            const k = document.createElement('canvas');
            k.width = k.height = 1;
            const g = k.getContext('2d');
            g.drawImage(v, 0, 0, 1, 1);
            console.log(Array.from(g.getImageData(0, 0, 1, 1).data).join());
        };
        const state = () => console.log(v.networkState, v.readyState, v.duration, v.videoWidth + 'x' + v.videoHeight, v.paused, v.buffered.length + v.seekable.length);
    "##;

    fn page() -> ScriptRuntime {
        let document = Document::parse("<body></body>").expect("the page parses");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.execute(PAGE).expect("the page runs");
        runtime
    }

    fn said(runtime: &mut ScriptRuntime, script: &str) -> Vec<String> {
        let from = runtime.logs().len();
        runtime.execute(script).expect("the step runs");
        for _ in 0..10 {
            runtime.advance_time(16).expect("time passes");
            runtime.pump().expect("the page pumps");
        }
        runtime.execute("flush()").expect("the events are listed");
        runtime.logs()[from..].to_vec()
    }

    #[test]
    fn a_video_follows_the_canvas_behind_its_stream() {
        let mut runtime = page();
        assert_eq!(
            said(
                &mut runtime,
                "console.log(v.srcObject); v.srcObject = s; console.log(v.srcObject === s)"
            ),
            [
                "null",
                "true",
                "loadstart durationchange resize loadedmetadata loadeddata canplay canplaythrough"
            ]
        );
        assert_eq!(
            said(&mut runtime, "state(); v.play()"),
            ["2 4 Infinity 20x10 true 0", "play playing"]
        );
        said(&mut runtime, "paint('#0000ff')");
        assert_eq!(
            said(
                &mut runtime,
                "pixel(); v.currentTime = 9; v.playbackRate = 2; console.log(v.currentTime < 9, v.playbackRate); c.width = 8; paint('#00ff00')"
            ),
            ["0,0,255,255", "true 1", "resize"]
        );
        said(&mut runtime, "s.getTracks()[0].enabled = false");
        assert_eq!(
            said(&mut runtime, "pixel(); s.getTracks()[0].enabled = true"),
            ["0,0,0,255", ""]
        );
        assert_eq!(
            said(&mut runtime, "pixel(); v.pause(); paint('#ff0000')"),
            ["0,255,0,255", "pause"]
        );
        assert_eq!(
            said(&mut runtime, "pixel(); s.getTracks()[0].stop()"),
            ["0,255,0,255", "suspend"]
        );
        assert_eq!(
            said(&mut runtime, "state(); v.srcObject = null; state()"),
            [
                "1 4 Infinity 8x10 true 0",
                "0 0 NaN 0x0 true 0",
                "abort emptied"
            ]
        );
    }

    #[test]
    fn a_stream_wins_over_src_and_waits_for_a_track() {
        let mut runtime = page();
        assert_eq!(
            said(
                &mut runtime,
                "v.src = 'gone.webm'; v.srcObject = new MediaStream()"
            ),
            ["abort emptied loadstart"]
        );
        assert_eq!(
            said(
                &mut runtime,
                "console.log('[' + v.currentSrc + ']'); v.autoplay = true; v.srcObject.addTrack(s.getTracks()[0])"
            ),
            [
                "[]",
                "durationchange resize loadedmetadata loadeddata canplay play playing canplaythrough"
            ]
        );
        assert_eq!(
            said(
                &mut runtime,
                "for (const bad of [{}, 5, new Blob([])]) try { v.srcObject = bad } catch (e) { console.log(e.name) }"
            ),
            ["TypeError", "TypeError", "TypeError", ""]
        );
    }

    #[test]
    fn a_voice_plays_what_its_tape_heard_at_the_speed_of_the_output() {
        let heard = Heard::default();
        let mut voice = Voice::new(&heard, 24_000);
        let ramp = (0..4_800)
            .flat_map(|frame| [frame as f32, -(frame as f32)])
            .collect::<Vec<_>>();
        lock(&heard).write(&ramp, usize::MAX);
        let mut out = vec![0.0; 960];
        voice.add_to(&mut out, 2, 48_000, 0.5);
        assert_eq!(out[..6], [0.0, 0.0, 0.25, -0.25, 0.5, -0.5]);
        out.fill(0.0);
        voice.add_to(&mut out, 2, 48_000, 0.5);
        assert_eq!(out[..4], [120.0, -120.0, 120.25, -120.25]);
        for _ in 0..40 {
            out.fill(0.0);
            voice.add_to(&mut out, 2, 48_000, 0.5);
        }
        assert!(out.iter().all(|sample| *sample == 0.0));
    }
}
