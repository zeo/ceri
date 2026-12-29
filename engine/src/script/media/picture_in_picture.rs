// a video shown in a small window of its own: the page's side of it, and the frames and actions
// that pass between the page and the host that owns the window

use super::events::{HostEventFields, ListenerTarget};
use super::*;
use crate::css::Color;
use crate::video::{PictureInPictureAction, PictureInPictureFrame};

// the box a window's first picture fits, until the host says how large it made the window
const FIRST_SIZE: (u32, u32) = (480, 480);
// a larger window stretches its picture rather than move more pixels for every frame
const LARGEST_SIDE: u32 = 1440;

#[derive(Default)]
pub(in crate::script) struct PictureInPicture {
    // whether the host can show a video in a window of its own
    allowed: bool,
    open: Option<Open>,
}

struct Open {
    node: NodeId,
    window: ObjectHandle,
    // the window's size in css pixels, as the page reads it
    size: (u32, u32),
    // the box in device pixels a picture is made to fit
    fit: (u32, u32),
    sent: Option<Stamp>,
    // what the page shows in the video's place, kept so that it paints once
    blank: Arc<Image>,
    notice: Arc<[String]>,
    // a frame went out that the host has not shown yet, so the next one waits
    waiting: bool,
}

// what a frame shows, to tell whether another would show anything new
#[derive(Clone, Copy, PartialEq)]
struct Stamp {
    presented: u64,
    fit: (u32, u32),
    playing: bool,
    muted: bool,
    // quarter seconds, which is as fine as a progress bar shows
    position: i64,
    duration: u64,
}

impl PictureInPicture {
    pub(in crate::script) fn trace(&self, tracer: &mut heap::Tracer) {
        if let Some(open) = &self.open {
            tracer.mark_object(open.window.clone());
        }
    }
}

fn contain(video: (u32, u32), fit: (u32, u32)) -> (u32, u32) {
    let ratio = (f64::from(fit.0) / f64::from(video.0.max(1)))
        .min(f64::from(fit.1) / f64::from(video.1.max(1)))
        .min(1.0);
    let side = |length: u32| ((f64::from(length) * ratio).round() as u32).max(1);
    (side(video.0), side(video.1))
}

// the picture as opaque rgba rows of the given size, which is never the larger one; each pixel
// averages a few of those it stands for
fn shrink(image: &Image, (width, height): (u32, u32)) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    if (width, height) == (image.width, image.height) {
        for color in &image.pixels {
            rgba.extend([color.red, color.green, color.blue, 255]);
        }
        return rgba;
    }
    let taps = |from: u32, to: u32| from.div_ceil(to).clamp(1, 3);
    let (across, down) = (taps(image.width, width), taps(image.height, height));
    let places = |from: u32, to: u32, taps: u32| -> Vec<usize> {
        (0..u64::from(to * taps))
            .map(|tap| ((2 * tap + 1) * u64::from(from) / u64::from(2 * to * taps)) as usize)
            .collect()
    };
    let columns = places(image.width, width, across);
    let rows = places(image.height, height, down);
    let count = across * down;
    for rows in rows.chunks_exact(down as usize) {
        for columns in columns.chunks_exact(across as usize) {
            let mut sum = [count / 2; 3];
            for row in rows {
                let start = row * image.width as usize;
                for column in columns {
                    let color = image.pixels[start + column];
                    sum[0] += u32::from(color.red);
                    sum[1] += u32::from(color.green);
                    sum[2] += u32::from(color.blue);
                }
            }
            rgba.extend(sum.map(|sum| (sum / count) as u8));
            rgba.push(255);
        }
    }
    rgba
}

impl ScriptRuntime {
    pub(crate) fn allow_picture_in_picture(&mut self, allowed: bool) {
        self.picture_in_picture.allowed = allowed;
    }

    pub(in crate::script) fn picture_in_picture_enabled(&self) -> bool {
        self.picture_in_picture.allowed
    }

    pub(crate) fn picture_in_picture_element(&self) -> Option<NodeId> {
        self.picture_in_picture.open.as_ref().map(|open| open.node)
    }

    // width and height of the window a page was given, nothing once it closed
    pub(in crate::script) fn picture_in_picture_size(
        &mut self,
        this: &Value,
    ) -> Result<(u32, u32), ScriptError> {
        let Value::Object(object) = this.resolve() else {
            return Err(self.type_error("Illegal invocation"));
        };
        if !self.implements(&Value::Object(object.clone()), "PictureInPictureWindow") {
            return Err(self.type_error("Illegal invocation"));
        }
        Ok(self
            .picture_in_picture
            .open
            .as_ref()
            .filter(|open| ObjectHandle::ptr_eq(&open.window, &object))
            .map_or((0, 0), |open| open.size))
    }

    fn picture_in_picture_refusal(&self, node: NodeId) -> Option<(&'static str, &'static str)> {
        if !self.picture_in_picture.allowed {
            return Some(("NotSupportedError", "Picture-in-Picture is not available."));
        }
        let document = self.document.borrow();
        if document
            .attribute(node, "disablepictureinpicture")
            .is_some()
        {
            return Some((
                "InvalidStateError",
                "\"disablePictureInPicture\" attribute is present.",
            ));
        }
        if !self.connected_to_document(node) {
            return Some(("InvalidStateError", "The element is not in a document."));
        }
        let element = self.media.elements.get(&node);
        if element.is_none_or(|element| element.ready == HAVE_NOTHING) {
            return Some((
                "InvalidStateError",
                "Metadata for the video element are not loaded yet.",
            ));
        }
        element
            .and_then(|element| element.info)
            .is_none_or(|info| info.width == 0)
            .then_some(("InvalidStateError", "The video element has no video track."))
    }

    pub(in crate::script) fn request_picture_in_picture(
        &mut self,
        node: NodeId,
    ) -> Result<Value, ScriptError> {
        let refusal = self.picture_in_picture_refusal(node).or_else(|| {
            let gesture =
                self.picture_in_picture.open.is_some() || self.transiently_active();
            (!gesture).then_some((
                "NotAllowedError",
                "Must be handling a user gesture if there isn't already an element in Picture-in-Picture.",
            ))
        });
        if let Some((name, reason)) = refusal {
            let message = format!(
                "Failed to execute 'requestPictureInPicture' on 'HTMLVideoElement': {reason}"
            );
            let error = dom_exception(name, &message);
            return Ok(Value::Promise(self.rejected_promise_value(error)));
        }
        self.activated_at = None;
        let window = self.enter_picture_in_picture(node)?;
        Ok(Value::Promise(self.fulfilled_promise(window)))
    }

    fn enter_picture_in_picture(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        if let Some(open) = &self.picture_in_picture.open
            && open.node == node
        {
            return Ok(Value::Object(open.window.clone()));
        }
        self.leave_picture_in_picture()?;
        let video = self.video_size(node);
        let (width, height) = contain(video, (64, 64));
        let mut blank = Image::new(width, height);
        blank.pixels.fill(Color::BLACK);
        let filled = self.fullscreen_element.is_some_and(|full| {
            full == node || self.document.borrow().ancestors(node).any(|up| up == full)
        });
        if filled {
            self.leave_fullscreen()?;
        }
        let prototype = self
            .intrinsics
            .navigator_apis
            .picture_in_picture_window
            .clone();
        let window = self.new_event_target(prototype);
        self.picture_in_picture.open = Some(Open {
            node,
            window: window.clone(),
            size: contain(video, FIRST_SIZE),
            fit: FIRST_SIZE,
            sent: None,
            blank: Arc::new(blank),
            notice: vec!["Playing in Picture-in-Picture".to_string()].into(),
            waiting: false,
        });
        let window = Value::Object(window);
        self.fire_picture_in_picture("enterpictureinpicture", node, window.clone())?;
        Ok(window)
    }

    fn fire_picture_in_picture(
        &mut self,
        name: &str,
        node: NodeId,
        window: Value,
    ) -> Result<(), ScriptError> {
        let event = self.new_event(
            "PictureInPictureEvent",
            name.to_string(),
            true,
            false,
            false,
            true,
        );
        event.set_field("pictureInPictureWindow", window);
        self.dispatch(&event, ListenerTarget::Node(node))?;
        Ok(())
    }

    // closes the window and tells the video that was in it
    pub(crate) fn leave_picture_in_picture(&mut self) -> Result<bool, ScriptError> {
        let _heap = heap::enter(self.heap_id);
        let Some(open) = self.picture_in_picture.open.take() else {
            return Ok(false);
        };
        let window = Value::Object(open.window);
        self.fire_picture_in_picture("leavepictureinpicture", open.node, window)?;
        Ok(true)
    }

    pub(in crate::script) fn exit_picture_in_picture(&mut self) -> Result<Value, ScriptError> {
        Ok(Value::Promise(if self.leave_picture_in_picture()? {
            self.fulfilled_promise(Value::Undefined)
        } else {
            self.rejected_promise_value(dom_exception(
                "InvalidStateError",
                "Failed to execute 'exitPictureInPicture' on 'Document': There is no Picture-in-Picture element in this document.",
            ))
        }))
    }

    // a video taken out of its document, or told not to, does not stay in the window
    pub(in crate::script) fn picture_in_picture_ended(&self) -> bool {
        self.picture_in_picture_element().is_some_and(|node| {
            !self.connected_to_document(node)
                || self
                    .document
                    .borrow()
                    .attribute(node, "disablepictureinpicture")
                    .is_some()
        })
    }

    // the video the user means: the one under the pointer, else the one that plays, with its
    // sound on before others, and the largest of several
    pub(in crate::script) fn video_under_pointer(&self, at: (f32, f32)) -> bool {
        self.picture_in_picture_candidate(Some(at), false).is_some()
    }

    fn picture_in_picture_candidate(
        &self,
        at: Option<(f32, f32)>,
        fallback: bool,
    ) -> Option<NodeId> {
        let main = self.document_node();
        let rank = |node: NodeId| {
            let element = &self.media.elements[&node];
            let (width, height) = self
                .bounding_box(node)
                .map_or((0.0, 0.0), |found| (found.width, found.height));
            let muted = self.document.borrow().attribute(node, "muted").is_some();
            let audible = !element.muted.unwrap_or(muted);
            (
                !element.paused,
                !element.paused && audible,
                (width * height) as u64,
            )
        };
        let usable = || {
            self.media
                .elements
                .keys()
                .copied()
                .filter(|&node| self.picture_in_picture_refusal(node).is_none())
        };
        let under = at.and_then(|(x, y)| {
            usable()
                .filter(|&node| self.document.borrow().shadow_including_root(node) == main)
                .filter(|&node| {
                    self.bounding_box(node).is_some_and(|found| {
                        (found.x..found.x + found.width).contains(&x)
                            && (found.y..found.y + found.height).contains(&y)
                    })
                })
                .max_by_key(|&node| rank(node))
        });
        if fallback {
            under.or_else(|| usable().max_by_key(|&node| rank(node)))
        } else {
            under
        }
    }

    // what the user did to the window, or to open one; false when it changed nothing
    pub(crate) fn picture_in_picture_action(
        &mut self,
        action: PictureInPictureAction,
    ) -> Result<bool, ScriptError> {
        use interfaces::Access::Set;
        let _heap = heap::enter(self.heap_id);
        if let PictureInPictureAction::Toggle { at } = action {
            if self.leave_picture_in_picture()? {
                return Ok(true);
            }
            let Some(node) = self.picture_in_picture_candidate(at, true) else {
                return Ok(false);
            };
            self.enter_picture_in_picture(node)?;
            return Ok(true);
        }
        let Some(open) = &mut self.picture_in_picture.open else {
            return Ok(false);
        };
        let node = open.node;
        match action {
            PictureInPictureAction::Toggle { .. } => {}
            PictureInPictureAction::Shown => open.waiting = false,
            PictureInPictureAction::Resize { css, device } => {
                let side = |length: u32| length.clamp(1, LARGEST_SIDE);
                open.fit = (side(device.0), side(device.1));
                let changed = std::mem::replace(&mut open.size, css) != css;
                let window = open.window.clone();
                if changed && let ObjectClass::EventTarget(id) = window.borrow().class {
                    self.fire(
                        ListenerTarget::Object(id),
                        "resize",
                        HostEventFields::default(),
                    )?;
                }
            }
            PictureInPictureAction::Close { pause } => {
                if pause {
                    self.steer_media(node, false);
                }
                self.leave_picture_in_picture()?;
            }
            PictureInPictureAction::TogglePlay => {
                let paused = self.media.elements.get(&node).is_none_or(|at| at.paused);
                self.steer_media(node, paused);
            }
            PictureInPictureAction::ToggleMute => {
                let muted = self.document.borrow().attribute(node, "muted").is_some();
                let muted = self
                    .media
                    .elements
                    .get(&node)
                    .and_then(|element| element.muted)
                    .unwrap_or(muted);
                self.media_member(node, "muted", Set, &[Value::Bool(!muted)])?;
            }
            PictureInPictureAction::SeekBy(_) | PictureInPictureAction::SeekTo(_) => {
                let now = self.clock;
                let Some(element) = self.media.elements.get(&node) else {
                    return Ok(false);
                };
                let (start, end) = element.seek_window();
                let length = end - start;
                if !(length.is_finite() && length > 0.0) {
                    return Ok(false);
                }
                let to = match action {
                    PictureInPictureAction::SeekBy(seconds) => element.current_time(now) + seconds,
                    PictureInPictureAction::SeekTo(share) => start + length * share,
                    _ => return Ok(false),
                };
                if !to.is_finite() {
                    return Ok(false);
                }
                let to = Value::Number(to.clamp(start, end));
                self.media_member(node, "currentTime", Set, &[to])?;
            }
        }
        Ok(true)
    }

    // the next frame for the window, none while it shows all there is or is still busy
    pub(crate) fn picture_in_picture_frame(&mut self) -> Option<PictureInPictureFrame> {
        let now = self.clock;
        let open = self.picture_in_picture.open.as_mut()?;
        if open.waiting {
            return None;
        }
        let element = self.media.elements.get(&open.node)?;
        let muted = self
            .document
            .borrow()
            .attribute(open.node, "muted")
            .is_some();
        let (start, end) = element.seek_window();
        let frame = PictureInPictureFrame {
            playing: !element.paused,
            muted: element.muted.unwrap_or(muted),
            position: element.current_time(now) - start,
            duration: end - start,
            ..PictureInPictureFrame::default()
        };
        let stamp = Stamp {
            presented: element.presented,
            fit: open.fit,
            playing: frame.playing,
            muted: frame.muted,
            position: (frame.position * 4.0) as i64,
            duration: frame.duration.to_bits(),
        };
        if open.sent == Some(stamp) {
            return None;
        }
        // one that only moves the progress bar carries no picture
        let same = open
            .sent
            .is_some_and(|sent| (sent.presented, sent.fit) == (stamp.presented, stamp.fit));
        let picture = element.frame.as_ref().filter(|_| !same);
        open.sent = Some(stamp);
        open.waiting = true;
        let Some(image) = picture
            .map(|picture| picture.pixels())
            .filter(|image| image.pixels.len() == image.width as usize * image.height as usize)
            .filter(|image| !image.pixels.is_empty())
        else {
            return Some(frame);
        };
        let (width, height) = contain((image.width, image.height), open.fit);
        Some(PictureInPictureFrame {
            video: (image.width, image.height),
            width,
            height,
            rgba: shrink(&image, (width, height)).into(),
            ..frame
        })
    }

    // what the page shows in place of a video that plays in the window
    pub(in crate::script) fn picture_in_picture_layer(&self, node: NodeId) -> Option<ImageLayer> {
        let open = self.picture_in_picture.open.as_ref()?;
        (open.node == node).then(|| ImageLayer {
            node,
            image: open.blank.clone(),
            background: None,
            captions: Some(open.notice.clone()),
        })
    }
}
