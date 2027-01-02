use crate::AccessibilityNode;
use crate::bridge::Waker;
use crate::layout::Size;
use crate::navigation::{
    Browser, Departure, Entrance, HistoryPlace, LastFrame, NavigationError, NavigationFailure,
    NavigationStatus, UserPreferences,
};
use crate::paint::Canvas;
pub use crate::script::KeyModifiers;
use crate::script::{Incoming, PauseSource};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{
    self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod a11y;
mod automation;
pub(crate) mod between;
pub mod gpu;
pub mod image_decoder;
pub(crate) mod interrupt;
mod logins;
mod names;
pub mod pdf;
#[cfg(all(target_os = "windows", feature = "windowed"))]
pub(crate) mod uia;

use between::{Between, Held};

thread_local! {
    pub(crate) static INPUT_TIME: Cell<Option<Instant>> = const { Cell::new(None) };
}

pub use a11y::{
    A11yNode, AccessibilityAction, AccessibilityDiff, AccessibilitySnapshot, LiveAnnouncement,
    LivePoliteness, SharedAccessibility, Toggle, diff_accessibility_snapshots,
};
pub use gpu::{
    GpuAdapter, GpuAdapterInfo, GpuAdapterOptions, GpuAddressMode, GpuBackendKind, GpuBindGroup,
    GpuBindGroupDescriptor, GpuBindGroupEntry, GpuBindingResource, GpuBlendState, GpuBuffer,
    GpuBufferDescriptor, GpuBufferUsage, GpuCommandBuffer, GpuCommandEncoder, GpuCompareFunction,
    GpuComputePass, GpuComputePipeline, GpuComputePipelineDescriptor, GpuDepthLoadOp,
    GpuDepthStencilState, GpuDevice, GpuFilterMode, GpuIndexFormat, GpuLimits, GpuLinuxSurfaceCaps,
    GpuLoadOp, GpuPowerPreference, GpuPrimitiveTopology, GpuQueue, GpuRenderPass,
    GpuRenderPassColorAttachment, GpuRenderPassDepthStencilAttachment, GpuRenderPipeline,
    GpuRenderPipelineDescriptor, GpuRenderProgram, GpuSampler, GpuSamplerDescriptor,
    GpuShaderModule, GpuShaderSource, GpuStoreOp, GpuTexture, GpuTextureDescriptor,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, HostGpu,
};
pub use image_decoder::{
    DecodedImageFrame, HostImageDecoder, ImageDecodeOptions, ImageDecoderConfig, ImageTrackInfo,
};
pub use logins::{LoginEvent, LoginField, LoginFill, LoginSent};
pub use names::PageNames;
pub use pdf::{PdfWriter, PressedPage, encode_pdf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PointerButton {
    Primary,
    Secondary,
    Auxiliary,
}

// the MouseEvent.button number of a host button
fn button_index(button: PointerButton) -> i16 {
    match button {
        PointerButton::Primary => 0,
        PointerButton::Auxiliary => 1,
        PointerButton::Secondary => 2,
    }
}

// w3c mouse event buttons bit for a host button
fn button_mask(button: PointerButton) -> u8 {
    match button {
        PointerButton::Primary => 1,
        PointerButton::Secondary => 2,
        PointerButton::Auxiliary => 4,
    }
}

#[derive(Clone, Copy, Default)]
pub struct PointerMoves {
    initial: u8,
}

impl PointerMoves {
    pub fn replaceable(&mut self, event: &InputEvent) -> bool {
        match event {
            // let gestures cross the drag threshold and establish direction before folding moves
            InputEvent::PointerDown { .. } => self.initial = 2,
            InputEvent::PointerUp { .. } => self.initial = 0,
            InputEvent::PointerMove { .. } if self.initial > 0 => self.initial -= 1,
            InputEvent::PointerMove { .. } => return true,
            _ => {}
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputEvent {
    Resize(Size),
    // how often the window's display refreshes, in millihertz
    RefreshRate(u32),
    // the display the window is on in CSS pixels: its whole size, and the part a taskbar or
    // dock leaves free as left, top, width and height
    Display {
        size: (f32, f32),
        available: [f32; 4],
    },
    // the window was shown, or hidden or minimised
    Visible(bool),
    ExitFullscreen,
    PictureInPicture(crate::PictureInPictureAction),
    PointerMove {
        x: f32,
        y: f32,
    },
    // files dragged in from another program
    FilesOver {
        x: f32,
        y: f32,
        paths: Vec<std::path::PathBuf>,
    },
    FilesLeft,
    // how far the mouse moved while the page holds the pointer in place
    PointerMotion {
        delta_x: f32,
        delta_y: f32,
    },
    // the window could not hold the pointer, or gave it back
    ExitPointerLock,
    FilesDropped {
        x: f32,
        y: f32,
        paths: Vec<std::path::PathBuf>,
    },
    PointerDown {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    PointerUp {
        x: f32,
        y: f32,
        button: PointerButton,
    },
    Click {
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },
    // discrete wheel scroll eased over frames unless reduced motion is set
    SmoothScroll {
        x: f32,
        y: f32,
        delta_x: f32,
        delta_y: f32,
    },
    KeyDown {
        key: String,
    },
    KeyDownWithModifiers {
        key: String,
        modifiers: KeyModifiers,
    },
    // a key press as a window reports it, with the physical key code and auto-repeat flag
    Key {
        key: String,
        code: String,
        modifiers: KeyModifiers,
        repeat: bool,
        pressed: bool,
    },
    TextInput {
        text: String,
    },
    CompositionUpdate {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    CompositionCommit {
        text: String,
    },
    CompositionCancel,
    // the window lost the focus, or got it
    Blur,
    Focus,
    ModifiersChanged(KeyModifiers),
    ScaleChanged(f32),
    PreferencesChanged(Box<UserPreferences>),
    AdvanceTime(u64),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContextMenuTarget {
    pub document_id: Option<String>,
    pub link_url: Option<String>,
    pub link_text: Option<String>,
    pub image_url: Option<String>,
    pub media_type: Option<String>,
    pub media_url: Option<String>,
    pub selection_text: Option<String>,
    pub editable: bool,
    pub video: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputResult {
    pub handled: bool,
    pub tasks_run: usize,
    pub frame_requested: bool,
    // the pointer shape after a pointer move, for the host to show
    pub cursor: Option<crate::css::Cursor>,
    // the address of the link under the pointer after a pointer move. it comes from the document
    // and not from the page's scripts, so a page can't show the user another one
    pub link: Option<String>,
    // the address the drag under way carries, which can be let go outside of the page
    pub dragged: Option<String>,
    pub context_menu: Option<Box<ContextMenuTarget>>,
    // a press on an app-region drag area, which the window answers instead of the page
    pub region: Option<RegionPress>,
    // viewport-clamped css rect [x, y, w, h] of the focused text control for os ime candidate popups
    pub ime_cursor_area: Option<[i32; 4]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionPress {
    Move,
    ToggleMaximize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PrintOptions {
    // paper dimensions in postscript points (1/72 inch); default a4 (595.28 x 841.89)
    pub paper_width_pt: f32,
    pub paper_height_pt: f32,
    // [top, right, bottom, left] margins in postscript points
    pub margins_pt: [f32; 4],
    pub landscape: bool,
    pub scale: f32,
    pub dpi: f32,
    pub print_background: bool,
    pub grayscale: bool,
    // smaller than the scale where the page would otherwise run off the side of the paper
    pub fit: bool,
    pub selection_only: bool,
    pub max_pages: usize,
}

impl Default for PrintOptions {
    fn default() -> Self {
        Self::a4()
    }
}

impl PrintOptions {
    pub const fn a4() -> Self {
        Self {
            paper_width_pt: 595.28,
            paper_height_pt: 841.89,
            margins_pt: [36.0; 4],
            landscape: false,
            scale: 1.0,
            dpi: 96.0,
            print_background: true,
            grayscale: false,
            fit: false,
            selection_only: false,
            max_pages: 200,
        }
    }

    pub const fn letter() -> Self {
        Self {
            paper_width_pt: 612.0,
            paper_height_pt: 792.0,
            ..Self::a4()
        }
    }

    pub fn effective_page_size_pt(self) -> (f32, f32) {
        if self.landscape {
            (self.paper_height_pt, self.paper_width_pt)
        } else {
            (self.paper_width_pt, self.paper_height_pt)
        }
    }

    pub fn printable_size_pt(self) -> (f32, f32) {
        let (w, h) = self.effective_page_size_pt();
        let [top, right, bottom, left] = self.margins_pt;
        ((w - left - right).max(1.0), (h - top - bottom).max(1.0))
    }

    pub fn validate(self) -> Result<(), String> {
        let (w, h) = self.effective_page_size_pt();
        if !w.is_finite() || !h.is_finite() || w < 36.0 || h < 36.0 || w > 14_400.0 || h > 14_400.0
        {
            return Err(format!("invalid print paper dimensions {w}x{h} pt"));
        }
        let [top, right, bottom, left] = self.margins_pt;
        if self.margins_pt.iter().any(|m| !m.is_finite() || *m < 0.0)
            || left + right >= w - 1.0
            || top + bottom >= h - 1.0
        {
            return Err("print margins must be non-negative and fit inside paper size".to_string());
        }
        if !self.scale.is_finite() || !(0.1..=4.0).contains(&self.scale) {
            return Err(format!(
                "print scale {} must be within 0.1..=4.0",
                self.scale
            ));
        }
        if !self.dpi.is_finite() || !(36.0..=600.0).contains(&self.dpi) {
            return Err(format!("print dpi {} must be within 36..=600", self.dpi));
        }
        if self.max_pages == 0 {
            return Err("print max_pages must be at least 1".to_string());
        }
        Ok(())
    }

    pub fn viewport_css(self) -> Size {
        let (pw, ph) = self.printable_size_pt();
        let pt_to_css = 96.0 / 72.0;
        Size {
            width: (pw * pt_to_css / self.scale).max(1.0),
            height: (ph * pt_to_css / self.scale).max(1.0),
        }
    }

    pub fn render_scale(self) -> f32 {
        (self.dpi / 96.0) * self.scale
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintPage {
    pub width: u32,
    pub height: u32,
    // premultiplied rgba pixels top-to-bottom
    pub rgba: Vec<u8>,
    // resolved page sheet size in postscript points when css @page overrides document options
    pub paper_size_pt: Option<(f32, f32)>,
    // resolved pdf margins [top, right, bottom, left] in points; zero when rendered inside rgba
    pub margins_pt: Option<[f32; 4]>,
}

#[derive(Clone, Debug)]
pub struct PrintDocument {
    pub title: Option<String>,
    pub options: PrintOptions,
    pub pages: Vec<PrintPage>,
}

pub trait PrintProvider {
    fn render_pdf(&self, document: &PrintDocument) -> Result<Vec<u8>, String>;
}

pub(crate) fn render_browser_print_pages(
    browser: &mut Browser,
    options: PrintOptions,
) -> Result<PrintDocument, String> {
    let mut job = browser.print_job().map_err(|error| error.to_string())?;
    let sheets = job.lay_out(options, None)?.sheets;
    let pages = (0..sheets.len())
        .map(|page| job.paint(page, options.dpi, 0..u32::MAX))
        .collect::<Result<_, _>>()?;
    Ok(PrintDocument {
        title: browser.title(),
        options,
        pages,
    })
}

// layout and paint go one call deeper for each level of the tree, and a debug build's calls
// are large, so the engine's thread reserves far more than the default; only what is touched
// is ever backed by memory
pub const ENGINE_STACK: usize = 64 << 20;

#[derive(Clone, Debug)]
pub struct Frame {
    pub sequence: u64,
    pub viewport: Size,
    pub scale: f32,
    pub title: Option<String>,
    // whether the page asked for fullscreen through requestFullscreen
    pub fullscreen: bool,
    // whether an element of the page holds the pointer through requestPointerLock
    pub pointer_locked: bool,
    pub canvas: std::sync::Arc<Canvas>,
    // the page's canvas colour, which fills the window past this frame while one of a new
    // size is made
    pub background: [u8; 3],
    // video frames to show under the canvas where it leaves them transparent
    #[cfg_attr(not(feature = "windowed"), expect(dead_code))]
    pub(crate) planes: Vec<crate::paint::PlaneFrame>,
}

impl Frame {
    pub fn canvas_revision(&self) -> u64 {
        self.canvas.number()
    }

    // base revision and device-pixel damage rects [left, top, right, bottom] when incremental
    pub fn damage_rects(&self) -> Option<(u64, Vec<[u32; 4]>)> {
        let (base, boxes) = self.canvas.revision().damage()?;
        #[cfg(feature = "windowed")]
        {
            let bounds = boxes.bounds();
            if bounds[0] >= bounds[2] || bounds[1] >= bounds[3] {
                return Some((base, Vec::new()));
            }
        }
        Some((base, boxes.iter().collect()))
    }
}

pub struct EngineHost {
    browser: Browser,
    viewport: Size,
    scale: f32,
    selecting: bool,
    selecting_thumb: Option<crate::ThumbDrag>,
    resizing: Option<crate::navigation::ResizeDrag>,
    range_drag: Option<crate::layout::RangeDrag>,
    next_frame: u64,
    dirty: bool,
    // a hidden window is painted no frames; what changed meanwhile shows when it returns
    visible: bool,
    // milliseconds of host clock, used to count rapid presses as one series
    clock: u64,
    // the time being advanced is what a live window found gone, so one frame is drawn for it
    ticking: bool,
    last_press: Option<Press>,
    // the press in progress went to a drag region, so its release and click stay out of the page
    region_press: bool,
    // a press was let go on a select's menu, so the click that follows isn't the page's
    menu_release: bool,
    // where a primary press on a draggable element began, until it moves far enough to drag
    drag_press: Option<(f32, f32, crate::dom::NodeId)>,
    // the press became a drag, so its release and click aren't the page's
    drag_spent: bool,
    // the frames go to a presenter that can show videos under the canvas
    planes: bool,
    // in-flight discrete wheel scroll easing toward its target offset
    smooth_scroll: Option<SmoothScroll>,
    // the page was scrolled by the next wheel before it could be told of it
    wheel_taken: bool,
    wheel_run: Option<WheelRun>,
    beat: Beat,
    // bitmask matching w3c mouse event buttons (1=primary, 2=secondary, 4=auxiliary)
    pointer_buttons: u8,
    // original viewport/scale/display saved before cdp Emulation.setDeviceMetricsOverride
    emulated_metrics: Option<EmulatedMetrics>,
    // active touch points tracked across cdp Input.dispatchTouchEvent sequences
    active_touches: Vec<crate::navigation::TouchEventPoint>,
    touch_tap_start: Option<(i64, f32, f32)>,
    touch_prevented: bool,
    // the host has a video in a window of its own to close when the page lets go of it
    picture_in_picture: bool,
    // for a host that keeps logins
    logins: Option<logins::LoginWatch>,
    // for one that hides things
    names: Option<names::NameWatch>,
}

#[derive(Clone, Copy)]
struct EmulatedMetrics {
    viewport: Size,
    scale: f32,
    display: Option<((f32, f32), [f32; 4])>,
}

// the display's own pace, which a page keeps while it is told of every frame that was taken
#[derive(Clone, Copy, Default)]
struct Beat {
    last: Option<Instant>,
    // whether what moves has yet to take its step for the frame after that
    step_due: bool,
}

impl Beat {
    // how much longer than a frame the next one is waited for, as clocks differ
    const LATE: Duration = Duration::from_millis(2);

    // how long after the last frame the next is due without having been told so
    fn slot(self, frame: Duration) -> Duration {
        match self.goes_on(frame) {
            true => frame + Self::LATE,
            false => frame,
        }
    }

    fn goes_on(self, frame: Duration) -> bool {
        self.last.is_some_and(|at| at.elapsed() < frame * 3)
    }

    // the display took the last frame, so the next is due
    fn came(&mut self, frame: Duration, last_frame: &mut Option<Instant>) {
        let now = Instant::now();
        self.last = Some(now);
        self.step_due = true;
        let before = now.checked_sub(self.slot(frame));
        *last_frame = last_frame.map(|at| before.map_or(at, |before| at.min(before)));
    }
}

#[derive(Clone, Copy)]
struct SmoothScroll {
    // what the first wheel took hold of, which keeps the whole scroll
    node: crate::dom::NodeId,
    across: Glide,
    down: Glide,
    // when it last moved, by the clock of a page that keeps real time
    at: Instant,
}

impl SmoothScroll {
    fn new(node: crate::dom::NodeId, x: f32, y: f32) -> Self {
        let mut scroll = Self {
            node,
            across: Glide::default(),
            down: Glide::default(),
            at: Instant::now(),
        };
        scroll.add(x, y);
        scroll
    }

    fn add(&mut self, x: f32, y: f32) {
        self.across.add(x);
        self.down.add(y);
    }

    fn take_step(&mut self, milliseconds: f32, scale: f32) -> (f32, f32) {
        self.at = Instant::now();
        (
            self.across.take_step(milliseconds, scale),
            self.down.take_step(milliseconds, scale),
        )
    }

    // what is left of the way
    fn rest(&self) -> (f32, f32) {
        (self.across.left, self.down.left)
    }

    fn since_last_step(&self) -> f32 {
        self.at.elapsed().as_secs_f32() * 1000.0
    }

    fn is_done(&self) -> bool {
        self.rest() == (0.0, 0.0)
    }
}

// turns of a wheel that come close upon each other at one place. what the page let the first of
// them do the others do without asking it, and all of them move what the first took hold of
#[derive(Clone, Copy)]
struct WheelRun {
    at: Instant,
    place: (f32, f32),
    node: Option<crate::dom::NodeId>,
}

impl WheelRun {
    const PAUSE: Duration = Duration::from_millis(500);
    const SLOP: f32 = 10.0;

    fn is_near(&self, place: (f32, f32)) -> bool {
        (self.place.0 - place.0).abs() <= Self::SLOP && (self.place.1 - place.1).abs() <= Self::SLOP
    }

    // the run that another turn belongs to, if it is no first one
    fn that_goes_on(run: Option<Self>, at: Instant, place: (f32, f32)) -> Option<Self> {
        run.filter(|run| run.is_near(place) && at.saturating_duration_since(run.at) < Self::PAUSE)
    }

    fn after(
        run: Option<Self>,
        at: Instant,
        place: (f32, f32),
        scroll: Option<SmoothScroll>,
    ) -> Self {
        Self {
            at,
            place: run.map_or(place, |run| run.place),
            node: (scroll.map(|scroll| scroll.node)).or(run.and_then(|run| run.node)),
        }
    }
}

// a way that a wheel asks for along one axis. it is gone as by a spring that never swings back,
// which takes up the speed it has when more is asked for, so turning a wheel on and on moves a
// page evenly and not by notches
#[derive(Clone, Copy, Default)]
struct Glide {
    left: f32,
    // in pixels a millisecond
    speed: f32,
}

impl Glide {
    // half of the way takes 1.7 of these, in milliseconds, and nine tenths 3.9
    const PACE: f32 = 33.0;
    // less than this is gone with the step before, so that none is left to wake up for
    const LEAST: f32 = 0.5;

    fn add(&mut self, way: f32) {
        if way == 0.0 {
            return;
        }
        if self.left != 0.0 && self.left.signum() != way.signum() {
            *self = Self::default();
        }
        self.left += way;
    }

    // steps are whole device pixels, at least one, so a frame can move the pixels of the last
    // one; what rounding leaves out stays for the next step
    fn take_step(&mut self, milliseconds: f32, scale: f32) -> f32 {
        let (left, speed) = (self.left, self.speed);
        let time = milliseconds.min(1000.0) / Self::PACE;
        let fade = (-time).exp();
        let pull = left - speed * Self::PACE;
        let then = (left + pull * time) * fade;
        self.speed = (speed + pull * time / Self::PACE) * fade;
        let device = ((left - then) * scale).round();
        let step = match device == 0.0 || device.signum() != left.signum() {
            true => left.signum() / scale,
            false => device / scale,
        };
        if left.abs() - step.abs() <= Self::LEAST {
            *self = Self::default();
            return left;
        }
        self.left = left - step;
        step
    }
}

#[derive(Clone, Copy)]
struct Press {
    time: u64,
    x: f32,
    y: f32,
    count: u32,
}

// how far a press moves before it drags, in CSS pixels along either axis, as in Blink
#[cfg(target_os = "macos")]
const DRAG_THRESHOLD: f32 = 3.0;
#[cfg(not(target_os = "macos"))]
const DRAG_THRESHOLD: f32 = 4.0;

// the platform defaults on Windows; a press inside both continues the series
const MULTI_CLICK_MILLISECONDS: u64 = 500;
const MULTI_CLICK_DISTANCE: f32 = 4.0;

#[derive(Debug)]
pub enum EngineWorkerEvent {
    Navigated {
        request_id: u64,
        result: Result<NavigationStatus, NavigationError>,
    },
    Input {
        request_id: u64,
        result: Result<InputResult, NavigationError>,
    },
    Frame {
        request_id: u64,
        result: Result<Option<Frame>, NavigationError>,
    },
    Accessibility {
        request_id: u64,
        tree: Option<AccessibilityNode>,
    },
    NavigationFailure {
        request_id: u64,
        failure: Option<NavigationFailure>,
    },
    Evaluated {
        id: u64,
        result: Result<String, String>,
    },
    // the document may still be loading after its first frame
    PageLoading(bool),
    // whether a live worker's page can be heard
    Sounds(bool),
    NavigationChanged {
        url: String,
        title: Option<String>,
        can_back: bool,
        can_forward: bool,
        scroll: (f32, f32),
        place: HistoryPlace,
    },
    // the page was left for one in another process
    Departed(Box<Departure>),
    Console {
        level: String,
        message: String,
    },
    Metrics {
        id: u64,
        json: String,
    },
    DomTree {
        id: u64,
        json: String,
    },
    NodeInspected {
        id: u64,
        json: String,
    },
    // the next frame of a video in a window of its own, answered with
    // PictureInPictureAction::Shown to get another, or none once the window should close
    PictureInPicture(Option<crate::PictureInPictureFrame>),
    // from a live worker told to watch for logins
    Login(LoginEvent),
    // from one told to watch for names
    Names(PageNames),
    // a live worker's page changed on its own and has a new frame to render
    Invalidated,
    // a live worker's own clock failed
    Failed(NavigationError),
}

pub(crate) enum EngineWorkerCommand {
    Navigate {
        request_id: u64,
        url: String,
    },
    GoBack {
        request_id: u64,
    },
    GoForward {
        request_id: u64,
    },
    Reload {
        request_id: u64,
    },
    Enter {
        request_id: u64,
        entrance: Box<Entrance>,
    },
    Depart {
        request_id: u64,
    },
    SetUserCss {
        css: Option<String>,
    },
    Evaluate {
        request_id: u64,
        source: String,
        after_scripts: bool,
    },
    Inject {
        request_id: u64,
        injection: Box<crate::ScriptInjection>,
        frames: Vec<crate::ScriptFrame>,
    },
    SetScroll {
        x: f32,
        y: f32,
    },
    SetZoom {
        zoom: f32,
    },
    SetMuted {
        muted: bool,
    },
    WatchLogins,
    WatchNames,
    FillLogin(Box<LoginFill>),
    TrimMemory,
    Redraw,
    Sheets(bool),
    DropKeptPages,
    QueryMetrics {
        request_id: u64,
    },
    QueryDom {
        request_id: u64,
        max_depth: usize,
    },
    InspectNode {
        request_id: u64,
        node_id: u64,
    },
    Print,
    Input {
        request_id: u64,
        event: InputEvent,
        queued_at: Instant,
    },
    Render {
        request_id: u64,
    },
    // the display has taken the last frame, so the next one is due whatever the clock says
    Taken,
    // the frames go to a presenter that shows videos under the canvas
    #[cfg_attr(not(feature = "windowed"), expect(dead_code))]
    Planes,
    Accessibility {
        request_id: u64,
    },
    AccessibilitySnapshot {
        reply: SyncSender<Option<Arc<a11y::AccessibilitySnapshot>>>,
    },
    AccessibilityAction(a11y::AccessibilityAction),
    NavigationFailure {
        request_id: u64,
    },
    // work arrived from another thread
    Wake,
    // an event for the page's ceri.listen callbacks
    HostEvent {
        name: String,
        payload: String,
    },
    Inspector(crate::devtools::Inbound),
    ConfirmClose {
        request_id: u64,
        answer: Box<dyn FnOnce(bool) + Send>,
    },
    StopLoading {
        request_id: u64,
    },
    Shutdown,
}

impl EngineWorkerCommand {
    fn interrupt(&self) -> Option<u64> {
        match *self {
            Self::Navigate { request_id, .. }
            | Self::GoBack { request_id }
            | Self::GoForward { request_id }
            | Self::Reload { request_id }
            | Self::Enter { request_id, .. }
            | Self::Depart { request_id }
            | Self::ConfirmClose { request_id, .. }
            | Self::StopLoading { request_id } => Some(request_id),
            _ => None,
        }
    }
}

struct WorkerThreadGuard {
    alive: Arc<AtomicBool>,
}

impl Drop for WorkerThreadGuard {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        // release thread-local fonts before unregistering the directwrite loader
        crate::font::clear_active_fonts();
        #[cfg(windows)]
        crate::dwrite::release_thread();
    }
}

fn worker_panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(msg) = payload.downcast_ref::<&str>() {
        format!("engine worker panicked: {msg}")
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        format!("engine worker panicked: {msg}")
    } else {
        "engine worker panicked".to_string()
    }
}

pub struct EngineWorker {
    interrupt: Arc<interrupt::Interrupt>,
    commands: SyncSender<EngineWorkerCommand>,
    events: Receiver<EngineWorkerEvent>,
    next_request_id: Cell<u64>,
    // the window's entry in the devtools target list, while devtools are served
    _devtools: Option<crate::devtools::Registration>,
    accessibility: Arc<a11y::SharedAccessibility>,
    alive: Arc<AtomicBool>,
}

impl EngineWorker {
    pub fn spawn<F>(viewport: Size, factory: F) -> Result<Self, String>
    where
        F: FnOnce() -> Result<Browser, String> + Send + 'static,
    {
        let (commands, command_receiver) = mpsc::sync_channel(64);
        let (events, event_receiver) = mpsc::channel();
        let (ready, ready_receiver) = mpsc::channel();
        let accessibility = Arc::new(a11y::SharedAccessibility::new(commands.clone()));
        let worker_a11y = accessibility.clone();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = alive.clone();
        let interrupt = Arc::new(interrupt::Interrupt::default());
        let signal = interrupt.clone();
        thread::Builder::new()
            .name("ceri-engine".to_string())
            .stack_size(ENGINE_STACK)
            .spawn(move || {
                let _allocator = crate::enter_engine_allocator();
                let _guard = WorkerThreadGuard {
                    alive: worker_alive,
                };
                let panic_events = events.clone();
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let browser = match factory() {
                        Ok(browser) => browser,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return;
                        }
                    };
                    if browser.is_web_mode() {
                        signal.watch();
                    }
                    let _ = ready.send(Ok(()));
                    let mut host = EngineHost::new(browser, viewport);
                    run_engine_worker(&mut host, command_receiver, events, worker_a11y);
                    close_page(&mut host);
                })) {
                    let _ = panic_events.send(EngineWorkerEvent::Failed(NavigationError::Script(
                        worker_panic_message(payload),
                    )));
                }
            })
            .map_err(|error| format!("could not start engine worker: {error}"))?;
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                commands,
                events: event_receiver,
                next_request_id: Cell::new(1),
                interrupt,
                _devtools: None,
                accessibility,
                alive,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("engine worker stopped during initialization".to_string()),
        }
    }

    // a worker whose page keeps real time, waking itself for timers and animation, and
    // calling notify whenever it has an event to poll
    pub fn spawn_live<F>(viewport: Size, factory: F, notify: Waker) -> Result<Self, String>
    where
        F: FnOnce() -> Result<Browser, String> + Send + 'static,
    {
        Self::spawn_live_with_exit(viewport, factory, notify, None)
    }

    #[cfg_attr(not(feature = "windowed"), allow(dead_code))]
    pub(crate) fn spawn_live_with_exit<F>(
        viewport: Size,
        factory: F,
        notify: Waker,
        on_exit: Option<Waker>,
    ) -> Result<Self, String>
    where
        F: FnOnce() -> Result<Browser, String> + Send + 'static,
    {
        let (commands, command_receiver) = mpsc::sync_channel(64);
        let (events, event_receiver) = mpsc::channel();
        let (ready, ready_receiver) = mpsc::channel();
        let wake = commands.clone();
        let accessibility = Arc::new(a11y::SharedAccessibility::new(commands.clone()));
        let worker_a11y = accessibility.clone();
        let devtools = crate::devtools::register(commands.clone());
        let page = devtools
            .as_ref()
            .map(|registration| registration.page.clone());
        let target = devtools
            .as_ref()
            .map(|registration| registration.id.clone());
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = alive.clone();
        let interrupt = Arc::new(interrupt::Interrupt::default());
        let signal = interrupt.clone();
        let worker = thread::Builder::new()
            .name("ceri-engine".to_string())
            .stack_size(ENGINE_STACK)
            .spawn(move || {
                let _allocator = crate::enter_engine_allocator();
                let _guard = WorkerThreadGuard {
                    alive: worker_alive,
                };
                let panic_events = events.clone();
                let panic_notify = notify.clone();
                if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some(target) = target {
                        crate::script::set_frame_id(&target);
                    }
                    let mut browser = match factory() {
                        Ok(browser) => browser,
                        Err(error) => {
                            let _ = ready.send(Err(error));
                            return;
                        }
                    };
                    let wakes = Arc::new(Wakes::default());
                    let waking = wakes.clone();
                    browser.set_waker(Arc::new(move || waking.send(&wake)));
                    if browser.is_web_mode() {
                        signal.watch();
                    }
                    let _ = ready.send(Ok(()));
                    let mut host = EngineHost::new(browser, viewport);
                    run_live_engine_worker(
                        &mut host,
                        command_receiver,
                        events,
                        notify,
                        page,
                        worker_a11y,
                        &wakes,
                    );
                    close_page(&mut host);
                })) {
                    let _ = panic_events.send(EngineWorkerEvent::Failed(NavigationError::Script(
                        worker_panic_message(payload),
                    )));
                    panic_notify();
                }
            })
            .map_err(|error| format!("could not start engine worker: {error}"))?;
        // the heap a worker leaves behind is only abandoned once its thread has ended, so the
        // release that hands a closed window's page back to the system runs after it
        if cfg!(feature = "mimalloc") || on_exit.is_some() {
            let _ = thread::Builder::new()
                .name("ceri-release".to_string())
                .stack_size(64 * 1024)
                .spawn(move || {
                    let _ = worker.join();
                    crate::release_after_worker_exit();
                    if let Some(on_exit) = on_exit {
                        on_exit();
                        // catch async com, tsf and dwm teardown that finishes after window destruction
                        #[cfg(all(target_os = "windows", feature = "windowed"))]
                        {
                            thread::sleep(Duration::from_millis(600));
                            on_exit();
                        }
                    }
                });
        } else {
            drop(worker);
        }
        match ready_receiver.recv() {
            Ok(Ok(())) => Ok(Self {
                commands,
                events: event_receiver,
                next_request_id: Cell::new(1),
                interrupt,
                _devtools: devtools,
                accessibility,
                alive,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("engine worker stopped during initialization".to_string()),
        }
    }

    pub fn navigate(&mut self, url: impl Into<String>) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Navigate {
            request_id,
            url: url.into(),
        })?;
        Ok(request_id)
    }

    pub fn go_back(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::GoBack { request_id })?;
        Ok(request_id)
    }

    pub fn go_forward(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::GoForward { request_id })?;
        Ok(request_id)
    }

    pub fn reload(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Reload { request_id })?;
        Ok(request_id)
    }

    // shows a page after one that another process showed in the same tab
    pub fn enter(&mut self, entrance: Entrance) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Enter {
            request_id,
            entrance: Box::new(entrance),
        })?;
        Ok(request_id)
    }

    // has the page make way for one in another process, which Departed answers
    pub fn depart(&mut self) -> Result<(), String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Depart { request_id })
    }

    pub fn set_user_css(&mut self, css: Option<String>) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::SetUserCss { css })?;
        Ok(request_id)
    }

    pub fn evaluate(&mut self, source: impl Into<String>) -> Result<u64, String> {
        self.queue_evaluation(source.into(), true)
    }

    /// read or update the current document without draining the deferred script queue
    pub fn evaluate_current(&mut self, source: impl Into<String>) -> Result<u64, String> {
        self.queue_evaluation(source.into(), false)
    }

    fn queue_evaluation(&mut self, source: String, after_scripts: bool) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Evaluate {
            request_id,
            source,
            after_scripts,
        })?;
        Ok(request_id)
    }

    pub fn inject_script(&mut self, injection: crate::ScriptInjection) -> Result<u64, String> {
        self.inject_frames(injection, vec![])
    }

    pub fn inject_frames(
        &mut self,
        injection: crate::ScriptInjection,
        frames: Vec<crate::ScriptFrame>,
    ) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Inject {
            request_id,
            injection: Box::new(injection),
            frames,
        })?;
        Ok(request_id)
    }

    pub fn set_scroll(&mut self, x: f32, y: f32) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::SetScroll { x, y })?;
        Ok(request_id)
    }

    pub fn set_zoom(&mut self, zoom: f32) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::SetZoom { zoom })?;
        Ok(request_id)
    }

    // has the page's login forms told of as EngineWorkerEvent::Login from here on
    pub fn watch_logins(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::WatchLogins)
    }

    // has the classes and ids of the page told of as EngineWorkerEvent::Names from here on, and
    // all of them once more when that was so already
    pub fn watch_names(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::WatchNames)
    }

    pub fn fill_login(&mut self, fill: LoginFill) -> Result<(), String> {
        self.queue(EngineWorkerCommand::FillLogin(Box::new(fill)))
    }

    pub fn set_muted(&mut self, muted: bool) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::SetMuted { muted })?;
        Ok(request_id)
    }

    pub fn trim_memory(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::TrimMemory)?;
        Ok(request_id)
    }

    // lets go of the pages held for going back and forward, which load again then
    pub fn drop_kept_pages(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::DropKeptPages)?;
        Ok(request_id)
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn query_metrics(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::QueryMetrics { request_id })?;
        Ok(request_id)
    }

    pub fn query_dom(&mut self, max_depth: usize) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::QueryDom {
            request_id,
            max_depth,
        })?;
        Ok(request_id)
    }

    pub fn inspect_node(&mut self, node_id: u64) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::InspectNode {
            request_id,
            node_id,
        })?;
        Ok(request_id)
    }

    // has the page printed, which its script dialogs then show the user
    pub fn print(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::Print)
    }

    pub fn input(&mut self, event: InputEvent) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Input {
            request_id,
            event,
            queued_at: Instant::now(),
        })?;
        Ok(request_id)
    }

    // an event for the page's ceri.listen callbacks
    pub fn emit(&mut self, name: &str, payload: &str) -> Result<(), String> {
        self.queue(EngineWorkerCommand::HostEvent {
            name: name.to_string(),
            payload: payload.to_string(),
        })
    }

    pub fn render(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Render { request_id })?;
        Ok(request_id)
    }

    // the display has taken the last frame. told so after each, the page keeps its pace
    pub fn frame_taken(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::Taken)
    }

    // has a frame come even if nothing changed, for a window that lost the last one
    pub fn redraw(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::Redraw)
    }

    // whether frames may come with a sheet to be laid over their picture, which is there for who
    // can do that without going over every pixel
    pub fn allow_sheets(&mut self, allowed: bool) -> Result<(), String> {
        self.queue(EngineWorkerCommand::Sheets(allowed))
    }

    #[cfg(feature = "windowed")]
    pub(crate) fn show_planes(&mut self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::Planes)
    }

    pub fn accessibility(&self) -> Arc<SharedAccessibility> {
        self.accessibility.clone()
    }

    pub fn accessibility_tree(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::Accessibility { request_id })?;
        Ok(request_id)
    }

    pub fn last_navigation_failure(&mut self) -> Result<u64, String> {
        let request_id = self.next_request();
        self.queue(EngineWorkerCommand::NavigationFailure { request_id })?;
        Ok(request_id)
    }

    pub fn poll(&self) -> Vec<EngineWorkerEvent> {
        self.events.try_iter().collect()
    }

    pub fn wait(&self) -> Result<EngineWorkerEvent, String> {
        self.events
            .recv()
            .map_err(|_| "engine worker stopped".to_string())
    }

    pub fn interrupt_handle(&self) -> impl Fn() + Send + 'static {
        let signal = self.interrupt.clone();
        move || signal.stop_current()
    }

    pub fn try_stop_loading(&self) -> Result<(), String> {
        self.queue(EngineWorkerCommand::StopLoading {
            request_id: self.next_request(),
        })
    }

    pub fn stop_loading(&self) {
        if self.try_stop_loading().is_err() {
            self.interrupt.stop_current();
        }
    }

    // ends the worker once the page has heard that it is closed; the flag clears when it has
    pub fn shutdown(self) -> Arc<AtomicBool> {
        self.interrupt.request(u64::MAX);
        let _ = self.commands.try_send(EngineWorkerCommand::Shutdown);
        self.alive
    }

    // asks the page whether it may be closed; the answer comes on the worker's thread
    pub fn confirm_close(&self, answer: impl FnOnce(bool) + Send + 'static) -> Result<(), String> {
        self.queue(EngineWorkerCommand::ConfirmClose {
            request_id: self.next_request(),
            answer: Box::new(answer),
        })
    }

    fn queue(&self, command: EngineWorkerCommand) -> Result<(), String> {
        let interrupt = command.interrupt();
        match self.commands.try_send(command) {
            Ok(()) => {
                if let Some(id) = interrupt {
                    self.interrupt.request(id);
                }
                Ok(())
            }
            Err(TrySendError::Full(_)) => Err("engine worker queue is full".to_string()),
            Err(TrySendError::Disconnected(_)) => Err("engine worker is unavailable".to_string()),
        }
    }

    fn next_request(&self) -> u64 {
        let request_id = self.next_request_id.get();
        self.next_request_id.set(request_id.saturating_add(1));
        request_id
    }
}

fn normalize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

// whether a page can be heard, for which the gaps between short sounds are no silence
#[derive(Default)]
struct Heard {
    last: Option<Instant>,
    told: bool,
}

impl Heard {
    const SILENT_AFTER: Duration = Duration::from_secs(2);

    fn changes(&mut self, plays: bool, now: Instant) -> Option<bool> {
        if plays {
            self.last = Some(now);
        }
        let heard = (self.last).is_some_and(|at| now - at < Self::SILENT_AFTER);
        (std::mem::replace(&mut self.told, heard) != heard).then_some(heard)
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        let last = self.last.filter(|_| self.told)?;
        Some(Self::SILENT_AFTER.saturating_sub(now - last))
    }
}

struct NavTracker {
    loading: bool,
    url: String,
    title: Option<String>,
    can_back: bool,
    can_forward: bool,
}

impl NavTracker {
    fn capture(host: &EngineHost) -> Self {
        Self {
            loading: host.browser.page_loading(),
            url: host.browser.current_url_string().unwrap_or_default(),
            title: host.browser.title(),
            can_back: host.browser.can_go_back(),
            can_forward: host.browser.can_go_forward(),
        }
    }

    fn changes(
        &mut self,
        host: &mut EngineHost,
        force: bool,
    ) -> impl Iterator<Item = EngineWorkerEvent> + use<> {
        let next = Self::capture(host);
        let differs = next.url != self.url
            || next.title != self.title
            || next.can_back != self.can_back
            || next.can_forward != self.can_forward
            || host.browser.has_moved();
        let loading = (force || self.loading != next.loading)
            .then_some(EngineWorkerEvent::PageLoading(next.loading));
        *self = next;
        let nav = (force || differs).then(|| EngineWorkerEvent::NavigationChanged {
            url: self.url.clone(),
            title: self.title.clone(),
            can_back: self.can_back,
            can_forward: self.can_forward,
            scroll: host.browser.document_scroll_offset(),
            place: host.browser.history_place(),
        });
        nav.into_iter().chain(loading)
    }
}

// the window is gone, so a page whose storage cannot be saved has nobody left to tell
fn close_page(host: &mut EngineHost) {
    interrupt::accept(u64::MAX);
    if let Err(error) = host.browser.close_page() {
        eprintln!("ceri: the page's storage was not saved: {error}");
    }
}

fn run_engine_worker(
    host: &mut EngineHost,
    commands: Receiver<EngineWorkerCommand>,
    events: Sender<EngineWorkerEvent>,
    accessibility: Arc<a11y::SharedAccessibility>,
) {
    let mut nav = NavTracker::capture(host);
    let send = {
        let events = events.clone();
        move |event| events.send(event).is_ok()
    };
    while let Ok(command) = commands.recv() {
        if interrupt::closing() || matches!(command, EngineWorkerCommand::Shutdown) {
            break;
        }
        let is_nav_cmd = matches!(
            command,
            EngineWorkerCommand::GoBack { .. }
                | EngineWorkerCommand::GoForward { .. }
                | EngineWorkerCommand::Reload { .. }
                | EngineWorkerCommand::Enter { .. }
        ) || (host.browser.is_web_mode()
            && matches!(command, EngineWorkerCommand::Navigate { .. }));
        let event = answer(host, command, &accessibility, &send);
        if let Some(event) = event
            && events.send(event).is_err()
        {
            break;
        }
        if (host.browser.is_web_mode() || is_nav_cmd)
            && nav
                .changes(host, is_nav_cmd)
                .any(|event| events.send(event).is_err())
        {
            break;
        }
        if host.browser.is_web_mode() {
            for (level, message) in host.browser.take_console_logs() {
                if events
                    .send(EngineWorkerEvent::Console { level, message })
                    .is_err()
                {
                    return;
                }
            }
        }
    }
}

// tells a live worker that work has come from other threads, with at most one command queued
// however much has come, so that it never crowds out what the window asks for
#[derive(Default)]
struct Wakes {
    arrived: AtomicBool,
    queued: AtomicBool,
}

impl Wakes {
    fn send(&self, commands: &SyncSender<EngineWorkerCommand>) {
        self.arrived.store(true, Ordering::SeqCst);
        // a full queue already holds a command that will wake the worker
        if !self.queued.swap(true, Ordering::SeqCst)
            && commands.try_send(EngineWorkerCommand::Wake).is_err()
        {
            self.queued.store(false, Ordering::SeqCst);
        }
    }

    // whether work has come since the last time, asked once a command was taken
    fn take(&self, command: Option<&EngineWorkerCommand>) -> bool {
        if matches!(command, Some(EngineWorkerCommand::Wake)) {
            self.queued.store(false, Ordering::SeqCst);
        }
        self.arrived.swap(false, Ordering::SeqCst)
    }
}

// a worker that keeps its page's clock in real time and sleeps until the page, a command or
// a waker has work for it
fn run_live_engine_worker(
    host: &mut EngineHost,
    commands: Receiver<EngineWorkerCommand>,
    events: Sender<EngineWorkerEvent>,
    notify: Waker,
    page: Option<Arc<Mutex<crate::devtools::PageInfo>>>,
    accessibility: Arc<a11y::SharedAccessibility>,
    wakes: &Wakes,
) {
    let commands = Rc::new(commands);
    let queued = Rc::new(RefCell::new(VecDeque::new()));
    if background_mode() {
        disable_background_throttling();
    }
    host.browser.follow_real_time();
    host.browser.draw_early();
    host.browser.set_pause_source(Rc::new(PausedQueue {
        commands: commands.clone(),
        queued: queued.clone(),
    }));
    // enqueue the event before waking the ui loop so a woken non-blocking poll never misses it
    let send = move |event| {
        if events.send(event).is_ok() {
            notify();
            true
        } else {
            false
        }
    };
    let breaks = Between::new(commands.clone(), queued.clone(), Box::new(send.clone()));
    // the last frame but for its pixels, and the wheels that were scrolled by ahead of the page
    let mut shown_frame: Option<Frame> = None;
    let mut taken = HashSet::new();
    let mut last_tick = Instant::now();
    let mut nav_at = last_tick;
    // whether the page as it loaded, or as its last scripts left it, has yet to be drawn
    let mut fresh = true;
    let mut announced = false;
    // when the window was told of a turn that took a while, and how long that took: it has as
    // long to ask for its frame before the page runs on, so a busy page runs once a frame
    let mut offered: Option<(Instant, Duration)> = None;
    let mut held = None;
    let mut last_frame: Option<Instant> = None;
    // renders asked for before their frame slot opens
    let mut deferred: VecDeque<u64> = VecDeque::new();
    let mut fine_timer = false;
    // whether a frame has been made since the page last rested
    let mut reserved = false;
    let mut nav = NavTracker::capture(host);
    let mut heard = Heard::default();
    // longer than the second a live readout or a clock waits between its frames
    const REST_AFTER: Duration = Duration::from_secs(5);
    // a render that failed leaves the page stale, and asking again at once would fail the
    // same way for as long as the page lives
    const RETRY_AFTER: Duration = Duration::from_secs(1);
    const FIRST_FRAME_WITHIN: Duration = Duration::from_millis(200);
    // when the scripts of a page that nobody draws run
    const SCRIPTS_WITHIN: Duration = Duration::from_millis(500);
    // the least they run before the window has a turn
    const SCRIPTS_TURN: Duration = Duration::from_millis(100);
    const EARLY: Duration = Duration::from_millis(1);
    // a turn quicker than this is taken again sooner than the window could ask
    const LONG_TURN: Duration = Duration::from_millis(8);
    let mut failed_at: Option<Instant> = None;
    // whether work from another thread waits for the page's next turn
    let mut woken = false;
    // since when a page with scripts left to run has waited for its first frame, which comes
    // before them unless nobody asks for one
    let mut undrawn: Option<Instant> = None;
    let mut unfinished = false;
    // when those scripts last gave the window a turn, and whether a frame came since
    let mut turn_ended: Option<Instant> = None;
    let mut shown = false;
    let mut moves = PointerMoves::default();
    const MAX_POINTER_BURST: u8 = 8;
    let mut pending_pointer = 0;
    macro_rules! turns {
        (off_beat: $off_beat:literal) => {
            turns!(off_beat: $off_beat, input_next: None)
        };
        (off_beat: $off_beat:literal, input_next: $input_next:expr) => {
            Turns {
                between: &breaks,
                shown: shown_frame.as_ref(),
                held: &mut held,
                queued: &queued,
                deferred: &mut deferred,
                announced: &mut announced,
                last_frame: &mut last_frame,
                taken: &mut taken,
                off_beat: $off_beat,
                input_next: $input_next,
            }
        };
    }
    while !interrupt::closing() {
        let frame = Duration::from_millis(host.browser.frame_interval());
        // timers, frame callbacks, css animations and the window asking again as each frame
        // lands all tick apart, so a page renders at most once per frame slot
        let retry = failed_at.map_or(Duration::ZERO, |at| {
            RETRY_AFTER.saturating_sub(at.elapsed())
        });
        let slot = (!deferred.is_empty() || (host.is_dirty() && !announced)).then(|| {
            last_frame
                .map_or(Duration::ZERO, |at| {
                    host.beat.slot(frame).saturating_sub(at.elapsed())
                })
                .max(retry)
        });
        // after the first frame, give the window two frame intervals to show the scripts' changes
        let frame_wait = if last_frame.is_some() {
            (frame * 2).min(FIRST_FRAME_WITHIN)
        } else {
            FIRST_FRAME_WITHIN
        };
        let frame_hold = (fresh && host.is_dirty())
            .then(|| frame_wait.saturating_sub(nav_at.elapsed()))
            .filter(|delay| !delay.is_zero());
        let wait = next_worker_wait(host.next_wake(), last_tick.elapsed(), slot, frame_hold);
        hold_fine_timer(&mut fine_timer, wait.is_some_and(|wait| wait < frame * 2));
        // what a frame leaves behind to make the next one cheaper is let go once no frame
        // has come for a while: frames driven by the pointer or the keyboard come apart
        // from each other with nothing pending between them
        let quiet = reserved
            .then(|| REST_AFTER.saturating_sub(last_frame.map_or(REST_AFTER, |at| at.elapsed())));
        if quiet == Some(Duration::ZERO) {
            host.browser.rest();
            reserved = false;
        }
        let waiting_for_resource = unfinished && host.browser.waiting_for_resource();
        let wait = wait
            .into_iter()
            .chain(quiet.filter(|quiet| !quiet.is_zero()))
            .chain((woken && frame_hold.is_none()).then_some(Duration::ZERO))
            .chain((unfinished && !waiting_for_resource).then(|| {
                undrawn.map_or(Duration::ZERO, |since| {
                    SCRIPTS_WITHIN.saturating_sub(since.elapsed())
                })
            }))
            .chain(heard.wait(Instant::now()))
            .chain(host.logins_wait())
            .chain(host.names_wait())
            .min();
        let wait = match offered.filter(|_| !unfinished) {
            Some((at, within)) if at.elapsed() < within => Some(within - at.elapsed()),
            _ => wait,
        };
        let waiting = Instant::now();
        let ready = held
            .take()
            .or_else(|| queued.borrow_mut().pop_front())
            .map_or_else(|| commands.try_recv(), Ok);
        // let a press, drag and release reach the same frame without starving timers
        if pending_pointer < MAX_POINTER_BURST
            && let Ok(clock @ (EngineWorkerCommand::Wake | EngineWorkerCommand::Render { .. })) =
                &ready
            && pointer_waiting(&queued, &commands)
        {
            woken |= wakes.take(Some(clock));
            if let EngineWorkerCommand::Render { request_id } = clock {
                deferred.push_back(*request_id);
            }
            continue;
        }
        let motion =
            pending_pointer < MAX_POINTER_BURST && ready.as_ref().is_ok_and(is_pointer_input);
        pending_pointer = if motion { pending_pointer + 1 } else { 0 };
        let command = match ready {
            Ok(command) => Some(command),
            Err(TryRecvError::Disconnected) => break,
            Err(TryRecvError::Empty) => match wait {
                Some(delay) if delay.is_zero() => None,
                Some(delay) => match commands.recv_timeout(delay) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match commands.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                },
            },
        };
        let waited = waiting.elapsed().as_millis() as u64;
        woken |= wakes.take(command.as_ref());
        let taken_now = matches!(&command, Some(EngineWorkerCommand::Taken));
        let command = command.filter(|_| !taken_now);
        if taken_now {
            host.beat.came(frame, &mut last_frame);
        }
        // only the newest of a run of queued pointer moves matters, so a fast mouse cannot
        // queue more work than one frame needs
        let next = || {
            queued
                .borrow_mut()
                .pop_front()
                .or_else(|| commands.try_recv().ok())
        };
        let mut command = match command {
            Some(mut command) if foldable_move(&command, &mut moves) => {
                while let Some(next) = next() {
                    if let Some(next) = fold_command(&mut command, next) {
                        held = Some(next);
                        break;
                    }
                }
                Some(command)
            }
            // what a wheel turned while the page was busy is one turn to it
            Some(mut command) if is_wheel(&command) => {
                while let Some(next) = next() {
                    if let Some(next) = fold_wheel(&mut command, next, &mut taken) {
                        held = Some(next);
                        break;
                    }
                }
                Some(command)
            }
            // a drag resizes many times a frame and each size lays the page out again, so a
            // resize with a newer one already waiting gives way to it
            Some(command) if is_resize(&command) => {
                while let Ok(next) = commands.try_recv() {
                    queued.borrow_mut().push_back(next);
                }
                let newer = held.iter().chain(queued.borrow().iter()).any(is_resize);
                if newer {
                    continue;
                }
                Some(command)
            }
            other => other,
        };
        let is_explicit_advance = matches!(
            command,
            Some(EngineWorkerCommand::Input {
                event: InputEvent::AdvanceTime(_),
                ..
            })
        );
        let finishes = match &command {
            Some(
                EngineWorkerCommand::Navigate { .. }
                | EngineWorkerCommand::GoBack { .. }
                | EngineWorkerCommand::GoForward { .. }
                | EngineWorkerCommand::Reload { .. }
                | EngineWorkerCommand::Enter { .. }
                | EngineWorkerCommand::Depart { .. }
                | EngineWorkerCommand::StopLoading { .. }
                | EngineWorkerCommand::ConfirmClose { .. }
                | EngineWorkerCommand::Shutdown,
            ) => false,
            Some(EngineWorkerCommand::Print) => true,
            _ if waiting_for_resource => false,
            Some(EngineWorkerCommand::Inject { injection, .. }) => !injection.immediately,
            Some(EngineWorkerCommand::Evaluate { after_scripts, .. }) => *after_scripts,
            Some(EngineWorkerCommand::QueryDom { .. }) => true,
            // a frame that was asked for comes first however late, and one between two turns
            // of the scripts
            Some(EngineWorkerCommand::Render { .. }) if undrawn.is_some() || !shown => false,
            _ => {
                undrawn.is_none_or(|since| deferred.is_empty() && since.elapsed() >= SCRIPTS_WITHIN)
            }
        };
        if unfinished && finishes {
            // allow inspection to run all ready scripts without blocking on the network
            let time = match command {
                Some(EngineWorkerCommand::Print) => None,
                Some(
                    EngineWorkerCommand::Evaluate { .. }
                    | EngineWorkerCommand::QueryDom { .. }
                    | EngineWorkerCommand::Inject { .. },
                ) => Some(Duration::MAX),
                _ => {
                    let between = turn_ended.map_or(Duration::ZERO, |at| at.elapsed());
                    Some((between * 5).clamp(SCRIPTS_TURN, SCRIPTS_TURN * 5))
                }
            };
            let unstyled = host.browser.waiting_for_style();
            let turns = turns!(off_beat: false);
            if let Err(error) = turns.during(host, |host| host.finish_page(time)) {
                send(EngineWorkerEvent::Failed(error));
                break;
            }
            turn_ended = Some(Instant::now());
            shown = false;
            // what the scripts took is not time the page has run
            last_tick = Instant::now();
            unfinished = host.browser.is_unfinished();
            // a page that only now has its sheets is drawn before its scripts go on
            let styled = unstyled && !host.browser.waiting_for_style();
            undrawn = (styled && unfinished && last_frame.is_none()).then(Instant::now);
            if !unfinished {
                nav_at = last_tick;
                fresh = true;
            }
        }
        let skip_pre_tick = fresh
            && !host.browser.waiting_for_style()
            && ((host.is_dirty() && nav_at.elapsed() < frame_wait && command.is_none())
                || command
                    .as_ref()
                    .is_some_and(|cmd| !matches!(cmd, EngineWorkerCommand::Input { .. })));
        // the frame of the turn the page has just taken
        let in_turn = motion
            || (matches!(command, Some(EngineWorkerCommand::Render { .. }))
                && offered.is_some_and(|(at, within)| at.elapsed() < within + LONG_TURN));
        offered = None;
        let turn = Instant::now();
        if !skip_pre_tick && !in_turn {
            woken = false;
            // a display that is a moment early has the clock go along with it
            let early = if taken_now { EARLY } else { Duration::ZERO };
            let gone = (last_tick.elapsed() + early).as_millis() as u64;
            last_tick += Duration::from_millis(gone);
            // until the page first shows, its timers are not charged for what loading it took
            let elapsed = if is_explicit_advance {
                // settle time the script already observed before stepping the virtual clock
                0
            } else if fresh {
                gone.min(waited.max(50))
            } else {
                gone
            };
            // the page's turn may take long enough for the frame to come from between its work
            if let Some(EngineWorkerCommand::Render { request_id }) = command {
                deferred.push_back(request_id);
                command = None;
            }
            let run = host.wheel_run;
            let input_next = (command.as_ref()).and_then(|command| needs_the_page(command, run));
            let turns = turns!(off_beat: false, input_next: input_next);
            // the clock starts with the first page
            if host.browser.current_url().is_some()
                && let Err(error) = turns.during(host, |host| host.tick(elapsed))
            {
                send(EngineWorkerEvent::Failed(error));
                break;
            }
        } else if !in_turn {
            last_tick = Instant::now();
        }
        let turn = turn.elapsed();
        let slot_open = last_frame.is_none_or(|at| at.elapsed() >= host.beat.slot(frame));
        let command = match command {
            Some(EngineWorkerCommand::Render { request_id })
                if !slot_open || !deferred.is_empty() =>
            {
                deferred.push_back(request_id);
                if slot_open {
                    deferred
                        .pop_front()
                        .map(|request_id| EngineWorkerCommand::Render { request_id })
                } else {
                    None
                }
            }
            None if slot_open => deferred
                .pop_front()
                .map(|request_id| EngineWorkerCommand::Render { request_id }),
            other => {
                if slot_open
                    && !motion
                    && held.is_none()
                    && let Some(request_id) = deferred.pop_front()
                {
                    held = Some(EngineWorkerCommand::Render { request_id });
                }
                other
            }
        };
        // laying a page out can take several frames, which scrolling goes on in
        let command = match command {
            Some(EngineWorkerCommand::Render { request_id }) => {
                deferred.push_front(request_id);
                let turns = turns!(off_beat: false);
                // one that is ready within this is shown itself
                let ready = |host: &mut EngineHost| {
                    host.take_news()?;
                    match host.is_dirty() {
                        true => host.lay_out(),
                        false => Ok(()),
                    }
                };
                if let Err(error) = turns.during_after(frame / 2, host, ready) {
                    send(EngineWorkerEvent::Frame {
                        request_id,
                        result: Err(error),
                    });
                    failed_at = Some(Instant::now());
                    announced = false;
                    deferred.retain(|id| *id != request_id);
                }
                deferred
                    .pop_front()
                    .map(|request_id| EngineWorkerCommand::Render { request_id })
            }
            other => other,
        };
        let started = Instant::now();
        let is_nav_cmd = matches!(
            command,
            Some(
                EngineWorkerCommand::Navigate { .. }
                    | EngineWorkerCommand::GoBack { .. }
                    | EngineWorkerCommand::GoForward { .. }
                    | EngineWorkerCommand::Reload { .. }
                    | EngineWorkerCommand::Enter { .. }
            )
        );
        let event = match command {
            Some(EngineWorkerCommand::Shutdown) => break,
            Some(EngineWorkerCommand::Input {
                request_id,
                event,
                queued_at,
            }) => {
                host.wheel_taken = taken.remove(&request_id) || host.goes_ahead(&event, queued_at);
                // others may start, stop or turn a scroll themselves
                let apart = host.wheel_taken || matches!(event, InputEvent::PointerMove { .. });
                let turns = turns!(off_beat: true);
                let previous = INPUT_TIME.replace(Some(queued_at));
                let result = if apart {
                    turns.during(host, |host| host.input(event))
                } else {
                    host.input(event)
                };
                INPUT_TIME.set(previous);
                Some(EngineWorkerEvent::Input { request_id, result })
            }
            // what the browser asks of a page can take long in a large one
            Some(
                command @ (EngineWorkerCommand::Evaluate { .. }
                | EngineWorkerCommand::Inject { .. }),
            ) => {
                let turns = turns!(off_beat: true);
                match turns.during(host, |host| {
                    Ok(answer(host, command, &accessibility, &send))
                }) {
                    Ok(event) => event,
                    Err(error) => {
                        send(EngineWorkerEvent::Failed(error));
                        break;
                    }
                }
            }
            Some(command) => answer(host, command, &accessibility, &send),
            None => None,
        };
        if is_nav_cmd || is_explicit_advance {
            // do not charge navigation fetch/parse or explicit advance time as elapsed backlog
            last_tick = Instant::now();
        }
        if is_nav_cmd {
            nav_at = last_tick;
            last_frame = None;
            shown_frame = None;
            fresh = true;
            failed_at = None;
        }
        if is_nav_cmd || host.browser.is_unfinished() != unfinished {
            unfinished = host.browser.is_unfinished();
            turn_ended = None;
            undrawn = (unfinished && !host.browser.waiting_for_style()).then(Instant::now);
        }
        host.browser.flush_inspector();
        if let Some(event) = event {
            if accessibility.is_active()
                && matches!(
                    event,
                    EngineWorkerEvent::Navigated { .. } | EngineWorkerEvent::Frame { .. }
                )
            {
                accessibility.publish(host.accessibility_snapshot().map(Arc::new));
            }
            if let Some(page) = &page
                && matches!(
                    event,
                    EngineWorkerEvent::Navigated { .. } | EngineWorkerEvent::Frame { .. }
                )
            {
                let mut page = page.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                page.title = host.title().unwrap_or_default();
                page.url = host
                    .browser
                    .current_url()
                    .map(ToString::to_string)
                    .unwrap_or_default();
            }
            if let EngineWorkerEvent::Frame { result, .. } = &event {
                announced = false;
                failed_at = result.is_err().then_some(started);
                if matches!(result, Ok(None)) {
                    // nothing goes to the display, so nothing comes back from it
                    host.beat.last = None;
                }
                if let Ok(Some(frame)) = result {
                    // without the pixels, which the next frame can be painted over once nobody
                    // holds them
                    shown_frame = Some(Frame {
                        canvas: Arc::new(Canvas::new(1, 1, crate::css::Color::WHITE)),
                        ..frame.clone()
                    });
                    undrawn = None;
                    shown = true;
                    if fresh {
                        fresh = false;
                        last_tick = Instant::now();
                    }
                    last_frame = Some(started);
                    reserved = true;
                }
            }
            if !send(event) {
                break;
            }
        }
        if nav.changes(host, is_nav_cmd).any(|event| !send(event)) {
            break;
        }
        if let Some(sounds) = heard.changes(host.browser.is_playing_audio(), Instant::now())
            && !send(EngineWorkerEvent::Sounds(sounds))
        {
            break;
        }
        if let Some(frame) = host.take_picture_in_picture()
            && !send(EngineWorkerEvent::PictureInPicture(frame))
        {
            break;
        }
        let logins = host.take_login_events();
        if logins
            .into_iter()
            .any(|event| !send(EngineWorkerEvent::Login(event)))
        {
            break;
        }
        // before the frame that could do without what the host hides
        if let Some(names) = host.take_names()
            && !send(EngineWorkerEvent::Names(names))
        {
            break;
        }
        let mut console_broken = false;
        for (level, message) in host.browser.take_console_logs() {
            if !send(EngineWorkerEvent::Console { level, message }) {
                console_broken = true;
                break;
            }
        }
        if console_broken {
            break;
        }
        if host.is_dirty()
            && !announced
            && last_frame.is_none_or(|at| at.elapsed() >= frame)
            && failed_at.is_none_or(|at| at.elapsed() >= RETRY_AFTER)
        {
            announced = true;
            offered = (turn >= LONG_TURN).then(|| (Instant::now(), turn.min(frame)));
            if !send(EngineWorkerEvent::Invalidated) {
                break;
            }
        }
    }
    hold_fine_timer(&mut fine_timer, false);
}

// what the loop of a live worker shares with the turns taken between the page's own work
struct Turns<'a> {
    between: &'a Rc<Between>,
    shown: Option<&'a Frame>,
    held: &'a mut Option<EngineWorkerCommand>,
    queued: &'a RefCell<VecDeque<EngineWorkerCommand>>,
    deferred: &'a mut VecDeque<u64>,
    announced: &'a mut bool,
    last_frame: &'a mut Option<Instant>,
    taken: &'a mut HashSet<u64>,
    // whether the work can come at any time, where a tick comes with the beat of the display
    off_beat: bool,
    // the input that comes after the work, if the page has to answer it
    input_next: Option<u64>,
}

impl Turns<'_> {
    // runs the page's work, with scrolling going on meanwhile
    fn during<T>(
        self,
        host: &mut EngineHost,
        work: impl FnOnce(&mut EngineHost) -> Result<T, NavigationError>,
    ) -> Result<T, NavigationError> {
        self.during_after(Duration::ZERO, host, work)
    }

    // the same once the work has taken as long as it is given at first
    fn during_after<T>(
        self,
        patience: Duration,
        host: &mut EngineHost,
        work: impl FnOnce(&mut EngineHost) -> Result<T, NavigationError>,
    ) -> Result<T, NavigationError> {
        let last = self
            .shown
            .and_then(|frame| Some((host.last_frame()?, frame.clone())));
        let off_beat = self.off_beat;
        if last.is_none() {
            let result = work(host)?;
            host.scroll_in_time(BTreeMap::new(), off_beat)?;
            return Ok(result);
        }
        let page = host.browser.document_id();
        // the order they came in
        if let Some(command) = self.held.take() {
            self.queued.borrow_mut().push_front(command);
        }
        let opened = self.between.open(
            last,
            Held {
                scroll: host.smooth_scroll,
                deferred: std::mem::take(self.deferred),
                announced: *self.announced,
                last_frame: *self.last_frame,
                moved: BTreeMap::new(),
                taken: std::mem::take(self.taken),
                wheel_run: host.wheel_run,
                beat: host.beat,
                input_next: self.input_next,
            },
            patience,
        );
        let mut result = work(host);
        // the way the page is told of starts from its layout, which scrolling goes on in too
        if result.is_ok()
            && opened.scrolls()
            && let Err(error) = host.browser.layout(host.viewport)
        {
            result = Err(error);
        }
        let (held, sequence) = opened.close();
        *self.deferred = held.deferred;
        *self.announced = held.announced;
        *self.last_frame = held.last_frame;
        *self.taken = held.taken;
        host.beat = held.beat;
        host.next_frame = sequence.map_or(host.next_frame, |last| host.next_frame.max(last + 1));
        if host.browser.document_id() == page {
            host.smooth_scroll = held.scroll;
            host.wheel_run = held.wheel_run;
            host.scroll_in_time(held.moved, off_beat)?;
        }
        result
    }
}

// subtracts time already spent since the last clock advance so render, script, and cdp work
// does not push animation frames past their deadline while keeping idle pages asleep
fn next_worker_wait(
    wake_ms: Option<u64>,
    since_tick: Duration,
    slot: Option<Duration>,
    frame_hold: Option<Duration>,
) -> Option<Duration> {
    // a download may already have woken the page while timers were on hold
    let wake = frame_hold.or_else(|| {
        wake_ms.map(|delay| Duration::from_millis(delay.max(1)).saturating_sub(since_tick))
    });
    wake.into_iter().chain(slot).min()
}

// background mode runs automated and headless sessions without stealing focus or timer pacing
pub(crate) fn background_mode() -> bool {
    static BACKGROUND: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *BACKGROUND
        .get_or_init(|| std::env::var_os("CERI_BACKGROUND").is_some_and(|value| value == "1"))
}

// windows 11 ignores high-resolution timers and applies ecoqos throttling to background processes;
// opt background runs out so headless and off-display raf callbacks keep display pacing
#[cfg(target_os = "windows")]
pub(crate) fn disable_background_throttling() {
    use std::sync::Once;
    use windows::Win32::System::Threading::{
        GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    };
    static APPLIED: Once = Once::new();
    APPLIED.call_once(|| {
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
                | PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        // safety: state matches the win32 power throttling struct layout and size
        unsafe {
            let _ = SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
    });
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn disable_background_throttling() {}

// windows rounds channel timeouts up to its default 15.6 ms tick, which holds animations near
// 40 fps, so the 1 ms tick is held only while a wait that short is pending
#[cfg(target_os = "windows")]
fn hold_fine_timer(held: &mut bool, wanted: bool) {
    use std::sync::OnceLock;
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{s, w};

    type FarProc = unsafe extern "system" fn() -> isize;
    type PeriodFn = unsafe extern "system" fn(u32) -> u32;
    static WINMM: OnceLock<Option<(PeriodFn, PeriodFn)>> = OnceLock::new();

    if *held == wanted {
        return;
    }
    let Some(&(begin, end)) = WINMM
        .get_or_init(|| {
            // safety: winmm stays loaded for the process lifetime and exports match winmm signatures
            unsafe {
                let module = LoadLibraryW(w!("winmm.dll")).ok()?;
                let begin = GetProcAddress(module, s!("timeBeginPeriod"))?;
                let end = GetProcAddress(module, s!("timeEndPeriod"))?;
                Some((
                    std::mem::transmute::<FarProc, PeriodFn>(begin),
                    std::mem::transmute::<FarProc, PeriodFn>(end),
                ))
            }
        })
        .as_ref()
    else {
        return;
    };
    // safety: `held` pairs every begin with one end
    unsafe {
        if wanted {
            begin(1);
        } else {
            end(1);
        }
    }
    *held = wanted;
}

#[cfg(not(target_os = "windows"))]
fn hold_fine_timer(_: &mut bool, _: bool) {}

// the worker's queue as a page paused in its debugger reads it: devtools messages go to the
// debugger and the rest waits in order for the page to run again
struct PausedQueue {
    commands: Rc<Receiver<EngineWorkerCommand>>,
    queued: Rc<RefCell<VecDeque<EngineWorkerCommand>>>,
}

impl PausedQueue {
    fn sort(&self, command: EngineWorkerCommand) -> Option<Incoming> {
        use crate::devtools::Inbound;
        let command = match command {
            EngineWorkerCommand::Inspector(Inbound::Message { session, text }) => {
                return Some(Incoming::Message { session, text });
            }
            command => command,
        };
        let incoming = match &command {
            EngineWorkerCommand::Inspector(Inbound::Detach { session }) => {
                Some(Incoming::Detached(*session))
            }
            EngineWorkerCommand::Shutdown => Some(Incoming::Closed),
            _ => None,
        };
        let mut queued = self.queued.borrow_mut();
        match queued.back_mut() {
            Some(last) => {
                let next = fold_command(last, command);
                queued.extend(next);
            }
            None => queued.push_back(command),
        }
        incoming
    }
}

impl PauseSource for PausedQueue {
    fn next(&self) -> Incoming {
        loop {
            if interrupt::closing() {
                return Incoming::Closed;
            }
            let Ok(command) = self.commands.recv() else {
                return Incoming::Closed;
            };
            if let Some(incoming) = self.sort(command) {
                return incoming;
            }
        }
    }

    fn poll(&self) -> Option<Incoming> {
        while let Ok(command) = self.commands.try_recv() {
            if let Some(incoming) = self.sort(command) {
                return Some(incoming);
            }
        }
        None
    }

    fn defer(&self, session: u64, text: String) {
        let message = crate::devtools::Inbound::Message { session, text };
        self.queued
            .borrow_mut()
            .push_back(EngineWorkerCommand::Inspector(message));
    }
}

fn is_resize(command: &EngineWorkerCommand) -> bool {
    matches!(
        command,
        EngineWorkerCommand::Input {
            event: InputEvent::Resize(_),
            ..
        }
    )
}

fn is_pointer_input(command: &EngineWorkerCommand) -> bool {
    is_pointer_move(command)
        || matches!(
            command,
            EngineWorkerCommand::Input {
                event: InputEvent::PointerDown { .. } | InputEvent::PointerUp { .. },
                ..
            }
        )
}

// a wake and a frame request can both land in the middle of one drag
fn pointer_waiting(
    queued: &RefCell<VecDeque<EngineWorkerCommand>>,
    commands: &Receiver<EngineWorkerCommand>,
) -> bool {
    let mut pending = queued.borrow_mut();
    for index in 0..2 {
        if index == pending.len() {
            let Ok(command) = commands.try_recv() else {
                return false;
            };
            pending.push_back(command);
        }
        match &pending[index] {
            EngineWorkerCommand::Wake | EngineWorkerCommand::Render { .. } => {}
            other => return is_pointer_input(other),
        }
    }
    false
}

fn foldable_move(command: &EngineWorkerCommand, moves: &mut PointerMoves) -> bool {
    let EngineWorkerCommand::Input { event, .. } = command else {
        return false;
    };
    moves.replaceable(event) || matches!(event, InputEvent::PointerMotion { .. })
}

fn is_pointer_move(command: &EngineWorkerCommand) -> bool {
    matches!(
        command,
        EngineWorkerCommand::Input {
            event: InputEvent::PointerMove { .. } | InputEvent::PointerMotion { .. },
            ..
        }
    )
}

// the input there, where a hand does something that the page has to answer. where the pointer is can wait
// for it, and a wheel that is turned on and on moves the page without it. a window of another
// size shows the wrong part of a page until that has laid itself out for it
fn needs_the_page(command: &EngineWorkerCommand, run: Option<WheelRun>) -> Option<u64> {
    use InputEvent as E;
    let EngineWorkerCommand::Input {
        request_id,
        event,
        queued_at,
    } = command
    else {
        return None;
    };
    let needed = match *event {
        E::SmoothScroll { x, y, .. } => WheelRun::that_goes_on(run, *queued_at, (x, y)).is_none(),
        E::Resize(_)
        | E::ScaleChanged(_)
        | E::PointerDown { .. }
        | E::PointerUp { .. }
        | E::Click { .. }
        | E::Scroll { .. }
        | E::KeyDown { .. }
        | E::KeyDownWithModifiers { .. }
        | E::Key { .. }
        | E::TextInput { .. }
        | E::CompositionUpdate { .. }
        | E::CompositionCommit { .. }
        | E::CompositionCancel => true,
        _ => false,
    };
    needed.then_some(*request_id)
}

fn is_wheel(command: &EngineWorkerCommand) -> bool {
    matches!(
        command,
        EngineWorkerCommand::Input {
            event: InputEvent::SmoothScroll { .. },
            ..
        }
    )
}

// folds a turn of a wheel into the one queued just ahead of it, if both have been gone already or
// neither has. gives the command back when the two do not go together
fn fold_wheel(
    last: &mut EngineWorkerCommand,
    next: EngineWorkerCommand,
    taken: &mut HashSet<u64>,
) -> Option<EngineWorkerCommand> {
    let (
        EngineWorkerCommand::Input {
            request_id: last_id,
            event:
                InputEvent::SmoothScroll {
                    x: last_x,
                    y: last_y,
                    delta_x: across,
                    delta_y: down,
                },
            ..
        },
        EngineWorkerCommand::Input {
            request_id,
            event:
                InputEvent::SmoothScroll {
                    x,
                    y,
                    delta_x,
                    delta_y,
                },
            ..
        },
    ) = (last, &next)
    else {
        return Some(next);
    };
    if (*last_x, *last_y) != (*x, *y) || taken.contains(last_id) != taken.contains(request_id) {
        return Some(next);
    }
    *across += delta_x;
    *down += delta_y;
    taken.remove(last_id);
    *last_id = *request_id;
    None
}

// folds a pointer move into the one queued just ahead of it: the newest place stands for a run
// of them, and motion adds up. gives the event back when the two do not go together
pub(crate) fn fold_move(last: &mut InputEvent, next: InputEvent) -> Option<InputEvent> {
    match (&mut *last, next) {
        (InputEvent::PointerMove { .. }, next @ InputEvent::PointerMove { .. })
        | (InputEvent::FilesOver { .. }, next @ InputEvent::FilesOver { .. }) => *last = next,
        (
            InputEvent::PointerMotion { delta_x, delta_y },
            InputEvent::PointerMotion {
                delta_x: x,
                delta_y: y,
            },
        ) => {
            *delta_x += x;
            *delta_y += y;
        }
        (_, next) => return Some(next),
    }
    None
}

fn fold_command(
    last: &mut EngineWorkerCommand,
    next: EngineWorkerCommand,
) -> Option<EngineWorkerCommand> {
    match (last, next) {
        (
            EngineWorkerCommand::Input {
                request_id: last_id,
                event: last,
                queued_at: last_time,
            },
            EngineWorkerCommand::Input {
                request_id,
                event,
                queued_at,
            },
        ) => {
            let left = fold_move(last, event);
            if left.is_none() {
                *last_id = request_id;
                *last_time = queued_at;
            }
            left.map(|event| EngineWorkerCommand::Input {
                request_id,
                event,
                queued_at,
            })
        }
        (_, next) => Some(next),
    }
}

fn answer(
    host: &mut EngineHost,
    command: EngineWorkerCommand,
    accessibility: &a11y::SharedAccessibility,
    send: &(impl Fn(EngineWorkerEvent) -> bool + Clone + 'static),
) -> Option<EngineWorkerEvent> {
    if let Some(id) = command.interrupt() {
        interrupt::accept(id);
    }
    Some(match command {
        EngineWorkerCommand::Navigate { request_id, url } => EngineWorkerEvent::Navigated {
            request_id,
            result: host.navigate(&url),
        },
        EngineWorkerCommand::GoBack { request_id } => EngineWorkerEvent::Navigated {
            request_id,
            result: host.go_status(-1),
        },
        EngineWorkerCommand::GoForward { request_id } => EngineWorkerEvent::Navigated {
            request_id,
            result: host.go_status(1),
        },
        EngineWorkerCommand::Reload { request_id } => EngineWorkerEvent::Navigated {
            request_id,
            result: host.reload(),
        },
        EngineWorkerCommand::Enter {
            request_id,
            entrance,
        } => EngineWorkerEvent::Navigated {
            request_id,
            result: host.enter(*entrance),
        },
        EngineWorkerCommand::Depart { .. } => EngineWorkerEvent::Departed(Box::new(host.depart())),
        EngineWorkerCommand::SetUserCss { css } => {
            host.set_user_css(css);
            return None;
        }
        EngineWorkerCommand::Inject {
            request_id,
            injection,
            frames,
        } => {
            let send = send.clone();
            host.dirty = true;
            host.browser
                .inject_frames(*injection, frames, move |result| {
                    send(EngineWorkerEvent::Evaluated {
                        id: request_id,
                        result,
                    });
                });
            return None;
        }
        EngineWorkerCommand::Evaluate {
            request_id, source, ..
        } => EngineWorkerEvent::Evaluated {
            id: request_id,
            result: host.evaluate(&source),
        },
        EngineWorkerCommand::SetScroll { x, y } => {
            host.set_scroll(x, y);
            return None;
        }
        EngineWorkerCommand::SetZoom { zoom } => {
            host.set_zoom(zoom);
            return None;
        }
        EngineWorkerCommand::WatchLogins => {
            host.watch_logins();
            return None;
        }
        EngineWorkerCommand::WatchNames => {
            host.watch_names();
            return None;
        }
        EngineWorkerCommand::FillLogin(fill) => {
            if let Err(error) = host.fill_login(*fill) {
                return Some(EngineWorkerEvent::Failed(error));
            }
            return None;
        }
        EngineWorkerCommand::SetMuted { muted } => {
            host.set_muted(muted);
            return None;
        }
        EngineWorkerCommand::TrimMemory => {
            host.trim_memory();
            return None;
        }
        EngineWorkerCommand::Redraw => {
            host.dirty = true;
            return None;
        }
        EngineWorkerCommand::Sheets(allowed) => {
            host.allow_sheets(allowed);
            return None;
        }
        EngineWorkerCommand::DropKeptPages => {
            host.browser.drop_kept_pages();
            return None;
        }
        EngineWorkerCommand::QueryMetrics { request_id } => EngineWorkerEvent::Metrics {
            id: request_id,
            json: host.frame_metrics_json(),
        },
        EngineWorkerCommand::QueryDom {
            request_id,
            max_depth,
        } => EngineWorkerEvent::DomTree {
            id: request_id,
            json: host.dom_tree_json(max_depth),
        },
        EngineWorkerCommand::InspectNode {
            request_id,
            node_id,
        } => EngineWorkerEvent::NodeInspected {
            id: request_id,
            json: host.inspect_node_json(node_id),
        },
        EngineWorkerCommand::Print => {
            host.browser.await_fonts();
            host.dirty = true;
            if let Err(error) = host.browser.print() {
                eprintln!("the page could not be printed: {error}");
            }
            return None;
        }
        EngineWorkerCommand::Input {
            request_id, event, ..
        } => EngineWorkerEvent::Input {
            request_id,
            result: host.input(event),
        },
        EngineWorkerCommand::Render { request_id } => EngineWorkerEvent::Frame {
            request_id,
            result: host.render(),
        },
        EngineWorkerCommand::Planes => {
            host.planes = true;
            host.dirty = true;
            return None;
        }
        EngineWorkerCommand::Accessibility { request_id } => EngineWorkerEvent::Accessibility {
            request_id,
            tree: host.accessibility_tree(),
        },
        EngineWorkerCommand::AccessibilitySnapshot { reply } => {
            let snapshot = host.accessibility_snapshot().map(Arc::new);
            accessibility.publish(snapshot.clone());
            let _ = reply.send(snapshot);
            return None;
        }
        EngineWorkerCommand::AccessibilityAction(action) => {
            match host.perform_accessibility_action(action) {
                Ok(_) => {
                    if accessibility.is_active() {
                        accessibility.publish(host.accessibility_snapshot().map(Arc::new));
                    }
                    return None;
                }
                Err(error) => return Some(EngineWorkerEvent::Failed(error)),
            }
        }
        EngineWorkerCommand::NavigationFailure { request_id } => {
            EngineWorkerEvent::NavigationFailure {
                request_id,
                failure: host.last_navigation_failure().cloned(),
            }
        }
        // the clock tick before every command already pumped the page
        EngineWorkerCommand::Wake | EngineWorkerCommand::Taken => return None,
        EngineWorkerCommand::HostEvent { name, payload } => {
            return match host.emit_event(&name, &payload) {
                Ok(()) => None,
                Err(error) => Some(EngineWorkerEvent::Failed(error)),
            };
        }
        EngineWorkerCommand::Inspector(inbound) => {
            use crate::devtools::Inbound;
            match inbound {
                Inbound::Attach { session, outgoing } => {
                    host.browser.attach_inspector(session, outgoing)
                }
                Inbound::Detach { session } => host.browser.detach_inspector(session),
                Inbound::Message { session, text } => {
                    // whatever the session ran may have changed the page
                    host.dirty = true;
                    if let Some(reply) = host.automation_call(&text) {
                        host.browser
                            .answer_inspector(session, reply.id, reply.answer);
                        return reply
                            .input
                            .filter(|result| result.cursor.is_some() || result.region.is_some())
                            .map(|result| EngineWorkerEvent::Input {
                                request_id: 0,
                                result: Ok(result),
                            });
                    }
                    if let Some(url) = host.browser.inspect(session, &text) {
                        return Some(EngineWorkerEvent::Navigated {
                            request_id: 0,
                            result: host.navigate(&url),
                        });
                    }
                }
            }
            return None;
        }
        EngineWorkerCommand::ConfirmClose { answer, .. } => {
            answer(host.browser.confirm_leaving());
            return None;
        }
        EngineWorkerCommand::StopLoading { .. } | EngineWorkerCommand::Shutdown => return None,
    })
}

impl EngineHost {
    pub fn new(browser: Browser, viewport: Size) -> Self {
        Self::with_scale(browser, viewport, 1.0)
    }

    pub fn with_scale(mut browser: Browser, viewport: Size, scale: f32) -> Self {
        let scale = normalize_scale(scale);
        browser.set_viewport(viewport, scale);
        Self {
            browser,
            viewport,
            scale,
            selecting: false,
            selecting_thumb: None,
            resizing: None,
            range_drag: None,
            next_frame: 1,
            dirty: true,
            visible: true,
            clock: 0,
            ticking: false,
            last_press: None,
            region_press: false,
            menu_release: false,
            drag_press: None,
            drag_spent: false,
            planes: false,
            smooth_scroll: None,
            wheel_taken: false,
            wheel_run: None,
            beat: Beat::default(),
            pointer_buttons: 0,
            emulated_metrics: None,
            active_touches: Vec::new(),
            touch_tap_start: None,
            touch_prevented: false,
            picture_in_picture: false,
            logins: None,
            names: None,
        }
    }

    pub fn browser(&self) -> &Browser {
        &self.browser
    }

    pub fn browser_mut(&mut self) -> &mut Browser {
        &mut self.browser
    }

    // releases idle layout/paint caches and prompts the allocator to return unused pages
    pub fn trim_memory(&mut self) {
        self.browser.trim_runtime();
    }

    // returns the viewport-clamped css bounding box of the focused text control for ime positioning
    pub fn ime_cursor_area(&mut self) -> Option<[f32; 4]> {
        self.browser.focused_ime_cursor_rect(self.viewport)
    }

    pub fn viewport(&self) -> Size {
        self.viewport
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    pub fn request_gpu_adapter(&self, options: &GpuAdapterOptions) -> Result<GpuAdapter, String> {
        HostGpu::request_adapter(options)
    }

    pub fn accessibility_tree(&self) -> Option<AccessibilityNode> {
        self.browser.accessibility_tree()
    }

    pub fn title(&self) -> Option<String> {
        self.browser.title()
    }

    pub fn last_navigation_failure(&self) -> Option<&NavigationFailure> {
        self.browser.last_navigation_failure()
    }

    pub fn navigate(&mut self, url: &str) -> Result<NavigationStatus, NavigationError> {
        self.smooth_scroll = None;
        self.active_touches.clear();
        self.touch_tap_start = None;
        self.touch_prevented = false;
        self.leave_login();
        let status = self.browser.navigate(url)?;
        self.browser.sample_transitions(self.viewport)?;
        self.dirty = true;
        Ok(status)
    }

    // see Browser::enter
    pub fn enter(&mut self, entrance: Entrance) -> Result<NavigationStatus, NavigationError> {
        let status = self.browser.enter(entrance)?;
        self.browser.sample_transitions(self.viewport)?;
        self.dirty = true;
        Ok(status)
    }

    pub fn depart(&mut self) -> Departure {
        self.smooth_scroll = None;
        self.active_touches.clear();
        self.touch_tap_start = None;
        self.touch_prevented = false;
        self.leave_login();
        self.dirty = false;
        self.browser.depart()
    }

    fn finish_page(&mut self, time: Option<Duration>) -> Result<(), NavigationError> {
        if self.browser.finish_page(time)? {
            self.browser.sample_transitions(self.viewport)?;
            self.dirty = true;
        }
        Ok(())
    }

    pub fn click_id(&mut self, id: &str) -> Result<bool, NavigationError> {
        let handled = self.browser.click_id(id)?;
        self.dirty |= handled;
        Ok(handled)
    }

    pub fn go(&mut self, delta: isize) -> Result<bool, NavigationError> {
        self.smooth_scroll = None;
        self.active_touches.clear();
        self.touch_tap_start = None;
        self.touch_prevented = false;
        self.leave_login();
        let handled = self.browser.go(delta)?;
        self.dirty |= handled;
        Ok(handled)
    }

    pub fn back(&mut self) -> Result<bool, NavigationError> {
        self.go(-1)
    }

    pub fn forward(&mut self) -> Result<bool, NavigationError> {
        self.go(1)
    }

    fn go_status(&mut self, delta: isize) -> Result<NavigationStatus, NavigationError> {
        let _ = self.go(delta)?;
        Ok(self
            .browser
            .last_navigation_failure()
            .map_or(NavigationStatus::Loaded, |failure| {
                NavigationStatus::ErrorPage {
                    status: failure.status,
                }
            }))
    }

    pub fn reload(&mut self) -> Result<NavigationStatus, NavigationError> {
        self.smooth_scroll = None;
        self.active_touches.clear();
        self.touch_tap_start = None;
        self.touch_prevented = false;
        self.leave_login();
        let status = self.browser.reload()?;
        self.browser.sample_transitions(self.viewport)?;
        self.dirty = true;
        Ok(status)
    }

    pub fn set_user_css(&mut self, css: Option<String>) {
        self.browser.set_user_stylesheet(css);
        self.dirty = true;
    }

    pub fn evaluate(&mut self, source: &str) -> Result<String, String> {
        let result = self.browser.evaluate_script(source);
        self.dirty = true;
        result
    }

    pub fn set_scroll(&mut self, x: f32, y: f32) {
        self.smooth_scroll = None;
        self.browser.set_document_scroll_offset(x, y);
        self.dirty = true;
    }

    pub fn set_zoom(&mut self, zoom: f32) {
        self.browser.set_zoom(zoom);
        self.dirty = true;
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.browser.set_muted(muted);
    }

    pub fn frame_metrics_json(&self) -> String {
        self.browser.frame_metrics_json()
    }

    pub fn dom_tree_json(&self, max_depth: usize) -> String {
        self.browser.dom_tree_json(max_depth)
    }

    pub fn inspect_node_json(&mut self, node_id: u64) -> String {
        self.browser.inspect_node_json(node_id)
    }

    fn count_press(&mut self, x: f32, y: f32) -> u32 {
        let count = match self.last_press {
            Some(press)
                if self.clock.saturating_sub(press.time) <= MULTI_CLICK_MILLISECONDS
                    && (press.x - x).abs() <= MULTI_CLICK_DISTANCE
                    && (press.y - y).abs() <= MULTI_CLICK_DISTANCE =>
            {
                press.count + 1
            }
            _ => 1,
        };
        self.last_press = Some(Press {
            time: self.clock,
            x,
            y,
            count,
        });
        count
    }

    // advances the page by the time a live window found gone since its last tick: timers
    // run as the clock says and animation frames once, where time advanced by request runs
    // every frame that was due
    pub(crate) fn tick(&mut self, milliseconds: u64) -> Result<InputResult, NavigationError> {
        self.ticking = true;
        let result = self.input(InputEvent::AdvanceTime(milliseconds));
        self.ticking = false;
        result
    }

    fn drag_result(&self) -> InputResult {
        InputResult {
            handled: true,
            frame_requested: true,
            cursor: Some(self.browser.cursor()),
            dragged: self.browser.dragged_link(),
            ..InputResult::default()
        }
    }

    pub fn input(&mut self, event: InputEvent) -> Result<InputResult, NavigationError> {
        self.notice_login(&event);
        self.pump_workers()?;
        // a window that takes a press or a key has the focus, told so or not
        if matches!(
            event,
            InputEvent::PointerDown { .. }
                | InputEvent::Click { .. }
                | InputEvent::KeyDown { .. }
                | InputEvent::Key { pressed: true, .. }
                | InputEvent::TextInput { .. }
        ) {
            self.browser.set_focused(true)?;
        }
        // a devtools session picking a node takes the pointer from the page
        let picked = match &event {
            InputEvent::PointerMove { x, y } => self.browser.pick_hover(self.viewport, *x, *y)?,
            InputEvent::PointerDown {
                x,
                y,
                button: PointerButton::Primary,
            } => self.browser.pick_press(self.viewport, *x, *y)?,
            InputEvent::PointerUp {
                button: PointerButton::Primary,
                ..
            } => self.browser.pick_release(false),
            InputEvent::Click { .. } => self.browser.pick_release(true),
            _ => false,
        };
        let ticks = matches!(event, InputEvent::AdvanceTime(_));
        let held = self.pointer_buttons != 0
            || self.browser.dragging()
            || self.browser.pointer_locked()
            || self.browser.menu_is_open();
        let passed = match picked {
            true => None,
            false => self.browser.embedded_input(
                self.viewport,
                &event,
                held,
                self.smooth_scroll.is_some(),
            )?,
        };
        let result = match event {
            _ if let Some(result) = passed => result,
            _ if picked => InputResult {
                handled: true,
                frame_requested: true,
                ..InputResult::default()
            },
            _ if self.menu_input(&event)? => InputResult {
                handled: true,
                frame_requested: true,
                cursor: Some(crate::css::Cursor::Default),
                ..InputResult::default()
            },
            InputEvent::Resize(viewport) => {
                self.smooth_scroll = None;
                self.viewport = viewport;
                self.browser.set_viewport(viewport, self.scale);
                InputResult {
                    frame_requested: true,
                    ..InputResult::default()
                }
            }
            InputEvent::RefreshRate(millihertz) => {
                self.browser.set_refresh_rate(millihertz);
                InputResult::default()
            }
            InputEvent::Display { size, available } => {
                self.browser.set_display(size, available);
                InputResult::default()
            }
            InputEvent::PointerMotion { .. }
            | InputEvent::PointerMove { .. }
            | InputEvent::PointerDown { .. }
            | InputEvent::PointerUp { .. }
            | InputEvent::Click { .. }
            | InputEvent::Scroll { .. }
            | InputEvent::SmoothScroll { .. }
                if self.browser.pointer_locked() =>
            {
                InputResult {
                    handled: self.locked_input(event)?,
                    ..InputResult::default()
                }
            }
            InputEvent::PointerMotion { .. } => InputResult::default(),
            InputEvent::ExitPointerLock => InputResult {
                handled: self.browser.exit_pointer_lock()?,
                ..InputResult::default()
            },
            InputEvent::ExitFullscreen => InputResult {
                handled: self.browser.exit_fullscreen()?,
                ..InputResult::default()
            },
            InputEvent::PictureInPicture(action) => {
                // a frame that was shown changes nothing on the page
                let handled = self.browser.picture_in_picture_action(action)?
                    && action != crate::PictureInPictureAction::Shown;
                InputResult {
                    handled,
                    ..InputResult::default()
                }
            }
            InputEvent::Visible(visible) => {
                self.visible = visible;
                if !visible {
                    self.smooth_scroll = None;
                }
                self.browser.set_visible(visible)?;
                InputResult {
                    frame_requested: visible,
                    ..InputResult::default()
                }
            }
            InputEvent::ScaleChanged(scale) => {
                self.smooth_scroll = None;
                self.scale = normalize_scale(scale);
                self.browser.set_viewport(self.viewport, self.scale);
                InputResult {
                    frame_requested: true,
                    ..InputResult::default()
                }
            }
            InputEvent::PreferencesChanged(preferences) => {
                let changed = self.browser.user_preferences() != *preferences;
                let reduced_motion = preferences.reduced_motion;
                self.browser.set_user_preferences(*preferences);
                let flushed = if reduced_motion && let Some(state) = self.smooth_scroll.take() {
                    self.browser.scroll_by(
                        self.viewport,
                        state.node,
                        state.rest().0,
                        state.rest().1,
                    )?
                } else {
                    false
                };
                InputResult {
                    frame_requested: changed || flushed,
                    ..InputResult::default()
                }
            }
            InputEvent::FilesOver { x, y, paths } => {
                self.browser.hold_files(self.viewport, x, y, &paths)?;
                self.drag_result()
            }
            InputEvent::FilesLeft => {
                self.browser.cancel_drag()?;
                self.drag_result()
            }
            InputEvent::FilesDropped { x, y, paths } => {
                let handled = self.browser.drop_files(self.viewport, x, y, &paths)?;
                InputResult {
                    handled,
                    ..self.drag_result()
                }
            }
            InputEvent::PointerMove { x, y } if self.browser.dragging() => {
                self.browser.drag_to(self.viewport, x, y)?;
                self.drag_result()
            }
            InputEvent::PointerUp {
                x,
                y,
                button: PointerButton::Primary,
            } if self.drag_spent => {
                self.pointer_buttons &= !button_mask(PointerButton::Primary);
                if self.browser.dragging() {
                    self.browser.drop_drag(self.viewport, x, y)?;
                }
                self.drag_result()
            }
            InputEvent::Click { .. } if self.drag_spent => {
                self.drag_spent = false;
                InputResult::default()
            }
            // the other buttons do nothing while a drag has the pointer
            InputEvent::PointerDown { .. } | InputEvent::PointerUp { .. }
                if self.browser.dragging() =>
            {
                InputResult::default()
            }
            InputEvent::KeyDown { ref key }
            | InputEvent::KeyDownWithModifiers { ref key, .. }
            | InputEvent::Key {
                ref key,
                pressed: true,
                ..
            } if key == "Escape" && self.browser.dragging() => {
                self.browser.cancel_drag()?;
                self.drag_result()
            }
            InputEvent::PointerMove { x, y } => {
                let dispatched = self
                    .browser
                    .dispatch_at(self.viewport, x, y, "pointermove")?;
                let started = match self.drag_press {
                    Some((from_x, from_y, source))
                        if (x - from_x).abs() >= DRAG_THRESHOLD
                            || (y - from_y).abs() >= DRAG_THRESHOLD =>
                    {
                        self.drag_press = None;
                        self.selecting = false;
                        self.browser.start_drag(source, from_x, from_y)?
                    }
                    _ => false,
                };
                if started {
                    self.drag_spent = true;
                    if self.browser.dragging() {
                        self.browser.drag_to(self.viewport, x, y)?;
                    }
                    return Ok(self.drag_result());
                }
                let dragged = match (&self.resizing, &self.selecting_thumb, &self.range_drag) {
                    (Some(drag), ..) => self.browser.drag_resize(drag, x, y)?,
                    (_, Some(drag), _) => self.browser.drag_thumb(drag, x, y)?,
                    (.., Some(drag)) => self.browser.drag_range(drag, x, y)?,
                    _ => false,
                };
                let extended =
                    self.selecting && self.browser.select_at(self.viewport, x, y, true)?;
                InputResult {
                    handled: dispatched || dragged || extended,
                    frame_requested: dragged || extended,
                    cursor: Some(self.browser.cursor()),
                    link: self.browser.hovered_link(),
                    ..InputResult::default()
                }
            }
            InputEvent::PointerDown { x, y, button }
                if button == PointerButton::Primary
                    && self.browser.drag_region_at(self.viewport, x, y) =>
            {
                self.smooth_scroll = None;
                self.region_press = true;
                let region = if self.count_press(x, y) >= 2 {
                    self.last_press = None;
                    RegionPress::ToggleMaximize
                } else {
                    RegionPress::Move
                };
                InputResult {
                    region: Some(region),
                    ..InputResult::default()
                }
            }
            InputEvent::PointerUp { .. } | InputEvent::Click { .. } if self.region_press => {
                InputResult::default()
            }
            InputEvent::PointerDown { x, y, button } => {
                self.smooth_scroll = None;
                self.region_press = false;
                self.drag_spent = false;
                self.pointer_buttons |= button_mask(button);
                self.browser.set_pointer_button(button_index(button), true);
                let dispatched = self
                    .browser
                    .dispatch_at(self.viewport, x, y, "pointerdown")?;
                let primary = button == PointerButton::Primary;
                let count = if primary { self.count_press(x, y) } else { 1 };
                // a box's resize grip sits over its scrollbars' corner
                self.resizing = primary
                    .then(|| self.browser.resize_grip_at(self.viewport, x, y))
                    .flatten();
                let thumb_drag = (primary && self.resizing.is_none())
                    .then(|| self.browser.thumb_at(self.viewport, x, y))
                    .flatten();
                match &thumb_drag {
                    Some(drag) if drag.page != 0.0 => {
                        self.browser.page_by_bar(drag)?;
                    }
                    Some(drag) => self.selecting_thumb = Some(drag.clone()),
                    None => {}
                }
                if primary && thumb_drag.is_none() && self.resizing.is_none() {
                    self.range_drag = self.browser.press_range(self.viewport, x, y)?;
                }
                // a canceled mousedown keeps the selection, as a toolbar over a field needs
                let grabbed = thumb_drag.is_some()
                    || self.resizing.is_some()
                    || self.range_drag.is_some()
                    || self.browser.press_prevented();
                self.drag_press = (primary && !grabbed)
                    .then(|| self.browser.drag_source_at(self.viewport, x, y))
                    .flatten()
                    .map(|source| (x, y, source));
                // a press on a scrollbar thumb or a slider drags it and leaves the selection alone
                let selected = primary
                    && !grabbed
                    && self
                        .browser
                        .press_selection(self.viewport, x, y, count.min(3))?;
                self.selecting = selected;
                InputResult {
                    handled: dispatched || grabbed || selected,
                    frame_requested: grabbed || selected,
                    ..InputResult::default()
                }
            }
            InputEvent::PointerUp { x, y, button } => {
                let pressed_here = self.pointer_buttons & button_mask(button) != 0;
                self.pointer_buttons &= !button_mask(button);
                self.browser.set_pointer_button(button_index(button), false);
                if button == PointerButton::Primary {
                    self.drag_press = None;
                }
                let released = if button == PointerButton::Primary {
                    self.selecting = false;
                    self.selecting_thumb = None;
                    self.resizing = None;
                    self.range_drag.take()
                } else {
                    None
                };
                let mut handled = self.browser.dispatch_at(self.viewport, x, y, "pointerup")?;
                if let Some(drag) = &released {
                    self.browser.release_range(drag)?;
                }
                // the embedder sends Click for the primary button alone; the others click here
                if button != PointerButton::Primary && pressed_here {
                    handled |= self.browser.dispatch_at(self.viewport, x, y, "auxclick")?;
                }
                let context_menu = if button == PointerButton::Secondary {
                    let (used, target) =
                        self.browser
                            .context_menu_at(self.viewport, x, y, pressed_here)?;
                    handled |= used;
                    target
                } else {
                    None
                };
                InputResult {
                    context_menu,
                    handled: handled || released.is_some(),
                    frame_requested: released.is_some(),
                    ..InputResult::default()
                }
            }
            InputEvent::Click { x, y } => {
                let count = self.last_press.map_or(1, |press| press.count);
                InputResult {
                    handled: self
                        .browser
                        .click_at_with_count(self.viewport, x, y, count)?,
                    ..InputResult::default()
                }
            }
            InputEvent::Scroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                self.smooth_scroll = None;
                let (wheel_handled, prevented) =
                    self.browser
                        .wheel_at(self.viewport, (x, y), (delta_x, delta_y), true)?;
                let scrolled = if prevented {
                    false
                } else {
                    self.browser
                        .scroll_at(self.viewport, x, y, delta_x, delta_y)?
                };
                let handled = wheel_handled || scrolled;
                InputResult {
                    handled,
                    frame_requested: handled,
                    ..InputResult::default()
                }
            }
            InputEvent::SmoothScroll {
                x,
                y,
                delta_x,
                delta_y,
            } => {
                let delta_x = if delta_x.is_finite() { delta_x } else { 0.0 };
                let delta_y = if delta_y.is_finite() { delta_y } else { 0.0 };
                if delta_x == 0.0 && delta_y == 0.0 {
                    InputResult::default()
                } else {
                    let at = INPUT_TIME.get().unwrap_or_else(Instant::now);
                    let taken = std::mem::take(&mut self.wheel_taken);
                    let run = WheelRun::that_goes_on(self.wheel_run, at, (x, y));
                    let asks = run.is_none() && !taken;
                    let (wheel_handled, prevented) =
                        self.browser
                            .wheel_at(self.viewport, (x, y), (delta_x, delta_y), asks)?;
                    if taken {
                        InputResult {
                            handled: true,
                            ..InputResult::default()
                        }
                    } else if prevented {
                        self.smooth_scroll = None;
                        self.wheel_run = None;
                        InputResult {
                            handled: wheel_handled,
                            frame_requested: wheel_handled,
                            ..InputResult::default()
                        }
                    } else if self.browser.user_preferences().reduced_motion {
                        self.smooth_scroll = None;
                        let scrolled =
                            self.browser
                                .scroll_at(self.viewport, x, y, delta_x, delta_y)?;
                        let handled = wheel_handled || scrolled;
                        InputResult {
                            handled,
                            frame_requested: handled,
                            ..InputResult::default()
                        }
                    } else {
                        let was_idle = self.smooth_scroll.is_none();
                        self.smooth_scroll = match self.smooth_scroll {
                            Some(mut state) => {
                                state.add(delta_x, delta_y);
                                Some(state)
                            }
                            None => match run.and_then(|run| run.node) {
                                Some(node) => Some(SmoothScroll::new(node, delta_x, delta_y)),
                                None => self
                                    .browser
                                    .scroller_at(self.viewport, x, y, delta_x, delta_y)?
                                    .map(|(node, x, y)| SmoothScroll::new(node, x, y)),
                            },
                        };
                        self.wheel_run = Some(WheelRun::after(run, at, (x, y), self.smooth_scroll));
                        let moved = if was_idle {
                            let step_ms = self.browser.frame_interval().max(1);
                            self.step_smooth_scroll(step_ms)?
                        } else {
                            true
                        };
                        let handled = wheel_handled || moved;
                        InputResult {
                            handled,
                            frame_requested: handled,
                            ..InputResult::default()
                        }
                    }
                }
            }
            InputEvent::KeyDown { key } => InputResult {
                handled: self.browser.key_down(&key)?,
                ..InputResult::default()
            },
            InputEvent::KeyDownWithModifiers { key, modifiers } => InputResult {
                handled: self.browser.key_down_with_modifiers(&key, modifiers)?,
                ..InputResult::default()
            },
            InputEvent::Key {
                key,
                code,
                modifiers,
                repeat,
                pressed,
            } => InputResult {
                handled: if pressed {
                    self.browser
                        .key_down_with_code(&key, Some(&code), modifiers, repeat)?
                } else {
                    self.browser.key_up(&key, &code, modifiers)?
                },
                ..InputResult::default()
            },
            InputEvent::TextInput { text } => InputResult {
                handled: self.browser.insert_text(&text)?,
                ..InputResult::default()
            },
            InputEvent::CompositionUpdate { text, cursor } => {
                let cursor = Browser::sanitize_ime_cursor_utf8(&text, cursor);
                InputResult {
                    handled: self.browser.composition_update(&text, cursor)?,
                    ..InputResult::default()
                }
            }
            InputEvent::CompositionCommit { text } => InputResult {
                handled: self.browser.composition_commit(&text)?,
                ..InputResult::default()
            },
            InputEvent::CompositionCancel => InputResult {
                handled: self.browser.composition_cancel()?,
                ..InputResult::default()
            },
            InputEvent::Blur => InputResult {
                handled: self.browser.blur()?,
                ..InputResult::default()
            },
            InputEvent::Focus => InputResult {
                handled: self.browser.set_focused(true)?,
                ..InputResult::default()
            },
            InputEvent::ModifiersChanged(modifiers) => {
                self.browser.set_pointer_modifiers(modifiers);
                InputResult::default()
            }
            InputEvent::AdvanceTime(milliseconds) => {
                self.clock = self.clock.saturating_add(milliseconds);
                let bars = self.browser.overlay_bars();
                let tasks_run = match self.ticking {
                    true => self.browser.advance_tick(milliseconds)?,
                    false => self.browser.advance_time(milliseconds)?,
                };
                let scrolled = !self.ticking && self.step_smooth_scroll(milliseconds)?;
                InputResult {
                    tasks_run,
                    frame_requested: scrolled
                        || self.browser.motion_due()
                        || bars != self.browser.overlay_bars(),
                    ..InputResult::default()
                }
            }
        };
        self.pump_workers()?;
        self.browser.settle_embedded_focus();
        self.dirty |= self.browser.settle_menu()?;
        self.dirty |= self.browser.press_thumb(self.selecting_thumb.as_ref());
        // state changes may start a transition, which needs frames until it finishes
        let quiet = ticks && result.tasks_run == 0;
        let transitioning = self.browser.sample_motion(self.viewport, quiet)?;
        self.dirty |= result.frame_requested
            || result.handled
            || result.tasks_run > 0
            || transitioning
            || self.browser.motion_due();
        let ime_cursor_area = if result.ime_cursor_area.is_some() {
            result.ime_cursor_area
        } else if result.handled {
            self.browser
                .focused_ime_cursor_rect(self.viewport)
                .map(|[x, y, w, h]| {
                    [
                        x.round() as i32,
                        y.round() as i32,
                        w.round().max(1.0) as i32,
                        h.round().max(1.0) as i32,
                    ]
                })
        } else {
            None
        };
        Ok(InputResult {
            frame_requested: self.dirty,
            ime_cursor_area,
            ..result
        })
    }

    // whether the open menu of a select takes an input, which then never reaches the page
    fn menu_input(&mut self, event: &InputEvent) -> Result<bool, NavigationError> {
        // the click that follows a release on the menu
        if matches!(event, InputEvent::Click { .. }) {
            return Ok(std::mem::take(&mut self.menu_release));
        }
        if matches!(event, InputEvent::PointerDown { .. }) {
            self.menu_release = false;
        }
        if !self.browser.menu_is_open() {
            return Ok(false);
        }
        Ok(match event {
            InputEvent::PointerMove { x, y } => self.browser.point_menu(*x, *y),
            InputEvent::PointerDown { x, y, .. } => self.browser.press_menu(*x, *y)?,
            InputEvent::PointerUp { x, y, button } if *button == PointerButton::Primary => {
                let pressed = self.pointer_buttons & button_mask(*button) != 0;
                self.menu_release = self.browser.release_on_menu(*x, *y, pressed)?;
                if self.menu_release {
                    self.pointer_buttons &= !button_mask(*button);
                }
                self.menu_release
            }
            InputEvent::Scroll { x, y, delta_y, .. }
            | InputEvent::SmoothScroll { x, y, delta_y, .. } => {
                self.browser.scroll_menu(*x, *y, *delta_y)
            }
            InputEvent::KeyDown { key } => {
                self.browser.press_menu_key(key, KeyModifiers::default())?;
                true
            }
            InputEvent::KeyDownWithModifiers { key, modifiers } => {
                self.browser.press_menu_key(key, *modifiers)?;
                true
            }
            InputEvent::Key {
                key,
                modifiers,
                pressed,
                ..
            } => {
                if *pressed {
                    self.browser.press_menu_key(key, *modifiers)?;
                }
                true
            }
            InputEvent::TextInput { .. }
            | InputEvent::CompositionUpdate { .. }
            | InputEvent::CompositionCommit { .. }
            | InputEvent::CompositionCancel => true,
            InputEvent::Blur => {
                self.browser.dismiss_menu()?;
                false
            }
            _ => false,
        })
    }

    // what the mouse does while an element holds the pointer goes to that element alone
    fn locked_input(&mut self, event: InputEvent) -> Result<bool, NavigationError> {
        // a press that locked the pointer drags nothing further
        self.selecting = false;
        self.selecting_thumb = None;
        self.resizing = None;
        self.range_drag = None;
        self.drag_press = None;
        self.smooth_scroll = None;
        let still = (0.0, 0.0);
        match event {
            InputEvent::PointerMotion { delta_x, delta_y }
                if delta_x.is_finite() && delta_y.is_finite() =>
            {
                self.browser
                    .dispatch_locked("pointermove", (delta_x, delta_y))
            }
            InputEvent::PointerDown { button, .. } => {
                self.pointer_buttons |= button_mask(button);
                self.browser.set_pointer_button(button_index(button), true);
                self.browser.dispatch_locked("pointerdown", still)
            }
            InputEvent::PointerUp { button, .. } => {
                let pressed_here = self.pointer_buttons & button_mask(button) != 0;
                self.pointer_buttons &= !button_mask(button);
                self.browser.set_pointer_button(button_index(button), false);
                let mut handled = self.browser.dispatch_locked("pointerup", still)?;
                if button != PointerButton::Primary && pressed_here {
                    handled |= self.browser.dispatch_locked("auxclick", still)?;
                    if button == PointerButton::Secondary {
                        handled |= self.browser.dispatch_locked("contextmenu", still)?;
                    }
                }
                Ok(handled)
            }
            InputEvent::Click { .. } => self.browser.click_locked(),
            InputEvent::Scroll {
                delta_x, delta_y, ..
            }
            | InputEvent::SmoothScroll {
                delta_x, delta_y, ..
            } if delta_x.is_finite() && delta_y.is_finite() => {
                self.browser.wheel_locked(delta_x, delta_y)
            }
            _ => Ok(false),
        }
    }

    // the next EngineWorkerEvent::PictureInPicture, for hosts without a worker
    pub fn take_picture_in_picture(&mut self) -> Option<Option<crate::PictureInPictureFrame>> {
        if !self.browser.picture_in_picture() {
            return std::mem::take(&mut self.picture_in_picture).then_some(None);
        }
        let frame = self.browser.picture_in_picture_frame()?;
        self.picture_in_picture = true;
        Some(Some(frame))
    }

    // lays the page out for its next frame
    fn lay_out(&mut self) -> Result<(), NavigationError> {
        // what has changed since the last input may start a transition, which this frame shows
        self.browser.sample_transitions(self.viewport)?;
        self.browser.follow_caret(self.viewport)?;
        self.browser.settle_scroll(self.viewport)?;
        self.browser.layout(self.viewport).map(|_| ())
    }

    // takes up what came from other threads, such as a picture, which a frame then shows
    fn take_news(&mut self) -> Result<(), NavigationError> {
        self.pump_workers()?;
        self.dirty |= self.browser.settle_menu()?;
        Ok(())
    }

    pub fn allow_sheets(&mut self, allowed: bool) {
        self.browser.allow_sheets(allowed);
        self.dirty |= !allowed;
    }

    pub fn render(&mut self) -> Result<Option<Frame>, NavigationError> {
        self.take_news()?;
        if !self.is_dirty() {
            return Ok(None);
        }
        self.lay_out()?;
        let (canvas, planes) =
            self.browser
                .render_planes(self.viewport, self.scale, self.planes)?;
        let frame = Frame {
            sequence: self.next_frame,
            viewport: self.viewport,
            scale: self.scale,
            title: self.browser.title(),
            fullscreen: self.browser.fullscreen(),
            pointer_locked: self.browser.pointer_locked(),
            canvas,
            background: self.browser.canvas_color(),
            planes,
        };
        self.next_frame = self.next_frame.saturating_add(1);
        self.dirty = false;
        Ok(Some(frame))
    }

    // paginates the loaded document under @media print and @page without altering host viewport state
    pub fn render_print_pages(&mut self, options: PrintOptions) -> Result<PrintDocument, String> {
        options.validate()?;
        self.pump_workers().map_err(|error| error.to_string())?;
        let orig_viewport = self.viewport;
        let orig_scale = self.scale;
        let result = render_browser_print_pages(&mut self.browser, options);
        self.browser.set_viewport(orig_viewport, orig_scale);
        let _ = self.browser.layout(orig_viewport);
        result
    }

    pub fn print_pdf(
        &mut self,
        options: PrintOptions,
        provider: &dyn PrintProvider,
    ) -> Result<Vec<u8>, String> {
        let document = self.render_print_pages(options)?;
        provider.render_pdf(&document)
    }

    pub fn print_pdf_bytes(&mut self, options: PrintOptions) -> Result<Vec<u8>, String> {
        let document = self.render_print_pages(options)?;
        encode_pdf(&document)
    }

    // milliseconds until the page has work of its own
    pub fn next_wake(&self) -> Option<u64> {
        self.browser.current_url()?;
        let browser = self.browser.next_wake();
        let frame = Duration::from_millis(self.browser.frame_interval());
        let scroll = (self.visible && self.smooth_scroll.is_some())
            .then(|| self.beat.slot(frame).as_millis() as u64);
        browser.into_iter().chain(scroll).min()
    }

    // what a turn between the page's own work needs, none where a frame takes more than moving
    // pixels
    fn last_frame(&self) -> Option<LastFrame> {
        let own = self.visible && !self.planes && !self.browser.user_preferences().reduced_motion;
        own.then(|| self.browser.last_frame())?
    }

    fn step_smooth_scroll(&mut self, milliseconds: u64) -> Result<bool, NavigationError> {
        if milliseconds == 0 {
            return Ok(false);
        }
        self.scroll_on(milliseconds as f32)
    }

    // has a turn of a wheel move the page before the page hears of it, unless that may call it off
    fn goes_ahead(&mut self, event: &InputEvent, at: Instant) -> bool {
        let &InputEvent::SmoothScroll {
            x,
            y,
            delta_x,
            delta_y,
        } = event
        else {
            return false;
        };
        let place = (x, y);
        let known = delta_x.is_finite() && delta_y.is_finite();
        let Some(last) = self.last_frame().filter(|_| known) else {
            return false;
        };
        let run = WheelRun::that_goes_on(self.wheel_run, at, place);
        if run.is_none() && last.wheel_waits(place) {
            return false;
        }
        if let Some(scroll) = &mut self.smooth_scroll {
            scroll.add(delta_x, delta_y);
        } else {
            let held = run
                .and_then(|run| run.node)
                .map(|node| (node, delta_x, delta_y));
            let Some((node, x, y)) = held.or_else(|| last.scroller_at(place, (delta_x, delta_y)))
            else {
                return false;
            };
            let mut scroll = SmoothScroll::new(node, x, y);
            // the first step is due at once
            let frame = Duration::from_millis(self.browser.frame_interval());
            scroll.at = scroll.at.checked_sub(frame).unwrap_or(scroll.at);
            self.smooth_scroll = Some(scroll);
        }
        self.wheel_run = Some(WheelRun::after(run, at, place, self.smooth_scroll));
        true
    }

    pub(crate) fn tick_in_time(
        &mut self,
        milliseconds: u64,
    ) -> Result<InputResult, NavigationError> {
        let ticked = self.tick(milliseconds)?;
        self.scroll_in_time(BTreeMap::new(), false)?;
        Ok(InputResult {
            frame_requested: self.dirty,
            ..ticked
        })
    }

    // the scroll of a page that keeps real time goes on by a clock of its own, as it also moves
    // in the middle of the page's work, by as much as `moved`. ticks come more often than
    // frames, and a step is at least a pixel
    fn scroll_in_time(
        &mut self,
        mut moved: BTreeMap<crate::dom::NodeId, (f32, f32)>,
        off_beat: bool,
    ) -> Result<(), NavigationError> {
        let mut going = None;
        if let Some(mut state) = self.smooth_scroll {
            let gone = state.since_last_step();
            let frame = Duration::from_millis(self.browser.frame_interval());
            // ahead of the beat it would be a step of another length than the rest
            let least = match self.beat.slot(frame) {
                slot if slot > frame && !self.beat.step_due => slot,
                _ if off_beat => frame,
                _ => frame / 2,
            };
            if gone >= least.as_secs_f32() * 1000.0 {
                self.beat.step_due = false;
                let step = state.take_step(gone, self.browser.effective_dpr(self.scale));
                let way = moved.entry(state.node).or_default();
                *way = (way.0 + step.0, way.1 + step.1);
                self.smooth_scroll = (!state.is_done()).then_some(state);
                going = Some(state.node);
            }
        }
        // one layout for both
        for (node, (x, y)) in moved {
            if self.browser.scroll_by(self.viewport, node, x, y)? {
                self.dirty = true;
            } else if going == Some(node) {
                self.smooth_scroll = None;
            }
        }
        Ok(())
    }

    fn scroll_on(&mut self, gone: f32) -> Result<bool, NavigationError> {
        let Some(mut state) = self.smooth_scroll else {
            return Ok(false);
        };
        let scale = self.browser.effective_dpr(self.scale);
        let (step_x, step_y) = state.take_step(gone, scale);
        if step_x == 0.0 && step_y == 0.0 {
            self.smooth_scroll = None;
            return Ok(false);
        }
        let moved = self
            .browser
            .scroll_by(self.viewport, state.node, step_x, step_y)?;
        if !moved || state.is_done() {
            self.smooth_scroll = None;
        } else {
            self.smooth_scroll = Some(state);
        }
        Ok(moved)
    }

    // an event for the page's ceri.listen callbacks; a page with no listeners ignores it
    pub fn emit_event(&mut self, name: &str, payload: &str) -> Result<(), NavigationError> {
        if self.browser.current_url().is_none() {
            return Ok(());
        }
        self.dirty |= self.browser.emit_event(name, payload)? > 0;
        Ok(())
    }

    // whether a render would produce a new frame
    pub fn is_dirty(&self) -> bool {
        self.dirty && self.visible && !self.browser.waiting_for_style()
    }

    pub(crate) fn pump_workers(&mut self) -> Result<(), NavigationError> {
        if self.browser.current_url().is_some() {
            self.dirty |= self.browser.pump()? > 0;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::css::Color;
    use crate::navigation::{
        APP_ORIGIN, AppUrl, Resource, ResourceBundle, ResourceProvider, ResourceRequest,
        ResourceResponse,
    };
    use serde_json::{Value as Json, json};
    use std::collections::BTreeMap;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};
    use std::thread::ThreadId;

    // the pages these tests build lay out from the viewport's corner, as most apps reset it
    const PAGE_RESET: &str = "<style>body { margin: 0 }</style>";

    fn bundle(source: &str) -> ResourceBundle {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                format!("<!doctype html>{PAGE_RESET}{source}").into_bytes(),
            )
            .expect("HTML resource should be accepted");
        resources
    }

    #[test]
    fn live_workers_wake_for_timers_and_command_replies_and_sleep_when_idle() {
        use crate::bridge::{Capabilities, CommandCall, CommandReply, CommandRouter, Grant};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        struct Later;

        impl CommandRouter for Later {
            fn invoke(&self, _call: CommandCall, reply: CommandReply) {
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(30));
                    reply.send(Ok("\"late\"".to_string()));
                });
            }
        }

        let notified = Arc::new(AtomicUsize::new(0));
        let counter = notified.clone();
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 120.0,
                height: 80.0,
            },
            || {
                Ok(Browser::new(bundle(
                    r#"<p id="status">idle</p><script>
                        const status = document.getElementById("status");
                        setTimeout(() => { status.textContent = "timer"; }, 40);
                        setTimeout(() => {
                            window.ceri.invoke("later").then((reply) => { status.textContent = reply; });
                        }, 1000);
                    </script>"#,
                ))
                .with_host_bridge(crate::script::HostBridge::new(
                    Rc::new(Later),
                    Capabilities::new(vec![Grant {
                        windows: vec!["*".to_string()],
                        origins: vec!["*".to_string()],
                        commands: vec!["later".to_string()],
                    }]),
                    "main",
                )))
            },
            Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .expect("worker should start");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigation should queue");
        let deadline = Instant::now() + Duration::from_secs(5);
        let wait_for = |worker: &EngineWorker, want: &dyn Fn(&EngineWorkerEvent) -> bool| loop {
            assert!(
                Instant::now() < deadline,
                "the worker should report in time"
            );
            if worker.poll().iter().any(want) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        };
        wait_for(&worker, &|event| {
            matches!(event, EngineWorkerEvent::Navigated { .. })
        });
        worker.render().expect("render should queue");
        // the timer fires on the worker's own clock, with nothing sent to it
        wait_for(&worker, &|event| {
            matches!(event, EngineWorkerEvent::Invalidated)
        });
        worker.render().expect("render should queue");
        wait_for(&worker, &|event| {
            matches!(event, EngineWorkerEvent::Frame { .. })
        });
        thread::sleep(Duration::from_millis(100));
        worker.poll();
        let quiet = notified.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(
            notified.load(Ordering::SeqCst),
            quiet,
            "an idle page does not wake anyone"
        );
        // the reply lands from another thread and wakes the worker to settle it
        let says_late = |node: &AccessibilityNode| {
            fn find(node: &AccessibilityNode) -> bool {
                node.name == "late" || node.children.iter().any(find)
            }
            find(node)
        };
        loop {
            assert!(Instant::now() < deadline, "the reply should settle");
            worker.accessibility_tree().expect("tree should queue");
            let settled = loop {
                if let EngineWorkerEvent::Accessibility { tree, .. } =
                    worker.wait().expect("the worker answers")
                {
                    break tree.as_ref().is_some_and(says_late);
                }
            };
            if settled {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        worker.shutdown();
    }

    #[test]
    fn live_workers_answer_a_run_of_queued_pointer_moves_with_the_newest() {
        use std::time::{Duration, Instant};

        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 200.0,
                height: 100.0,
            },
            || {
                Ok(Browser::new(bundle(
                    r#"<main style="height: 100px"><p id="status">none</p></main><script>
                        let moves = 0;
                        let x = 0;
                        // keeps the worker busy while the test queues its moves
                        for (let i = 0; i < 300000; i++) {}
                        document.addEventListener("pointermove", (event) => {
                            moves += 1;
                            x = event.clientX;
                        });
                        document.addEventListener("click", () => {
                            document.getElementById("status").textContent = `moves ${moves} x ${x}`;
                        });
                    </script>"#,
                )))
            },
            Arc::new(|| {}),
        )
        .expect("worker should start");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigation should queue");
        for x in 1..=40 {
            worker
                .input(InputEvent::PointerMove {
                    x: x as f32,
                    y: 20.0,
                })
                .expect("move should queue");
        }
        worker
            .input(InputEvent::Click { x: 40.0, y: 20.0 })
            .expect("click should queue");
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            assert!(Instant::now() < deadline, "the click should land");
            worker.accessibility_tree().expect("tree should queue");
            let tree = loop {
                if let EngineWorkerEvent::Accessibility { tree, .. } =
                    worker.wait().expect("the worker answers")
                {
                    break tree;
                }
            };
            fn find(node: &AccessibilityNode) -> Option<String> {
                if node.name.starts_with("moves ") {
                    return Some(node.name.clone());
                }
                node.children.iter().find_map(find)
            }
            if let Some(status) = tree.as_ref().and_then(find) {
                break status;
            }
            thread::sleep(Duration::from_millis(10));
        };
        let moves: u32 = status
            .split(' ')
            .nth(1)
            .and_then(|count| count.parse().ok())
            .expect("status should count moves");
        assert!(status.ends_with(" x 40"), "the newest move wins: {status}");
        assert!(moves < 40, "queued moves should merge: {status}");
        worker.shutdown();
    }

    struct ThreadRecordingProvider {
        thread: Arc<Mutex<Option<ThreadId>>>,
    }

    impl ResourceProvider for ThreadRecordingProvider {
        fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn provide_response(
            &self,
            request: &ResourceRequest,
        ) -> Result<Option<ResourceResponse>, NavigationError> {
            *self
                .thread
                .lock()
                .expect("thread marker should not be poisoned") = Some(std::thread::current().id());
            if request.url().path() != "/" {
                return Ok(None);
            }
            ResourceResponse::new(
                200,
                "text/html",
                BTreeMap::new(),
                b"<main><p id='status'>worker</p></main>".to_vec(),
            )
            .map(Some)
        }
    }

    #[test]
    fn host_runs_navigation_input_and_frame_lifecycle() {
        let browser = Browser::new(bundle(
            r#"<main><button id="go" style="display: block; width: 120px; height: 40px">run</button><p id="status">idle</p></main><script>
                const button = document.getElementById("go");
                const status = document.getElementById("status");
                button.addEventListener("click", () => { status.textContent = "clicked"; });
                setTimeout(() => { status.textContent = "timer"; }, 25);
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        assert_eq!(
            host.navigate("https://app.ceri.invalid/")
                .expect("page should load"),
            NavigationStatus::Loaded
        );
        let first = host
            .render()
            .expect("initial frame should render")
            .expect("initial frame should be present");
        assert_eq!(first.sequence, 1);
        assert_eq!(first.canvas.width(), 320);
        assert_eq!(
            first.canvas.rgba_pixels().len(),
            first.canvas.bytes_per_row() * 180
        );
        assert!(host.render().expect("clean host should render").is_none());

        let click = host
            .input(InputEvent::Click { x: 10.0, y: 10.0 })
            .expect("click should dispatch");
        assert!(click.handled);
        let second = host
            .render()
            .expect("clicked frame should render")
            .expect("clicked frame should be present");
        assert_eq!(second.sequence, 2);

        let tick = host
            .input(InputEvent::AdvanceTime(25))
            .expect("timer should advance");
        assert_eq!(tick.tasks_run, 1);
        let third = host
            .render()
            .expect("timer frame should render")
            .expect("timer frame should be present");
        assert_eq!(third.sequence, 3);

        host.input(InputEvent::Resize(Size {
            width: 640.0,
            height: 240.0,
        }))
        .expect("resize should be accepted");
        let resized = host
            .render()
            .expect("resized frame should render")
            .expect("resized frame should be present");
        assert_eq!(resized.viewport.width, 640.0);
        assert_eq!(resized.canvas.height(), 240);
    }

    #[test]
    fn host_routes_wheel_input_to_element_scrolling_and_frame_invalidation() {
        let browser = Browser::new(bundle(
            r#"<style>#viewport { width: 40px; height: 20px; overflow: auto; margin: 0; } #content { width: 40px; height: 80px; margin: 0; }</style><div id="viewport"><div id="content"></div></div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.render()
            .expect("initial frame should render")
            .expect("initial frame should be present");
        let scroll = host
            .input(InputEvent::Scroll {
                x: 10.0,
                y: 10.0,
                delta_x: 0.0,
                delta_y: 30.0,
            })
            .expect("wheel input should be accepted");
        assert!(scroll.handled);
        assert!(scroll.frame_requested);
        let frame = host
            .render()
            .expect("scroll should invalidate the frame")
            .expect("scrolled frame should be present");
        assert_eq!(frame.viewport.height, 100.0);
        let layout = host
            .browser()
            .layout(Size {
                width: 120.0,
                height: 100.0,
            })
            .expect("scrolled host page should layout");
        let content = layout.body().children[0].children[0].node;
        assert_eq!(layout.find_node_boxes(content)[0].rect.y, -30.0);
    }

    #[test]
    fn host_keeps_sticky_content_at_the_scrollport_edge() {
        let browser = Browser::new(bundle(
            r#"<style>
                #viewport { width: 80px; height: 40px; overflow: auto; margin: 0; }
                #sticky { position: sticky; top: 0; width: 80px; height: 10px; margin: 0; }
                #spacer { width: 80px; height: 80px; margin: 0; }
            </style>
            <div id="viewport"><div id="sticky">sticky</div><div id="spacer"></div></div>
            <p id="status">idle</p>
            <script>
                document.getElementById("sticky").addEventListener("click", () => {
                    document.getElementById("status").textContent = "clicked";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("sticky page should load");
        let scroll = host
            .input(InputEvent::Scroll {
                x: 10.0,
                y: 10.0,
                delta_x: 0.0,
                delta_y: 20.0,
            })
            .expect("sticky wheel input should be accepted");
        assert!(scroll.handled);
        assert!(scroll.frame_requested);
        let layout = host
            .browser()
            .layout(Size {
                width: 120.0,
                height: 80.0,
            })
            .expect("sticky page should layout");
        let sticky = &layout.body().children[0].children[0];
        assert_eq!(layout.find_node_boxes(sticky.node)[0].rect.y, 0.0);
        assert_eq!(sticky.visual_offset, (0.0, 20.0));
        let click = host
            .input(InputEvent::Click { x: 10.0, y: 4.0 })
            .expect("sticky click should be accepted");
        assert!(click.handled);
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("clicked")
        );
    }

    #[test]
    fn host_answers_presses_on_drag_regions_instead_of_the_page() {
        let browser = Browser::new(bundle(
            r#"<style>
                body { margin: 0; }
                #bar { app-region: drag; height: 20px; }
                #close { -webkit-app-region: no-drag; width: 20px; height: 20px; margin-left: auto; }
            </style>
            <div id="bar"><div id="close"></div></div>
            <p id="status">idle</p>
            <script>
                const status = document.getElementById("status");
                document.getElementById("bar").addEventListener("pointerdown", () => {
                    status.textContent = "bar";
                });
                document.getElementById("close").addEventListener("click", () => {
                    status.textContent = "close";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("drag region page should load");
        let status = |host: &EngineHost| {
            let document = host.browser().document().expect("document should exist");
            let document = document.borrow();
            let status = document
                .find_element_by_id("status")
                .expect("status should exist");
            document.element_text_content(status)
        };
        let press = |host: &mut EngineHost, x: f32| {
            host.input(InputEvent::PointerDown {
                x,
                y: 10.0,
                button: PointerButton::Primary,
            })
            .expect("press should be accepted")
            .region
        };
        let release = |host: &mut EngineHost, x: f32| {
            host.input(InputEvent::PointerUp {
                x,
                y: 10.0,
                button: PointerButton::Primary,
            })
            .expect("release should be accepted");
            host.input(InputEvent::Click { x, y: 10.0 })
                .expect("click should be accepted");
        };

        assert_eq!(press(&mut host, 10.0), Some(RegionPress::Move));
        release(&mut host, 10.0);
        assert_eq!(status(&host).as_deref(), Some("idle"));
        assert_eq!(press(&mut host, 10.0), Some(RegionPress::ToggleMaximize));
        release(&mut host, 10.0);
        assert_eq!(press(&mut host, 110.0), None);
        release(&mut host, 110.0);
        assert_eq!(status(&host).as_deref(), Some("close"));
    }

    #[test]
    fn context_targets_follow_the_document_and_leave_password_text_out() {
        let browser = Browser::new(bundle(
            r#"<style>*{margin:0;padding:0;border:0}input,img,button{display:block;width:120px;height:30px}</style>
                <input type=password value="private" onfocus="this.select()">
                <input value="Cedar" onfocus="this.select()">
                <a href="/news"><img src="/photo.png"></a>
                <button oncontextmenu="event.preventDefault()">Cancel</button>
                <script>document.elementFromPoint=()=>document.body</script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 180.,
                height: 170.,
            },
        );
        host.navigate("https://app.ceri.invalid/").unwrap();
        let mut menu = |y| {
            let (x, button) = (18., PointerButton::Secondary);
            host.input(InputEvent::PointerMove { x, y }).unwrap();
            host.input(InputEvent::PointerDown { x, y, button })
                .unwrap();
            host.input(InputEvent::PointerUp { x, y, button })
                .unwrap()
                .context_menu
        };
        let password = menu(14.).unwrap();
        assert!(password.editable && password.selection_text.is_none());
        let ordinary = menu(44.).unwrap();
        assert!(ordinary.editable);
        assert_eq!(ordinary.selection_text.as_deref(), Some("Cedar"));
        let image = menu(74.).unwrap();
        assert_eq!(
            image.link_url.as_deref(),
            Some("https://app.ceri.invalid/news")
        );
        assert_eq!(
            image.image_url.as_deref(),
            Some("https://app.ceri.invalid/photo.png")
        );
        assert!(image.selection_text.is_none());
        assert!(!image.editable);
        assert!(menu(104.).is_none());
    }

    #[test]
    fn a_press_and_release_of_another_button_is_an_auxclick_and_the_secondary_asks_for_a_menu() {
        let browser = Browser::new(bundle(
            r#"<div id="box" style="width: 100px; height: 60px"></div><p id="status"></p>
            <script>
                const status = document.getElementById("status");
                for (const type of ["mouseup", "auxclick", "contextmenu", "click"]) {
                    document.getElementById("box").addEventListener(type, (event) => {
                        status.textContent += `${type}:${event.button}:${event.constructor.name} `;
                    });
                }
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("the page should load");
        let mut send = |event: InputEvent| host.input(event).expect("input should be accepted");
        let (x, y) = (10.0, 10.0);
        for button in [PointerButton::Auxiliary, PointerButton::Secondary] {
            send(InputEvent::PointerDown { x, y, button });
            send(InputEvent::PointerUp { x, y, button });
        }
        // a release whose press this page never saw clicks nothing
        send(InputEvent::PointerUp {
            x,
            y,
            button: PointerButton::Auxiliary,
        });
        let button = PointerButton::Primary;
        send(InputEvent::PointerDown { x, y, button });
        send(InputEvent::PointerUp { x, y, button });
        send(InputEvent::Click { x, y });
        let document = host.browser().document().expect("document should exist");
        let document = document.borrow();
        let status = document
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.element_text_content(status).as_deref(),
            Some(
                "mouseup:1:MouseEvent auxclick:1:PointerEvent mouseup:2:MouseEvent \
                 auxclick:2:PointerEvent contextmenu:2:PointerEvent mouseup:1:MouseEvent \
                 mouseup:0:MouseEvent click:0:PointerEvent "
            )
        );
    }

    #[derive(Default)]
    struct Links {
        foreground: std::cell::RefCell<Vec<String>>,
        background: std::cell::RefCell<Vec<String>>,
        windows: std::cell::RefCell<Vec<String>>,
    }

    impl crate::LinkOpener for Links {
        fn open(&self, url: &str) {
            self.foreground.borrow_mut().push(url.to_owned());
        }

        fn open_in_background(&self, url: &str) {
            self.background.borrow_mut().push(url.to_owned());
        }

        fn open_from(&self, _: Option<&str>, url: &str, place: crate::navigation::OpenIn) {
            use crate::navigation::OpenIn;
            match place {
                OpenIn::Tab => self.open(url),
                OpenIn::BackgroundTab => self.open_in_background(url),
                OpenIn::Window | OpenIn::Popup { .. } => {
                    self.windows.borrow_mut().push(url.to_owned());
                }
            }
        }
    }

    fn link_host() -> (EngineHost, Rc<Links>) {
        struct Page;
        impl ResourceProvider for Page {
            fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = br#"<html><head><base href="/docs/">
                <style>body { margin: 0 } a, span { display: block; height: 20px }</style></head>
                <body><a href="next" style="height:40px"><span id="one">a</span><span id="two">b</span></a>
                <a id="cancel" href="next">c</a>
                <input type="checkbox" id="box" style="margin:0;width:20px;height:20px">
                <script>
                  var seen = [];
                  document.getElementById('cancel').addEventListener('auxclick', e => e.preventDefault());
                  document.getElementById('cancel').addEventListener('click', e => e.preventDefault());
                  document.addEventListener('auxclick', e => seen.push(e.target.id || e.target.tagName));
                  document.addEventListener('click', e => seen.push(e.target.id + ':' + e.ctrlKey + ':' + e.shiftKey));
                </script></body></html>"#;
                Ok(Some(Resource::new("text/html", html.to_vec())))
            }
        }
        let links = Rc::new(Links::default());
        let browser = Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Page))
            .with_web_mode(true)
            .with_link_opener(links.clone());
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 90.0,
            },
        );
        host.navigate("https://site.test/").unwrap();
        (host, links)
    }

    #[test]
    fn a_middle_click_opens_only_the_uncancelled_link_under_both_press_and_release() {
        let (mut host, links) = link_host();
        let button = PointerButton::Auxiliary;
        for (down, up) in [(10.0, 30.0), (50.0, 50.0), (50.0, 10.0)] {
            host.input(InputEvent::PointerDown {
                x: 10.0,
                y: down,
                button,
            })
            .unwrap();
            host.input(InputEvent::PointerUp {
                x: 10.0,
                y: up,
                button,
            })
            .unwrap();
        }
        assert_eq!(host.evaluate("seen.join(',')").unwrap(), "A,cancel,BODY");
        assert_eq!(
            &*links.background.borrow(),
            &["https://site.test/docs/next"]
        );
        assert!(links.foreground.borrow().is_empty());
    }

    #[test]
    fn control_click_reaches_controls_and_opens_only_uncancelled_links() {
        let (mut host, links) = link_host();
        let click = |host: &mut EngineHost, y, control, shift| {
            host.input(InputEvent::ModifiersChanged(KeyModifiers {
                control,
                shift,
                ..KeyModifiers::default()
            }))
            .unwrap();
            press(host, (10.0, y));
            release(host, (10.0, y));
        };
        click(&mut host, 70.0, true, false);
        assert_eq!(
            said(&mut host, "document.getElementById('box').checked"),
            "true"
        );
        click(&mut host, 50.0, true, false);
        click(&mut host, 10.0, true, false);
        assert_eq!(
            &*links.background.borrow(),
            &["https://site.test/docs/next"]
        );
        assert!(links.foreground.borrow().is_empty());
        click(&mut host, 30.0, true, true);
        assert_eq!(
            &*links.foreground.borrow(),
            &["https://site.test/docs/next"]
        );
        assert_eq!(
            said(&mut host, "seen.join(',')"),
            "box:true:false,cancel:true:false,one:true:false,two:true:true"
        );
        click(&mut host, 10.0, false, true);
        assert_eq!(&*links.windows.borrow(), &["https://site.test/docs/next"]);
        assert_eq!(said(&mut host, "location.href"), "https://site.test/");
        click(&mut host, 10.0, false, false);
        assert_eq!(said(&mut host, "location.pathname"), "/docs/next");
    }

    #[test]
    fn host_keeps_scrollbar_gutter_out_of_content_hit_testing() {
        let browser = Browser::new(bundle(
            r#"<style>
                #viewport { width: 40px; height: 40px; overflow: auto; margin: 0; }
                #content { width: 80px; height: 60px; margin: 0; }
            </style>
            <div id="viewport"><div id="content">run</div></div>
            <p id="status">idle</p>
            <script>
                document.getElementById("content").addEventListener("click", () => {
                    document.getElementById("status").textContent = "clicked";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("scrollbar page should load");
        host.render()
            .expect("initial scrollbar frame should render")
            .expect("initial scrollbar frame should be present");
        let click = host
            .input(InputEvent::Click { x: 35.0, y: 20.0 })
            .expect("gutter click should be accepted");
        assert!(!click.handled);
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("idle")
        );
        let scroll = host
            .input(InputEvent::Scroll {
                x: 35.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: 10.0,
            })
            .expect("gutter wheel input should be accepted");
        assert!(scroll.handled);
        assert!(scroll.frame_requested);
        let layout = host
            .browser()
            .layout(Size {
                width: 80.0,
                height: 80.0,
            })
            .expect("scrolled scrollbar page should layout");
        assert_eq!(layout.body().children[0].scroll_offset, (0.0, 10.0));
    }

    #[test]
    fn a_slider_follows_the_pointer_and_the_keys_and_reports_input_then_change() {
        let mut host = EngineHost::new(
            Browser::new(bundle(
                r#"<input type="range" id="slider" style="width: 116px; margin: 0">
                <p id="log"></p><p id="model"></p><script>
                    const slider = document.getElementById("slider");
                    const log = document.getElementById("log");
                    slider.addEventListener("input", () => { log.textContent += "i" + slider.value + " "; });
                    slider.addEventListener("change", () => { log.textContent += "c" + slider.value + " "; });
                    const probe = document.createElement("input");
                    probe.type = "range";
                    probe.step = "5";
                    probe.value = "33.4";
                    const snapped = probe.value;
                    probe.valueAsNumber = 71;
                    document.getElementById("model").textContent =
                        snapped + " " + probe.value + " " + probe.valueAsNumber + " " + slider.valueAsNumber;
                </script>"#,
            )),
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("slider page should load");
        let text = |host: &EngineHost, id: &str| {
            let document = host.browser().document().expect("document should exist");
            let node = document
                .borrow()
                .find_element_by_id(id)
                .expect("element should exist");
            document
                .borrow()
                .element_text_content(node)
                .unwrap_or_default()
        };
        assert_eq!(text(&host, "model"), "35 70 70 50");
        let press = |x: f32| InputEvent::PointerDown {
            x,
            y: 8.0,
            button: PointerButton::Primary,
        };
        let release = |x: f32| InputEvent::PointerUp {
            x,
            y: 8.0,
            button: PointerButton::Primary,
        };

        // the thumb's center travels from x 8 to 108, so a press on the track at 83 jumps to 75
        assert!(host.input(press(83.0)).expect("press").frame_requested);
        host.input(InputEvent::PointerMove { x: 33.0, y: 40.0 })
            .expect("drag");
        host.input(release(33.0)).expect("release");
        assert_eq!(text(&host, "log"), "i75 i25 c25 ");

        // a press on the thumb keeps the pointer's offset in it instead of jumping
        host.input(press(30.0)).expect("thumb press");
        host.input(InputEvent::PointerMove { x: 50.0, y: 8.0 })
            .expect("thumb drag");
        host.input(release(50.0)).expect("thumb release");
        assert_eq!(text(&host, "log"), "i75 i25 c25 i45 c45 ");

        // the press focused the slider, so the keys step it
        for key in ["ArrowRight", "PageDown", "End", "End"] {
            host.input(InputEvent::KeyDown {
                key: key.to_string(),
            })
            .expect("key should be accepted");
        }
        assert_eq!(
            text(&host, "log"),
            "i75 i25 c25 i45 c45 i46 c46 i36 c36 i100 c100 "
        );
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("slider page should layout");
        assert!(matches!(
            layout.body().children[0].control,
            Some(crate::layout::ControlPaint::Range { fraction, .. }) if fraction == 1.0
        ));
    }

    #[test]
    fn dragging_the_scrollbar_thumb_scrolls_and_the_track_and_buttons_page() {
        let browser = Browser::new(bundle(
            r#"<style>
                #viewport { width: 60px; height: 60px; overflow: auto; margin: 0; }
                #content { width: 40px; height: 300px; margin: 0; }
            </style>
            <div id="viewport"><div id="content"></div></div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("scrollbar page should load");
        let offset = |host: &EngineHost| {
            host.browser()
                .layout(host.viewport())
                .expect("page should layout")
                .body()
                .children[0]
                .scroll_offset
                .1
        };
        let press = |host: &mut EngineHost, y: f32| {
            let pressed = host
                .input(InputEvent::PointerDown {
                    x: 52.0,
                    y,
                    button: PointerButton::Primary,
                })
                .expect("bar press should be accepted");
            assert!(pressed.handled && pressed.frame_requested);
            host.input(InputEvent::PointerUp {
                x: 52.0,
                y,
                button: PointerButton::Primary,
            })
            .expect("release should be accepted");
        };

        // the 15px bar has a 15px arrow button at each end, and the 8px thumb starts 3px
        // below the top one, at y 18, sliding 16px for 240px of scrolling
        host.input(InputEvent::PointerDown {
            x: 52.0,
            y: 20.0,
            button: PointerButton::Primary,
        })
        .expect("thumb press should be accepted");
        let moved = host
            .input(InputEvent::PointerMove { x: 52.0, y: 30.0 })
            .expect("thumb drag should be accepted");
        assert!(moved.handled && moved.frame_requested);
        assert_eq!(offset(&host), 150.0);
        host.input(InputEvent::PointerUp {
            x: 52.0,
            y: 30.0,
            button: PointerButton::Primary,
        })
        .expect("release should be accepted");
        host.input(InputEvent::PointerMove { x: 52.0, y: 40.0 })
            .expect("post-release move should be accepted");
        assert_eq!(offset(&host), 150.0, "a move after release does not drag");

        // the track below the thumb pages by 0.875 of the 60px view, the down arrow by a line
        press(&mut host, 40.0);
        assert_eq!(offset(&host), 202.5);
        press(&mut host, 55.0);
        assert_eq!(offset(&host), 240.0);
        press(&mut host, 22.0);
        assert_eq!(offset(&host), 187.5);
        press(&mut host, 5.0);
        assert_eq!(offset(&host), 147.5);
    }

    #[test]
    fn host_routes_wheel_input_to_document_scrolling() {
        let browser = Browser::new(bundle(
            r#"<div id="content" style="width: 40px; height: 180px; margin: 0"></div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.render()
            .expect("initial frame should render")
            .expect("initial frame should be present");
        let scroll = host
            .input(InputEvent::Scroll {
                x: 10.0,
                y: 10.0,
                delta_x: 0.0,
                delta_y: 30.0,
            })
            .expect("document wheel input should be accepted");
        assert!(scroll.handled);
        let layout = host
            .browser()
            .layout(Size {
                width: 120.0,
                height: 100.0,
            })
            .expect("scrolled document should layout");
        let content = layout.body().children[0].node;
        assert_eq!(layout.find_node_boxes(content)[0].rect.y, -30.0);
    }

    #[test]
    fn a_wheel_moves_the_innermost_scroller_that_can_still_go_its_way() {
        let browser = Browser::new(bundle(
            r#"<style>
              body { margin: 0; height: 900px }
              .s { width: 100px; height: 50px; overflow: auto }
              .s p { height: 90px; margin: 0 }
              #veil { position: fixed; inset: 0; pointer-events: none; overflow: auto }
            </style>
            <div class="s" id="a"><p></p></div>
            <div class="s" id="b" style="overscroll-behavior: contain"><p></p></div>
            <div id="veil"></div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 200.0,
                height: 200.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.render().expect("the first frame should render");
        for (y, delta_y, offsets) in [
            (70.0, 100.0, "0,40,0"),
            (70.0, 10.0, "0,40,0"),
            (20.0, 100.0, "40,40,0"),
            (20.0, 10.0, "40,40,10"),
            (150.0, -10.0, "40,40,0"),
        ] {
            host.input(InputEvent::Scroll {
                x: 10.0,
                y,
                delta_x: 0.0,
                delta_y,
            })
            .expect("the wheel should turn");
            assert_eq!(
                host.evaluate("[a.scrollTop, b.scrollTop, scrollY].join()")
                    .expect("offsets should read"),
                offsets
            );
        }
    }

    #[test]
    fn host_render_pumps_packaged_worker_callbacks() {
        let mut resources = bundle(
            r#"<p id='status'>idle</p><script>
              const status = document.getElementById("status");
              const worker = new Worker("/worker.js");
              worker.onmessage = (event) => { status.textContent = event.data; };
              worker.postMessage("ready");
            </script>"#,
        );
        resources
            .insert(
                "/worker.js",
                "text/javascript",
                br#"self.onmessage = (event) => { postMessage(event.data + "!"); };"#.to_vec(),
            )
            .expect("worker resource should be accepted");
        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 320.0,
                height: 200.0,
            },
        );
        host.navigate("https://app.ceri.invalid/index.html")
            .expect("packaged document should load");
        // the worker runs on its own thread, which a loaded machine may start late
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let _ = host.render().expect("worker frame should render");
            let document = host.browser().document().expect("document should exist");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status should exist");
            if document.borrow().element_text_content(status).as_deref() == Some("ready!") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("host render loop did not deliver the worker callback");
    }

    #[test]
    fn host_exposes_the_current_accessibility_tree() {
        let browser = Browser::new(bundle(
            r#"<main><button aria-label="Run">run</button><p hidden>ignored</p></main>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let tree = host
            .accessibility_tree()
            .expect("loaded page should expose an accessibility tree");
        assert_eq!(tree.role, "document");
        assert_eq!(tree.children[0].role, "main");
        assert_eq!(tree.children[0].children.len(), 1);
        assert_eq!(tree.children[0].children[0].name, "Run");
    }

    #[test]
    fn host_preserves_pointer_event_order_at_a_layout_target() {
        let browser = Browser::new(bundle(
            r#"<button id="go" style="display: block; width: 120px; height: 40px">run</button><p id="status">idle</p><script>
                const button = document.getElementById("go");
                const status = document.getElementById("status");
                button.addEventListener("pointerdown", () => { status.textContent = "down"; });
                button.addEventListener("pointerup", () => { status.textContent = status.textContent + " up"; });
                button.addEventListener("click", () => { status.textContent = status.textContent + " click"; });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.render()
            .expect("initial frame should render")
            .expect("initial frame should be present");
        assert!(
            host.input(InputEvent::PointerDown {
                x: 10.0,
                y: 10.0,
                button: PointerButton::Primary,
            })
            .expect("pointerdown should dispatch")
            .handled
        );
        assert!(
            host.input(InputEvent::PointerUp {
                x: 10.0,
                y: 10.0,
                button: PointerButton::Primary,
            })
            .expect("pointerup should dispatch")
            .handled
        );
        assert!(
            host.input(InputEvent::Click { x: 10.0, y: 10.0 })
                .expect("click should dispatch")
                .handled
        );
        let status = host.browser().document().expect("document should exist");
        let status = status
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            host.browser()
                .document()
                .expect("document should exist")
                .borrow()
                .element_text_content(status)
                .as_deref(),
            Some("down up click")
        );
    }

    #[test]
    fn pointer_drag_selects_control_text_and_the_clipboard_shortcuts_edit_it() {
        use crate::navigation::ClipboardProvider;
        use std::cell::RefCell;

        #[derive(Default)]
        struct RecordingClipboard {
            text: RefCell<String>,
        }

        impl ClipboardProvider for RecordingClipboard {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok(self.text.borrow().clone())
            }

            fn write_text(&self, text: &str) -> Result<(), NavigationError> {
                *self.text.borrow_mut() = text.to_string();
                Ok(())
            }
        }

        let clipboard = Rc::new(RecordingClipboard::default());
        let browser = Browser::new(bundle(
            "<input id='name' value='hello world' style='width: 300px; margin: 0'>",
        ))
        .with_clipboard_provider(clipboard.clone());
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 60.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");

        // a press near the start puts the caret at the beginning
        assert!(
            host.input(InputEvent::PointerDown {
                x: 3.0,
                y: 10.0,
                button: PointerButton::Primary,
            })
            .expect("pointer down should be accepted")
            .handled
        );
        // dragging to the right edge extends the selection to the end of the value
        assert!(
            host.input(InputEvent::PointerMove { x: 290.0, y: 10.0 })
                .expect("pointer move should be accepted")
                .handled
        );
        host.input(InputEvent::PointerUp {
            x: 290.0,
            y: 10.0,
            button: PointerButton::Primary,
        })
        .expect("pointer up should be accepted");

        let copy = InputEvent::KeyDownWithModifiers {
            key: "c".to_string(),
            modifiers: KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        };
        assert!(host.input(copy).expect("copy should be handled").handled);
        assert_eq!(clipboard.text.borrow().as_str(), "hello world");

        let cut = InputEvent::KeyDownWithModifiers {
            key: "x".to_string(),
            modifiers: KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        };
        assert!(host.input(cut).expect("cut should be handled").handled);
        let document = host.browser().document().expect("document should exist");
        let path = document
            .borrow()
            .find_element_by_id("name")
            .expect("input should exist");
        assert_eq!(
            host.browser().control_value(path).as_deref(),
            Some(""),
            "cutting the selection empties the control"
        );

        let paste = InputEvent::KeyDownWithModifiers {
            key: "v".to_string(),
            modifiers: KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        };
        assert!(host.input(paste).expect("paste should be handled").handled);
        assert_eq!(
            host.browser().control_value(path).as_deref(),
            Some("hello world")
        );
    }

    #[test]
    fn pointer_drag_selects_prose_and_ctrl_c_copies_it() {
        use crate::navigation::ClipboardProvider;

        struct RecordingClipboard {
            text: std::cell::RefCell<String>,
        }

        impl ClipboardProvider for RecordingClipboard {
            fn read_text(&self) -> Result<String, NavigationError> {
                Ok(self.text.borrow().clone())
            }

            fn write_text(&self, text: &str) -> Result<(), NavigationError> {
                *self.text.borrow_mut() = text.to_string();
                Ok(())
            }
        }

        let clipboard = Rc::new(RecordingClipboard {
            text: std::cell::RefCell::new(String::new()),
        });
        let browser = Browser::new(bundle(
            "<style>p { margin: 0; font-size: 16px; }</style><p id='copy'>selectable prose</p>",
        ))
        .with_clipboard_provider(clipboard.clone());
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        // dragging across the paragraph selects its text
        assert!(
            host.input(InputEvent::PointerDown {
                x: 12.0,
                y: 14.0,
                button: PointerButton::Primary,
            })
            .expect("pointer down should be accepted")
            .handled,
            "pressing on prose should start a selection"
        );
        assert!(
            host.input(InputEvent::PointerMove { x: 300.0, y: 10.0 })
                .expect("pointer move should be accepted")
                .handled,
            "dragging over prose should extend the selection"
        );
        host.input(InputEvent::PointerUp {
            x: 300.0,
            y: 14.0,
            button: PointerButton::Primary,
        })
        .expect("pointer up should be accepted");

        // the selection paints as a highlight behind the glyphs
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should resolve");
        assert!(
            !layout.prose_selections.is_empty(),
            "the drag should leave a document selection"
        );
        let canvas = layout.paint();
        let pixels = canvas.rgba_pixels();
        let highlight_count = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[..3] == [170, 205, 238])
            .count();
        assert!(
            highlight_count > 0,
            "the selected span should paint the highlight colour"
        );
        // Ctrl+C copies the prose through the host clipboard seam
        let copy = InputEvent::KeyDownWithModifiers {
            key: "c".to_string(),
            modifiers: KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        };
        assert!(host.input(copy).expect("copy should be handled").handled);
        let copied = clipboard.text.borrow().clone();
        assert!(
            ["selectable", "prose"]
                .iter()
                .any(|word| copied.contains(word)),
            "the copied text should come from the paragraph, got {copied:?}"
        );
    }

    #[test]
    fn a_host_can_show_the_engine_recovery_document_after_a_restart() {
        let mut host = EngineHost::new(
            Browser::new(bundle("<main><p id='status'>ready</p></main>")),
            Size {
                width: 200.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.browser_mut()
            .show_recovery(500, "the engine worker stopped");
        let document = host.browser().document().expect("document should exist");
        assert!(
            document.borrow().find_element_by_id("status").is_none(),
            "the recovery document replaces the app document"
        );
        let failure = host
            .last_navigation_failure()
            .expect("a recovery leaves a typed failure");
        assert_eq!(failure.status, 500);
        assert!(failure.detail.contains("worker stopped"));
        let frame = host
            .render()
            .expect("the recovery document should render")
            .expect("a frame should be produced");
        assert!(frame.canvas.non_background_pixels() > 0);
    }

    #[test]
    fn hovering_a_button_transitions_its_colour_over_the_clock() {
        let mut host = EngineHost::new(
            Browser::new(bundle(
                "<style>button { width: 100px; height: 40px; margin: 0; background-color: #000000; transition: background-color 200ms linear } button:hover { background-color: #ffffff }</style><button id='go'>go</button>",
            )),
            Size {
                width: 160.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let background = |host: &EngineHost| {
            let layout = host
                .browser()
                .layout(host.viewport())
                .expect("layout should resolve");
            find_button(&layout.root)
                .expect("the button should lay out")
                .background
        };
        assert_eq!(background(&host), Color::opaque(0, 0, 0));

        // moving onto the button starts the transition rather than jumping to the target
        host.input(InputEvent::PointerMove { x: 50.0, y: 20.0 })
            .expect("pointer move should be accepted");
        let started = background(&host);
        assert!(
            started.red < 40,
            "the transition starts near the old colour, got {started:?}"
        );
        assert!(host.browser().has_active_animations());

        host.input(InputEvent::AdvanceTime(100))
            .expect("the clock should advance");
        let midway = background(&host);
        assert!(
            (100..=160).contains(&midway.red),
            "halfway through 200ms the colour should be halfway, got {midway:?}"
        );

        host.input(InputEvent::AdvanceTime(150))
            .expect("the clock should advance");
        assert_eq!(background(&host), Color::opaque(255, 255, 255));
        assert!(
            !host.browser().has_active_animations(),
            "a finished transition stops asking for frames"
        );
    }

    fn find_button(layout_box: &crate::layout::LayoutBox) -> Option<&crate::layout::LayoutBox> {
        if layout_box.tag == "button" {
            return Some(layout_box);
        }
        layout_box
            .children
            .iter()
            .find_map(|child| find_button(child))
    }

    #[test]
    fn device_scale_only_changes_the_frame_surface() {
        let mut host = EngineHost::with_scale(
            Browser::new(bundle("<main><p id='status'>ready</p></main>")),
            Size {
                width: 160.0,
                height: 100.0,
            },
            2.0,
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let frame = host
            .render()
            .expect("frame should render")
            .expect("first frame should be dirty");
        assert_eq!(frame.scale, 2.0);
        assert_eq!(
            (frame.viewport, frame.canvas.width(), frame.canvas.height()),
            (
                Size {
                    width: 160.0,
                    height: 100.0
                },
                320,
                200
            )
        );

        assert!(
            host.input(InputEvent::ScaleChanged(1.0))
                .expect("scale change should be accepted")
                .frame_requested
        );
        let frame = host
            .render()
            .expect("frame should render")
            .expect("scale change should invalidate the frame");
        assert_eq!(
            (frame.scale, frame.canvas.width(), frame.canvas.height()),
            (1.0, 160, 100)
        );
    }

    #[test]
    fn pages_read_the_host_viewport_and_device_pixel_ratio() {
        let mut host = EngineHost::with_scale(
            Browser::new(bundle(
                r#"<p id="status">idle</p><script>
                    document.getElementById("status").textContent =
                        window.innerWidth + "x" + window.innerHeight + "@" + window.devicePixelRatio;
                </script>"#,
            )),
            Size {
                width: 640.0,
                height: 480.0,
            },
            1.5,
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("640x480@1.5")
        );
    }

    #[test]
    fn rendered_frames_carry_the_document_title() {
        let mut host = EngineHost::new(
            Browser::new(bundle(
                "<html><head><title>Ceri Console</title></head><body><p>ready</p></body></html>",
            )),
            Size {
                width: 120.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let frame = host
            .render()
            .expect("frame should render")
            .expect("first frame should be dirty");
        assert_eq!(frame.title.as_deref(), Some("Ceri Console"));
        assert_eq!(host.title().as_deref(), Some("Ceri Console"));
    }

    #[test]
    fn host_routes_pointer_input_to_relative_visual_coordinates() {
        let browser = Browser::new(bundle(
            r#"<button id="go" style="position: relative; left: 30px; top: 10px; display: block; width: 80px; height: 24px; margin: 0">run</button><p id="status">idle</p><script>
                document.getElementById("go").addEventListener("click", () => {
                    document.getElementById("status").textContent = "clicked";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 160.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(
            host.input(InputEvent::Click { x: 35.0, y: 15.0 })
                .expect("visual click should dispatch")
                .handled
        );
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("clicked")
        );
    }

    #[test]
    fn host_routes_clicks_through_atomic_stacking_contexts() {
        let browser = Browser::new(bundle(
            r#"<style>
                #low { position: relative; z-index: 1; width: 30px; height: 30px; margin: 0; }
                #low-child { position: absolute; left: 0; top: 0; width: 30px; height: 30px; margin: 0; z-index: 100; }
                #high { position: relative; z-index: 2; top: -30px; width: 30px; height: 30px; margin: 0; }
            </style>
            <div id="low"><div id="low-child">low</div></div>
            <button id="high">high</button>
            <p id="status">idle</p>
            <script>
                document.getElementById("low-child").addEventListener("click", () => {
                    document.getElementById("status").textContent = "low";
                });
                document.getElementById("high").addEventListener("click", () => {
                    document.getElementById("status").textContent = "high";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 80.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("stacking page should load");
        let click = host
            .input(InputEvent::Click { x: 10.0, y: 10.0 })
            .expect("stacking click should be accepted");
        assert!(click.handled);
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("high")
        );
    }

    #[test]
    fn repaint_retargets_a_stationary_pointer_without_a_move() {
        let browser = Browser::new(bundle(
            r#"
            <style>
                body { margin: 0 }
                #a, #b { position: absolute; top: 10px; left: 10px; width: 70px; height: 70px }
                #a { background: red }
                #b { background: blue; pointer-events: none; cursor: pointer }
            </style>
            <div id="a"></div><div id="b"></div>
            <script>
                const a=document.getElementById('a'),b=document.getElementById('b');
                const seen=[];
                for (const el of [a,b]) for (const event of ['pointermove','mousemove','pointerover','pointerout','pointerenter','pointerleave','mouseover','mouseout','mouseenter','mouseleave']) {
                    el.addEventListener(event,e=>seen.push(event+':'+el.id+':'+(e.relatedTarget?.id||'')+':'+e.clientX));
                }
                a.onclick=()=>b.style.pointerEvents='auto';
                b.onpointerenter=()=>document.title='over';
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.,
                height: 180.,
            },
        );
        host.navigate("https://app.ceri.invalid/").unwrap();
        host.render().unwrap();
        let pointer = (23., 34.);
        host.input(InputEvent::PointerMove {
            x: pointer.0,
            y: pointer.1,
        })
        .unwrap();
        host.render().unwrap();
        host.evaluate("seen.length=0").unwrap();
        host.input(InputEvent::Click {
            x: pointer.0,
            y: pointer.1,
        })
        .unwrap();
        let frame = host.render().unwrap().unwrap();
        assert_eq!(
            host.evaluate("seen.splice(0).join(',')").unwrap(),
            "pointerout:a:b:23,pointerleave:a:b:23,pointerover:b:a:23,pointerenter:b:a:23,mouseout:a:b:23,mouseleave:a:b:23,mouseover:b:a:23,mouseenter:b:a:23"
        );
        assert_eq!(frame.title.as_deref(), Some("over"));
        host.evaluate("b.style.display='none'").unwrap();
        host.render().unwrap();
        assert_eq!(
            host.evaluate("seen.splice(0).join(',')").unwrap(),
            "pointerout:b:a:23,pointerleave:b:a:23,pointerover:a:b:23,pointerenter:a:b:23,mouseout:b:a:23,mouseleave:b:a:23,mouseover:a:b:23,mouseenter:a:b:23"
        );
        host.evaluate("a.textContent='same box'").unwrap();
        host.render().unwrap();
        assert_eq!(host.evaluate("seen.length").unwrap(), "0");
    }

    #[test]
    fn host_pointer_and_key_input_reach_page_listeners_with_details() {
        let browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } button { display: block; width: 100px; height: 40px }</style><button id="go">Go</button><p id="status">idle</p><script>
                const button = document.getElementById("go");
                const seen = [];
                const report = () => document.getElementById("status").textContent = seen.join(",");
                button.addEventListener("mouseenter", () => { seen.push("enter"); report(); });
                button.addEventListener("pointerdown", (event) => { seen.push("down:" + event.button + ":" + event.buttons + ":" + event.clientX); report(); });
                button.addEventListener("mousedown", () => { seen.push("mousedown"); report(); });
                button.addEventListener("pointerup", (event) => { seen.push("up:" + event.buttons); report(); });
                button.addEventListener("click", (event) => { seen.push("click:" + event.clientY); report(); });
                button.addEventListener("keydown", (event) => { seen.push(event.key + ":" + event.code + ":" + event.repeat); report(); });
                button.addEventListener("keyup", (event) => { seen.push("keyup:" + event.code); report(); });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let point = (20.0, 10.0);
        host.input(InputEvent::PointerMove {
            x: point.0,
            y: point.1,
        })
        .expect("move should be accepted");
        press(&mut host, point);
        release(&mut host, point);
        for (pressed, repeat) in [(true, false), (true, true), (false, false)] {
            host.input(InputEvent::Key {
                key: "a".to_string(),
                code: "KeyA".to_string(),
                modifiers: KeyModifiers::default(),
                repeat,
                pressed,
            })
            .expect("key should be accepted");
        }
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("enter,down:0:1:20,mousedown,up:0,click:10,a:KeyA:false,a:KeyA:true,keyup:KeyA")
        );
    }

    #[test]
    fn a_captured_press_keeps_its_moves_release_and_click_on_the_capturing_element() {
        let browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } p { display: block; width: 100px; height: 40px; margin: 0 }</style><p id="handle">drag</p><p id="other">other</p><p id="status"></p><script>
                const seen = [];
                const note = (entry) => { seen.push(entry); document.getElementById("status").textContent = seen.join(","); };
                const handle = document.getElementById("handle");
                document.getElementById("other").addEventListener("pointermove", () => note("other"));
                document.addEventListener("gotpointercapture", (event) => note("got:" + event.target.id + ":" + event.bubbles));
                document.addEventListener("lostpointercapture", (event) => note("lost:" + event.target.id));
                handle.addEventListener("pointerdown", (event) => {
                    let threw = "";
                    try { handle.setPointerCapture(7); } catch (error) { threw = error.name; }
                    handle.setPointerCapture(event.pointerId);
                    note("down:" + threw + ":" + handle.hasPointerCapture(1));
                    handle.onpointermove = (move) => note("move:" + move.clientY);
                    handle.onpointerup = () => note("up");
                });
                handle.addEventListener("mouseup", () => note("mouseup"));
                document.addEventListener("click", (event) => note("click:" + event.target.id));
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        press(&mut host, (10.0, 10.0));
        drag(&mut host, (10.0, 50.0));
        drag(&mut host, (10.0, 400.0));
        release(&mut host, (10.0, 50.0));
        drag(&mut host, (12.0, 50.0));
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some(
                "down:NotFoundError:true,got:handle:true,move:50,move:400,up,lost:handle,mouseup,click:handle,other"
            )
        );
    }

    #[test]
    fn a_press_that_moves_four_pixels_on_a_draggable_element_starts_a_drag() {
        let browser = Browser::new(bundle(
            r#"<style>body { margin: 0 } li, p { display: block; width: 100px; height: 40px; margin: 0 }</style><ul style="margin: 0; padding: 0"><li id="card" draggable="true"><span>one</span></li></ul><p id="plain">two</p><p id="status"></p><script>
                const seen = [];
                document.addEventListener("dragstart", (event) => {
                    seen.push(event.target.id + ":" + (event instanceof DragEvent) + ":" + event.cancelable + ":" + event.clientX);
                    event.preventDefault();
                    document.getElementById("status").textContent = seen.join(",");
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        press(&mut host, (10.0, 10.0));
        drag(&mut host, (13.0, 12.0));
        drag(&mut host, (14.0, 12.0));
        drag(&mut host, (30.0, 12.0));
        release(&mut host, (30.0, 12.0));
        press(&mut host, (10.0, 50.0));
        drag(&mut host, (40.0, 50.0));
        release(&mut host, (40.0, 50.0));
        drag(&mut host, (10.0, 10.0));
        drag(&mut host, (40.0, 10.0));
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("card:true:true:10")
        );
    }

    #[test]
    fn devtools_input_and_screenshots_reach_the_host() {
        let browser = Browser::new(bundle(
            r#"<button id="go" style="display: block; width: 100px; height: 30px; margin: 0">go</button><input id="field" style="display: block; width: 100px; height: 30px; margin: 0; padding: 0; border: 0"><p id="status">idle</p><script>
                const status = document.getElementById("status");
                document.getElementById("go").addEventListener("click", () => { status.textContent = "clicked"; });
                document.getElementById("field").addEventListener("input", (event) => { status.textContent = event.target.value; });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 160.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let mut id = 0;
        let mut call = |host: &mut EngineHost, method: &str, params: Json| {
            id += 1;
            let message = json!({ "id": id, "method": method, "params": params });
            let reply = host
                .automation_call(&message.to_string())
                .unwrap_or_else(|| panic!("the host should answer {method}"));
            assert_eq!(reply.id, id);
            reply
                .answer
                .unwrap_or_else(|error| panic!("{method} failed: {error:?}"))
        };
        let status = |host: &EngineHost| {
            let document = host.browser().document().expect("document should exist");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status should exist");
            document.borrow().element_text_content(status)
        };
        let press = |kind: &str, x: f32, y: f32| json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 });
        call(
            &mut host,
            "Input.dispatchMouseEvent",
            press("mousePressed", 50.0, 15.0),
        );
        call(
            &mut host,
            "Input.dispatchMouseEvent",
            press("mouseReleased", 50.0, 15.0),
        );
        assert_eq!(status(&host).as_deref(), Some("clicked"));

        call(
            &mut host,
            "Input.dispatchMouseEvent",
            press("mousePressed", 50.0, 45.0),
        );
        call(
            &mut host,
            "Input.dispatchMouseEvent",
            press("mouseReleased", 50.0, 45.0),
        );
        for key in ["d", "e"] {
            let down = json!({ "type": "keyDown", "key": key, "code": "", "text": key });
            call(&mut host, "Input.dispatchKeyEvent", down);
            call(
                &mut host,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key }),
            );
        }
        let backspace =
            json!({ "type": "rawKeyDown", "key": "Backspace", "code": "Backspace", "text": "" });
        call(&mut host, "Input.dispatchKeyEvent", backspace);
        call(&mut host, "Input.insertText", json!({ "text": "xy" }));
        assert_eq!(status(&host).as_deref(), Some("dxy"));

        // enter types no carriage return into a single-line field
        let enter = json!({ "type": "keyDown", "key": "Enter", "code": "Enter", "text": "\r" });
        call(&mut host, "Input.dispatchKeyEvent", enter);
        call(
            &mut host,
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "key": "Enter", "code": "Enter" }),
        );
        assert_eq!(status(&host).as_deref(), Some("dxy"));

        let metrics = call(&mut host, "Page.getLayoutMetrics", json!({}));
        // the status paragraph overflows, so the root's bar takes its width from the client
        let client = metrics["cssLayoutViewport"]["clientWidth"]
            .as_f64()
            .expect("a client width");
        assert!(client < 160.0, "{client}");
        assert_eq!(metrics["cssVisualViewport"]["scale"], 1);
        // the status paragraph runs past the viewport's foot
        assert!(metrics["cssContentSize"]["height"].as_f64() > Some(100.0));

        assert_devtools_screenshots(&mut host, &mut call);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_devtools_screenshots(
        host: &mut EngineHost,
        call: &mut dyn FnMut(&mut EngineHost, &str, Json) -> Json,
    ) {
        let shot = |host: &mut EngineHost,
                    call: &mut dyn FnMut(&mut EngineHost, &str, Json) -> Json,
                    params: Json| {
            let answer = call(host, "Page.captureScreenshot", params);
            let data = answer["data"].as_str().expect("a screenshot carries data");
            let (_, bytes) =
                crate::image::decode_data_url(&format!("data:image/png;base64,{data}"))
                    .expect("the data should be base64");
            let image = crate::png::decode_png(&bytes).expect("the data should be a png");
            (image.width, image.height)
        };
        assert_eq!(shot(host, call, json!({})), (160, 100));
        let clip = json!({ "clip": { "x": 0, "y": 0, "width": 80, "height": 40, "scale": 1 } });
        assert_eq!(shot(host, call, clip), (80, 40));
        let zoomed = json!({ "clip": { "x": 10, "y": 10, "width": 20, "height": 10, "scale": 2 } });
        assert_eq!(shot(host, call, zoomed), (40, 20));
        // a jpeg starts with its marker ff d8 ff, and any other format is refused
        let jpeg = call(
            host,
            "Page.captureScreenshot",
            json!({ "format": "jpeg", "quality": 50 }),
        );
        assert!(
            jpeg["data"]
                .as_str()
                .expect("jpeg data")
                .starts_with("/9j/")
        );
        let webp =
            json!({ "id": 98, "method": "Page.captureScreenshot", "params": { "format": "webp" } });
        let reply = host
            .automation_call(&webp.to_string())
            .expect("the host answers screenshots");
        assert!(reply.answer.is_err());
        // a clip on the last half pixel takes the edge pixel, where it used to panic
        let edge =
            json!({ "clip": { "x": 159.5, "y": 99.5, "width": 1, "height": 1, "scale": 1 } });
        assert_eq!(shot(host, call, edge), (1, 1));
        // a runaway scale is refused instead of overflowing the image size
        let message = json!({ "id": 99, "method": "Page.captureScreenshot", "params": { "clip": { "x": 0, "y": 0, "width": 10, "height": 10, "scale": 1e9 } } });
        let reply = host
            .automation_call(&message.to_string())
            .expect("the host answers screenshots");
        assert!(reply.answer.is_err());
        assert!(
            host.automation_call(r#"{"id":9,"method":"Page.navigate","params":{}}"#)
                .is_none()
        );
    }

    #[test]
    fn a_prevented_keydown_types_nothing_and_click_counts_come_from_the_protocol() {
        let browser = Browser::new(bundle(
            r#"<input id="field" style="display: block; width: 100px; height: 30px; margin: 0; padding: 0; border: 0"><p id="status"></p><script>
                const status = document.getElementById("status");
                const field = document.getElementById("field");
                field.addEventListener("keydown", (event) => { if (event.key === "x") event.preventDefault(); });
                field.addEventListener("input", () => { status.textContent = field.value; });
                field.addEventListener("dblclick", () => { status.textContent += "|dbl"; });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 160.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let status = |host: &EngineHost| {
            let document = host.browser().document().expect("document should exist");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status");
            document
                .borrow()
                .element_text_content(status)
                .unwrap_or_default()
        };
        let call = |host: &mut EngineHost, method: &str, params: Json| {
            let message = json!({ "id": 1, "method": method, "params": params });
            let reply = host
                .automation_call(&message.to_string())
                .expect("the host answers input");
            reply
                .answer
                .unwrap_or_else(|error| panic!("{method} failed: {error:?}"));
        };
        let click = |count: u64| {
            [
                json!({ "type": "mousePressed", "x": 50, "y": 15, "button": "left", "clickCount": count }),
                json!({ "type": "mouseReleased", "x": 50, "y": 15, "button": "left", "clickCount": count }),
            ]
        };
        for event in click(1) {
            call(&mut host, "Input.dispatchMouseEvent", event);
        }
        for key in ["a", "x", "b"] {
            call(
                &mut host,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "key": key, "text": key }),
            );
            call(
                &mut host,
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": key }),
            );
        }
        // the window path: a prevented keydown swallows the text that follows it
        host.input(InputEvent::Key {
            key: "x".to_string(),
            code: "KeyX".to_string(),
            modifiers: KeyModifiers::default(),
            repeat: false,
            pressed: true,
        })
        .expect("key");
        host.input(InputEvent::TextInput {
            text: "x".to_string(),
        })
        .expect("text");
        assert_eq!(status(&host), "ab");
        // a second click at the same spot with clickCount 1 is no double click, as in chrome
        for event in click(1).into_iter().chain(click(2)) {
            call(&mut host, "Input.dispatchMouseEvent", event);
        }
        assert_eq!(status(&host), "ab|dbl");
    }

    #[test]
    fn host_routes_text_input_to_the_focused_control() {
        let browser = Browser::new(bundle(
            r#"<input id="name" value="R" style="display: block; width: 180px; height: 32px"><p id="status">idle</p><script>
                const input = document.getElementById("name");
                const status = document.getElementById("status");
                input.addEventListener("input", () => { status.textContent = input.value; });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(host.click_id("name").expect("click should focus the input"));
        assert!(
            host.input(InputEvent::TextInput {
                text: "ust".to_string(),
            })
            .expect("text should be inserted")
            .handled
        );
        assert!(
            host.input(InputEvent::KeyDown {
                key: "Backspace".to_string(),
            })
            .expect("backspace should be handled")
            .handled
        );
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("usR")
        );
    }

    #[test]
    fn host_routes_modifier_key_selection_to_the_focused_control() {
        let browser = Browser::new(bundle(
            r#"<input id="name" value="abcd" style="display: block; width: 180px; height: 32px"><p id="status">idle</p><script>
                const input = document.getElementById("name");
                const status = document.getElementById("status");
                let flags = "";
                input.addEventListener("keydown", (event) => {
                    flags = event.shiftKey + ":" + event.ctrlKey + ":" + event.altKey + ":" + event.metaKey;
                });
                input.addEventListener("select", () => {
                    status.textContent = input.selectionStart + "|" + input.selectionEnd + "|" + input.selectionDirection + "|" + flags;
                });
                input.focus();
                input.setSelectionRange(3, 3);
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let document = host.browser().document().expect("document should exist");
        assert!(
            host.input(InputEvent::KeyDownWithModifiers {
                key: "ArrowLeft".to_string(),
                modifiers: KeyModifiers {
                    shift: true,
                    control: true,
                    alt: false,
                    meta: true,
                },
            })
            .expect("shift arrow should be handled")
            .handled
        );
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("0|3|backward|true:true:false:true")
        );
    }

    #[test]
    fn host_routes_native_composition_updates_and_commits() {
        let browser = Browser::new(bundle(
            r#"<input id="name" value="ab" style="display: block; width: 180px; height: 32px"><p id="status">idle</p><script>
                const input = document.getElementById("name");
                const status = document.getElementById("status");
                let events = "";
                input.addEventListener("compositionstart", () => { events = events + "start|"; });
                input.addEventListener("compositionupdate", () => { events = events + "update:" + input.value + "|"; });
                input.addEventListener("input", () => { events = events + "input:" + input.value + "|"; });
                input.addEventListener("compositionend", () => { status.textContent = events + "end:" + input.value; });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert!(host.click_id("name").expect("click should focus the input"));
        assert!(
            host.input(InputEvent::CompositionUpdate {
                text: "x".to_string(),
                cursor: Some((1, 1)),
            })
            .expect("composition update should be handled")
            .handled
        );
        assert!(
            host.input(InputEvent::CompositionCommit {
                text: "安".to_string(),
            })
            .expect("composition commit should be handled")
            .handled
        );
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("start|update:ab|input:xab|input:安ab|end:安ab")
        );
    }

    #[test]
    fn host_ime_composition_clamps_utf8_utf16_cursors_and_reports_candidate_rect() {
        // utf-8 byte offsets clamp cleanly to valid char boundaries and map to utf-16 units
        let sample = "安😀x";
        assert_eq!(
            Browser::sanitize_ime_cursor_utf8(sample, Some((1, 5))),
            Some((0, 3))
        );
        assert_eq!(
            Browser::sanitize_ime_cursor_utf8(sample, Some((99, 2))),
            Some((0, 8))
        );
        assert_eq!(Browser::sanitize_ime_cursor_utf8(sample, None), None);
        assert_eq!(
            Browser::ime_cursor_utf8_to_utf16(sample, Some((3, 7))),
            Some((1, 3))
        );
        assert_eq!(
            Browser::ime_cursor_utf8_to_utf16(sample, Some((7, 8))),
            Some((3, 4))
        );

        let browser = Browser::new(bundle(
            r#"<div style="padding: 20px 0 0 30px">
                <input id="box" value="hi" style="display: block; width: 160px; height: 28px">
            </div><p id="log"></p><script>
                const box = document.getElementById("box");
                const log = document.getElementById("log");
                const out = [];
                box.addEventListener("compositionstart", () => out.push("start"));
                box.addEventListener("compositionupdate", (e) => out.push("upd:" + e.data));
                box.addEventListener("compositionend", (e) => { out.push("end:" + e.data); log.textContent = out.join("|"); });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 200.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        assert_eq!(host.ime_cursor_area(), None);
        assert!(host.click_id("box").expect("focus input"));
        let area = host
            .ime_cursor_area()
            .expect("focused text input reports ime candidate rect");
        assert!(area[0] >= 25.0 && area[1] >= 15.0 && area[2] >= 140.0 && area[3] >= 20.0);

        // mid-codepoint and inverted byte offsets never panic and still report candidate bounds
        let upd = host
            .input(InputEvent::CompositionUpdate {
                text: "安😀".to_string(),
                cursor: Some((6, 2)),
            })
            .expect("composition update");
        assert!(upd.handled);
        let upd_area = upd.ime_cursor_area.expect("input result carries ime area");
        assert!(upd_area[0] >= 25 && upd_area[1] >= 15 && upd_area[2] >= 140 && upd_area[3] >= 20);

        assert!(
            host.input(InputEvent::CompositionCancel)
                .expect("composition cancel")
                .handled
        );
        assert!(
            host.input(InputEvent::CompositionUpdate {
                text: "東京".to_string(),
                cursor: Some((0, 6)),
            })
            .expect("second composition update")
            .handled
        );
        assert!(
            host.input(InputEvent::CompositionCommit {
                text: "東京".to_string(),
            })
            .expect("commit")
            .handled
        );
        let doc = host.browser().document().expect("doc");
        let log = doc.borrow().find_element_by_id("log").expect("log");
        assert_eq!(
            doc.borrow().element_text_content(log).as_deref(),
            Some("start|upd:安😀|upd:|end:|start|upd:東京|end:東京")
        );
        let _ = host.input(InputEvent::Blur).expect("blur");
        assert_eq!(host.ime_cursor_area(), None);
    }

    #[test]
    fn host_exposes_session_history_traversal() {
        let mut resources = bundle(r#"<a id="go" href="/about.html">about</a>"#);
        resources
            .insert(
                "/about.html",
                "text/html",
                b"<p id='status'>about</p>".to_vec(),
            )
            .expect("about page should be accepted");
        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 320.0,
                height: 180.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("home should load");
        assert!(host.click_id("go").expect("link should activate"));
        assert_eq!(
            host.browser()
                .current_url()
                .expect("URL should exist")
                .path(),
            "/about.html"
        );
        assert!(host.back().expect("history back should run"));
        assert_eq!(
            host.browser()
                .current_url()
                .expect("URL should exist")
                .path(),
            "/"
        );
        assert!(
            host.render()
                .expect("history frame should render")
                .is_some()
        );
    }

    #[test]
    fn worker_keeps_blocking_resource_work_off_the_calling_thread() {
        let caller = std::thread::current().id();
        let provider_thread = Arc::new(Mutex::new(None));
        let marker = provider_thread.clone();
        let mut worker = EngineWorker::spawn(
            Size {
                width: 320.0,
                height: 180.0,
            },
            move || {
                Ok(Browser::with_resource_provider(
                    ResourceBundle::default(),
                    Rc::new(ThreadRecordingProvider { thread: marker }),
                ))
            },
        )
        .expect("engine worker should start");
        let request_id = worker
            .navigate(format!("{APP_ORIGIN}/"))
            .expect("navigation should queue");
        match worker.wait().expect("worker should report navigation") {
            EngineWorkerEvent::Navigated {
                request_id: completed,
                result,
            } => {
                assert_eq!(completed, request_id);
                assert_eq!(
                    result.expect("navigation should load"),
                    NavigationStatus::Loaded
                );
            }
            other => panic!("unexpected worker event: {other:?}"),
        }
        let provider_thread = provider_thread
            .lock()
            .expect("thread marker should not be poisoned")
            .expect("provider should record its thread");
        assert_ne!(provider_thread, caller);
        worker.shutdown();
    }

    #[test]
    fn worker_preserves_command_order_and_returns_frames() {
        let mut worker = EngineWorker::spawn(
            Size {
                width: 320.0,
                height: 180.0,
            },
            move || {
                Ok(Browser::new(bundle(
                    "<button id='go' style='display: block; width: 100px; height: 30px'>go</button>",
                )))
            },
        )
        .expect("engine worker should start");
        let navigate = worker
            .navigate(format!("{APP_ORIGIN}/"))
            .expect("navigation should queue");
        let input = worker
            .input(InputEvent::Click { x: 4.0, y: 4.0 })
            .expect("input should queue");
        let render = worker.render().expect("render should queue");

        let first = worker.wait().expect("navigation event should arrive");
        let second = worker.wait().expect("input event should arrive");
        let third = worker.wait().expect("frame event should arrive");
        assert!(matches!(
            first,
            EngineWorkerEvent::Navigated {
                request_id,
                result: Ok(NavigationStatus::Loaded)
            } if request_id == navigate
        ));
        assert!(matches!(
            second,
            EngineWorkerEvent::Input {
                request_id,
                result: Ok(InputResult { handled: true, .. })
            } if request_id == input
        ));
        assert!(matches!(
            third,
            EngineWorkerEvent::Frame {
                request_id,
                result: Ok(Some(Frame { sequence: 1, .. }))
            } if request_id == render
        ));
        worker.shutdown();
    }

    fn status_text(host: &EngineHost) -> String {
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        document
            .borrow()
            .element_text_content(status)
            .unwrap_or_default()
    }

    #[test]
    fn a_stepping_animation_moves_on_its_steps_and_keeps_counting_iterations() {
        let browser = Browser::new(bundle(
            r#"<style>@keyframes grow { from { width: 10px } to { width: 110px } } #box { height: 10px; animation: grow 100ms steps(2, end) infinite; } .row { transition: color 1s }</style><div id="box"></div><p class="row">a</p><p id="status"></p><script>
                let iterations = 0;
                document.getElementById("box").addEventListener("animationiteration", () => {
                    document.getElementById("status").textContent = String(++iterations);
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let width = |host: &EngineHost| {
            let layout = host.browser().layout(host.viewport()).expect("layout");
            layout.body().children[0].rect.width
        };
        host.input(InputEvent::AdvanceTime(10)).expect("tick");
        let first = width(&host);
        host.input(InputEvent::AdvanceTime(10)).expect("tick");
        assert_eq!(width(&host), first, "a step holds its value");
        host.input(InputEvent::AdvanceTime(50)).expect("tick");
        assert_ne!(width(&host), first, "the next step moves it");
        for _ in 0..20 {
            host.input(InputEvent::AdvanceTime(16)).expect("tick");
        }
        let counted: u32 = status_text(&host).parse().expect("iterations counted");
        assert!(counted >= 3, "{counted}");
    }

    #[test]
    fn a_stepping_animation_asks_for_frames_only_at_its_steps() {
        let browser = Browser::new(bundle(
            r#"<style>@keyframes pulse { 50% { opacity: .3 } } #dot { animation: 1600ms steps(2, end) infinite pulse; }</style><div id="dot">x</div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.input(InputEvent::AdvanceTime(16)).expect("tick");
        host.render().expect("frame");
        let quiet = host.input(InputEvent::AdvanceTime(16)).expect("tick");
        assert!(!quiet.frame_requested, "nothing changes between steps");
        assert!(host.render().expect("frame").is_none());
        let wake = host.next_wake().expect("the next step is due");
        // the two steps fall between each keyframe and the next
        assert_eq!(wake, 368);
        let step = host
            .input(InputEvent::AdvanceTime(wake))
            .expect("tick to the step");
        assert!(step.frame_requested, "the step shows something new");
    }

    #[test]
    fn script_reads_a_stepping_box_as_it_stands_at_each_step() {
        let browser = Browser::new(bundle(
            r#"<style>@keyframes grow { from { width: 10px } to { width: 110px } } #box { height: 10px; animation: grow 100ms steps(2, end) infinite; }</style><div id="box"></div><p id="status"></p><script>
                const widths = new Set();
                setInterval(() => {
                    widths.add(document.getElementById("box").getBoundingClientRect().width);
                    document.getElementById("status").textContent = [...widths].sort((a, b) => a - b).join(",");
                }, 10);
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        for _ in 0..20 {
            host.input(InputEvent::AdvanceTime(10)).expect("tick");
        }
        assert_eq!(status_text(&host), "10,60");
    }

    #[test]
    fn a_transition_starts_when_only_a_custom_property_it_reads_changed() {
        let browser = Browser::new(bundle(
            r#"<style>#wrap { --size: 40px } #wrap.wide { --size: 200px } #box { height: 10px; width: var(--size); transition: width 100ms linear; } #other { transition: color 1s }</style><div id="wrap"><div id="box"></div></div><p id="other">x</p><p id="status"></p><script>
                document.getElementById("box").addEventListener("transitionrun", () => {
                    document.getElementById("status").textContent = "run";
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        for _ in 0..3 {
            host.input(InputEvent::AdvanceTime(16)).expect("tick");
        }
        let document = host.browser().document().expect("document");
        let wrap = document.borrow().find_element_by_id("wrap").expect("wrap");
        assert!(
            document
                .borrow_mut()
                .set_attribute(wrap, "class", "wide".to_string())
        );
        host.input(InputEvent::AdvanceTime(16)).expect("tick");
        assert_eq!(status_text(&host), "run");
    }

    #[test]
    fn a_transition_starts_after_frames_that_only_changed_text() {
        let browser = Browser::new(bundle(
            r#"<style>#box { width: 40px; height: 20px; transition: width 100ms linear; } #box.wide { width: 200px; }</style><div id="box"></div><p id="tick">0</p><p id="status"></p><script>
                const box = document.getElementById("box");
                box.addEventListener("transitionrun", () => { document.getElementById("status").textContent = "run"; });
                let ticks = 0;
                setInterval(() => { document.getElementById("tick").textContent = String(++ticks); }, 10);
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        for _ in 0..5 {
            host.input(InputEvent::AdvanceTime(16)).expect("tick");
        }
        assert_eq!(status_text(&host), "");
        let document = host.browser().document().expect("document");
        let path = document.borrow().find_element_by_id("box").expect("box");
        assert!(
            document
                .borrow_mut()
                .set_attribute(path, "class", "wide".to_string())
        );
        host.input(InputEvent::AdvanceTime(16)).expect("tick");
        assert_eq!(status_text(&host), "run");
    }

    #[test]
    fn transitions_report_run_start_end_and_cancel_in_order() {
        let browser = Browser::new(bundle(
            r#"<style>#box { width: 40px; height: 20px; background: #000000; transition: all 100ms linear; } #box.wide { width: 200px; transform: rotate(10deg); }</style><div id="box"></div><p id="status"></p><script>
                const box = document.getElementById("box");
                const status = document.getElementById("status");
                for (const kind of ["transitionrun", "transitionstart", "transitionend", "transitioncancel"]) {
                    box.addEventListener(kind, (event) => {
                        if (event.propertyName === "width") {
                            status.textContent = status.textContent + kind + ":" + event.elapsedTime + "|";
                        }
                    });
                }
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let set_class = |host: &mut EngineHost, class: &str| {
            let document = host.browser().document().expect("document");
            let path = document.borrow().find_element_by_id("box").expect("box");
            assert!(
                document
                    .borrow_mut()
                    .set_attribute(path, "class", class.to_string())
            );
        };
        set_class(&mut host, "wide");
        host.input(InputEvent::AdvanceTime(10)).expect("tick");
        assert_eq!(status_text(&host), "transitionrun:0|transitionstart:0|");
        // halfway the width and the rotation are both in flight
        host.input(InputEvent::AdvanceTime(50)).expect("tick");
        let layout = host.browser().layout(host.viewport()).expect("layout");
        let width = layout.body().children[0].rect.width;
        assert!(width > 60.0 && width < 180.0, "{width}");
        assert!(layout.body().children[0].transform.is_some());
        host.input(InputEvent::AdvanceTime(100)).expect("tick");
        assert_eq!(
            status_text(&host),
            "transitionrun:0|transitionstart:0|transitionend:0.1|"
        );
        // reversing mid-flight cancels the running transition
        set_class(&mut host, "");
        host.input(InputEvent::AdvanceTime(10)).expect("tick");
        set_class(&mut host, "wide");
        host.input(InputEvent::AdvanceTime(30)).expect("tick");
        assert!(
            status_text(&host).contains("transitioncancel:"),
            "{}",
            status_text(&host)
        );
    }

    #[test]
    fn stepped_animations_sleep_until_their_next_step_and_unused_keyframes_never_wake() {
        let page = |rules: &str| {
            let mut host = EngineHost::new(
                Browser::new(bundle(&format!(
                    "<style>@keyframes blink {{ from {{ background: #ff0000 }} to {{ background: #0000ff }} }} #dot {{ width: 20px; height: 20px }} {rules}</style><div id=\"dot\"></div>"
                ))),
                Size {
                    width: 40.0,
                    height: 40.0,
                },
            );
            host.navigate("https://app.ceri.invalid/")
                .expect("page should load");
            host
        };
        let color = |host: &mut EngineHost| {
            let frame = host
                .render()
                .expect("render")
                .expect("a changed page renders");
            let pixel =
                &frame.canvas.rgba_pixels()[(5 * frame.canvas.width() as usize + 5) * 4..][..3];
            [pixel[0], pixel[1], pixel[2]]
        };
        let mut blinking = page("#dot { animation: blink 1s steps(2, end) infinite }");
        assert_eq!(color(&mut blinking), [255, 0, 0]);
        assert_eq!(blinking.next_wake(), Some(500));
        blinking.input(InputEvent::AdvanceTime(499)).expect("tick");
        assert_eq!(blinking.next_wake(), Some(1));
        blinking.input(InputEvent::AdvanceTime(1)).expect("tick");
        assert_eq!(
            color(&mut blinking),
            [128, 0, 128],
            "the second of two steps is halfway"
        );
        assert_eq!(blinking.next_wake(), Some(500));
        let mut unused = page("");
        color(&mut unused);
        assert_eq!(
            unused.next_wake(),
            None,
            "keyframes no element runs never wake the page"
        );
        assert!(!unused.browser().has_active_animations());
    }

    #[test]
    fn animations_start_when_applied_and_report_iterations_and_end() {
        let browser = Browser::new(bundle(
            r#"<style>@keyframes grow { from { width: 10px } to { width: 110px } } #bar { height: 10px; width: 10px; } #bar.run { animation: grow 100ms linear 2; }</style><div id="bar"></div><p id="status"></p><script>
                const bar = document.getElementById("bar");
                const status = document.getElementById("status");
                for (const kind of ["animationstart", "animationiteration", "animationend"]) {
                    bar.addEventListener(kind, (event) => {
                        status.textContent = status.textContent + kind + ":" + event.animationName + "|";
                    });
                }
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 320.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        host.input(InputEvent::AdvanceTime(1000)).expect("tick");
        let document = host.browser().document().expect("document");
        let path = document.borrow().find_element_by_id("bar").expect("bar");
        assert!(
            document
                .borrow_mut()
                .set_attribute(path, "class", "run".to_string())
        );
        host.input(InputEvent::AdvanceTime(1)).expect("tick");
        assert_eq!(status_text(&host), "animationstart:grow|");
        // the animation runs from when the class arrived, not from page load
        host.input(InputEvent::AdvanceTime(49)).expect("tick");
        let width = host
            .browser()
            .layout(host.viewport())
            .expect("layout")
            .body()
            .children[0]
            .rect
            .width;
        assert!((width - 60.0).abs() < 3.0, "{width}");
        host.input(InputEvent::AdvanceTime(60)).expect("tick");
        host.input(InputEvent::AdvanceTime(100)).expect("tick");
        assert_eq!(
            status_text(&host),
            "animationstart:grow|animationiteration:grow|animationend:grow|"
        );
    }

    struct SharedClipboard {
        text: std::cell::RefCell<String>,
    }

    impl crate::navigation::ClipboardProvider for SharedClipboard {
        fn read_text(&self) -> Result<String, NavigationError> {
            Ok(self.text.borrow().clone())
        }

        fn write_text(&self, text: &str) -> Result<(), NavigationError> {
            *self.text.borrow_mut() = text.to_string();
            Ok(())
        }
    }

    #[test]
    fn a_locked_pointer_sends_motion_presses_and_wheel_to_its_element() {
        let mut browser = Browser::new(bundle(
            "<body style='margin:0'><div id=a style='width:50px;height:50px'></div>\
             <div id=b style='width:50px;height:50px'></div><script>\
             const log = e => console.log(e.type, e.target.id, e.clientX, e.movementX, e.movementY);\
             for (const t of ['mousemove', 'mousedown', 'mouseup', 'click', 'wheel', 'contextmenu'])\
             addEventListener(t, log);\
             a.onmousedown = () => { a.requestPointerLock() }</script>",
        ));
        browser.set_pointer_lock(true);
        let size = Size {
            width: 100.0,
            height: 100.0,
        };
        let mut host = EngineHost::new(browser, size);
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let send = |host: &mut EngineHost, event| {
            let seen = host.browser_mut().console_logs().len();
            host.input(event).expect("the input lands");
            host.input(InputEvent::AdvanceTime(1)).expect("time passes");
            host.browser_mut().console_logs()[seen..].to_vec()
        };
        let motion = InputEvent::PointerMotion {
            delta_x: 7.0,
            delta_y: -3.0,
        };
        assert!(send(&mut host, motion.clone()).is_empty());
        let to = |x| InputEvent::PointerMove { x, y: 60.0 };
        assert_eq!(send(&mut host, to(10.0)), ["mousemove b 10 0 0"]);
        assert_eq!(send(&mut host, to(15.0)), ["mousemove b 15 5 0"]);
        let (x, y, button) = (20.0, 20.0, PointerButton::Primary);
        assert_eq!(
            send(&mut host, InputEvent::PointerDown { x, y, button }),
            ["mousedown a 20 0 0"]
        );
        let frame = host.render().expect("a frame").expect("a new frame");
        assert!(frame.pointer_locked);
        assert!(send(&mut host, to(30.0)).is_empty());
        assert_eq!(send(&mut host, motion.clone()), ["mousemove a 20 7 -3"]);
        let y = 80.0;
        assert_eq!(
            send(&mut host, InputEvent::PointerUp { x, y, button }),
            ["mouseup a 20 0 0"]
        );
        assert_eq!(
            send(&mut host, InputEvent::Click { x, y }),
            ["click a 20 0 0"]
        );
        let button = PointerButton::Secondary;
        send(&mut host, InputEvent::PointerDown { x, y, button });
        assert_eq!(
            send(&mut host, InputEvent::PointerUp { x, y, button }),
            ["mouseup a 20 0 0", "contextmenu a 20 0 0"]
        );
        let wheel = InputEvent::SmoothScroll {
            x,
            y,
            delta_x: 0.0,
            delta_y: 9.0,
        };
        assert_eq!(send(&mut host, wheel), ["wheel a 20 0 0"]);
        send(&mut host, InputEvent::Blur);
        let frame = host.render().expect("a frame").expect("a new frame");
        assert!(!frame.pointer_locked);
        assert!(send(&mut host, motion).is_empty());
    }

    #[test]
    fn queued_pointer_motion_adds_up_while_queued_moves_give_way_to_the_newest() {
        let motion = |delta_x, delta_y| InputEvent::PointerMotion { delta_x, delta_y };
        let mut last = motion(1.0, 2.0);
        assert_eq!(fold_move(&mut last, motion(3.0, -5.0)), None);
        assert_eq!(last, motion(4.0, -3.0));
        let place = |x| InputEvent::PointerMove { x, y: 0.0 };
        assert_eq!(fold_move(&mut last, place(1.0)), Some(place(1.0)));
        let mut last = place(1.0);
        assert_eq!(fold_move(&mut last, place(2.0)), None);
        assert_eq!(last, place(2.0));
    }

    fn prose_host(source: &str, width: f32, height: f32) -> (EngineHost, Rc<SharedClipboard>) {
        let clipboard = Rc::new(SharedClipboard {
            text: std::cell::RefCell::new(String::new()),
        });
        let browser = Browser::new(bundle(source)).with_clipboard_provider(clipboard.clone());
        let mut host = EngineHost::new(browser, Size { width, height });
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        (host, clipboard)
    }

    // the viewport point at the start or end of the run that draws a word
    fn word_point(host: &EngineHost, word: &str, at_end: bool) -> (f32, f32) {
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should resolve");
        let prose = layout
            .prose_runs()
            .into_iter()
            .find(|prose| prose.run.text.trim() == word)
            .unwrap_or_else(|| panic!("a run should draw {word}"));
        let y = prose.run.y + prose.line_height() / 2.0;
        if at_end {
            (prose.run.x + prose.run.width - 0.25, y)
        } else {
            (prose.run.x + 0.25, y)
        }
    }

    #[cfg(feature = "media")]
    #[test]
    fn native_media_controls_drive_playback_without_clicking_the_page() {
        let mut resources = bundle(
            r#"<audio id="player" style="display:block" controls muted src="/tone.wav"></audio>
            <script>
                const player = document.getElementById("player"), log = [];
                document.onmousedown = document.onclick = () => log.push('page');
                for (const name of ['play', 'pause', 'seeked', 'volumechange'])
                    player.addEventListener(name, () => log.push(name));
            </script>"#,
        );
        let mut wave = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x40\x1f\0\0".to_vec();
        wave.resize(8044, 0);
        resources.insert("/tone.wav", "audio/wav", wave).unwrap();
        let mut host = EngineHost::new(
            Browser::new(resources),
            Size {
                width: 360.0,
                height: 200.0,
            },
        );
        host.navigate("https://app.ceri.invalid/").unwrap();
        for _ in 0..1000 {
            host.browser_mut().pump().unwrap();
            host.browser_mut().advance_time(10).unwrap();
            if said(&mut host, "player.readyState >= 2") == "true" {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert_eq!(said(&mut host, "player.duration"), "0.5");
        let before = host.render().unwrap().unwrap();
        press(&mut host, (26.0, 27.0));
        release(&mut host, (26.0, 27.0));
        assert_eq!(
            said(
                &mut host,
                "!player.paused && document.activeElement === player"
            ),
            "true"
        );
        let playing = host.render().unwrap().unwrap();
        assert!(before.canvas.rgba_pixels() != playing.canvas.rgba_pixels());
        keys(&mut host, "Space");
        assert_eq!(said(&mut host, "player.paused"), "true");
        press(&mut host, (65.0, 27.0));
        drag(&mut host, (110.0, 75.0));
        release(&mut host, (110.0, 75.0));
        assert_eq!(said(&mut host, "player.currentTime"), "0.25");
        press(&mut host, (280.0, 27.0));
        drag(&mut host, (250.0, 27.0));
        release(&mut host, (250.0, 27.0));
        assert_eq!(
            said(&mut host, "!player.muted && player.volume === 0.5"),
            "true"
        );
        press(&mut host, (192.0, 27.0));
        release(&mut host, (192.0, 27.0));
        assert_eq!(said(&mut host, "player.muted"), "true");
        keys(&mut host, "m ArrowUp");
        host.browser_mut().advance_time(10).unwrap();
        assert_eq!(
            said(&mut host, "!player.muted && player.volume === 0.6"),
            "true"
        );
        assert_eq!(
            said(
                &mut host,
                "log.includes('play') && log.includes('pause') && log.includes('volumechange') && !log.includes('page')"
            ),
            "true"
        );
    }

    fn press(host: &mut EngineHost, (x, y): (f32, f32)) {
        host.input(InputEvent::PointerDown {
            x,
            y,
            button: PointerButton::Primary,
        })
        .expect("pointer down should be accepted");
    }

    fn drag(host: &mut EngineHost, (x, y): (f32, f32)) {
        host.input(InputEvent::PointerMove { x, y })
            .expect("pointer move should be accepted");
    }

    fn release(host: &mut EngineHost, (x, y): (f32, f32)) {
        host.input(InputEvent::PointerUp {
            x,
            y,
            button: PointerButton::Primary,
        })
        .expect("pointer up should be accepted");
        host.input(InputEvent::Click { x, y })
            .expect("click should be accepted");
    }

    fn chord(host: &mut EngineHost, key: &str, modifiers: KeyModifiers) {
        host.input(InputEvent::KeyDownWithModifiers {
            key: key.to_string(),
            modifiers,
        })
        .expect("key should be accepted");
    }

    // runs steps on an editing host `h` and gives the input events with their target ranges,
    // and what `D()` says of its contents and selection
    fn edited(html: &str, steps: &[&str]) -> String {
        const PAGE: &str = r#"<style>body{margin:0;font:16px/20px monospace}#h{outline:none;width:300px;min-height:40px}p{margin:0}</style><script>const out=[];const log=x=>out.push(x);const N=n=>n===h?'h':n.nodeType===3?'"'+n.data+'"':n.nodeName.toLowerCase();const S=()=>{const s=getSelection();return s.rangeCount?N(s.anchorNode)+':'+s.anchorOffset+(s.isCollapsed?'':'-'+N(s.focusNode)+':'+s.focusOffset):'none'};const R=e=>e.getTargetRanges().map(r=>N(r.startContainer)+':'+r.startOffset+'-'+N(r.endContainer)+':'+r.endOffset);for(const t of ['beforeinput','input'])document.addEventListener(t,e=>log(t[0]+'.'+e.inputType+'.'+e.data+(t[0]=='b'?R(e):'')));const A=(sel,o)=>{h.focus();const n=typeof sel=='string'?document.querySelector(sel):sel;try{getSelection().collapse(n,o)}catch(e){log('!'+e.name)}};const D=()=>log(h.innerHTML+' @'+S())</script>"#;
        let (mut host, _clipboard) = prose_host(&format!("{PAGE}{html}"), 800.0, 600.0);
        for step in steps {
            let (verb, rest) = step.split_once(' ').unwrap_or((step, ""));
            match verb {
                "js" => {
                    host.browser_mut()
                        .evaluate_script(rest)
                        .expect("a step should run");
                }
                "press" | "down" | "move" | "up" => {
                    let (x, y) = rest.split_once(',').expect("a pointer has a place");
                    let at = (x.parse().unwrap(), y.parse().unwrap());
                    if verb == "move" {
                        drag(&mut host, at);
                    }
                    if matches!(verb, "press" | "down") {
                        press(&mut host, at);
                    }
                    if matches!(verb, "press" | "up") {
                        release(&mut host, at);
                    }
                }
                "key" => {
                    let (held, key) = rest.rsplit_once('+').unwrap_or(("", rest));
                    let key = if key == "Space" { " " } else { key };
                    let modifiers = KeyModifiers {
                        control: held.contains("ctrl"),
                        shift: held.contains("shift"),
                        meta: held.contains("cmd"),
                        ..KeyModifiers::default()
                    };
                    chord(
                        &mut host,
                        key,
                        crate::script::native_control(modifiers, key),
                    );
                    if key == " " {
                        host.input(InputEvent::TextInput { text: key.into() })
                            .expect("text should be accepted");
                    }
                }
                "type" => {
                    for typed in rest.chars().map(String::from) {
                        chord(&mut host, &typed, KeyModifiers::default());
                        host.input(InputEvent::TextInput { text: typed })
                            .expect("text should be accepted");
                    }
                }
                "away" => {
                    host.input(InputEvent::Blur).expect("blur");
                }
                "back" => {
                    host.input(InputEvent::Focus).expect("focus");
                }
                "focus" => {
                    host.browser_mut()
                        .evaluate_script(&format!("document.getElementById('{rest}').focus()"))
                        .expect("the element should take focus");
                }
                other => panic!("unknown step {other}"),
            }
        }
        let browser = host.browser_mut();
        browser
            .evaluate_script("console.log('said' + JSON.stringify(out.join(' ')))")
            .expect("the page should answer");
        let said = browser
            .console_logs()
            .iter()
            .rev()
            .find_map(|line| line.strip_prefix("said"))
            .expect("the page logs what happened");
        serde_json::from_str(said).expect("the log is quoted")
    }

    #[test]
    fn selection_modify_moves_by_each_granularity() {
        const HELPERS: &str = r#"<script>const one=h.firstChild.firstChild;const M=(from,...a)=>{const s=getSelection();if(from!==null)s.collapse(one,from);log(s.modify(...a)??S().replaceAll('"'+one.data+'"','1'))}</script>"#;
        const TEXT: &str = "<p>One two. Three four five six. Last.</p><p>next <b>bold</b> text</p>";
        for editable in ["", " contenteditable"] {
            for (step, expected) in [
                (r#"M(12,"move","forward","character")"#, "1:13"),
                (r#"M(12,"MOVE","Left","Character")"#, "1:11"),
                (r#"M(12,"extend","right","word")"#, "1:12-1:15"),
                (r#"M(12,"move","backward","word")"#, "1:9"),
                (r#"M(12,"move","forward","sentence")"#, "1:30"),
                (
                    r#"M(12,"extend","backward","sentenceboundary")"#,
                    "1:12-1:9",
                ),
                (r#"M(9,"move","backward","sentence")"#, "1:0"),
                (r#"M(12,"move","forward","paragraphboundary")"#, "1:35"),
                (r#"M(12,"move","backward","paragraphboundary")"#, "1:0"),
                (
                    r#"M(12,"extend","forward","documentboundary")"#,
                    r#"1:12-" text":5"#,
                ),
                (r#"M(12,"move","backward","lineboundary")"#, "1:0"),
                (r#"M(2,"move","forward","paragraph")"#, r#""next ":2"#),
                (
                    r#"M(12,"extend","forward","word"); js M(null,"move","backward","character")"#,
                    "1:12-1:15 1:12",
                ),
                (
                    r#"getSelection().collapse(h.lastChild.firstChild,5); js M(null,"move","forward","word")"#,
                    r#"" text":1"#,
                ),
                (r#"M(12,"move","forward","page")"#, "1:12"),
                (r#"M(12,"move","up","line")"#, "1:12"),
                (r#"M(12)"#, "1:12"),
                (
                    r#"getSelection().removeAllRanges(); js M(null,"move","forward","word")"#,
                    "none",
                ),
            ] {
                let html = format!("<div id=h{editable}>{TEXT}</div>{HELPERS}");
                let script = format!("js {step}");
                let steps: Vec<&str> = script.split("; ").collect();
                assert_eq!(edited(&html, &steps), expected, "{editable} {step}");
            }
        }
        let lines = format!("<div id=h>{TEXT}</div>{HELPERS}");
        let kept = edited(
            &lines,
            &[
                r#"js M(35,"move","backward","line")"#,
                r#"js M(null,"move","forward","line")"#,
                r#"js M(null,"move","forward","lineboundary")"#,
            ],
        );
        let places: Vec<u32> = kept
            .split(' ')
            .map(|place| place.trim_start_matches("1:").parse().unwrap())
            .collect();
        assert!(
            places[0] < places[1] && places[1] <= 35 && places[2] == 35,
            "{kept}"
        );
        let rtl = format!("<div id=h dir=rtl>{TEXT}</div>{HELPERS}");
        assert_eq!(
            edited(&rtl, &[r#"js M(12,"move","left","character")"#]),
            "1:13"
        );
        let picture = "<div id=h><p>Ab. <img> Cd. Ef</p></div>";
        assert_eq!(
            edited(
                picture,
                &[
                    r#"js getSelection().collapse(h.firstChild,2)"#,
                    r#"js getSelection().modify("move","forward","sentence")"#,
                    r#"js log(S())"#,
                ]
            ),
            r#"" Cd. Ef":5"#
        );
    }

    #[test]
    fn a_selection_in_a_shadow_tree_shows_its_host_unless_the_root_is_listed() {
        let said = edited(
            "<div id=h>ab<span id=s></span>ef</div>",
            &[
                r#"js r=s.attachShadow({mode:'open'})"#,
                r#"js r.innerHTML='cdef'"#,
                r#"js C=(...a)=>log(getSelection().getComposedRanges(...a).map(c=>[N(c.startContainer),c.startOffset,N(c.endContainer),c.endOffset,c instanceof StaticRange]).join())"#,
                r#"js C()"#,
                r#"js getSelection().setBaseAndExtent(r.firstChild,3,r.firstChild,1)"#,
                r#"js C()"#,
                r#"js C({shadowRoots:[r]})"#,
                r#"js try{C({shadowRoots:[h]})}catch(e){log(e.name)}"#,
                r#"js const g=getSelection();log([N(g.baseNode),g.baseOffset,N(g.extentNode),g.extentOffset].join())"#,
            ],
        );
        assert_eq!(
            said,
            r#" h,1,h,2,true "cdef",1,"cdef",3,true TypeError "cdef",3,"cdef",1"#
        );
    }

    #[test]
    fn a_host_that_delegates_focus_hands_it_to_its_shadow_tree() {
        let page = |init: &str| {
            format!(
                "<style>div{{width:60px;height:40px}}</style><div id=h></div><input id=y><script>\
                 const r=h.attachShadow({{mode:'open',{init}}});\
                 r.innerHTML='<p id=t style=margin:0;height:20px>t</p><input id=k><input id=z>';\
                 const st=()=>log((document.activeElement.id||'-')+'/'+\
                 (r.activeElement?r.activeElement.id:'-')+' '+\
                 [':focus',':focus-within',':focus-visible'].map(s=>+h.matches(s)).join(''));\
                 </script>"
            )
        };
        let delegating = page("delegatesFocus:true");
        assert_eq!(
            edited(
                &delegating,
                &["js h.focus()", "js st()", "js h.blur()", "js st()"]
            ),
            "h/k 110 -/- 000"
        );
        assert_eq!(
            edited(
                &delegating,
                &[
                    "js h.tabIndex=0",
                    "key Tab",
                    "js st()",
                    "key Tab",
                    "js st()",
                    "key Tab",
                    "js st()"
                ]
            ),
            "h/k 110 h/z 110 y/- 000"
        );
        assert_eq!(edited(&delegating, &["press 15,15", "js st()"]), "h/k 110");
        assert_eq!(
            edited(&delegating, &["js h.tabIndex=-1", "key Tab", "js st()"]),
            "y/- 000"
        );
        assert_eq!(
            edited(
                &page(""),
                &["js h.focus()", "js st()", "press 15,15", "js st()"]
            ),
            "-/- 000 -/- 000"
        );
    }

    #[test]
    fn focus_and_keys_move_between_the_page_and_the_document_of_an_iframe() {
        const FRAMED: &str = r#"<style>body{margin:0}input,button,iframe{position:absolute}iframe{border:0}</style><input id=o style="left:0;top:0;width:80px;height:20px"><iframe id=f style="left:100px;top:50px;width:200px;height:200px"></iframe><script>
            const name = t => t.id || t.nodeName || (t === window ? 'page' : 'frame');
            const W = f.contentWindow, D = f.contentDocument;
            D.write("<body style='margin:0;height:600px'><style>input,button{position:absolute;left:10px;width:100px;height:20px}</style><input id=i style='top:10px'><button id=b style='top:50px'>go</button>");
            D.close();
            for (const w of [window, W]) for (const type of ['focus', 'blur', 'keydown'])
                w.addEventListener(type, e => log(type + ' ' + name(e.target) + (e.relatedTarget ? '<' + name(e.relatedTarget) : '')), true);
            const st = () => log([document.activeElement, D.activeElement].map(name) + ' ' + D.hasFocus() + ' ' + (D.querySelector(':focus') || {}).id + ' ' + document.querySelector(':focus')?.id + ';');
        </script>"#;
        for (steps, expected) in [
            (
                &[
                    "press 120,70",
                    "type a",
                    "js st(); log(D.getElementById('i').value)",
                ][..],
                "blur page focus frame focus i keydown i f,i true i undefined; a",
            ),
            (
                &[
                    "js o.focus()",
                    "key Tab",
                    "key Tab",
                    "js st()",
                    "key Tab",
                    "js st()",
                ],
                "focus o keydown o blur o blur page focus frame focus i keydown i blur i<b focus b<i \
                 f,b true b undefined; keydown b blur b blur frame focus page focus o \
                 o,BODY false undefined o;",
            ),
            (
                &[
                    "js o.focus()",
                    "js f.focus()",
                    "js st()",
                    "js f.blur()",
                    "js st()",
                ],
                "focus o blur o<f blur page focus frame focus f<o f,BODY true undefined undefined; \
                 blur frame focus page blur f BODY,BODY false undefined undefined;",
            ),
            (
                &[
                    "js D.getElementById('i').focus()",
                    "js f.remove()",
                    "js log(name(document.activeElement))",
                ],
                "blur page focus frame focus i BODY",
            ),
            (
                &[
                    "js D.getElementById('i').focus()",
                    "js D.body.innerHTML = ''",
                    "js st()",
                ],
                "blur page focus frame focus i blur i f,BODY true undefined undefined;",
            ),
            (
                &[
                    "press 250,200",
                    "key End",
                    "js log(W.scrollY + ' ' + scrollY)",
                ],
                "blur page focus frame keydown BODY 400 0",
            ),
        ] {
            assert_eq!(edited(FRAMED, steps), expected, "{steps:?}");
        }
    }

    #[test]
    fn a_frame_selects_drags_and_edits_in_its_own_document() {
        const FRAMED: &str = r#"<style>body{margin:0;font:16px/20px monospace}iframe,input{position:absolute}iframe{border:0;left:100px;top:50px;width:200px;height:200px}</style><input id=o style="left:0;top:300px"><p id=q>page words</p><iframe id=f></iframe><script>
            const W = f.contentWindow, D = f.contentDocument, el = id => D.getElementById(id);
            D.write("<body style='margin:0;height:600px;font:16px/20px monospace'><style>p{margin:0}input,#z{position:absolute;left:10px;margin:0;width:100px;height:20px;box-sizing:border-box}</style><p id=t>hello wide world</p><input id=r type=range style='top:40px'><input id=i value='abc defgh' style='top:70px'><div id=z style='top:100px;height:40px;resize:both;overflow:auto'></div><p style='margin-top:140px'>last <b>line</b></p>");
            D.close();
            for (const [name, d] of [['P', document], ['F', D]]) for (const type of ['selectstart', 'selectionchange', 'input', 'change'])
                d.addEventListener(type, e => log(name + '.' + type));
            const st = () => log('[' + W.getSelection() + '|' + getSelection() + ']');
        </script>"#;
        const START: &str = "F.selectstart F.selectionchange";
        for (steps, expected) in [
            (
                &["press 150,60", "press 150,60", "js st()"][..],
                format!("{START} {START} [hello|]"),
            ),
            (
                &["press 150,60", "press 150,60", "press 150,60", "js st()"],
                format!("{START} {START} {START} [hello wide world|]"),
            ),
            (
                &["down 101,60", "move 320,60", "up 320,60", "js st()"],
                format!("{START} F.selectionchange [hello wide|]"),
            ),
            (
                &[
                    "press 150,60",
                    "key ctrl+a",
                    "key ctrl+c",
                    "js o.focus(); out.length = 0",
                    "key ctrl+v",
                    "js out.length = 0; log(o.value)",
                ],
                "hello wide world last line".to_string(),
            ),
            (
                &[
                    "down 120,100",
                    "js log(el('r').value)",
                    "move 190,300",
                    "js log(el('r').value)",
                    "up 190,300",
                    "js st()",
                ],
                "F.input 2 F.input 86 F.change [|]".to_string(),
            ),
            (
                &[
                    "down 293,70",
                    "move 293,100",
                    "js log(W.scrollY > 20 && scrollY == 0)",
                    "up 293,100",
                    "js st()",
                ],
                "true [|]".to_string(),
            ),
            (
                &[
                    "down 206,186",
                    "move 226,196",
                    "js log(el('z').offsetWidth + 'x' + el('z').offsetHeight)",
                    "up 226,196",
                    "js st()",
                ],
                "120x50 [|]".to_string(),
            ),
            (
                &[
                    "press 130,130",
                    "press 130,130",
                    "js log(el('i').value.slice(el('i').selectionStart, el('i').selectionEnd))",
                ],
                "F.selectionchange F.selectionchange abc".to_string(),
            ),
            (
                &[
                    "js W.getSelection().selectAllChildren(el('t'))",
                    "js log(D.getSelection() === W.getSelection())",
                    "js W.getSelection().collapse(el('t').firstChild, 2)",
                    "js W.getSelection().modify('extend', 'forward', 'character')",
                    "js getSelection().selectAllChildren(q)",
                    "js st()",
                ],
                "F.selectionchange true F.selectionchange F.selectionchange P.selectionchange [l|page words]"
                    .to_string(),
            ),
            (
                &[
                    "js getSelection().collapse(el('t'), 0)",
                    "js W.getSelection().collapse(q, 0)",
                    "js log(getSelection().rangeCount + W.getSelection().rangeCount)",
                ],
                "0".to_string(),
            ),
            (
                &[
                    "js el('t').contentEditable = true",
                    "js el('t').focus(); W.getSelection().selectAllChildren(el('t')); out.length = 0",
                    "js log(D.execCommand('bold')); log(document.execCommand('italic'))",
                    "js log(el('t').innerHTML)",
                ],
                "F.selectionchange F.input true false F.selectionchange <b>hello wide world</b>".to_string(),
            ),
        ] {
            assert_eq!(edited(FRAMED, steps), expected, "{steps:?}");
        }
    }

    #[test]
    fn design_mode_edits_the_whole_document() {
        const STATE: &str = "js log([document.designMode,a.isContentEditable,document.activeElement.nodeName,a.textContent].join())";
        for (html, steps, expected) in [
            (
                "<p id=a>one two</p>",
                vec![
                    STATE,
                    "js document.designMode='ON'",
                    "js document.designMode='what'",
                    "press 300,500",
                    "type X",
                    STATE,
                    "js addEventListener('focusout',e=>log(e.target.nodeName))",
                    "js document.designMode='off'",
                    "type Y",
                    STATE,
                ],
                "off,false,BODY,one two i.insertText.X on,true,BODY,one twoX BODY off,false,BODY,one twoX",
            ),
            (
                "<div><a id=a href='#z'>linklink</a></div><input id=i value=v>",
                vec![
                    "js document.designMode='on'",
                    "press 20,10",
                    "js log(location.hash+document.activeElement.nodeName)",
                    "js document.designMode='off'",
                    "press 20,10",
                    "js log(location.hash+document.activeElement.nodeName)",
                ],
                "BODY #zA",
            ),
            (
                "<div contenteditable><a id=a href='#z'>linklink</a></div>",
                vec![
                    "press 20,10",
                    "js log(location.hash+document.activeElement.nodeName)",
                ],
                "DIV",
            ),
        ] {
            assert_eq!(edited(html, &steps), expected, "{html}");
        }
    }

    #[test]
    fn empty_space_below_the_content_belongs_to_the_root_element() {
        const LISTEN: &str = "js for(const t of ['pointerdown','mouseup','click'])document.addEventListener(t,e=>log(t+':'+e.target.nodeName))";
        for (html, steps, expected) in [
            (
                "<p>one</p>",
                vec![LISTEN, "press 300,500"],
                "pointerdown:HTML mouseup:HTML click:HTML",
            ),
            (
                "<style>#d::backdrop{display:none}</style><dialog id=d>hi</dialog>",
                vec!["js d.showModal()", LISTEN, "press 30,550"],
                "pointerdown:HTML mouseup:HTML click:HTML",
            ),
        ] {
            assert_eq!(edited(html, &steps), expected, "{html}");
        }
    }

    #[test]
    fn a_page_is_heard_until_it_was_silent_for_a_while() {
        let mut nav = Heard::default();
        let start = Instant::now();
        let at = |milliseconds| start + Duration::from_millis(milliseconds);
        assert_eq!(nav.changes(false, at(0)), None);
        assert_eq!(nav.changes(true, at(10)), Some(true));
        assert_eq!(nav.changes(false, at(1_000)), None);
        assert_eq!(nav.wait(at(1_010)), Some(Duration::from_millis(1_000)));
        assert_eq!(nav.changes(true, at(1_500)), None);
        assert_eq!(nav.changes(false, at(3_400)), None);
        assert_eq!(nav.changes(false, at(3_500)), Some(false));
        assert_eq!(nav.wait(at(3_500)), None);
    }

    #[test]
    fn focus_shows_again_as_it_did_once_the_window_is_back() {
        let show =
            "js log(document.querySelector(':focus')?.id + ' ' + a.matches(':focus-visible'))";
        for (first, expected) in [
            ("key Tab", "a true undefined false a true"),
            ("press 10,10", "a false undefined false a false"),
        ] {
            let page = "<style>button{display:block;height:30px}</style><button id=a>go</button>";
            let steps = [first, show, "away", show, "back", show];
            assert_eq!(edited(page, &steps), expected, "{first}");
        }
    }

    #[test]
    fn a_window_takes_the_focus_from_its_page_and_gives_it_back() {
        let page = r#"<input id=a><input id=b><script>
            const said = () => log([document.hasFocus(), document.activeElement.id,
                document.querySelector(":focus")?.id].join());
            for (const type of ["focus", "blur", "focusin", "focusout", "change"])
                addEventListener(type, (e) => log(type + ":" + (e.target.id ?? "window")), true);
        </script>"#;
        assert_eq!(
            edited(
                page,
                &[
                    "js a.focus()",
                    "type q",
                    "js out.length = 0",
                    "away",
                    "js said()",
                    "js b.focus()",
                    "js said()",
                    "back",
                    "js said()",
                ]
            ),
            "change:a blur:a focusout:a blur:window false,a, false,b, \
             focus:window focus:b focusin:b true,b,b"
        );
        assert_eq!(
            edited(
                page,
                &["js a.focus()", "away", "js out.length = 0", "type q"]
            ),
            "focus:window focus:a focusin:a b.insertText.q i.insertText.q"
        );
    }

    #[test]
    fn an_editing_host_changes_its_lines_and_looks_as_commands_ask() {
        const HELPERS: &str = r#"<script>const exec=(...a)=>document.execCommand(...a);const state=c=>document.queryCommandState(c);const value=c=>document.queryCommandValue(c);const X=(...a)=>{log(exec(...a));D()};const Q=()=>log(['bold','underline'].map(n=>+state(n)+'/'+(+document.queryCommandIndeterm(n))+'/'+value(n)).join('|'));const E=(...a)=>{h.focus();getSelection().setBaseAndExtent(...a)};const t=s=>[...document.querySelectorAll('#h *')].flatMap(e=>[...e.childNodes]).concat([...h.childNodes]).find(n=>n.data==s)</script>"#;
        for (html, steps, expected) in [
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("insertUnorderedList"); js log(state("insertUnorderedList")+"|"+value("insertUnorderedList")); js X("insertUnorderedList"); js log(state("insertUnorderedList")+"|"+value("insertUnorderedList"))"#,
                r#"i.insertUnorderedList.null true <p><ul><li>ab</li><li>cd</li><li>ef</li></ul></p> @"ab":1-"ef":1 true|true i.insertUnorderedList.null true <p>ab<br>cd<br>ef</p> @"ab":1-"ef":1 false|false"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("indent"); js log(state("indent")+"|"+value("indent")); js X("indent"); js log(state("indent")+"|"+value("indent"))"#,
                r#"i.formatIndent.null true <blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>ab</p><p>cd</p><p>ef</p></blockquote> @"ab":1-"ef":1 false| i.formatIndent.null true <blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>ab</p><p>cd</p><p>ef</p></blockquote></blockquote> @"ab":1-"ef":1 false|"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("outdent"); js log(state("outdent")+"|"+value("outdent")); js X("outdent"); js log(state("outdent")+"|"+value("outdent"))"#,
                r#"i.formatOutdent.null true <p>ab</p><p>cd</p><p>ef</p> @"ab":1-"ef":1 false| i.formatOutdent.null true <p>ab</p><p>cd</p><p>ef</p> @"ab":1-"ef":1 false|"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("justifyCenter"); js log(state("justifyCenter")+"|"+value("justifyCenter")); js X("justifyCenter"); js log(state("justifyCenter")+"|"+value("justifyCenter"))"#,
                r#"i.formatJustifyCenter.null true <p style="text-align: center;">ab</p><p style="text-align: center;">cd</p><p style="text-align: center;">ef</p> @"ab":1-"ef":1 true|center i.formatJustifyCenter.null true <p style="text-align: center;">ab</p><p style="text-align: center;">cd</p><p style="text-align: center;">ef</p> @"ab":1-"ef":1 true|center"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("justifyFull"); js log(state("justifyFull")+"|"+value("justifyFull")); js X("justifyFull"); js log(state("justifyFull")+"|"+value("justifyFull"))"#,
                r#"i.formatJustifyFull.null true <p style="text-align: justify;">ab</p><p style="text-align: justify;">cd</p><p style="text-align: justify;">ef</p> @"ab":1-"ef":1 true|justify i.formatJustifyFull.null true <p style="text-align: justify;">ab</p><p style="text-align: justify;">cd</p><p style="text-align: justify;">ef</p> @"ab":1-"ef":1 true|justify"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js A(h.children[1].firstChild,1); js X("insertUnorderedList"); js A(h.lastChild.firstChild,1); js X("insertUnorderedList"); js X("insertOrderedList")"#,
                r#"i.insertUnorderedList.null true <p>ab</p><p><ul><li>cd</li></ul></p><p>ef</p> @"cd":0 i.insertUnorderedList.null true <p>ab</p><p><ul><li>cd</li><li>ef</li></ul></p> @"ef":0 i.insertOrderedList.null true <p>ab</p><p><ul><li>cd</li></ul><ol><li>ef</li></ol></p> @"ef":0"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js A(document.querySelectorAll("li")[1].firstChild,1); js X("indent"); js X("outdent"); js X("outdent")"#,
                r#"i.formatIndent.null true <ul><li>ab</li><ul><li>cd</li></ul><li>ef</li></ul> @"cd":1 i.formatOutdent.null true <ul><li>ab</li><li>cd</li><li>ef</li></ul> @"cd":1 i.formatOutdent.null true <ul><li>ab</li></ul>cd<br><ul><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "",
                r#"js A(h,0); js X("insertUnorderedList"); type a; js D()"#,
                r#"i.insertUnorderedList.null true <ul><li><br></li></ul> @li:0 b.insertText.ali:0-li:0 i.insertText.a <ul><li>a</li></ul> @"a":1"#,
            ),
            (
                "ab<br>cd",
                r#"js h.focus(); js getSelection().selectAllChildren(h); js X("insertUnorderedList")"#,
                "i.insertUnorderedList.null true <ul><li>ab</li><li>cd</li></ul> @li:0-li:1",
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(h.firstChild.firstChild,1,h.lastChild.firstChild,1); js X("formatBlock",0,"h1"); js log(value("formatBlock")); js X("formatBlock",0,"<h2>"); js X("formatBlock",0,"blockquote"); js X("formatBlock",0,"p"); js log(exec("formatBlock",0,"span")); js X("formatBlock",0,"div")"#,
                r#"i..null true <h1>ab<br>cd<br>ef</h1> @"ab":1-"ef":1 h1 i..null true <h2>ab<br>cd<br>ef</h2> @"ab":1-"ef":1 i..null true <blockquote>ab<br>cd<br>ef</blockquote> @"ab":1-"ef":1 i..null true <p>ab<br>cd<br>ef</p> @"ab":1-"ef":1 false i..null true <div>ab<br>cd<br>ef</div> @"ab":1-"ef":1"#,
            ),
            (
                "<ul><li>ab</li></ul>",
                r#"js A(document.querySelector("li").firstChild,1); js X("formatBlock",0,"h1")"#,
                r#"i..null true <ul><li><h1>ab</h1></li></ul> @"ab":1"#,
            ),
            (
                "<p>abcd</p>",
                r#"js A(h.firstChild.firstChild,2); js X("insertHorizontalRule")"#,
                "i..null true <p>ab</p><hr><p>cd</p> @h:2",
            ),
            (
                "",
                r#"js log(value("defaultParagraphSeparator")); js log(exec("defaultParagraphSeparator",0,"p")); js log(value("defaultParagraphSeparator")); js log(exec("defaultParagraphSeparator",0,"br")); js A(h,0); type a; key Enter; type b; js D()"#,
                r#"div true p true b.insertText.ah:0-h:0 i.insertText.a b.insertParagraph.null"a":1-"a":1 i.insertParagraph.null b.insertText.bp:0-p:0 i.insertText.b a<p>b</p> @"b":1"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(state("styleWithCSS")); js log(exec("styleWithCSS",0,"true")); js log(state("styleWithCSS")); js X("bold"); js X("italic"); js X("underline"); js X("bold")"#,
                r#"false true true i.formatBold.null true a<span style="font-weight: bold;">bc</span>d @"bc":0-"bc":2 i.formatItalic.null true a<span style="font-weight: bold; font-style: italic;">bc</span>d @"bc":0-"bc":2 i.formatUnderline.null true a<span style="font-weight: bold; font-style: italic; text-decoration-line: underline;">bc</span>d @"bc":0-"bc":2 i.formatBold.null true a<span style="font-style: italic; text-decoration-line: underline;">bc</span>d @"bc":0-"bc":2"#,
            ),
            (
                "abcd",
                r##"js E(h.firstChild,1,h.firstChild,3); js log(value("foreColor")+"|"+state("foreColor")); js X("foreColor",0,"red"); js log(value("foreColor")+"|"+state("foreColor")); js X("foreColor",0,"#00ff00"); js log(value("foreColor")+"|"+state("foreColor"))"##,
                r##"rgb(0, 0, 0)|false i..null true a<font color="#ff0000">bc</font>d @"bc":0-"bc":2 rgb(255, 0, 0)|false i..null true a<font color="#00ff00">bc</font>d @"bc":0-"bc":2 rgb(0, 255, 0)|false"##,
            ),
            (
                "abcd",
                r#"js A(h.firstChild,2); js X("foreColor",0,"red"); type x; js D()"#,
                r##"true abcd @"abcd":2 b.insertText.x"abcd":2-"abcd":2 i.insertText.x ab<font color="#ff0000">x</font>cd @"x":1"##,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(exec("styleWithCSS",0,"true")); js X("foreColor",0,"red")"#,
                r#"true i..null true a<span style="color: red;">bc</span>d @"bc":0-"bc":2"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(value("backColor")+"|"+state("backColor")); js X("backColor",0,"red"); js log(value("backColor")+"|"+state("backColor")); js X("backColor",0,"blue"); js log(value("backColor")+"|"+state("backColor"))"#,
                r#"rgba(0, 0, 0, 0)|false i..null true a<span style="background-color: red;">bc</span>d @"bc":0-"bc":2 rgb(255, 0, 0)|false i..null true a<span style="background-color: blue;">bc</span>d @"bc":0-"bc":2 rgb(0, 0, 255)|false"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(value("fontName")+"|"+state("fontName")); js X("fontName",0,"Arial"); js log(value("fontName")+"|"+state("fontName")); js X("fontName",0,"Courier New"); js log(value("fontName")+"|"+state("fontName"))"#,
                r#"monospace|false i..null true a<font face="Arial">bc</font>d @"bc":0-"bc":2 Arial|false i..null true a<font face="Courier New">bc</font>d @"bc":0-"bc":2 "Courier New"|false"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(value("fontSize")+"|"+state("fontSize")); js X("fontSize",0,"5"); js log(value("fontSize")+"|"+state("fontSize")); js X("fontSize",0,"2"); js log(value("fontSize")+"|"+state("fontSize"))"#,
                r#"4|false i..null true a<font size="5">bc</font>d @"bc":0-"bc":2 5|false i..null true a<font size="2">bc</font>d @"bc":0-"bc":2 2|false"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(exec("styleWithCSS",0,"true")); js X("fontSize",0,"5")"#,
                r#"true i..null true a<span style="font-size: x-large;">bc</span>d @"bc":0-"bc":2"#,
            ),
            (
                "abcd",
                r#"js E(h.firstChild,1,h.firstChild,3); js log(exec("foreColor",0,"nope")); js log(exec("foreColor",0,"")); js X("foreColor",0,"f00"); js X("fontSize",0,"20px"); js log(exec("fontSize",0,"x")); js X("fontSize",0,"+1")"#,
                r##"i..null true i..null true i..null true a<font color="#ff0000">bc</font>d @"bc":0-"bc":2 i..null true a<font color="#ff0000" size="7">bc</font>d @"bc":0-"bc":2 false i..null true a<font color="#ff0000" size="4">bc</font>d @"bc":0-"bc":2"##,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("formatBlock",0,"h1"); js X("formatBlock",0,"p")"#,
                r#"i..null true <ul><li>ab</li><li><h1>cd</h1></li><li>ef</li></ul> @"cd":1 i..null true <ul><li>ab</li><li><p>cd</p></li><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "<div><p>ab</p>cd</div>",
                r#"js E(t("ab"),1,t("ab"),1); js X("formatBlock",0,"h1")"#,
                r#"i..null true <div><h1>ab</h1>cd</div> @"ab":1"#,
            ),
            (
                "<blockquote><p>ab</p><p>cd</p></blockquote>",
                r#"js E(t("cd"),1,t("cd"),1); js X("formatBlock",0,"h1"); js X("formatBlock",0,"div")"#,
                r#"i..null true <blockquote><p>ab</p><h1>cd</h1></blockquote> @"cd":1 i..null true <blockquote><p>ab</p><div>cd</div></blockquote> @"cd":1"#,
            ),
            (
                "<p>a<b>bc</b>d</p><p>ef</p>",
                r#"js E(t("bc"),1,t("bc"),1); js X("formatBlock",0,"h2")"#,
                r#"i..null true <h2>a<b>bc</b>d</h2><p>ef</p> @"bc":1"#,
            ),
            (
                r#"<p class=k style="color:red">ab</p>"#,
                r#"js E(t("ab"),1,t("ab"),1); js X("formatBlock",0,"h2")"#,
                r#"i..null true <h2 style="color:red">ab</h2> @"ab":1"#,
            ),
            (
                "<p><br></p>",
                r#"js A(h.firstChild,0); js X("formatBlock",0,"h1")"#,
                "i..null true <h1><br></h1> @h1:0",
            ),
            (
                "<h1>ab</h1><h1>cd</h1>",
                r#"js E(t("ab"),1,t("cd"),1); js X("formatBlock",0,"p")"#,
                r#"i..null true <p>ab<br>cd</p> @"ab":1-"cd":1"#,
            ),
            (
                "ab<br>cd<br>ef",
                r#"js E(t("cd"),1,t("cd"),1); js X("insertUnorderedList"); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true ab<br><ul><li>cd</li></ul>ef @"cd":0 i.insertUnorderedList.null true ab<br>cd<br>ef @"cd":0"#,
            ),
            (
                "<p>ab</p><p><br></p>",
                r#"js A(h.lastChild,0); js X("insertUnorderedList"); js X("insertUnorderedList")"#,
                "i.insertUnorderedList.null true <p>ab</p><p><ul><li><br></li></ul></p> @li:0 i.insertUnorderedList.null true <p>ab</p><p><br></p> @p:0",
            ),
            (
                "<ul><li>ab</li></ul><p>cd</p><ul><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true <ul><li>ab</li><li>cd</li><li>ef</li></ul> @"cd":0"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("ab"),1,t("ef"),1); js X("insertOrderedList")"#,
                r#"i.insertOrderedList.null true <ol><li>ab</li><li>cd</li><li>ef</li></ol> @"ab":1-"ef":1"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("insertOrderedList")"#,
                r#"i.insertOrderedList.null true <ul><li>ab</li></ul><ol><li>cd</li></ol><ul><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "<p>ab</p><ul><li>cd</li></ul>",
                r#"js E(t("ab"),1,t("cd"),1); js X("insertUnorderedList"); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true <ul><li>ab</li><li>cd</li></ul> @"ab":1-"cd":1 i.insertUnorderedList.null true ab<br>cd @"ab":1-"cd":1"#,
            ),
            (
                "<ul><li>ab<ul><li>cd</li></ul></li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true <ul><li>ab</li><li>cd</li><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "<p>a<b>bc</b>d</p>",
                r#"js E(t("bc"),1,t("bc"),1); js X("insertUnorderedList"); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true <p><ul><li>a<b>bc</b>d</li></ul></p> @"a":0 i.insertUnorderedList.null true <p>a<b>bc</b>d</p> @"a":0"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("ab"),1,t("ab"),1); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true ab<br><ul><li>cd</li><li>ef</li></ul> @"ab":1"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("ef"),1,t("ef"),1); js X("insertUnorderedList")"#,
                r#"i.insertUnorderedList.null true <ul><li>ab</li><li>cd</li></ul>ef @"ef":1"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("ef"),1); js X("indent"); js X("outdent")"#,
                r#"i.formatIndent.null true <ul><li>ab</li><ul><li>cd</li><li>ef</li></ul></ul> @"cd":1-"ef":1 i.formatOutdent.null true <ul><li>ab</li><li>cd</li><li>ef</li></ul> @"cd":1-"ef":1"#,
            ),
            (
                "<ul><li>ab</li><ul><li>cd</li></ul><li>ef</li></ul>",
                r#"js E(t("ef"),1,t("ef"),1); js X("indent")"#,
                r#"i.formatIndent.null true <ul><li>ab</li><ul><li>cd</li><li>ef</li></ul></ul> @"ef":1"#,
            ),
            (
                "<ul><li>ab<ul><li>cd</li><li>gh</li></ul></li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("outdent")"#,
                r#"i.formatOutdent.null true <ul><li>ab</li><li>cd</li><ul><li>gh</li></ul><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(t("cd"),1,t("cd"),1); js X("indent"); js X("outdent")"#,
                r#"i.formatIndent.null true <p>ab</p><blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>cd</p></blockquote><p>ef</p> @"cd":1 i.formatOutdent.null true <p>ab</p><p>cd</p><p>ef</p> @"cd":1"#,
            ),
            (
                "<blockquote><p>ab</p><p>cd</p><p>ef</p></blockquote>",
                r#"js E(t("cd"),1,t("cd"),1); js X("outdent")"#,
                r#"i.formatOutdent.null true <blockquote><p>ab</p></blockquote><p>cd</p><blockquote><p>ef</p></blockquote> @"cd":1"#,
            ),
            (
                "<blockquote>ab</blockquote>",
                r#"js E(t("ab"),1,t("ab"),1); js X("outdent")"#,
                r#"i.formatOutdent.null true ab @"ab":1"#,
            ),
            (
                "<blockquote>ab<br>cd<br>ef</blockquote>",
                r#"js E(t("cd"),1,t("cd"),1); js X("outdent")"#,
                r#"i.formatOutdent.null true <blockquote>ab<br></blockquote>cd<br><blockquote>ef</blockquote> @"cd":1"#,
            ),
            (
                "ab<br>cd<br>ef",
                r#"js E(t("cd"),1,t("cd"),1); js X("indent"); js X("outdent")"#,
                r#"i.formatIndent.null true ab<br><blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;">cd</blockquote>ef @"cd":1 i.formatOutdent.null true ab<br>cd<br>ef @"cd":1"#,
            ),
            (
                "<p>ab</p><p>cd</p><p>ef</p>",
                r#"js E(t("ab"),1,t("ab"),1); js X("indent"); js E(t("cd"),1,t("cd"),1); js X("indent")"#,
                r#"i.formatIndent.null true <blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>ab</p></blockquote><p>cd</p><p>ef</p> @"ab":1 i.formatIndent.null true <blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>ab</p></blockquote><blockquote style="margin: 0 0 0 40px; border: none; padding: 0px;"><p>cd</p></blockquote><p>ef</p> @"cd":1"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li><li>ef</li></ul>",
                r#"js E(t("cd"),1,t("cd"),1); js X("justifyCenter")"#,
                r#"i.formatJustifyCenter.null true <ul><li>ab</li><li style="text-align: center;">cd</li><li>ef</li></ul> @"cd":1"#,
            ),
            (
                "<div><p>ab</p>cd</div>",
                r#"js E(t("cd"),1,t("cd"),1); js X("justifyCenter")"#,
                r#"i.formatJustifyCenter.null true <div><p>ab</p><div style="text-align: center;">cd</div></div> @"cd":1"#,
            ),
            (
                r#"<p style="text-align:center">ab</p>"#,
                r#"js E(t("ab"),1,t("ab"),1); js X("justifyLeft"); js X("justifyRight"); js X("justifyNone")"#,
                r#"i.formatJustifyLeft.null true <p style="text-align: left;">ab</p> @"ab":1 i.formatJustifyRight.null true <p style="text-align: right;">ab</p> @"ab":1 i.formatJustifyLeft.null true <p style="text-align: left;">ab</p> @"ab":1"#,
            ),
            (
                "ab<br>cd<br>ef",
                r#"js E(t("cd"),1,t("cd"),1); js X("justifyCenter"); js X("justifyLeft")"#,
                r#"i.formatJustifyCenter.null true ab<br><div style="text-align: center;">cd</div>ef @"cd":1 i.formatJustifyLeft.null true ab<br><div style="text-align: left;">cd</div>ef @"cd":1"#,
            ),
            (
                r#"<div style="text-align:center"><p>ab</p></div>"#,
                r#"js E(t("ab"),1,t("ab"),1); js X("justifyLeft"); js X("justifyCenter")"#,
                r#"i.formatJustifyLeft.null true <div style="text-align:center"><p style="text-align: left;">ab</p></div> @"ab":1 i.formatJustifyCenter.null true <div style="text-align:center"><p style="text-align: center;">ab</p></div> @"ab":1"#,
            ),
            (
                "ab",
                r#"js E(t("ab"),1,t("ab"),1); js X("insertHorizontalRule")"#,
                "i..null true a<hr>b @h:2",
            ),
            (
                "ab",
                r#"js E(t("ab"),2,t("ab"),2); js X("insertHorizontalRule",0,"q")"#,
                r#"i..null true ab<hr id="q"> @h:2"#,
            ),
            (
                "<h1>ab</h1><ul><li>c<b>d</b></li></ul>",
                r#"js E(t("ab"),1,t("ab"),1); js log(["insertUnorderedList","insertOrderedList","justifyCenter","formatBlock","bold","foreColor","fontSize","fontName"].map(n=>+state(n)+(+document.queryCommandIndeterm(n))+value(n)).join("|")); js E(t("d"),1,t("d"),1); js log(["insertUnorderedList","insertOrderedList","justifyCenter","formatBlock","bold","foreColor","fontSize","fontName"].map(n=>+state(n)+(+document.queryCommandIndeterm(n))+value(n)).join("|"))"#,
                "0false|0false|0left|0h1|1true|0rgb(0, 0, 0)|06|0monospace 1true|0false|0left|0|1true|0rgb(0, 0, 0)|04|0monospace",
            ),
            (
                r#"<p style="font-size:20px;text-align:center">ab</p>"#,
                r#"js E(t("ab"),1,t("ab"),1); js log(["insertUnorderedList","insertOrderedList","justifyCenter","formatBlock","bold","foreColor","fontSize","fontName"].map(n=>+state(n)+(+document.queryCommandIndeterm(n))+value(n)).join("|"))"#,
                "0false|0false|1center|0p|0false|0rgb(0, 0, 0)|05|0monospace",
            ),
            (
                "<b>ab</b>cd",
                r#"js E(t("ab"),0,t("cd"),2); js Q(); js X("bold"); js Q(); js X("bold"); js Q()"#,
                r#"0/1/false|0/0/false i.formatBold.null true <b>abcd</b> @"ab":0-"cd":2 1/0/true|0/0/false i.formatBold.null true abcd @"ab":0-"cd":2 0/0/false|0/0/false"#,
            ),
            (
                "ab<b>cd</b>",
                r#"js E(t("ab"),0,t("cd"),2); js Q(); js X("bold"); js Q(); js X("bold"); js Q()"#,
                r#"0/1/false|0/0/false i.formatBold.null true <b>abcd</b> @"ab":0-"cd":2 1/0/true|0/0/false i.formatBold.null true abcd @"ab":0-"cd":2 0/0/false|0/0/false"#,
            ),
            (
                "<h1>ab</h1>",
                r#"js E(t("ab"),0,t("ab"),2); js Q(); js X("bold"); js Q(); js X("bold"); js Q()"#,
                r#"1/0/true|0/0/false i.formatBold.null true <h1><span style="font-weight: normal;">ab</span></h1> @"ab":0-"ab":2 0/0/false|0/0/false i.formatBold.null true <h1>ab</h1> @"ab":0-"ab":2 1/0/true|0/0/false"#,
            ),
            (
                r#"a<span style="font-weight:bold;color:red">bc</span>d"#,
                r#"js E(t("bc"),0,t("bc"),2); js Q(); js X("bold"); js Q(); js X("bold"); js Q()"#,
                r#"1/0/true|0/0/false i.formatBold.null true a<span style="color: red;">bc</span>d @"bc":0-"bc":2 0/0/false|0/0/false i.formatBold.null true a<span style="color: red;"><b>bc</b></span>d @"bc":0-"bc":2 1/0/true|0/0/false"#,
            ),
            (
                "a<u>bcd</u>e",
                r#"js E(t("bcd"),1,t("bcd"),2); js Q(); js X("underline"); js Q(); js X("underline"); js Q()"#,
                r#"0/0/false|1/0/true i.formatUnderline.null true a<u>b</u>c<u>d</u>e @"c":0-"c":1 0/0/false|0/0/false i.formatUnderline.null true a<u>bcd</u>e @"c":0-"c":1 0/0/false|1/0/true"#,
            ),
            (
                "a<b>bc</b>d",
                r#"js E(t("bc"),0,t("bc"),2); js Q(); js X("styleWithCSS",0,"true"); js Q(); js X("bold"); js Q(); js X("bold"); js Q()"#,
                r#"1/0/true|0/0/false true a<b>bc</b>d @"bc":0-"bc":2 1/0/true|0/0/false i.formatBold.null true abcd @"bc":0-"bc":2 0/0/false|0/0/false i.formatBold.null true a<span style="font-weight: bold;">bc</span>d @"bc":0-"bc":2 1/0/true|0/0/false"#,
            ),
            (
                "abcd",
                r#"js E(t("abcd"),1,t("abcd"),3); js Q(); js X("styleWithCSS",0,"true"); js Q(); js X("underline"); js Q(); js X("strikeThrough"); js Q(); js X("underline"); js Q(); js X("subscript"); js Q(); js X("superscript"); js Q()"#,
                r#"0/0/false|0/0/false true abcd @"abcd":1-"abcd":3 0/0/false|0/0/false i.formatUnderline.null true a<span style="text-decoration-line: underline;">bc</span>d @"bc":0-"bc":2 0/0/false|1/0/true i.formatStrikeThrough.null true a<span style="text-decoration-line: underline line-through;">bc</span>d @"bc":0-"bc":2 0/0/false|1/0/true i.formatUnderline.null true a<span style="text-decoration-line: line-through;">bc</span>d @"bc":0-"bc":2 0/0/false|0/0/false i.formatSubscript.null true a<span style="text-decoration-line: line-through; vertical-align: sub;">bc</span>d @"bc":0-"bc":2 0/0/false|0/0/false i.formatSuperscript.null true a<span style="text-decoration-line: line-through; vertical-align: super;">bc</span>d @"bc":0-"bc":2 0/0/false|0/0/false"#,
            ),
            (
                "a<b>bc</b>d",
                r#"js E(t("a"),0,t("d"),1); js Q(); js X("foreColor",0,"red"); js Q(); js X("foreColor",0,"blue"); js Q(); js X("bold"); js Q()"#,
                r##"0/1/false|0/0/false i..null true <font color="#ff0000">a<b>bc</b>d</font> @"a":0-"d":1 0/1/false|0/0/false i..null true <font color="#0000ff">a<b>bc</b>d</font> @"a":0-"d":1 0/1/false|0/0/false i.formatBold.null true <font color="#0000ff"><b>abcd</b></font> @"a":0-"d":1 1/0/true|0/0/false"##,
            ),
            (
                r#"<font color="red">abcd</font>"#,
                r#"js E(t("abcd"),1,t("abcd"),3); js Q(); js X("foreColor",0,"blue"); js Q(); js X("fontSize",0,"5"); js Q()"#,
                r##"0/0/false|0/0/false i..null true <font color="red">a</font><font color="#0000ff">bc</font><font color="red">d</font> @"bc":0-"bc":2 0/0/false|0/0/false i..null true <font color="red">a</font><font color="#0000ff" size="5">bc</font><font color="red">d</font> @"bc":0-"bc":2 0/0/false|0/0/false"##,
            ),
            (
                "<p>ab</p><p>cd</p>",
                r#"js E(t("ab"),1,t("cd"),1); js Q(); js X("foreColor",0,"red"); js Q(); js X("fontName",0,"Arial"); js Q()"#,
                r##"0/0/false|0/0/false i..null true <p>a<font color="#ff0000">b</font></p><p><font color="#ff0000">c</font>d</p> @"b":0-"c":1 0/0/false|0/0/false i..null true <p>a<font color="#ff0000" face="Arial">b</font></p><p><font color="#ff0000" face="Arial">c</font>d</p> @"b":0-"c":1 0/0/false|0/0/false"##,
            ),
            (
                r#"<a href="q">ab</a>"#,
                r#"js E(t("ab"),0,t("ab"),2); js Q(); js X("foreColor",0,"rgba(255,0,0,.5)"); js Q(); js X("foreColor",0,"rgb(1,2,3)"); js Q()"#,
                r##"0/0/false|1/0/true i..null true <a href="q"><font color="rgba(255, 0, 0, 0.5)">ab</font></a> @"ab":0-"ab":2 0/0/false|1/0/true i..null true <a href="q"><font color="#010203">ab</font></a> @"ab":0-"ab":2 0/0/false|1/0/true"##,
            ),
            (
                "",
                r#"js h.focus(); js Q(); js X("defaultParagraphSeparator",0,"p"); js Q(); js X("justifyCenter"); js Q(); js X("formatBlock",0,"h1"); js Q()"#,
                r#"0/0/false|0/0/false true  @h:0 0/0/false|0/0/false i.formatJustifyCenter.null true <p style="text-align: center;"><br></p> @p:0 0/0/false|0/0/false i..null true <h1 style="text-align: center;"><br></h1> @h1:0 1/0/true|0/0/false"#,
            ),
            (
                "<p>ab</p><p>cd</p>",
                r#"js E(t("ab"),1,t("cd"),1); js X("insertUnorderedList"); key ctrl+z; js D(); js X("formatBlock",0,"h1"); js X("foreColor",0,"red"); key ctrl+z; js D(); key ctrl+z; js D(); key ctrl+y; js D()"#,
                r##"i.insertUnorderedList.null true <p><ul><li>ab</li><li>cd</li></ul></p> @"ab":1-"cd":1 b.historyUndo.null i.historyUndo.null <p>ab</p><p>cd</p> @"ab":1-"cd":1 i..null true <h1>ab<br>cd</h1> @"ab":1-"cd":1 i..null true <h1>a<font color="#ff0000">b<br>c</font>d</h1> @"b":0-"c":1 b.historyUndo.null i.historyUndo.null <h1>ab<br>cd</h1> @"ab":1-"cd":1 b.historyUndo.null i.historyUndo.null <p>ab</p><p>cd</p> @"ab":1-"cd":1 b.historyRedo.null i.historyRedo.null <h1>ab<br>cd</h1> @"ab":1-"cd":1"##,
            ),
        ] {
            let steps = steps.split("; ").collect::<Vec<_>>();
            let html = format!("{HELPERS}<div id=h contenteditable>{html}</div>");
            assert_eq!(edited(&html, &steps), expected, "{html} {steps:?}");
        }
    }

    #[test]
    fn an_editing_host_edits_and_moves_its_caret_as_keys_and_commands_ask() {
        for (html, steps, expected) in [
            (
                "ab",
                "js A(h.firstChild,1); type xy; js D()",
                r#"b.insertText.x"ab":1-"ab":1 i.insertText.x b.insertText.y"axb":2-"axb":2 i.insertText.y axyb @"axyb":3"#,
            ),
            (
                "ab",
                "js A(h.firstChild,2); key Space; js D(); key Space; js D(); type c; js D()",
                r#"b.insertText. "ab":2-"ab":2 i.insertText.  ab&nbsp; @"ab ":3 b.insertText. "ab ":3-"ab ":3 i.insertText.  ab&nbsp;&nbsp; @"ab  ":4 b.insertText.c"ab  ":4-"ab  ":4 i.insertText.c ab&nbsp; c @"ab  c":5"#,
            ),
            (
                "",
                "js A(h,0); js D(); type a; js D(); key Backspace; js D(); type b; js D()",
                r#" @h:0 b.insertText.ah:0-h:0 i.insertText.a a @"a":1 b.deleteContentBackward.null"a":0-"a":1 i.deleteContentBackward.null <br> @h:0 b.insertText.bh:0-h:0 i.insertText.b b @"b":1"#,
            ),
            (
                "abcd",
                "js A(h.firstChild,2); key Enter; js D(); type x; js D(); key Enter; js D(); key Enter; js D(); type y; js D()",
                r#"b.insertParagraph.null"abcd":2-"abcd":2 i.insertParagraph.null ab<div>cd</div> @"cd":0 b.insertText.x"cd":0-"cd":0 i.insertText.x ab<div>xcd</div> @"xcd":1 b.insertParagraph.null"xcd":1-"xcd":1 i.insertParagraph.null ab<div>x</div><div>cd</div> @"cd":0 b.insertParagraph.null"cd":0-"cd":0 i.insertParagraph.null ab<div>x</div><div><br></div><div>cd</div> @"cd":0 b.insertText.y"cd":0-"cd":0 i.insertText.y ab<div>x</div><div><br></div><div>ycd</div> @"ycd":1"#,
            ),
            (
                "abcd",
                "js A(h.firstChild,4); key Enter; js D(); key Backspace; js D()",
                r#"b.insertParagraph.null"abcd":4-"abcd":4 i.insertParagraph.null abcd<div><br></div> @div:0 b.deleteContentBackward.null"abcd":4-div:0 i.deleteContentBackward.null abcd @"abcd":4"#,
            ),
            (
                "abcd",
                "js A(h.firstChild,0); key Enter; js D()",
                r#"b.insertParagraph.null"abcd":0-"abcd":0 i.insertParagraph.null <div><br></div>abcd @"abcd":0"#,
            ),
            (
                "",
                "js A(h,0); key Enter; js D(); type a; js D()",
                r#"b.insertParagraph.nullh:0-h:0 i.insertParagraph.null <div><br></div><div><br></div> @div:0 b.insertText.adiv:0-div:0 i.insertText.a <div><br></div><div>a</div> @"a":1"#,
            ),
            (
                "<p>abcd</p>",
                "js A(h.firstChild.firstChild,2); key Enter; js D(); key Backspace; js D(); key Enter; type x; js D()",
                r#"b.insertParagraph.null"abcd":2-"abcd":2 i.insertParagraph.null <p>ab</p><p>cd</p> @"cd":0 b.deleteContentBackward.null"ab":2-p:0 i.deleteContentBackward.null <p>abcd</p> @"abcd":2 b.insertParagraph.null"abcd":2-"abcd":2 i.insertParagraph.null b.insertText.x"cd":0-"cd":0 i.insertText.x <p>ab</p><p>xcd</p> @"xcd":1"#,
            ),
            (
                "<p class=k id=z>ab</p>",
                "js A(h.firstChild.firstChild,2); key Enter; js D()",
                r#"b.insertParagraph.null"ab":2-"ab":2 i.insertParagraph.null <p class="k" id="z">ab</p><p class="k" id="z"><br></p> @p:0"#,
            ),
            (
                "<p>a<b>bc</b>d</p>",
                r#"js A("b",1); js getSelection().collapse(document.querySelector("b").firstChild,1); key Enter; js D()"#,
                r#"b.insertParagraph.null"bc":1-"bc":1 i.insertParagraph.null <p>a<b>b</b></p><p><b>c</b>d</p> @"c":0"#,
            ),
            (
                "<h1>ab</h1>",
                "js A(h.firstChild.firstChild,2); key Enter; js D()",
                r#"b.insertParagraph.null"ab":2-"ab":2 i.insertParagraph.null <h1>ab</h1><div><br></div> @div:0"#,
            ),
            (
                "<h1>abc</h1>",
                "js A(h.firstChild.firstChild,1); key Enter; js D()",
                r#"b.insertParagraph.null"abc":1-"abc":1 i.insertParagraph.null <h1>a</h1><h1>bc</h1> @"bc":0"#,
            ),
            (
                "<ul><li>ab</li></ul>",
                r#"js A(document.querySelector("li").firstChild,2); key Enter; js D(); type c; js D(); key Enter; js D(); key Enter; js D()"#,
                r#"b.insertParagraph.null"ab":2-"ab":2 i.insertParagraph.null <ul><li>ab</li><li><br></li></ul> @li:0 b.insertText.cli:0-li:0 i.insertText.c <ul><li>ab</li><li>c</li></ul> @"c":1 b.insertParagraph.null"c":1-"c":1 i.insertParagraph.null <ul><li>ab</li><li>c</li><li><br></li></ul> @li:0 b.insertParagraph.nullli:0-li:0 i.insertParagraph.null <ul><li>ab</li><li>c</li></ul><div><br></div> @div:0"#,
            ),
            (
                "ab",
                "js A(h.firstChild,2); key Backspace; js D(); key Backspace; js D(); key Backspace; js D()",
                r#"b.deleteContentBackward.null"ab":1-"ab":2 i.deleteContentBackward.null a @"a":1 b.deleteContentBackward.null"a":0-"a":1 i.deleteContentBackward.null <br> @h:0 b.deleteContentBackward.nullh:0-h:0 <br> @h:0"#,
            ),
            (
                "<p>ab</p><p>cd</p>",
                "js A(h.lastChild.firstChild,0); key Backspace; js D(); key Backspace; js D()",
                r#"b.deleteContentBackward.null"ab":2-p:0 i.deleteContentBackward.null <p>abcd</p> @"abcd":2 b.deleteContentBackward.null"abcd":1-"abcd":2 i.deleteContentBackward.null <p>acd</p> @"acd":1"#,
            ),
            (
                "<p>ab</p><p>cd</p>",
                "js A(h.firstChild.firstChild,2); key Delete; js D()",
                r#"b.deleteContentForward.null"ab":2-p:0 i.deleteContentForward.null <p>abcd</p> @"abcd":2"#,
            ),
            (
                "<p>a<b>b</b>c</p>",
                r#"js A(document.querySelector("b").firstChild,1); key Backspace; js D(); type x; js D()"#,
                r#"b.deleteContentBackward.null"b":0-"b":1 i.deleteContentBackward.null <p>ac</p> @"a":1 b.insertText.x"a":1-"a":1 i.insertText.x <p>a<b>x</b>c</p> @"x":1"#,
            ),
            (
                "<p>a</p>",
                "js A(h.firstChild.firstChild,1); key Backspace; js D(); key Backspace; js D(); type q; js D()",
                r#"b.deleteContentBackward.null"a":0-"a":1 i.deleteContentBackward.null <p><br></p> @p:0 b.deleteContentBackward.nullp:0-p:0 i.deleteContentBackward.null  @h:0 b.insertText.qh:0-h:0 i.insertText.q q @"q":1"#,
            ),
            (
                "<ul><li>ab</li><li>cd</li></ul>",
                r#"js A(document.querySelectorAll("li")[1].firstChild,0); key Backspace; js D(); js A(document.querySelector("li").firstChild,0); key Backspace; js D()"#,
                r#"b.deleteContentBackward.null"ab":2-li:0 i.deleteContentBackward.null <ul><li>abcd</li></ul> @"abcd":2 b.deleteContentBackward.null"abcd":0-"abcd":0 <ul><li>abcd</li></ul> @"abcd":0"#,
            ),
            (
                "a<img id=q>b",
                "js A(h.lastChild,0); key Backspace; js D()",
                r#"b.deleteContentBackward.nullh:1-h:2 i.deleteContentBackward.null ab @"a":1"#,
            ),
            (
                "<p>abcd</p><p>efgh</p>",
                "js h.focus(); js getSelection().setBaseAndExtent(h.firstChild.firstChild,2,h.lastChild.firstChild,2); key Backspace; js D()",
                r#"b.deleteContentBackward.null"abcd":2-"efgh":2 i.deleteContentBackward.null <p>abgh</p> @"abgh":2"#,
            ),
            (
                "<p>ab<b>cd</b></p><p>efgh</p>",
                r#"js h.focus(); js getSelection().setBaseAndExtent(document.querySelector("b").firstChild,1,h.lastChild.firstChild,2); type x; js D()"#,
                r#"b.insertText.x"cd":1-"efgh":2 i.insertText.x <p>ab<b>cx</b>gh</p> @"cx":2"#,
            ),
            (
                "<p>abcd</p>",
                "js h.focus(); js getSelection().setBaseAndExtent(h.firstChild.firstChild,1,h.firstChild.firstChild,3); key Enter; js D()",
                r#"b.insertParagraph.null"abcd":1-"abcd":3 i.insertParagraph.null <p>a</p><p>d</p> @"d":0"#,
            ),
            (
                "<p>ab</p><p>cd</p>",
                "js h.focus(); js getSelection().selectAllChildren(h); key Backspace; js D(); type x; js D()",
                r#"b.deleteContentBackward.null"ab":0-"cd":2 i.deleteContentBackward.null <p><br></p> @p:0 b.insertText.xp:0-p:0 i.insertText.x <p>x</p> @"x":1"#,
            ),
            (
                "<p>ab</p>",
                "focus h; js D(); type x; js D()",
                r#"<p>ab</p> @"ab":0 b.insertText.x"ab":0-"ab":0 i.insertText.x <p>xab</p> @"xab":1"#,
            ),
            (
                "<p>ab</p>",
                "press 200,35; js D(); type x; js D()",
                r#"<p>ab</p> @"ab":2 b.insertText.x"ab":2-"ab":2 i.insertText.x <p>abx</p> @"abx":3"#,
            ),
            (
                "",
                "press 200,35; js D(); js log(document.activeElement.id)",
                " @h:0 h",
            ),
            (
                "ab",
                r#"js A(h.firstChild,2); type xy; js D(); js document.execCommand("undo"); js D(); js document.execCommand("redo"); js D()"#,
                r#"b.insertText.x"ab":2-"ab":2 i.insertText.x b.insertText.y"abx":3-"abx":3 i.insertText.y abxy @"abxy":4 i.historyUndo.null ab @"ab":2 i.historyRedo.null abxy @"abxy":4"#,
            ),
            (
                "abcd",
                r#"js h.focus(); js getSelection().setBaseAndExtent(h.firstChild,1,h.firstChild,3); js log(document.execCommand("bold")); js D(); js log(document.queryCommandState("bold")); js document.execCommand("bold"); js D(); js document.execCommand("italic"); js D(); js document.execCommand("underline"); js D()"#,
                r#"i.formatBold.null true a<b>bc</b>d @"bc":0-"bc":2 true i.formatBold.null abcd @"bc":0-"bc":2 i.formatItalic.null a<i>bc</i>d @"bc":0-"bc":2 i.formatUnderline.null a<i><u>bc</u></i>d @"bc":0-"bc":2"#,
            ),
            (
                "ab",
                r#"js A(h.firstChild,2); js document.execCommand("bold"); js D(); type x; js D()"#,
                r#"ab @"ab":2 b.insertText.x"ab":2-"ab":2 i.insertText.x ab<b>x</b> @"x":1"#,
            ),
            (
                "ab",
                r#"js A(h.firstChild,1); js log(document.execCommand("insertText",false,"zz")); js D(); js document.execCommand("insertHTML",false,"<i>q</i>r"); js D(); js document.execCommand("insertParagraph"); js D(); js document.execCommand("insertLineBreak"); js D()"#,
                r#"i.insertText.zz true azzb @"azzb":3 i..null azz<i>q</i>rb @"r":1 i.insertParagraph.null azz<i>q</i>r<div>b</div> @"b":0 i.insertLineBreak.null azz<i>q</i>r<div><br>b</div> @"b":0"#,
            ),
            (
                "a<span contenteditable=false>bc</span>d",
                "js A(h.lastChild,0); key Backspace; js D()",
                r#"b.deleteContentBackward.nullh:1-h:2 i.deleteContentBackward.null ad @"a":1"#,
            ),
            (
                "<p>ab<br></p>",
                "js A(h.firstChild.firstChild,2); type c; js D()",
                r#"b.insertText.c"ab":2-"ab":2 i.insertText.c <p>abc<br></p> @"abc":3"#,
            ),
            (
                "",
                r#"js h.contentEditable="plaintext-only"; js A(h,0); type a; key Enter; type b; js D(); key Enter; js D()"#,
                r#"b.insertText.a i.insertText.a b.insertLineBreak.null i.insertLineBreak.null b.insertText.b i.insertText.b a
b @"a
b":3 b.insertLineBreak.null i.insertLineBreak.null a
b

 @"a
b

":4"#,
            ),
            (
                "ab",
                "js A(h.firstChild,2); js h.onbeforeinput=e=>e.preventDefault(); type c; key Enter; key Backspace; js D()",
                r#"b.insertText.c"ab":2-"ab":2 b.insertParagraph.null"ab":2-"ab":2 b.deleteContentBackward.null"ab":1-"ab":2 ab @"ab":2"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                "js A(h.firstChild.firstChild,5); key ArrowDown; js D(); key ArrowDown; js D(); key ArrowDown; js D(); key ArrowDown; js D()",
                r#"<p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":2 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"ijklmn":5 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"ijklmn":6 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"ijklmn":6"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                "js A(h.lastChild.firstChild,4); key ArrowUp; js D(); key ArrowUp; js D(); key ArrowUp; js D()",
                r#"<p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":2 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":4 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":0"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                "js A(h.firstChild.firstChild,3); key End; js D(); key Home; js D(); key Home; js D()",
                r#"<p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":6 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":0 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":0"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                "js A(h.children[1].firstChild,0); key ArrowLeft; js D(); key ArrowRight; js D(); key ArrowRight; key ArrowRight; js D(); key ArrowRight; js D()",
                r#"<p>abcdef</p><p>gh</p><p>ijklmn</p> @"abcdef":6 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":0 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":2 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"ijklmn":0"#,
            ),
            (
                "<p>a<b>b</b>c</p>",
                "js A(h.firstChild.firstChild,0); key ArrowRight; js D(); key ArrowRight; js D(); key ArrowRight; js D(); key ArrowRight; js D(); key ArrowLeft; js D(); key ArrowLeft; js D()",
                r#"<p>a<b>b</b>c</p> @"a":1 <p>a<b>b</b>c</p> @"b":1 <p>a<b>b</b>c</p> @"c":1 <p>a<b>b</b>c</p> @"c":1 <p>a<b>b</b>c</p> @"b":1 <p>a<b>b</b>c</p> @"a":1"#,
            ),
            (
                "ab<br><br>cd",
                "js A(h.firstChild,1); key ArrowDown; js D(); key ArrowDown; js D(); key ArrowUp; js D(); key Home; js D(); key End; js D(); key ArrowRight; js D()",
                r#"ab<br><br>cd @h:2 ab<br><br>cd @"cd":1 ab<br><br>cd @h:2 ab<br><br>cd @h:2 ab<br><br>cd @h:2 ab<br><br>cd @"cd":0"#,
            ),
            (
                "<p>ab</p><p><br></p><p>cd</p>",
                "js A(h.firstChild.firstChild,2); key ArrowDown; js D(); type x; js D(); key ArrowDown; js D()",
                r#"<p>ab</p><p><br></p><p>cd</p> @p:0 b.insertText.xp:0-p:0 i.insertText.x <p>ab</p><p>x</p><p>cd</p> @"x":1 <p>ab</p><p>x</p><p>cd</p> @"cd":1"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                "js h.focus(); js getSelection().setBaseAndExtent(h.firstChild.firstChild,1,h.firstChild.firstChild,4); key ArrowDown; js D(); js getSelection().setBaseAndExtent(h.lastChild.firstChild,4,h.lastChild.firstChild,1); key ArrowUp; js D()",
                r#"<p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":2 <p>abcdef</p><p>gh</p><p>ijklmn</p> @"gh":1"#,
            ),
            (
                "<p>abcdef</p><p>gh</p><p>ijklmn</p>",
                r#"key Tab; js log(document.activeElement.id+" "+h.tabIndex+" "+S())"#,
                r#"h -1 "abcdef":0"#,
            ),
        ] {
            let steps = steps.split("; ").collect::<Vec<_>>();
            let html = format!("<div id=h contenteditable>{html}</div>");
            assert_eq!(edited(&html, &steps), expected, "{html} {steps:?}");
        }
    }

    #[test]
    fn copying_and_cutting_an_editing_host_use_the_displayed_text() {
        let (mut host, clipboard) = prose_host(
            "<div id=h contenteditable>one   two<br><span hidden>hidden</span>three\
             <div style='white-space:pre-wrap'>four  five</div></div>",
            320.0,
            120.0,
        );
        press(&mut host, (12.0, 14.0));
        release(&mut host, (12.0, 14.0));
        said(&mut host, "getSelection().setBaseAndExtent(h,1,h,2)");
        assert_eq!(copied(&mut host, &clipboard), "\n");
        keys(&mut host, "ctrl+a");
        let expected = "one two\nthree\nfour  five";
        assert_eq!(copied(&mut host, &clipboard), expected);
        said(
            &mut host,
            "h.oncopy = e => {
                const nested = document.execCommand('copy');
                e.clipboardData.setData('text/plain', 'custom:' + nested);
                e.preventDefault();
            }",
        );
        assert_eq!(copied(&mut host, &clipboard), "custom:false");
        clipboard.text.borrow_mut().clear();
        assert_eq!(said(&mut host, "document.execCommand('copy')"), "true");
        assert_eq!(clipboard.text.borrow().as_str(), "custom:false");
        said(&mut host, "h.oncopy = null");
        clipboard.text.borrow_mut().clear();
        assert_eq!(said(&mut host, "document.execCommand('copy')"), "true");
        assert_eq!(clipboard.text.borrow().as_str(), expected);
        clipboard.text.borrow_mut().clear();
        keys(&mut host, "ctrl+x");
        assert_eq!(clipboard.text.borrow().as_str(), expected);
        assert_eq!(said(&mut host, "h.textContent"), "");
        keys(&mut host, "ctrl+v");
        assert_eq!(
            said(&mut host, "h.innerText.replace(/\\u00a0/g, ' ')"),
            expected
        );
    }

    #[test]
    fn an_editing_host_takes_modified_keys() {
        for (html, steps, expected) in [
            (
                "one two three",
                "js A(h.firstChild,7); key ctrl+Backspace; js D(); key ctrl+ArrowRight; js log(S())",
                r#"b.deleteWordBackward.null"one two three":4-"one two three":7 i.deleteWordBackward.null one&nbsp; three @"one  three":4 "one  three":5"#,
            ),
            (
                "abcd",
                "js A(h.firstChild,2); key shift+Enter; type x; js D()",
                r#"b.insertLineBreak.null"abcd":2-"abcd":2 i.insertLineBreak.null b.insertText.x"cd":0-"cd":0 i.insertText.x ab<br>xcd @"xcd":1"#,
            ),
            (
                "<p>ab</p><p>cd</p>",
                "js A(h.firstChild.firstChild,1); key shift+ArrowDown; js log(S()); key ctrl+End; js log(S()); key ctrl+Home; js log(S()); key ctrl+a; js log(S()); type x; js D()",
                r#""ab":1-"cd":1 "cd":2 "ab":0 "ab":0-"cd":2 b.insertText.x"ab":0-"cd":2 i.insertText.x <p>x</p> @"x":1"#,
            ),
        ] {
            let steps = steps.split("; ").collect::<Vec<_>>();
            let html = format!("<div id=h contenteditable>{html}</div>");
            assert_eq!(edited(&html, &steps), expected, "{html} {steps:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn command_arrows_take_an_editing_host_to_its_edges() {
        let steps = [
            "js A(h.firstChild.firstChild,1)",
            "key cmd+ArrowRight",
            "js log(S())",
            "key cmd+ArrowDown",
            "js log(S())",
            "key cmd+ArrowLeft",
            "js log(S())",
            "key cmd+ArrowUp",
            "js log(S())",
        ];
        assert_eq!(
            edited("<div id=h contenteditable><p>ab</p><p>cd</p></div>", &steps),
            r#""ab":2 "cd":2 "cd":0 "ab":0"#
        );
    }

    #[test]
    fn an_editing_host_is_read_write_and_a_tab_stop_with_its_own_wrapping() {
        let mut host = prose_host(
            "<div contenteditable=false><p id=a>a</p></div><div id=h contenteditable><p id=b>b</p></div><div id=p contenteditable=PLAINTEXT-only>c</div>",
            300.0,
            200.0,
        )
        .0;
        let said = said(
            &mut host,
            "[...document.querySelectorAll('[id]')].map((e) => [e.id, e.matches(':read-write'), e.matches(':read-only'), getComputedStyle(e).whiteSpace, getComputedStyle(e).overflowWrap, e.tabIndex].join()).join(' ')",
        );
        assert_eq!(
            said,
            "a,false,true,normal,normal,-1 h,true,false,normal,break-word,-1 b,true,false,normal,break-word,-1 p,true,false,pre-wrap,break-word,-1"
        );
        keys(&mut host, "Tab");
        assert_eq!(self::said(&mut host, "document.activeElement.id"), "h");
    }

    #[test]
    fn the_caret_of_an_editing_host_is_drawn_and_places_the_input_method() {
        let mut host = prose_host(
            "<style>body { margin: 0 } #h { font: 16px/20px monospace; caret-color: rgb(255, 0, 0); outline: none }</style><div id=h contenteditable>ab<br><br></div>",
            300.0,
            200.0,
        )
        .0;
        let red = |host: &mut EngineHost| {
            let viewport = host.viewport();
            let canvas = host
                .browser_mut()
                .paint(viewport)
                .expect("page should paint");
            (0..60)
                .filter(|&y| {
                    (0..300).any(|x| canvas.rgba_pixels()[(y * 300 + x) * 4..][..3] == [255, 0, 0])
                })
                .collect::<Vec<_>>()
        };
        assert!(red(&mut host).is_empty());
        said(&mut host, "h.focus()");
        let rows = red(&mut host);
        assert!(!rows.is_empty() && rows.iter().all(|&y| y < 20), "{rows:?}");
        keys(&mut host, "ArrowDown");
        let rows = red(&mut host);
        assert!(
            !rows.is_empty() && rows.iter().all(|&y| (20..40).contains(&y)),
            "{rows:?}"
        );
        let [x, y, ..] = host.ime_cursor_area().expect("a caret has a place");
        assert!(x < 1.0 && (20.0..40.0).contains(&y), "{x} {y}");
    }

    // a select at the top left whose events, each with what is selected, join up in `out`
    fn select_host(attributes: &str, options: &str) -> EngineHost {
        prose_host(
            &format!(
                "<style>body {{ margin: 0; height: 900px }} #s {{ position: absolute; left: 0; top: 0; width: 200px; font: 16px/20px Arial }}</style><select id=s {attributes}>{options}</select><script>const out = []; const s = document.getElementById('s'); const v = () => [...s.selectedOptions].map((o) => o.value).join('+') || '-'; for (const t of ['mousedown', 'mouseup', 'click', 'keydown', 'input', 'change', 'blur']) s.addEventListener(t, () => out.push(t + ':' + v())); const said = () => out.splice(0).join(' ');</script>"
            ),
            400.0,
            300.0,
        )
        .0
    }

    const FRUIT: &str = "<option>apple<option disabled>bad<option>bee<option>berry<option>cat<option>dog<option>egg<option>fig<option>goat<option>hen<option>ink<option>jam";

    fn said(host: &mut EngineHost, script: &str) -> String {
        host.browser_mut()
            .evaluate_script(script)
            .expect("script should run")
    }

    fn keys(host: &mut EngineHost, keys: &str) {
        for key in keys.split(' ') {
            let (modifier, key) = key.split_once('+').unwrap_or(("", key));
            let modifiers = KeyModifiers {
                shift: modifier == "shift",
                control: modifier == "ctrl",
                alt: modifier == "alt",
                meta: false,
            };
            chord(host, if key == "Space" { " " } else { key }, modifiers);
        }
    }

    #[test]
    fn focus_skips_hidden_controls_and_reaches_them_once_revealed() {
        let (mut host, _) = prose_host(
            "<input id=a hidden autofocus><input id=b autofocus>\
             <div style='display:none'><input id=c></div>\
             <input id=d style='visibility:hidden'><input id=e type=hidden tabindex=0>\
             <details><input id=f></details><input id=g style='opacity:0'><span id=empty tabindex=0></span>\
             <div id=h><input id=light></div><div style='content-visibility:hidden'><input id=blocked></div>\
             <div style='visibility:hidden'><input id=v style='visibility:visible'></div>\
             <dialog id=box><input hidden autofocus><button id=ok>ok</button></dialog>",
            320.0,
            180.0,
        );
        assert_eq!(said(&mut host, "document.activeElement.id"), "b");
        assert_eq!(
            said(
                &mut host,
                "h.attachShadow({mode:'open'});
                 [a,c,d,e,f,document.createElement('input'),light,blocked,v,g,empty].map(x => {
                     x.focus();
                     return document.activeElement.id;
                 }).join()"
            ),
            "b,b,b,b,b,b,b,b,v,g,empty"
        );
        assert_eq!(
            said(
                &mut host,
                "a.hidden=false; a.focus(); document.activeElement.id"
            ),
            "a"
        );
        assert_eq!(
            said(&mut host, "box.showModal(); document.activeElement.id"),
            "ok"
        );
    }

    #[test]
    fn radio_navigation_skips_unavailable_options_in_both_directions() {
        for unavailable in [
            "disabled",
            "hidden checked",
            "style='visibility:hidden'",
            "style='display:none'",
            "inert",
        ] {
            let (mut host, _) = prose_host(
                &format!(
                    "<button id=s>start</button><input type=radio name=g {unavailable}>\
                     <input id=a type=radio name=g><input id=b type=radio name=g>\
                     <button id=e>end</button>"
                ),
                320.0,
                120.0,
            );
            said(&mut host, "s.focus()");
            for (key, id) in [
                ("Tab", "a"),
                ("Tab", "e"),
                ("shift+Tab", "a"),
                ("ArrowLeft", "b"),
                ("ArrowRight", "a"),
            ] {
                keys(&mut host, key);
                assert_eq!(
                    said(&mut host, "document.activeElement.id"),
                    id,
                    "{unavailable} {key}"
                );
            }
            assert_eq!(said(&mut host, "a.checked"), "true");
        }
    }

    // every expectation in these is what edge logs for the same keys and presses
    #[test]
    fn keys_step_a_closed_select() {
        let mut host = select_host("", FRUIT);
        for (pressed, expected) in [
            ("ArrowDown", "dog"),
            ("ArrowUp", "berry"),
            ("ArrowRight", "dog"),
            ("ArrowLeft", "berry"),
            ("Home", "apple"),
            ("End", "jam"),
            ("PageDown", "fig"),
            ("PageUp", "apple"),
        ] {
            said(&mut host, "s.value = 'cat'; s.focus(); said()");
            keys(&mut host, pressed);
            assert_eq!(
                said(&mut host, "said()"),
                format!("keydown:cat input:{expected} change:{expected}"),
                "{pressed}"
            );
        }
        said(&mut host, "s.value = 'apple'; said()");
        keys(&mut host, "b");
        assert_eq!(said(&mut host, "v()"), "bee");
        keys(&mut host, "e r");
        assert_eq!(said(&mut host, "v()"), "berry");
        host.input(InputEvent::AdvanceTime(1500))
            .expect("time passes");
        keys(&mut host, "b b");
        assert_eq!(said(&mut host, "v()"), "berry");
        said(&mut host, "s.onkeydown = (e) => e.preventDefault()");
        keys(&mut host, "End");
        assert_eq!(said(&mut host, "v()"), "berry");
    }

    #[test]
    fn a_menu_chooses_by_keys_and_keeps_them_from_the_page() {
        let mut host = select_host("", FRUIT);
        for (pressed, expected) in [
            (
                "Space ArrowDown ArrowDown Enter",
                "input:dog change:dog click:dog",
            ),
            (
                "Enter ArrowDown Tab",
                "input:berry change:berry click:berry",
            ),
            ("F4 ArrowDown ArrowDown Escape", "input:dog change:dog"),
            ("Enter Enter", "click:bee"),
            (
                "alt+ArrowDown ArrowUp alt+ArrowUp",
                "input:apple change:apple",
            ),
            (
                "Enter ArrowDown Space ArrowLeft F4 Enter",
                "input:berry change:berry click:berry",
            ),
            ("Enter PageDown Enter", "input:jam change:jam click:jam"),
            ("Enter Home Enter", "input:apple change:apple click:apple"),
            ("Enter c Enter", "input:cat change:cat click:cat"),
        ] {
            let start = if pressed.starts_with("Space") || pressed.starts_with("F4") {
                "berry"
            } else {
                "bee"
            };
            said(
                &mut host,
                &format!("s.value = '{start}'; s.focus(); said()"),
            );
            keys(&mut host, pressed);
            assert_eq!(
                said(&mut host, "said()"),
                format!("keydown:{start} {expected}"),
                "{pressed}"
            );
        }
    }

    #[test]
    fn a_press_opens_a_menu_over_the_page_and_another_closes_it() {
        let mut host = select_host("", FRUIT);
        let closed = host.render().expect("renders").expect("a frame");
        let page = said(
            &mut host,
            "JSON.stringify(document.body.getBoundingClientRect())",
        );
        let on_select = (50.0, 8.0);
        press(&mut host, on_select);
        release(&mut host, on_select);
        assert_eq!(
            said(&mut host, "said()"),
            "mousedown:apple mouseup:apple click:apple"
        );
        let open = host.render().expect("renders").expect("a frame");
        let pixel = |frame: &Frame, x: usize, y: usize| {
            let canvas = &frame.canvas;
            let at = (y * canvas.width() as usize + x) * 4;
            <[u8; 4]>::try_from(&canvas.rgba_pixels()[at..at + 4]).expect("a pixel")
        };
        assert_eq!(pixel(&closed, 150, 60), [255; 4]);
        assert_ne!(pixel(&closed, 150, 25), pixel(&open, 150, 25));
        assert_eq!(
            said(
                &mut host,
                "JSON.stringify(document.body.getBoundingClientRect())"
            ),
            page
        );
        assert_eq!(
            said(&mut host, "document.elementFromPoint(50, 60).localName"),
            "body"
        );

        // the third row of the menu, which starts under the select
        let row = said(&mut host, "s.offsetHeight")
            .parse::<f32>()
            .expect("a height")
            + 1.0
            + 22.0 * 2.5;
        drag(&mut host, (50.0, row));
        press(&mut host, (50.0, row));
        release(&mut host, (50.0, row));
        assert_eq!(said(&mut host, "said()"), "input:bee change:bee click:bee");
        let chosen = host.render().expect("renders").expect("a frame");
        assert_eq!(pixel(&chosen, 150, 60), [255; 4]);

        press(&mut host, on_select);
        release(&mut host, on_select);
        press(&mut host, on_select);
        release(&mut host, on_select);
        said(&mut host, "said()");
        keys(&mut host, "ArrowDown");
        assert_eq!(
            said(&mut host, "said()"),
            "keydown:bee input:berry change:berry"
        );

        // held from the select into the menu and let go there
        press(&mut host, on_select);
        drag(&mut host, (50.0, row));
        release(&mut host, (50.0, row));
        assert_eq!(
            said(&mut host, "said()"),
            "mousedown:berry mouseup:berry input:bee change:bee click:bee"
        );

        said(
            &mut host,
            "s.blur(); s.onmousedown = (e) => e.preventDefault(); said()",
        );
        press(&mut host, on_select);
        release(&mut host, on_select);
        keys(&mut host, "ArrowDown");
        assert_eq!(
            said(&mut host, "said()"),
            "mousedown:bee mouseup:bee click:bee"
        );
    }

    #[test]
    fn a_menu_follows_its_select_and_closes_without_it() {
        let mut host = select_host("", FRUIT);
        let choose = |host: &mut EngineHost, between: &str| {
            said(host, "s.value = 'cat'; s.focus(); said()");
            keys(host, "Enter ArrowDown");
            said(host, between);
            host.render().expect("renders");
            keys(host, "Enter");
            said(host, "said()")
        };
        assert_eq!(
            choose(&mut host, "s.value = 'jam'"),
            "keydown:cat input:dog change:dog click:dog"
        );
        assert_eq!(
            choose(
                &mut host,
                "s.options[0].remove(); s.options[4].text = 'DOG'; 0"
            ),
            "keydown:cat input:egg change:egg click:egg".replace("egg", "DOG")
        );
        said(&mut host, "s.options[4].text = 'dog'; 0");
        assert_eq!(
            choose(&mut host, "s.blur()"),
            "keydown:cat blur:cat input:dog change:dog"
        );
        // the menu is gone by the last key, and the focus with it
        for gone in ["s.disabled = true", "s.style.display = 'none'"] {
            assert_eq!(
                choose(&mut host, gone),
                "keydown:cat input:dog change:dog blur:dog",
                "{gone}"
            );
            said(&mut host, "s.disabled = false; said()");
        }
    }

    #[test]
    fn show_picker_opens_a_menu_only_after_a_gesture() {
        let mut host = select_host("", FRUIT);
        let show = "(() => { try { s.showPicker(); return 'shown' } catch (error) { return error.name } })()";
        assert_eq!(said(&mut host, show), "NotAllowedError");
        press(&mut host, (300.0, 200.0));
        release(&mut host, (300.0, 200.0));
        assert_eq!(said(&mut host, show), "shown");
        host.render().expect("renders");
        keys(&mut host, "ArrowDown Enter");
        assert_eq!(said(&mut host, "said()"), "input:bee change:bee click:bee");
        assert_eq!(
            said(
                &mut host,
                "s.disabled = true; typeof document.createElement('div').showPicker"
            ),
            "undefined"
        );
        assert_eq!(said(&mut host, show), "InvalidStateError");
    }

    // the option that draws a word in a list box
    fn option_point(host: &mut EngineHost, value: &str) -> (f32, f32) {
        let at = said(
            host,
            &format!(
                "{{ const r = [...s.options].find((o) => o.value === '{value}').getBoundingClientRect(); r.x + 9 + ',' + (r.y + r.height / 2) }}"
            ),
        );
        let (x, y) = at.split_once(',').expect("a point");
        (x.parse().expect("a number"), y.parse().expect("a number"))
    }

    #[test]
    fn a_list_box_chooses_by_presses_drags_and_keys() {
        let mut host = select_host("size=6", FRUIT);
        let bee = option_point(&mut host, "bee");
        let cat = option_point(&mut host, "cat");
        let bad = option_point(&mut host, "bad");
        press(&mut host, bee);
        assert_eq!(said(&mut host, "said()"), "mousedown:-");
        release(&mut host, bee);
        assert_eq!(
            said(&mut host, "said()"),
            "mouseup:bee input:bee change:bee click:bee"
        );
        press(&mut host, bee);
        release(&mut host, bee);
        assert_eq!(
            said(&mut host, "said()"),
            "mousedown:bee mouseup:bee click:bee"
        );
        press(&mut host, bee);
        drag(&mut host, cat);
        release(&mut host, cat);
        assert_eq!(
            said(&mut host, "said().replace(/ click.*/, '')"),
            "mousedown:bee mouseup:cat input:cat change:cat"
        );
        press(&mut host, bad);
        release(&mut host, bad);
        assert_eq!(said(&mut host, "said(), v()"), "cat");
        for (pressed, expected) in [
            ("ArrowDown", "keydown:cat input:dog change:dog"),
            ("ArrowUp", "keydown:cat input:berry change:berry"),
            ("ArrowRight", "keydown:cat"),
            ("Home", "keydown:cat input:apple change:apple"),
            ("End", "keydown:cat input:jam change:jam"),
            ("PageDown", "keydown:cat input:hen change:hen"),
            ("PageUp", "keydown:cat input:apple change:apple"),
            ("Space", "keydown:cat"),
            ("b", "keydown:cat change:bee"),
        ] {
            said(&mut host, "s.value = 'cat'; s.focus(); said()");
            keys(&mut host, pressed);
            assert_eq!(said(&mut host, "said()"), expected, "{pressed}");
        }
        for (pressed, expected) in [("ArrowDown", "apple"), ("ArrowUp", "jam")] {
            said(&mut host, "s.selectedIndex = -1; said()");
            keys(&mut host, pressed);
            assert_eq!(said(&mut host, "v()"), expected);
        }
        assert_eq!(said(&mut host, "s.scrollTop > 0"), "true");
    }

    #[test]
    fn control_and_shift_choose_several_options_of_a_list_box() {
        let mut host = select_host("size=6 multiple", FRUIT);
        let points = ["apple", "bee", "berry", "cat"].map(|value| option_point(&mut host, value));
        let [apple, bee, berry, cat] = points;
        let click = |host: &mut EngineHost, at: (f32, f32), shift: bool, control: bool| {
            host.input(InputEvent::ModifiersChanged(KeyModifiers {
                shift,
                control,
                ..KeyModifiers::default()
            }))
            .expect("modifiers change");
            press(host, at);
            release(host, at);
            said(host, "said(), v()")
        };
        assert_eq!(click(&mut host, bee, false, false), "bee");
        assert_eq!(click(&mut host, cat, false, true), "bee+cat");
        assert_eq!(click(&mut host, bee, false, true), "cat");
        assert_eq!(click(&mut host, bee, false, false), "bee");
        assert_eq!(click(&mut host, cat, true, false), "bee+berry+cat");
        assert_eq!(click(&mut host, apple, true, false), "apple+bee");
        host.input(InputEvent::ModifiersChanged(KeyModifiers::default()))
            .expect("modifiers change");
        press(&mut host, bee);
        drag(&mut host, cat);
        drag(&mut host, berry);
        release(&mut host, berry);
        assert_eq!(said(&mut host, "said(), v()"), "bee+berry");
        said(&mut host, "s.value = 'cat'; said()");
        for (pressed, expected) in [
            ("ArrowDown", "dog"),
            ("shift+ArrowDown", "dog+egg"),
            ("shift+ArrowDown", "dog+egg+fig"),
            ("shift+ArrowUp", "dog+egg"),
            ("ctrl+a", "apple+bee+berry+cat+dog+egg+fig+goat+hen+ink+jam"),
        ] {
            keys(&mut host, pressed);
            assert_eq!(said(&mut host, "v()"), expected, "{pressed}");
        }
        said(&mut host, "s.value = 'cat'; said()");
        keys(&mut host, "ctrl+ArrowDown ctrl+ArrowDown");
        assert_eq!(said(&mut host, "said()"), "keydown:cat keydown:cat");
        keys(&mut host, "ctrl+Space");
        assert_eq!(said(&mut host, "v()"), "cat+egg");
        keys(&mut host, "Space");
        assert_eq!(said(&mut host, "v()"), "cat");
    }

    fn copied(host: &mut EngineHost, clipboard: &SharedClipboard) -> String {
        clipboard.text.borrow_mut().clear();
        chord(
            host,
            "c",
            KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        );
        clipboard.text.borrow().clone()
    }

    #[test]
    fn a_press_on_what_covers_a_text_field_stays_out_of_the_field() {
        let (mut host, _) = prose_host(
            "<style>body { margin: 0 } textarea { position: absolute; left: 0; top: 0; \
             width: 200px; height: 80px } i { position: absolute; left: 0; top: 0; width: 40px; \
             height: 80px; user-select: none } .through { pointer-events: none }</style>\
             <textarea id=field>some words</textarea><i id=cover></i>",
            320.0,
            120.0,
        );
        let mut focused = |x: f32, clicks: usize| {
            said(&mut host, "document.activeElement.blur()");
            for _ in 0..clicks {
                press(&mut host, (x, 10.0));
                release(&mut host, (x, 10.0));
            }
            said(&mut host, "document.activeElement.id")
        };
        assert_eq!(focused(20.0, 1), "");
        assert_eq!(focused(20.0, 2), "");
        assert_eq!(focused(60.0, 1), "field");
        said(
            &mut host,
            "document.activeElement.blur(); cover.className = 'through'",
        );
        press(&mut host, (20.0, 10.0));
        release(&mut host, (20.0, 10.0));
        assert_eq!(said(&mut host, "document.activeElement.id"), "field");
    }

    const TWO_PARAGRAPHS: &str = "<style>p { margin: 0 0 8px; font-size: 16px; }</style><script>const hidden = 'script text';</script><p>first para</p><p>second line</p>";

    #[test]
    fn a_drag_across_paragraphs_copies_the_rendered_text_and_highlights_both() {
        let (mut host, clipboard) = prose_host(TWO_PARAGRAPHS, 320.0, 120.0);
        let start = word_point(&host, "first", false);
        let end = word_point(&host, "second", true);
        press(&mut host, start);
        drag(&mut host, end);
        release(&mut host, end);
        assert_eq!(copied(&mut host, &clipboard), "first para\nsecond");

        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should resolve");
        assert_eq!(layout.prose_selections.len(), 2);
        let canvas = layout.paint();
        let width = canvas.width() as usize;
        let highlighted_rows = canvas
            .rgba_pixels()
            .chunks_exact(width * 4)
            .enumerate()
            .filter(|(_, row)| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .any(|pixel| pixel[..3] == [170, 205, 238])
            })
            .map(|(row, _)| row as f32)
            .collect::<Vec<_>>();
        assert!(
            highlighted_rows
                .iter()
                .any(|row| (*row - start.1).abs() < 4.0)
        );
        assert!(
            highlighted_rows
                .iter()
                .any(|row| (*row - end.1).abs() < 4.0)
        );
    }

    #[test]
    fn selectstart_fires_before_a_selection_and_can_stop_it() {
        let (mut host, _) = prose_host(
            "<style>body { margin: 0; font: 16px/20px Arial } p { margin: 0 }</style><p id=a>first para</p><p id=b>second <b>line</b></p><p id=n style='user-select: none'>locked</p><button id=u>push</button><p><a href='#x'>link</a></p><input id=i value='field text'><script>
                const out = [];
                let stop = false;
                document.onselectstart = (event) => {
                    const at = event.target;
                    out.push((at.data || at.id || at.nodeName) + '[' + getSelection() + ']');
                    if (stop) event.preventDefault();
                };
                const said = () => out.splice(0).join(' ') + '|' + String(getSelection()).replaceAll('\\n', '/');
            </script>",
            320.0,
            200.0,
        );
        let said = |host: &mut EngineHost, script: &str| {
            host.browser_mut()
                .evaluate_script(&format!("{script}; console.log(said())"))
                .expect("script should run");
            host.browser_mut()
                .console_logs()
                .last()
                .cloned()
                .unwrap_or_default()
        };
        let shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        };
        let control = KeyModifiers {
            control: true,
            ..KeyModifiers::default()
        };
        let first = word_point(&host, "first", false);
        let first = (first.0 + 0.5, first.1);
        let line = word_point(&host, "line", true);

        press(&mut host, first);
        drag(&mut host, line);
        release(&mut host, line);
        assert_eq!(said(&mut host, ""), "first para[]|first para//second line");

        for word in ["push", "link"] {
            let point = word_point(&host, word, false);
            let point = (point.0 + 2.0, point.1);
            press(&mut host, point);
            release(&mut host, point);
            assert_eq!(said(&mut host, ""), "|first para//second line", "{word}");
        }
        press(&mut host, (4.0, 50.0));
        release(&mut host, (4.0, 50.0));
        assert_eq!(said(&mut host, ""), "|first para//second line");

        // a prevented press leaves the selection and its drag selects nothing
        let para = word_point(&host, "para", true);
        said(&mut host, "stop = true; getSelection().removeAllRanges()");
        press(&mut host, first);
        drag(&mut host, line);
        release(&mut host, line);
        assert_eq!(said(&mut host, ""), "first para[]|");
        chord(&mut host, "a", control);
        assert_eq!(said(&mut host, "stop = false"), "BODY[]|");

        // shift extends from the caret, by a press or by a key
        host.input(InputEvent::AdvanceTime(1000))
            .expect("time should pass");
        press(&mut host, first);
        release(&mut host, first);
        assert_eq!(said(&mut host, ""), "first para[]|");
        chord(&mut host, "ArrowRight", shift);
        chord(&mut host, "ArrowRight", shift);
        assert_eq!(said(&mut host, ""), "first para[]|fi");
        host.input(InputEvent::ModifiersChanged(shift))
            .expect("modifiers should be accepted");
        press(&mut host, para);
        release(&mut host, para);
        assert_eq!(said(&mut host, ""), "first para[fi]|first para");
        host.input(InputEvent::ModifiersChanged(KeyModifiers::default()))
            .expect("modifiers should be accepted");

        // a field keeps presses to itself and tells of select all
        said(
            &mut host,
            "getSelection().removeAllRanges(); i.focus(); i.setSelectionRange(2, 2); stop = true; out.length = 0",
        );
        chord(&mut host, "a", control);
        assert_eq!(said(&mut host, "out.push(i.selectionEnd)"), "i[] 2|");
        said(&mut host, "stop = false");
        chord(&mut host, "a", control);
        assert_eq!(
            said(&mut host, "out.push(i.selectionEnd)"),
            "i[] 10|field text"
        );
    }

    #[test]
    fn a_backward_drag_keeps_the_press_point_as_the_anchor() {
        let (mut host, clipboard) = prose_host(TWO_PARAGRAPHS, 320.0, 120.0);
        let anchor = word_point(&host, "second", true);
        press(&mut host, anchor);
        let para = word_point(&host, "para", false);
        drag(&mut host, para);
        assert_eq!(copied(&mut host, &clipboard), "para\nsecond");
        let line_end = word_point(&host, "line", true);
        drag(&mut host, line_end);
        release(&mut host, line_end);
        assert_eq!(copied(&mut host, &clipboard), " line");
    }

    #[test]
    fn repeated_clicks_select_a_word_then_its_block_and_report_the_count() {
        let (mut host, clipboard) = prose_host(
            "<style>p { margin: 0 0 8px; font-size: 16px; }</style><p id='target'>first para</p><p id='status'>idle</p><script>
                const target = document.getElementById('target');
                const status = document.getElementById('status');
                let clicks = '';
                target.addEventListener('click', (event) => { clicks = clicks + event.detail; });
                target.addEventListener('dblclick', (event) => { status.textContent = 'dbl' + event.detail + ':' + clicks; });
            </script>",
            320.0,
            120.0,
        );
        let point = word_point(&host, "para", false);
        let point = (point.0 + 6.0, point.1);
        press(&mut host, point);
        release(&mut host, point);
        press(&mut host, point);
        release(&mut host, point);
        assert_eq!(copied(&mut host, &clipboard), "para");
        let document = host.browser().document().expect("document should exist");
        let status = document
            .borrow()
            .find_element_by_id("status")
            .expect("status should exist");
        assert_eq!(
            document.borrow().element_text_content(status).as_deref(),
            Some("dbl2:12")
        );
        press(&mut host, point);
        release(&mut host, point);
        assert_eq!(copied(&mut host, &clipboard), "first para");

        // a press after the series window starts a fresh single click
        host.input(InputEvent::AdvanceTime(600))
            .expect("clock should advance");
        press(&mut host, point);
        release(&mut host, point);
        assert_eq!(copied(&mut host, &clipboard), "");
    }

    #[test]
    fn a_drag_after_a_double_click_extends_by_whole_words() {
        let (mut host, clipboard) = prose_host(TWO_PARAGRAPHS, 320.0, 120.0);
        let point = word_point(&host, "para", false);
        let point = (point.0 + 6.0, point.1);
        press(&mut host, point);
        release(&mut host, point);
        press(&mut host, point);
        let into_line = word_point(&host, "line", false);
        drag(&mut host, (into_line.0 + 6.0, into_line.1));
        release(&mut host, (into_line.0 + 6.0, into_line.1));
        assert_eq!(copied(&mut host, &clipboard), "para\nsecond line");
    }

    #[test]
    fn shift_arrows_extend_prose_by_characters_words_and_lines() {
        let (mut host, clipboard) = prose_host(TWO_PARAGRAPHS, 320.0, 120.0);
        let point = word_point(&host, "first", false);
        let point = (point.0 + 6.0, point.1);
        press(&mut host, point);
        release(&mut host, point);
        press(&mut host, point);
        release(&mut host, point);
        assert_eq!(copied(&mut host, &clipboard), "first");

        let shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        };
        let word = KeyModifiers {
            shift: true,
            control: !cfg!(target_os = "macos"),
            alt: cfg!(target_os = "macos"),
            ..KeyModifiers::default()
        };
        chord(&mut host, "ArrowRight", shift);
        assert_eq!(copied(&mut host, &clipboard), "first ");
        chord(&mut host, "ArrowRight", word);
        assert_eq!(copied(&mut host, &clipboard), "first para");
        chord(&mut host, "ArrowRight", word);
        chord(&mut host, "End", shift);
        assert_eq!(copied(&mut host, &clipboard), "first para\nsecond line");
        chord(&mut host, "Home", shift);
        assert_eq!(copied(&mut host, &clipboard), "first para");
        chord(&mut host, "ArrowLeft", shift);
        assert_eq!(copied(&mut host, &clipboard), "first par");
    }

    #[test]
    fn a_textarea_wraps_between_words_and_a_press_past_a_line_stays_on_it() {
        let (mut host, _) = prose_host(
            "<style>textarea, input { border: 0; padding: 0; margin: 0; font-size: 16px; line-height: 20px } body { margin: 0 }</style><textarea id='note' style='display: block; width: 100px; height: 100px'>one two three\n\nabcdefghijk</textarea><input style='display: block; width: 120px; text-align: center; padding: 0 10px' value='ab'><input type='password' value='abc'>",
            400.0,
            200.0,
        );
        fn fields(
            layout_box: &crate::layout::LayoutBox,
            found: &mut Vec<crate::layout::LayoutBox>,
        ) {
            if layout_box.control_insets.is_some() {
                found.push(layout_box.clone());
            }
            for child in &layout_box.children {
                fields(child, found);
            }
        }
        let field = |host: &EngineHost, index: usize| {
            let layout = host.browser().layout(host.viewport()).expect("layout");
            let mut found = Vec::new();
            fields(&layout.root, &mut found);
            found.swap_remove(index)
        };
        let lines = |host: &EngineHost, index: usize| {
            let field = field(host, index);
            let mut lines = Vec::<(f32, f32, String)>::new();
            for run in &field.text {
                match lines.last_mut() {
                    Some((y, _, line)) if *y == run.y => line.push_str(&run.text),
                    _ => lines.push((run.y, run.x, run.text.clone())),
                }
            }
            lines
        };
        let note = lines(&host, 0);
        assert_eq!(
            note.iter()
                .map(|line| line.2.trim_end())
                .collect::<Vec<_>>(),
            ["one two", "three", "", "abcdefgh", "ijk"]
        );
        assert_eq!(lines(&host, 1)[0].1, 58.0, "centred between its paddings");
        assert_eq!(lines(&host, 2)[0].2, "\u{2022}\u{2022}\u{2022}");
        press(&mut host, (98.0, 10.0));
        assert_eq!(
            field(&host, 0).control_selection.as_deref().copied(),
            Some((7, 7, false)),
            "ahead of the space the line wrapped at"
        );
    }

    #[test]
    fn a_field_scrolls_to_its_caret_and_back_to_its_start_without_focus() {
        let (mut host, _) = prose_host(
            "<style>textarea, input { display: block; border: 0; margin: 0; font-size: 16px; line-height: 20px } body { margin: 0 }</style><input style='width: 60px; padding: 0 10px' value='abcdefgh'><textarea style='width: 100px; height: 40px; padding: 0; overflow: hidden'>a\nb\nc\nd</textarea>",
            400.0,
            200.0,
        );
        fn scrolled(layout_box: &crate::layout::LayoutBox, found: &mut Vec<(f32, f32)>) {
            if layout_box.control_insets.is_some() {
                found.push(layout_box.scroll_offset);
            }
            for child in &layout_box.children {
                scrolled(child, found);
            }
        }
        let press_key = |host: &mut EngineHost, key: &str, modifiers: KeyModifiers| {
            chord(host, key, modifiers);
            host.render().expect("the frame should paint");
            let layout = host.browser().layout(host.viewport()).expect("layout");
            let mut found = Vec::new();
            scrolled(&layout.root, &mut found);
            found
        };
        let plain = KeyModifiers::default();
        press(&mut host, (15.0, 10.0));
        assert_eq!(press_key(&mut host, "End", plain)[0], (36.0, 0.0));
        assert_eq!(press_key(&mut host, "ArrowLeft", plain)[0], (36.0, 0.0));
        assert_eq!(press_key(&mut host, "Home", plain)[0], (0.0, 0.0));
        press_key(&mut host, "End", plain);
        press(&mut host, (5.0, 25.0));
        let (key, held) = match cfg!(target_os = "macos") {
            true => (
                "ArrowDown",
                KeyModifiers {
                    meta: true,
                    ..plain
                },
            ),
            false => (
                "End",
                KeyModifiers {
                    control: true,
                    ..plain
                },
            ),
        };
        let moved = press_key(&mut host, key, held);
        assert_eq!(moved, [(0.0, 0.0), (0.0, 38.0)]);
    }

    #[test]
    fn copied_text_keeps_the_line_breaks_and_tabs_a_reader_sees() {
        let (mut host, clipboard) = prose_host(
            "<p style='width: 60px'>one two three four</p><pre>fn a() {\n\tlet  b;\n\n}</pre><p style='width: 400px'>five<br><br><br style='display: none'>six\nseven</p>",
            500.0,
            400.0,
        );
        chord(
            &mut host,
            "a",
            KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        );
        assert_eq!(
            copied(&mut host, &clipboard),
            "one two three four\nfn a() {\n\tlet  b;\n\n}\nfive\n\nsix seven"
        );
    }

    #[test]
    fn a_pointer_move_names_the_real_link_whatever_the_page_replaces() {
        let (mut host, _) = prose_host(
            "<base href='https://site.test/dir/'><style>body { margin: 0 } a, p { display: block; height: 20px; margin: 0 }</style>\
             <a href='one?a=1'><b>one</b></a><a>no address</a><a href='https://other.test/'>two</a><p>text</p>\
             <script>\
               const claimed = document.createElement('a');\
               claimed.href = 'https://claimed.test/';\
               document.elementFromPoint = () => claimed;\
               Element.prototype.closest = () => claimed;\
               Object.defineProperty(HTMLAnchorElement.prototype, 'href', { get: () => claimed.href });\
             </script>",
            300.0,
            200.0,
        );
        let mut link_at = |y| {
            let moved = InputEvent::PointerMove { x: 5.0, y };
            host.input(moved).unwrap().link
        };
        assert_eq!(
            link_at(10.0).as_deref(),
            Some("https://site.test/dir/one?a=1")
        );
        assert_eq!(link_at(30.0), None);
        assert_eq!(link_at(50.0).as_deref(), Some("https://other.test/"));
        assert_eq!(link_at(70.0), None);
    }

    #[test]
    fn select_all_without_focus_takes_every_rendered_line() {
        let (mut host, clipboard) = prose_host(TWO_PARAGRAPHS, 320.0, 120.0);
        chord(
            &mut host,
            "a",
            KeyModifiers {
                control: true,
                ..KeyModifiers::default()
            },
        );
        assert_eq!(copied(&mut host, &clipboard), "first para\nsecond line");
    }

    #[test]
    fn dragging_a_resize_grip_writes_the_size_into_the_style_attribute() {
        let (mut host, _) = prose_host(
            "<style>body { margin: 0 } .k { position: absolute; box-sizing: border-box; width: 200px; height: 100px; border: 1px solid; padding: 2px; margin: 0 }</style>\
             <textarea id=a class=k style='left: 10px; top: 10px'></textarea>\
             <textarea id=b style='position: absolute; left: 250px; top: 10px; width: 200px; height: 80px; margin: 0; padding: 2px; border: 1px solid'></textarea>\
             <textarea id=n class=k style='left: 10px; top: 150px; resize: none'></textarea>\
             <textarea id=v class=k style='left: 250px; top: 150px; resize: vertical'></textarea>",
            600.0,
            400.0,
        );
        drag(&mut host, (206.0, 106.0));
        assert_eq!(host.browser().cursor(), crate::css::Cursor::SeResize);
        for (from, to) in [
            ((206.0, 106.0), (256.0, 136.0)),
            ((452.0, 92.0), (492.0, 112.0)),
            ((446.0, 246.0), (486.0, 276.0)),
        ] {
            press(&mut host, from);
            drag(&mut host, to);
            release(&mut host, to);
        }
        assert_eq!(said(&mut host, "document.activeElement.tagName"), "BODY");
        press(&mut host, (206.0, 246.0));
        drag(&mut host, (256.0, 276.0));
        release(&mut host, (256.0, 276.0));
        assert_eq!(
            said(
                &mut host,
                "['a', 'b', 'n', 'v'].map((id) => { const e = document.getElementById(id), r = e.getBoundingClientRect(); return [e.style.width, e.style.height, r.width + 'x' + r.height].join(' '); }).join(' | ') + ' | ' + getComputedStyle(document.getElementById('a')).resize"
            ),
            "250px 130px 250x130 | 240px 100px 246x106 |   200x100 |  130px 200x130 | both"
        );
    }

    #[test]
    fn a_press_on_the_scrollbar_thumb_does_not_select_the_text_beside_it() {
        let (mut host, _) = prose_host(
            "<style>body { margin: 0; } #pane { width: 200px; height: 60px; overflow: auto; } p { margin: 0; font-size: 16px; }</style><div id='pane'><p>one</p><p>two</p><p>three</p><p>four</p><p>five</p><p>six</p></div>",
            320.0,
            120.0,
        );
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should resolve");
        let thumb = (0..200)
            .rev()
            .map(|x| (x as f32 + 0.5, 4.0))
            .find(|(x, y)| layout.thumb_drag_at(*x, *y, Default::default()).is_some())
            .expect("the pane should paint a thumb at its top");
        press(&mut host, thumb);
        let viewport = host.viewport();
        let page_selection = host
            .browser_mut()
            .selected_text(viewport)
            .expect("selection should read");
        assert_eq!(page_selection, "");
    }

    #[test]
    fn transformed_prose_with_length_changing_case_maps_selection_offsets() {
        let (mut host, clipboard) = prose_host(
            "<style>p { margin: 0; font-size: 16px; text-transform: uppercase; }</style><p>straße ǆemo</p>",
            320.0,
            80.0,
        );
        let start = word_point(&host, "STRASSE", false);
        let end = word_point(&host, "ǄEMO", true);
        press(&mut host, start);
        drag(&mut host, end);
        release(&mut host, end);
        assert_eq!(copied(&mut host, &clipboard), "STRASSE ǄEMO");
    }

    #[test]
    fn a_selection_across_inline_elements_keeps_the_spaces_between_them() {
        let (mut host, clipboard) = prose_host(
            "<style>p { margin: 0; font-size: 16px; }</style><p>plain <b>bold</b> tail</p>",
            320.0,
            80.0,
        );
        let start = word_point(&host, "plain", false);
        let end = word_point(&host, "tail", true);
        press(&mut host, start);
        drag(&mut host, end);
        release(&mut host, end);
        assert_eq!(copied(&mut host, &clipboard), "plain bold tail");
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should resolve");
        assert_eq!(layout.prose_selections.len(), 3);
    }

    #[test]
    fn a_devtools_pick_takes_the_click_from_the_page() {
        let browser = Browser::new(bundle(
            r#"<button id="go" style="display: block; width: 80px; height: 24px; margin: 0">run</button><p id="status">idle</p><script>
                for (const kind of ["pointerdown", "pointerup", "click"]) {
                    document.getElementById("go").addEventListener(kind, () => {
                        document.getElementById("status").textContent += " " + kind;
                    });
                }
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 160.0,
                height: 100.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let (outgoing, messages) = std::sync::mpsc::channel();
        host.browser.attach_inspector(1, outgoing);
        let pick = r#"{"id": 1, "method": "Overlay.setInspectMode", "params": {"mode": "searchForNode", "highlightConfig": {}}}"#;
        assert_eq!(host.browser.inspect(1, pick), None);
        let (x, y) = (20.0, 10.0);
        let button = PointerButton::Primary;
        for event in [
            InputEvent::PointerMove { x, y },
            InputEvent::PointerDown { x, y, button },
            InputEvent::PointerUp { x, y, button },
            InputEvent::Click { x, y },
        ] {
            assert!(host.input(event).expect("input should apply").handled);
        }
        fn status(host: &EngineHost) -> Option<String> {
            let document = host.browser().document().expect("document should exist");
            let status = document
                .borrow()
                .find_element_by_id("status")
                .expect("status should exist");
            document.borrow().element_text_content(status)
        }
        assert_eq!(status(&host).as_deref(), Some("idle"));
        assert!(
            messages
                .try_iter()
                .any(|message| message.contains("Overlay.inspectNodeRequested"))
        );
        host.input(InputEvent::Click { x, y })
            .expect("input should apply");
        assert_eq!(status(&host).as_deref(), Some("idle click"));
    }

    #[test]
    fn devtools_mouse_presses_on_drag_regions_forward_region_actions_to_the_window() {
        use crate::devtools::Inbound;

        let browser = Browser::new(bundle(
            r#"<div style="display: flex; width: 200px; height: 32px; -webkit-app-region: drag">
                <div style="width: 120px; height: 32px"></div>
                <button id="btn" style="width: 80px; height: 32px; -webkit-app-region: no-drag; border: 0; padding: 0">x</button>
            </div>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 200.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let (outgoing, messages) = std::sync::mpsc::channel();
        host.browser.attach_inspector(1, outgoing);

        let dispatch =
            |host: &mut EngineHost, id: u64, kind: &str, x: f32, y: f32, click_count: u64| {
                let text = json!({
                    "id": id,
                    "method": "Input.dispatchMouseEvent",
                    "params": {
                        "type": kind,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": click_count,
                    }
                })
                .to_string();
                let (tx, _rx) = mpsc::sync_channel(1);
                let accessibility = a11y::SharedAccessibility::new(tx);
                let event = answer(
                    host,
                    EngineWorkerCommand::Inspector(Inbound::Message { session: 1, text }),
                    &accessibility,
                    &|_| false,
                );
                let reply = messages.try_recv().expect("cdp should receive a reply");
                assert!(reply.contains(&format!(r#""id":{id}"#)), "{reply}");
                assert!(reply.contains(r#""result":{}"#), "{reply}");
                event
            };

        let first = dispatch(&mut host, 1, "mousePressed", 40.0, 16.0, 1);
        assert!(
            matches!(
                first,
                Some(EngineWorkerEvent::Input {
                    request_id: 0,
                    result: Ok(InputResult {
                        region: Some(RegionPress::Move),
                        ..
                    }),
                })
            ),
            "{first:?}"
        );
        assert!(dispatch(&mut host, 2, "mouseReleased", 40.0, 16.0, 1).is_none());

        let second = dispatch(&mut host, 3, "mousePressed", 40.0, 16.0, 2);
        assert!(
            matches!(
                second,
                Some(EngineWorkerEvent::Input {
                    request_id: 0,
                    result: Ok(InputResult {
                        region: Some(RegionPress::ToggleMaximize),
                        ..
                    }),
                })
            ),
            "{second:?}"
        );
        assert!(dispatch(&mut host, 4, "mouseReleased", 40.0, 16.0, 2).is_none());

        // a no-drag control inside the strip does not emit a window region press
        assert!(dispatch(&mut host, 5, "mousePressed", 160.0, 16.0, 2).is_none());

        // after maximizing resizes the viewport, a second double-click on the drag strip restores
        host.input(InputEvent::Resize(Size {
            width: 400.0,
            height: 200.0,
        }))
        .expect("resize should apply");
        let restore_first = dispatch(&mut host, 6, "mousePressed", 40.0, 16.0, 1);
        assert!(
            matches!(
                restore_first,
                Some(EngineWorkerEvent::Input {
                    request_id: 0,
                    result: Ok(InputResult {
                        region: Some(RegionPress::Move),
                        ..
                    }),
                })
            ),
            "{restore_first:?}"
        );
        assert!(dispatch(&mut host, 7, "mouseReleased", 40.0, 16.0, 1).is_none());
        let restore_second = dispatch(&mut host, 8, "mousePressed", 40.0, 16.0, 2);
        assert!(
            matches!(
                restore_second,
                Some(EngineWorkerEvent::Input {
                    request_id: 0,
                    result: Ok(InputResult {
                        region: Some(RegionPress::ToggleMaximize),
                        ..
                    }),
                })
            ),
            "{restore_second:?}"
        );
        assert!(dispatch(&mut host, 9, "mouseReleased", 40.0, 16.0, 2).is_none());
    }

    fn scrollable_host(content_height: u32) -> EngineHost {
        let html = format!(
            r#"<style>#viewport {{ width: 100px; height: 100px; overflow: auto; margin: 0; }} #content {{ width: 50px; height: {content_height}px; margin: 0; }}</style><div id="viewport"><div id="content"></div></div>"#
        );
        let browser = Browser::new(bundle(&html));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("scrollable page should load");
        host.render()
            .expect("initial frame should render")
            .expect("initial frame should exist");
        host
    }

    fn scroll_offset_y(host: &EngineHost) -> f32 {
        let layout = host
            .browser()
            .layout(host.viewport())
            .expect("layout should succeed");
        let content = layout.body().children[0].children[0].node;
        -layout.find_node_boxes(content)[0].rect.y
    }

    #[test]
    fn smooth_scroll_eases_to_exact_target_and_stops_waking() {
        let mut host = scrollable_host(1000);
        assert_eq!(host.next_wake(), None);

        let first = host
            .input(InputEvent::SmoothScroll {
                x: 20.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: 120.0,
            })
            .expect("smooth scroll should succeed");
        assert!(first.handled);
        assert!(first.frame_requested);
        let after_first = scroll_offset_y(&host);
        assert!(
            after_first > 0.0 && after_first < 120.0,
            "first frame should ease partially, got {after_first}"
        );
        assert!(host.next_wake().is_some());

        let mut prev = after_first;
        let mut steps = 0usize;
        while host.next_wake().is_some() {
            let tick = host
                .input(InputEvent::AdvanceTime(16))
                .expect("advance time should succeed");
            assert!(tick.frame_requested);
            let now = scroll_offset_y(&host);
            assert!(
                now > prev,
                "scroll should advance monotonically ({prev} -> {now})"
            );
            prev = now;
            steps += 1;
            assert!(steps < 60, "smooth scroll should settle promptly");
        }
        assert!(steps >= 3, "smooth scroll should span multiple frames");
        assert!((scroll_offset_y(&host) - 120.0).abs() < 1e-3);
        assert_eq!(host.next_wake(), None);

        // once rendered after settling, idle ticks cause zero wakeups and zero dirty frames
        host.render().expect("final frame should render");
        assert!(!host.is_dirty());
        let idle = host
            .input(InputEvent::AdvanceTime(16))
            .expect("idle tick should succeed");
        assert!(!idle.frame_requested);
        assert!(!host.is_dirty());
        assert_eq!(host.next_wake(), None);
    }

    #[test]
    fn a_wheel_turned_on_and_on_moves_a_page_evenly() {
        let mut way = Glide::default();
        let mut steps = Vec::new();
        for frame in 0..180 {
            // a notch every sixth frame of a display at 120 hz
            if frame % 6 == 0 {
                way.add(96.0);
            }
            steps.push(way.take_step(1000.0 / 120.0, 1.5));
        }
        let asked = 96.0 * 30.0;
        assert!((steps.iter().sum::<f32>() + way.left - asked).abs() < 1e-2);
        let steady = &steps[60..];
        let (least, most) = steady
            .iter()
            .fold((f32::MAX, 0.0_f32), |(least, most), &step| {
                (least.min(step), most.max(step))
            });
        assert!(most < least * 1.25, "steps from {least} to {most}");
        // it gets going within two frames, and is where it was asked to be a quarter second later
        assert!(steps[0] > 0.0 && steps[1] > steps[0]);
        let mut rest = 0;
        while way.left != 0.0 {
            way.take_step(1000.0 / 120.0, 1.5);
            rest += 1;
        }
        assert!((12..40).contains(&rest), "{rest} frames");
    }

    #[test]
    fn smooth_scroll_steps_land_on_device_pixels() {
        for scale in [1.0, 1.25, 1.5] {
            let mut host = scrollable_host(1000);
            host.scale = scale;
            host.input(InputEvent::SmoothScroll {
                x: 20.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: 100.0,
            })
            .expect("smooth scroll should succeed");
            while host.next_wake().is_some() {
                let device = scroll_offset_y(&host) * scale;
                assert!(
                    (device - device.round()).abs() < 1e-3,
                    "{device} is between two pixels at {scale}x"
                );
                host.input(InputEvent::AdvanceTime(4))
                    .expect("tick should succeed");
            }
            assert!((scroll_offset_y(&host) - 100.0).abs() < 1e-3);
        }
    }

    #[test]
    fn smooth_scroll_accumulates_and_reverses_cleanly() {
        let mut host = scrollable_host(1000);
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 80.0,
        })
        .expect("first notch should succeed");
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 80.0,
        })
        .expect("second notch should accumulate");

        while host.next_wake().is_some() {
            host.input(InputEvent::AdvanceTime(16))
                .expect("tick should succeed");
        }
        assert!((scroll_offset_y(&host) - 160.0).abs() < 1e-3);

        // start scrolling down, then reverse up mid-flight
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 200.0,
        })
        .expect("downward scroll should start");
        let before_reverse = scroll_offset_y(&host);
        assert!(before_reverse > 160.0);

        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: -60.0,
        })
        .expect("reverse scroll should override stale downward remainder");
        while host.next_wake().is_some() {
            host.input(InputEvent::AdvanceTime(16))
                .expect("reverse tick should succeed");
        }
        let settled = scroll_offset_y(&host);
        assert!(
            (settled - (before_reverse - 60.0)).abs() < 1e-3,
            "reversal should settle at {}, got {settled}",
            before_reverse - 60.0
        );
    }

    #[test]
    fn smooth_scroll_stops_immediately_at_scroll_boundary() {
        let mut host = scrollable_host(160);
        // already at top edge: scrolling up does not start an animation
        let at_top = host
            .input(InputEvent::SmoothScroll {
                x: 20.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: -40.0,
            })
            .expect("top edge scroll should succeed");
        assert!(!at_top.handled);
        assert!(!at_top.frame_requested);
        assert_eq!(host.next_wake(), None);

        // max vertical scroll is 60px; scrolling 500px clamps cleanly and cancels without spinning
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 500.0,
        })
        .expect("overscroll should start");
        let mut ticks = 0usize;
        while host.next_wake().is_some() {
            host.input(InputEvent::AdvanceTime(16))
                .expect("overscroll tick should succeed");
            ticks += 1;
            assert!(ticks < 10, "overscroll must cancel as soon as edge clamps");
        }
        let clamped = scroll_offset_y(&host);
        assert!(
            (clamped - 60.0).abs() < 1e-3,
            "expected clamp at 60.0, got {clamped}"
        );
        assert_eq!(host.next_wake(), None);
    }

    #[test]
    fn smooth_scroll_cancels_on_pointer_down_and_immediate_scroll() {
        let mut host = scrollable_host(1000);
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 200.0,
        })
        .expect("smooth scroll should start");
        let mid = scroll_offset_y(&host);
        assert!(host.next_wake().is_some());

        host.input(InputEvent::PointerDown {
            x: 20.0,
            y: 20.0,
            button: PointerButton::Primary,
        })
        .expect("pointer down should cancel smooth scroll");
        assert_eq!(host.next_wake(), None);
        host.input(InputEvent::AdvanceTime(16))
            .expect("tick after cancel should succeed");
        assert_eq!(scroll_offset_y(&host), mid);

        // immediate scroll also cancels any in-flight smooth scroll
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 200.0,
        })
        .expect("second smooth scroll should start");
        let before_immediate = scroll_offset_y(&host);
        assert!(host.next_wake().is_some());
        host.input(InputEvent::Scroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 10.0,
        })
        .expect("immediate scroll should apply and cancel animation");
        assert_eq!(host.next_wake(), None);
        assert!((scroll_offset_y(&host) - (before_immediate + 10.0)).abs() < 1e-3);
    }

    #[test]
    fn smooth_scroll_honors_reduced_motion_immediately_and_on_toggle() {
        let mut host = scrollable_host(1000);
        let mut prefs = UserPreferences {
            reduced_motion: true,
            ..UserPreferences::default()
        };
        host.input(InputEvent::PreferencesChanged(Box::new(prefs.clone())))
            .expect("preferences update should succeed");

        let result = host
            .input(InputEvent::SmoothScroll {
                x: 20.0,
                y: 20.0,
                delta_x: 0.0,
                delta_y: 120.0,
            })
            .expect("reduced motion scroll should succeed");
        assert!(result.handled);
        assert_eq!(host.next_wake(), None);
        assert!((scroll_offset_y(&host) - 120.0).abs() < 1e-3);

        // disable reduced motion, start easing, then re-enable reduced motion mid-flight
        prefs.reduced_motion = false;
        host.input(InputEvent::PreferencesChanged(Box::new(prefs.clone())))
            .expect("preferences reset should succeed");
        host.input(InputEvent::SmoothScroll {
            x: 20.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: 120.0,
        })
        .expect("smooth scroll should start");
        assert!(scroll_offset_y(&host) < 240.0);
        assert!(host.next_wake().is_some());

        prefs.reduced_motion = true;
        host.input(InputEvent::PreferencesChanged(Box::new(prefs)))
            .expect("toggling reduced motion should flush remaining scroll");
        assert_eq!(host.next_wake(), None);
        assert!((scroll_offset_y(&host) - 240.0).abs() < 1e-3);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn take_host_log_delta(host: &EngineHost, seen: &mut usize) -> String {
        let doc = host.browser().document().expect("document");
        let doc = doc.borrow();
        let node = doc.find_element_by_id("log").expect("log node");
        let full = doc.element_text_content(node).unwrap_or_default();
        let delta = full[*seen..].to_string();
        *seen = full.len();
        delta
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn cdp_dispatch_mouse_ok(host: &mut EngineHost, params: Json) {
        let msg = json!({
            "id": 1,
            "method": "Input.dispatchMouseEvent",
            "params": params,
        })
        .to_string();
        let reply = host
            .automation_call(&msg)
            .expect("dispatchMouseEvent should be handled");
        reply.answer.expect("dispatchMouseEvent should succeed");
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_mouse_modifier_clicks(
        host: &mut EngineHost,
        seen: &mut usize,
        live_shift: KeyModifiers,
    ) {
        // test alt(1), ctrl(2), meta(4), shift(8), and ctrl+shift(10) clicks
        for (bits, expected) in [
            (1u64, "1000"),
            (2, "0100"),
            (4, "0010"),
            (8, "0001"),
            (10, "0101"),
        ] {
            cdp_dispatch_mouse_ok(
                host,
                json!({ "type": "mousePressed", "x": 20, "y": 20, "button": "left", "clickCount": 1, "modifiers": bits }),
            );
            cdp_dispatch_mouse_ok(
                host,
                json!({ "type": "mouseReleased", "x": 20, "y": 20, "button": "left", "clickCount": 1, "modifiers": bits }),
            );
            let logged = take_host_log_delta(host, seen);
            assert_eq!(
                logged,
                format!(
                    "pointerdown:{expected};mousedown:{expected};pointerup:{expected};mouseup:{expected};click:{expected};"
                ),
                "unexpected click log for modifiers={bits}"
            );
            // live modifier state must be restored after every cdp call
            assert_eq!(host.browser().pointer_modifiers(), live_shift);
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_cdp_mouse_move_wheel_and_recovery(
        host: &mut EngineHost,
        seen: &mut usize,
        live_shift: KeyModifiers,
    ) {
        // modified mouse move
        cdp_dispatch_mouse_ok(
            host,
            json!({ "type": "mouseMoved", "x": 25, "y": 25, "modifiers": 3 }),
        );
        assert_eq!(
            take_host_log_delta(host, seen),
            "pointermove:1100;mousemove:1100;"
        );
        assert_eq!(host.browser().pointer_modifiers(), live_shift);

        // ctrl+wheel fires wheel event and preventdefault suppresses scrolling
        cdp_dispatch_mouse_ok(
            host,
            json!({ "type": "mouseWheel", "x": 20, "y": 20, "deltaX": 5, "deltaY": 60, "modifiers": 2 }),
        );
        assert_eq!(take_host_log_delta(host, seen), "wheel:0100:5,60;");
        assert_eq!(scroll_offset_y(host), 0.0);
        assert_eq!(host.browser().pointer_modifiers(), live_shift);

        // shift+wheel fires wheel event and scrolls when not prevented
        cdp_dispatch_mouse_ok(
            host,
            json!({ "type": "mouseWheel", "x": 20, "y": 20, "deltaX": 0, "deltaY": 40, "modifiers": 8 }),
        );
        assert_eq!(take_host_log_delta(host, seen), "wheel:0001:0,40;");
        assert!((scroll_offset_y(host) - 40.0).abs() < 1e-3);

        // float-encoded json modifiers (e.g. 15.0) must decode identically to integers
        cdp_dispatch_mouse_ok(
            host,
            json!({ "type": "mouseMoved", "x": 30, "y": 30, "modifiers": 15.0 }),
        );
        assert_eq!(
            take_host_log_delta(host, seen),
            "pointermove:1111;mousemove:1111;"
        );
        assert_eq!(host.browser().pointer_modifiers(), live_shift);

        // malformed cdp mouse press (missing button) must restore live modifiers on error
        let bad = json!({
            "id": 99,
            "method": "Input.dispatchMouseEvent",
            "params": { "type": "mousePressed", "x": 20, "y": 20, "modifiers": 15 },
        })
        .to_string();
        let bad_reply = host
            .automation_call(&bad)
            .expect("bad dispatchMouseEvent should still reply");
        assert!(bad_reply.answer.is_err());
        assert_eq!(host.browser().pointer_modifiers(), live_shift);

        // subsequent live window click still sees preserved live shift modifier
        host.input(InputEvent::Click { x: 20.0, y: 20.0 })
            .expect("live click should succeed");
        assert_eq!(take_host_log_delta(host, seen), "click:0001;");
    }

    #[test]
    fn cdp_dispatch_mouse_event_plumbs_modifiers_and_preserves_live_state() {
        let browser = Browser::new(bundle(
            r#"<style>
                #box { width: 100px; height: 100px; overflow: auto; margin: 0; }
                #inner { width: 50px; height: 300px; margin: 0; }
            </style>
            <div id="box"><div id="inner"></div></div>
            <p id="log"></p>
            <script>
                const box = document.getElementById("box");
                const log = document.getElementById("log");
                const fmt = (e) => `${e.type}:${e.altKey?1:0}${e.ctrlKey?1:0}${e.metaKey?1:0}${e.shiftKey?1:0}`;
                for (const name of ["pointermove", "mousemove", "pointerdown", "mousedown", "pointerup", "mouseup", "click"]) {
                    box.addEventListener(name, (e) => { log.textContent += fmt(e) + ";"; });
                }
                box.addEventListener("wheel", (e) => {
                    log.textContent += `${fmt(e)}:${e.deltaX},${e.deltaY};`;
                    if (e.ctrlKey) e.preventDefault();
                });
            </script>"#,
        ));
        let mut host = EngineHost::new(
            browser,
            Size {
                width: 120.0,
                height: 120.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("modifier test page should load");

        let mut seen = 0usize;
        // live window holds shift before any cdp call
        let live_shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        };
        host.input(InputEvent::ModifiersChanged(live_shift))
            .expect("live shift should apply");

        assert_cdp_mouse_modifier_clicks(&mut host, &mut seen, live_shift);
        assert_cdp_mouse_move_wheel_and_recovery(&mut host, &mut seen, live_shift);
    }

    #[test]
    fn worker_wait_subtracts_elapsed_time_for_prompt_raf_and_sleeps_when_idle() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // unit checks on next_worker_wait accounting
        assert_eq!(
            next_worker_wait(None, Duration::from_millis(5), None, None),
            None
        );
        assert_eq!(
            next_worker_wait(Some(16), Duration::from_millis(6), None, None),
            Some(Duration::from_millis(10))
        );
        assert_eq!(
            next_worker_wait(Some(16), Duration::from_millis(20), None, None),
            Some(Duration::ZERO)
        );
        assert_eq!(
            next_worker_wait(
                Some(16),
                Duration::from_millis(2),
                Some(Duration::from_millis(5)),
                None,
            ),
            Some(Duration::from_millis(5))
        );
        for timer in [None, Some(1), Some(4000)] {
            let hold = Some(Duration::from_millis(24));
            assert_eq!(
                next_worker_wait(timer, Duration::from_millis(35), None, hold),
                hold
            );
        }

        // live worker runs raf promptly after an immediate dom update, then sleeps with zero wakes
        let wakes = Arc::new(AtomicUsize::new(0));
        let notify = {
            let wakes = wakes.clone();
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::Release);
            })
        };
        let mut received = 0usize;
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 200.0,
                height: 120.0,
            },
            || {
                Ok(Browser::new(bundle(
                    r#"<button id="go" style="display:block;width:120px;height:40px">go</button><p id="status">init</p><script>
                        const status = document.getElementById("status");
                        document.getElementById("go").addEventListener("click", () => {
                            status.textContent = "sync";
                            requestAnimationFrame(() => {
                                requestAnimationFrame(() => {
                                    status.textContent = "raf2";
                                });
                            });
                        });
                    </script>"#,
                )))
            },
            notify,
        )
        .expect("live worker should start");

        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate should queue");
        loop {
            let event = worker.wait().expect("navigate event");
            received += 1;
            if matches!(event, EngineWorkerEvent::Navigated { .. }) {
                break;
            }
        }
        worker.render().expect("initial render");
        loop {
            let event = worker.wait().expect("initial frame event");
            received += 1;
            if matches!(event, EngineWorkerEvent::Frame { .. }) {
                break;
            }
        }

        // wait one frame interval after initial render so the sync render below runs in an open
        // slot right behind the click rather than deferring past both raf ticks under heavy load
        thread::sleep(Duration::from_millis(25));

        // queue click and sync render back-to-back so render runs before raf2 can fire, then send
        // zero commands so the worker must wake itself on its raf timer for raf2
        let click_start = Instant::now();
        worker
            .input(InputEvent::Click { x: 20.0, y: 20.0 })
            .expect("click should queue");
        worker.render().expect("sync render");
        let mut saw_input = false;
        let mut saw_frame = false;
        while !(saw_input && saw_frame) {
            let event = worker.wait().expect("click and sync frame events");
            received += 1;
            match event {
                EngineWorkerEvent::Input { .. } => saw_input = true,
                EngineWorkerEvent::Frame { .. } => saw_frame = true,
                _ => {}
            }
        }

        let wait_start = Instant::now();
        let mut saw_invalidated = false;
        while wait_start.elapsed() < Duration::from_millis(2000) {
            let drained = worker.poll();
            received += drained.len();
            if drained
                .iter()
                .any(|event| matches!(event, EngineWorkerEvent::Invalidated))
            {
                saw_invalidated = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            saw_invalidated,
            "worker must wake itself promptly for raf without incoming commands (elapsed={:?})",
            click_start.elapsed()
        );

        fn has_text(node: &AccessibilityNode, wanted: &str) -> bool {
            node.name == wanted || node.children.iter().any(|child| has_text(child, wanted))
        }
        let raf2_deadline = Instant::now() + Duration::from_millis(1500);
        let mut reached_raf2 = false;
        while !reached_raf2 && Instant::now() < raf2_deadline {
            worker.accessibility_tree().expect("tree request");
            while let Ok(event) = worker.wait() {
                received += 1;
                if let EngineWorkerEvent::Accessibility { tree, .. } = event {
                    reached_raf2 = tree.as_ref().is_some_and(|tree| has_text(tree, "raf2"));
                    break;
                }
            }
            if !reached_raf2 {
                thread::sleep(Duration::from_millis(15));
            }
        }
        assert!(
            reached_raf2,
            "two nested raf callbacks should complete promptly on worker clock"
        );

        // once settled and rendered, the idle worker must not wake again
        worker.render().expect("final render");
        loop {
            let event = worker.wait().expect("final frame event");
            received += 1;
            if matches!(event, EngineWorkerEvent::Frame { .. }) {
                break;
            }
        }
        // send enqueues the event before calling notify so wait for the final frame's paired wake
        let sync_deadline = Instant::now() + Duration::from_millis(500);
        while wakes.load(Ordering::Acquire) < received && Instant::now() < sync_deadline {
            thread::sleep(Duration::from_millis(1));
        }
        assert!(
            wakes.load(Ordering::Acquire) >= received,
            "each delivered event should have a paired wake notification"
        );
        let settled_wakes = wakes.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(120));
        assert_eq!(
            wakes.load(Ordering::Acquire),
            settled_wakes,
            "idle worker must not generate extra wakes once raf completes"
        );
        assert!(
            worker.poll().is_empty(),
            "idle worker must not enqueue events once settled"
        );
        worker.shutdown();
    }

    #[test]
    fn live_worker_wake_always_observes_already_enqueued_event_and_settles() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let (wake_tx, wake_rx) = mpsc::channel();
        let wakes = Arc::new(AtomicUsize::new(0));
        let notify = {
            let wakes = wakes.clone();
            Arc::new(move || {
                wakes.fetch_add(1, Ordering::Release);
                let _ = wake_tx.send(());
            })
        };
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 160.0,
                height: 90.0,
            },
            || Ok(Browser::new(bundle("<p>steady</p>"))),
            notify,
        )
        .expect("live worker should start");

        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate should queue");
        let mut navigated = false;
        while !navigated {
            wake_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("navigate wake");
            let events = worker.poll();
            assert!(
                !events.is_empty(),
                "event must already be readable from poll() when notify() fires"
            );
            navigated = events
                .iter()
                .any(|e| matches!(e, EngineWorkerEvent::Navigated { .. }));
        }
        // settle initial frame so no post-navigation Invalidated wake overlaps the loop below
        worker.render().expect("initial render");
        loop {
            if matches!(worker.wait(), Ok(EngineWorkerEvent::Frame { .. })) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
        let _ = worker.poll();
        while wake_rx.try_recv().is_ok() {}

        for _ in 0..5 {
            worker.render().expect("render should queue");
            wake_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("render wake");
            let events = worker.poll();
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, EngineWorkerEvent::Frame { .. })),
                "frame event must already be readable from poll() when notify() fires"
            );
            while wake_rx.try_recv().is_ok() {}
        }

        let settled = wakes.load(Ordering::Acquire);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(wakes.load(Ordering::Acquire), settled);
        worker.shutdown();
    }

    #[test]
    fn print_options_validation_and_host_pagination_restore_viewport() {
        let bad_dpi = PrintOptions {
            dpi: 10.0,
            ..PrintOptions::default()
        };
        assert!(bad_dpi.validate().is_err());

        let bad_margin = PrintOptions {
            margins_pt: [400.0, 400.0, 400.0, 400.0],
            ..PrintOptions::default()
        };
        assert!(bad_margin.validate().is_err());

        let bad_pages = PrintOptions {
            max_pages: 0,
            ..PrintOptions::default()
        };
        assert!(bad_pages.validate().is_err());

        let mut landscape = PrintOptions::letter();
        landscape.landscape = true;
        assert_eq!(landscape.effective_page_size_pt(), (792.0, 612.0));

        let html = r#"<!doctype html><html><head><title>Print Host</title><style>
            body { margin: 0; }
            .tall { height: 2200px; background: #336699; }
        </style></head><body><div class="tall"></div></body></html>"#;
        let initial_viewport = Size {
            width: 320.0,
            height: 200.0,
        };
        let mut host = EngineHost::with_scale(Browser::new(bundle(html)), initial_viewport, 1.5);
        host.navigate("https://app.ceri.invalid/").expect("nav");

        struct CountingProvider;
        impl PrintProvider for CountingProvider {
            fn render_pdf(&self, document: &PrintDocument) -> Result<Vec<u8>, String> {
                Ok(format!(
                    "pages={} title={}",
                    document.pages.len(),
                    document.title.as_deref().unwrap_or("")
                )
                .into_bytes())
            }
        }

        let mut opts = PrintOptions::a4();
        opts.dpi = 72.0;
        let doc = host.render_print_pages(opts).expect("render print pages");
        assert!(
            doc.pages.len() >= 2,
            "expected multi-page pagination, got {} page(s)",
            doc.pages.len()
        );
        assert_eq!(doc.title.as_deref(), Some("Print Host"));
        assert_eq!(host.viewport(), initial_viewport);
        assert_eq!(host.scale(), 1.5);

        let encoded = host
            .print_pdf(opts, &CountingProvider)
            .expect("print_pdf via provider");
        let text = String::from_utf8(encoded).expect("utf8");
        assert!(text.contains("Print Host"));
        assert!(text.starts_with(&format!("pages={}", doc.pages.len())));
    }

    #[test]
    fn render_print_pages_wires_at_page_first_media_print_and_break_before() {
        let html = r#"<!doctype html><html><head><title>Paged Host</title><style>
            * { margin: 0; padding: 0; box-sizing: border-box; }
            @page { size: 200px 160px; margin: 10px; background: #ffffff; }
            @page :first { margin-top: 40px; }
            .screen-only { height: 120px; background: #e02020; }
            .p1 { display: none; }
            @media print {
                .screen-only { display: none; }
                .p1 { display: block; height: 80px; background: #10a040; }
                .p2 { break-before: page; height: 80px; background: #2040e0; }
            }
        </style></head><body>
            <div class="screen-only"></div>
            <div class="p1"></div>
            <div class="p2"></div>
        </body></html>"#;
        let viewport = Size {
            width: 200.0,
            height: 160.0,
        };
        let mut host = EngineHost::new(Browser::new(bundle(html)), viewport);
        host.navigate("https://app.ceri.invalid/").expect("nav");

        let doc = host
            .render_print_pages(PrintOptions {
                dpi: 96.0,
                ..PrintOptions::a4()
            })
            .expect("render paged print");
        assert_eq!(doc.pages.len(), 2);
        assert_eq!(doc.pages[0].width, 200);
        assert_eq!(doc.pages[0].height, 160);
        assert_eq!(doc.pages[0].paper_size_pt, Some((150.0, 120.0)));
        assert_eq!(doc.pages[0].margins_pt, Some([0.0; 4]));

        let px = |page: &PrintPage, x: u32, y: u32| -> [u8; 3] {
            let at = (y as usize * page.width as usize + x as usize) * 4;
            [page.rgba[at], page.rgba[at + 1], page.rgba[at + 2]]
        };
        // page 0 :first has 40px top margin; green content starts below y=40
        assert_eq!(px(&doc.pages[0], 50, 20), [255, 255, 255]);
        assert!(px(&doc.pages[0], 50, 60)[1] >= 150);
        // page 1 forced break has 10px top margin; blue content starts below y=10
        assert_eq!(px(&doc.pages[1], 50, 5), [255, 255, 255]);
        assert!(px(&doc.pages[1], 50, 30)[2] >= 210);
        // print media guard dropped cleanly
        assert!(!crate::css::is_print_media());
    }

    fn page_running_script(live: bool) -> (EngineWorker, Receiver<Sender<()>>) {
        struct Site(Sender<Sender<()>>);
        impl ResourceProvider for Site {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                if url.path() == "/started" {
                    let (resume, wait) = mpsc::channel();
                    self.0.send(resume).unwrap();
                    wait.recv_timeout(Duration::from_secs(8)).expect("resume");
                    return Ok(Some(Resource::new("text/plain", b"ready".to_vec())));
                }
                if url.path() == "/busy" {
                    let html = format!(
                        "<title>busy</title><script>{SIGNAL_START} for(let n=0;n<10000000;n++){{}} window.finished=true;</script>"
                    );
                    return Ok(Some(Resource::new("text/html", html.into_bytes())));
                }
                Ok(Some(Resource::new(
                    "text/html",
                    b"<title>page</title>".to_vec(),
                )))
            }
        }
        let (signals, started) = mpsc::channel();
        let create = move || {
            Ok(
                Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Site(signals)))
                    .with_web_mode(true),
            )
        };
        let size = Size {
            width: 120.0,
            height: 100.0,
        };
        let mut worker = if live {
            EngineWorker::spawn_live(size, create, Arc::new(|| {}))
        } else {
            EngineWorker::spawn(size, create)
        }
        .unwrap();
        let nav = worker.navigate("https://run.test/first").unwrap();
        wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Navigated { request_id, result } if request_id == nav => {
                Some(result)
            }
            _ => None,
        })
        .unwrap();
        (worker, started)
    }

    const SIGNAL_START: &str = r#"
        const begun = new XMLHttpRequest();
        begun.open("GET", "/started", false);
        begun.send();
    "#;

    #[test]
    fn stop_interrupts_busy_script_and_wasm_and_leaves_the_page_usable() {
        for live in [false, true] {
            let (mut worker, started) = page_running_script(live);
            for task in [
                "try { for(let n=0;n<10000000;n++){} } catch(e) { window.rescued = true }",
                "new WebAssembly.Instance(new WebAssembly.Module(new Uint8Array([
                    0,97,115,109,1,0,0,0,1,4,1,96,0,0,3,2,1,0,7,8,1,4,115,112,105,110,
                    0,0,10,9,1,7,0,3,64,12,0,11,11
                ]))).exports.spin()",
            ] {
                let id = worker
                    .evaluate(format!("(()=>{{ {SIGNAL_START} {task} }})()"))
                    .unwrap();
                let resume = started
                    .recv_timeout(Duration::from_secs(8))
                    .expect("script started");
                worker.stop_loading();
                resume.send(()).unwrap();
                let error = wait_for(&mut worker, |event| match event {
                    EngineWorkerEvent::Evaluated { id: reply, result } if id == reply => {
                        Some(result)
                    }
                    _ => None,
                })
                .unwrap_err();
                assert!(
                    error.contains("interrupt") || error.contains("ended with its thread"),
                    "{error}"
                );
                assert_eq!(
                    worker_script(&mut worker, "typeof window.rescued + ':' + (40 + 2)"),
                    "undefined:42"
                );
            }
            worker.stop_loading();
            assert_eq!(
                worker_script(&mut worker, "for(let i=0;i<50000;i++){}; 42"),
                "42"
            );
            worker.shutdown();
        }
    }

    #[test]
    fn stop_during_initial_scripts_leaves_the_document_responsive() {
        for live in [false, true] {
            let (mut worker, started) = page_running_script(live);
            worker.navigate("https://run.test/busy").unwrap();
            let resume = started
                .recv_timeout(Duration::from_secs(8))
                .expect("script started");
            worker.stop_loading();
            resume.send(()).unwrap();
            assert_eq!(
                worker_script(
                    &mut worker,
                    "location.pathname + ':' + typeof window.finished"
                ),
                "/busy:undefined"
            );
            worker.shutdown();
        }
    }

    #[test]
    fn a_used_page_can_be_asked_to_close_even_when_its_script_is_busy() {
        for live in [false, true] {
            let (mut worker, started) = page_running_script(live);
            worker.evaluate(format!("(()=>{{ {SIGNAL_START} for(let n=0;n<10000000;n++){{}} window.finished=true; }})()")).unwrap();
            let resume = started
                .recv_timeout(Duration::from_secs(8))
                .expect("script started");
            let (tx, agreed) = mpsc::channel();
            worker
                .confirm_close(move |answer| tx.send(answer).unwrap())
                .unwrap();
            resume.send(()).unwrap();
            assert!(agreed.recv_timeout(Duration::from_secs(8)).expect("answer"));
            assert_eq!(
                worker_script(&mut worker, "typeof window.finished"),
                "undefined"
            );
            worker.shutdown();
        }
    }

    #[test]
    fn navigating_and_closing_a_running_page_preempt_its_script() {
        for live in [false, true] {
            let (mut worker, started) = page_running_script(live);
            let busy = format!("(()=>{{ {SIGNAL_START} for(let n=0;n<10000000;n++){{}} }})()");
            worker.evaluate(&busy).unwrap();
            let resume = started
                .recv_timeout(Duration::from_secs(8))
                .expect("script started");
            let next = worker.navigate("https://run.test/next").unwrap();
            resume.send(()).unwrap();
            wait_for(&mut worker, |event| match event {
                EngineWorkerEvent::Navigated { request_id, result } if request_id == next => {
                    Some(result)
                }
                _ => None,
            })
            .unwrap();
            assert_eq!(
                worker_script(&mut worker, "for(let i=0;i<50000;i++){}; location.pathname"),
                "/next"
            );
            worker.evaluate(&busy).unwrap();
            let resume = started
                .recv_timeout(Duration::from_secs(8))
                .expect("script started");
            let alive = worker.shutdown();
            resume.send(()).unwrap();
            wait_for_exit(alive);
        }
    }

    #[test]
    fn a_drag_behind_a_busy_script_keeps_the_start_and_latest_positions() {
        let (mut worker, started) = page_running_script(true);
        worker
            .evaluate(format!(
                r#"
            window.positions=[];
            for(const type of ['pointermove','pointerdown','pointerup','mousemove']) {{
                window.addEventListener(type, e=>positions.push(
                    [e.type,e.clientX,e.buttons,e.pressure,e.which].join(':')
                ));
            }}
            {SIGNAL_START}
        "#
            ))
            .unwrap();
        let resume = started
            .recv_timeout(Duration::from_secs(8))
            .expect("script started");
        let (y, button) = (23., PointerButton::Primary);
        worker
            .input(InputEvent::PointerDown { x: 15., y, button })
            .unwrap();
        for x in [24., 38., 57., 78.] {
            worker.input(InputEvent::PointerMove { x, y }).unwrap();
        }
        worker
            .input(InputEvent::PointerUp { x: 78., y, button })
            .unwrap();
        for x in [80., 91.] {
            worker.input(InputEvent::PointerMove { x, y }).unwrap();
        }
        resume.send(()).unwrap();
        let got = worker_script(&mut worker, "positions.join('|')");
        assert_eq!(
            got,
            concat!(
                "pointerdown:15:1:0.5:1|",
                "pointermove:24:1:0.5:0|mousemove:24:1::1|",
                "pointermove:38:1:0.5:0|mousemove:38:1::1|",
                "pointermove:78:1:0.5:0|mousemove:78:1::1|",
                "pointerup:78:0:0:1|pointermove:91:0:0:0|mousemove:91:0::0"
            )
        );
        worker.shutdown();
    }

    #[test]
    fn queued_positions_keep_their_time_while_a_handler_is_busy() {
        let (mut worker, started) = page_running_script(true);
        worker_script(
            &mut worker,
            &format!(
                r#"
                window.times = [];
                addEventListener('pointerdown', e => {{
                    times.push(e.timeStamp);
                    {SIGNAL_START}
                    times.push(new Event('ready').timeStamp);
                }});
                for (const name of ['mousedown', 'pointermove', 'mousemove', 'pointerup', 'mouseup'])
                    addEventListener(name, e => times.push(e.timeStamp));
                "#
            ),
        );
        let (y, button) = (23., PointerButton::Primary);
        worker
            .input(InputEvent::PointerDown { x: 15., y, button })
            .unwrap();
        let resume = started.recv_timeout(Duration::from_secs(8)).expect("press");
        worker.input(InputEvent::PointerMove { x: 24., y }).unwrap();
        thread::sleep(Duration::from_millis(12));
        worker.input(InputEvent::PointerMove { x: 38., y }).unwrap();
        worker
            .input(InputEvent::PointerUp { x: 38., y, button })
            .unwrap();
        thread::sleep(Duration::from_millis(12));
        resume.send(()).unwrap();
        let times = worker_script(&mut worker, "JSON.stringify(times)");
        worker.shutdown();
        let [
            down,
            created,
            mouse_down,
            a,
            mouse_a,
            b,
            mouse_b,
            up,
            mouse_up,
        ]: [f64; 9] = serde_json::from_str(&times).unwrap();
        assert_eq!([down, a, b, up], [mouse_down, mouse_a, mouse_b, mouse_up]);
        assert!(
            down <= a && a + 8.0 <= b && b <= up && up + 8.0 <= created,
            "{times}"
        );
    }

    #[test]
    fn a_drag_already_queued_at_a_frame_boundary_updates_the_next_frame() {
        queued_drag(false);
    }

    #[test]
    fn wake_and_render_requests_do_not_split_a_visible_drag() {
        queued_drag(true);
    }

    #[test]
    fn a_queued_press_reaches_the_frame_while_continuous_clicks_still_let_it_paint() {
        let (mut worker, started) = page_running_script(true);
        worker
            .evaluate(format!(
                r#"
            window.order = [];
            addEventListener("pointermove", e => order.push(e.clientX));
            addEventListener("pointerdown", () => order.push("down"));
            addEventListener("pointerup", () => order.push("up"));
            requestAnimationFrame(() => order.push("paint"));
            {SIGNAL_START}
        "#
            ))
            .unwrap();
        let resume = started
            .recv_timeout(Duration::from_secs(8))
            .expect("script");
        let (y, button) = (23., PointerButton::Primary);
        worker.input(InputEvent::PointerMove { x: 15., y }).unwrap();
        worker
            .input(InputEvent::PointerDown { x: 15., y, button })
            .unwrap();
        for x in [24., 38., 57.] {
            worker.input(InputEvent::PointerMove { x, y }).unwrap();
        }
        worker.render().unwrap();
        worker.input(InputEvent::PointerMove { x: 78., y }).unwrap();
        worker
            .input(InputEvent::PointerUp { x: 78., y, button })
            .unwrap();
        for _ in 0..6 {
            worker
                .input(InputEvent::PointerDown { x: 78., y, button })
                .unwrap();
            worker
                .input(InputEvent::PointerUp { x: 78., y, button })
                .unwrap();
        }
        std::thread::sleep(Duration::from_millis(35));
        resume.send(()).unwrap();
        let order = worker_script(&mut worker, "order.join(',')");
        worker.shutdown();
        let (before, after) = order.split_once("paint").unwrap();
        assert!(before.starts_with("15,down,24,38,57,78,up,"), "{order}");
        assert!(after.contains("down,up"), "{order}");
    }

    fn queued_drag(visible: bool) {
        let (mut worker, started) = page_running_script(true);
        let frame = |worker: &mut EngineWorker, id| {
            wait_for(worker, |event| match event {
                EngineWorkerEvent::Frame { request_id, result } if request_id == id => {
                    Some(result.unwrap())
                }
                _ => None,
            })
        };
        worker_script(
            &mut worker,
            &format!(
                r#"
                window.order = [];
                addEventListener('pointerdown', () => {{
                    order.push('down');
                    requestAnimationFrame(() => order.push('paint'));
                    {SIGNAL_START}
                }});
                addEventListener('pointermove', e => order.push(e.clientX));
                addEventListener('pointerup', () => order.push('up'));
                "#
            ),
        );
        if visible {
            let first = worker.render().unwrap();
            frame(&mut worker, first).expect("first frame");
        }
        let (y, button) = (23., PointerButton::Primary);
        worker
            .input(InputEvent::PointerDown { x: 15., y, button })
            .unwrap();
        let resume = started
            .recv_timeout(Duration::from_secs(8))
            .expect("pointer down");
        for x in [24., 38.] {
            worker.input(InputEvent::PointerMove { x, y }).unwrap();
        }
        let next = visible.then(|| {
            worker.commands.try_send(EngineWorkerCommand::Wake).unwrap();
            worker.render().unwrap()
        });
        for x in [57., 78.] {
            worker.input(InputEvent::PointerMove { x, y }).unwrap();
        }
        worker
            .input(InputEvent::PointerUp { x: 78., y, button })
            .unwrap();
        // hold the handler until the next animation frame is due
        std::thread::sleep(Duration::from_millis(35));
        resume.send(()).unwrap();
        if let Some(next) = next {
            frame(&mut worker, next);
        }
        worker.input(InputEvent::AdvanceTime(24)).unwrap();
        let order = worker_script(&mut worker, "order.join(',')");
        worker.shutdown();
        assert_eq!(order, "down,24,38,78,up,paint");
    }

    #[test]
    fn stop_interrupts_chains_of_short_microtasks() {
        let (mut worker, started) = page_running_script(true);
        worker
            .evaluate(format!(
                "(()=>{{ {SIGNAL_START}
            window.count=0;
            function again() {{ if(++count<100000) queueMicrotask(again) }}
            again();
        }})()"
            ))
            .unwrap();
        let resume = started
            .recv_timeout(Duration::from_secs(8))
            .expect("script started");
        worker.stop_loading();
        resume.send(()).unwrap();
        assert_eq!(
            worker_script(&mut worker, "count > 0 && count < 100000"),
            "true"
        );
        worker.shutdown();
    }

    #[test]
    fn a_full_queue_cannot_prevent_a_tab_from_closing() {
        let (mut worker, started) = page_running_script(true);
        worker
            .evaluate(format!(
                "(()=>{{ {SIGNAL_START} for(let n=0;n<10000000;n++){{}} }})()"
            ))
            .unwrap();
        let resume = started
            .recv_timeout(Duration::from_secs(8))
            .expect("script started");
        while worker.evaluate("0").is_ok() {}
        let alive = worker.shutdown();
        resume.send(()).unwrap();
        wait_for_exit(alive);
    }

    fn wait_for_exit(alive: Arc<AtomicBool>) {
        let start = Instant::now();
        while alive.load(Ordering::Acquire) {
            assert!(
                start.elapsed() < Duration::from_secs(8),
                "worker stayed open"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn worker_web_mode_supports_history_evaluate_user_css_and_scroll() {
        struct WebPages;
        impl ResourceProvider for WebPages {
            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = match url.path() {
                    "/one" => {
                        "<title>One</title><style>body{margin:0;background:#ffffff}</style><div style='height:400px'>1</div>"
                    }
                    "/two" => {
                        "<title>Two</title><style>body{margin:0;background:#eeeeee}</style><div style='height:400px'>2</div>"
                    }
                    _ => "<title>Other</title>",
                };
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let (wake_tx, _wake_rx) = mpsc::channel();
        let notify = Arc::new(move || {
            let _ = wake_tx.send(());
        });
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 120.0,
                height: 100.0,
            },
            || {
                Ok(
                    Browser::with_resource_provider(ResourceBundle::default(), Rc::new(WebPages))
                        .with_web_mode(true)
                        .with_see_through(true),
                )
            },
            notify,
        )
        .expect("worker spawns");

        let wait_nav = |worker: &EngineWorker, expected_url: &str| loop {
            match worker.wait().expect("event") {
                EngineWorkerEvent::NavigationChanged {
                    url,
                    title,
                    can_back,
                    can_forward,
                    scroll,
                    ..
                } => {
                    assert_eq!(url, expected_url);
                    return (title, can_back, can_forward, scroll);
                }
                _ => continue,
            }
        };

        worker.navigate("https://site.test/one").expect("nav 1");
        let (title1, back1, fwd1, _) = wait_nav(&worker, "https://site.test/one");
        assert_eq!(title1.as_deref(), Some("One"));
        assert!(!back1);
        assert!(!fwd1);

        worker.navigate("https://site.test/two").expect("nav 2");
        let (title2, back2, fwd2, _) = wait_nav(&worker, "https://site.test/two");
        assert_eq!(title2.as_deref(), Some("Two"));
        assert!(back2);
        assert!(!fwd2);

        worker.go_back().expect("back");
        let (title_b, back_b, fwd_b, _) = wait_nav(&worker, "https://site.test/one");
        assert_eq!(title_b.as_deref(), Some("One"));
        assert!(!back_b);
        assert!(fwd_b);

        worker.go_forward().expect("forward");
        let (title_f, back_f, fwd_f, _) = wait_nav(&worker, "https://site.test/two");
        assert_eq!(title_f.as_deref(), Some("Two"));
        assert!(back_f);
        assert!(!fwd_f);

        worker.reload().expect("reload");
        let (title_r, _, _, _) = wait_nav(&worker, "https://site.test/two");
        assert_eq!(title_r.as_deref(), Some("Two"));

        let eval_id = worker.evaluate("10 + 32").expect("eval");
        loop {
            match worker.wait().expect("eval event") {
                EngineWorkerEvent::Evaluated { id, result } => {
                    assert_eq!(id, eval_id);
                    assert_eq!(result, Ok("42".to_string()));
                    break;
                }
                _ => continue,
            }
        }

        worker
            .set_user_css(Some("body { background: #112233 !important; }".to_string()))
            .expect("user css");
        worker.set_scroll(0.0, 50.0).expect("set scroll");
        worker.render().expect("render");
        loop {
            if let EngineWorkerEvent::Frame {
                result: Ok(Some(frame)),
                ..
            } = worker.wait().expect("frame")
            {
                let stride = frame.canvas.width() as usize;
                let px = &frame.canvas.rgba_pixels()[(5 * stride + 5) * 4..][..4];
                assert_eq!(px, &[17, 34, 51, 255]);
                break;
            }
        }
        worker.shutdown();
    }

    #[test]
    fn worker_wave1_zoom_muted_console_metrics_and_dom_tree() {
        struct Wave1Site;
        impl ResourceProvider for Wave1Site {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let html = r#"<!doctype html><html><head><title>W1</title></head>
                    <body style="margin:0;background:#224466;"><section id="app"><p>ok</p></section>
                    <script>console.warn('worker-warn');</script></body></html>"#;
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let mut worker = EngineWorker::spawn(
            Size {
                width: 120.0,
                height: 80.0,
            },
            || {
                Ok(
                    Browser::with_resource_provider(ResourceBundle::default(), Rc::new(Wave1Site))
                        .with_web_mode(true),
                )
            },
        )
        .expect("spawn wave1 worker");

        worker.navigate("https://w1.test/").expect("nav");
        worker.set_muted(true).expect("mute");
        worker.set_zoom(1.5).expect("zoom");
        let render_id = worker.render().expect("render");
        let metrics_id = worker.query_metrics().expect("metrics");
        let dom_id = worker.query_dom(4).expect("dom");

        let mut saw_console = false;
        let mut saw_metrics = false;
        let mut saw_dom = false;
        let mut saw_frame = false;
        while !(saw_console && saw_metrics && saw_dom && saw_frame) {
            match worker.wait().expect("event") {
                EngineWorkerEvent::Console { level, message } => {
                    if level == "warn" && message.contains("worker-warn") {
                        saw_console = true;
                    }
                }
                EngineWorkerEvent::Frame {
                    request_id,
                    result: Ok(Some(frame)),
                } if request_id == render_id => {
                    assert_eq!(frame.canvas.width(), 120);
                    assert_eq!(frame.canvas.height(), 80);
                    saw_frame = true;
                }
                EngineWorkerEvent::Metrics { id, json } if id == metrics_id => {
                    let parsed: serde_json::Value = serde_json::from_str(&json).expect("metrics");
                    assert_eq!(parsed["zoom"].as_f64(), Some(1.5));
                    assert!(parsed["frameCount"].as_u64().unwrap_or(0) >= 1);
                    saw_metrics = true;
                }
                EngineWorkerEvent::DomTree { id, json } if id == dom_id => {
                    assert!(json.contains("\"section\""));
                    saw_dom = true;
                }
                _ => {}
            }
        }
        assert!(worker.is_alive());
        worker.trim_memory().expect("trim memory");
        worker.shutdown();
    }

    #[test]
    fn a_render_that_keeps_failing_is_not_asked_for_again_at_once() {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 100.0,
                height: 80.0,
            },
            || Ok(Browser::new(bundle("<p>never loaded</p>"))),
            Arc::new(|| {}),
        )
        .expect("spawn the page");
        // a host renders whenever the worker says the page is stale
        worker.render().expect("send render");
        let until = Instant::now() + Duration::from_millis(600);
        let mut failures = 0;
        while Instant::now() < until {
            for event in worker.poll() {
                match event {
                    EngineWorkerEvent::Invalidated => {
                        worker.render().expect("send render");
                    }
                    EngineWorkerEvent::Frame { result: Err(_), .. } => failures += 1,
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        assert!(failures > 0, "a page with nothing loaded cannot render");
        assert!(failures <= 2, "rendered {failures} times in 600 ms");
    }

    #[test]
    fn a_panic_under_compiled_script_fails_its_page_and_spares_another() {
        struct Panicking;
        impl crate::ScriptDialogs for Panicking {
            fn alert(&self, _title: &str, message: &str) {
                panic!("alert {message}");
            }
            fn confirm(&self, _title: &str, _message: &str) -> bool {
                false
            }
            fn prompt(&self, _title: &str, _message: &str, _default: &str) -> Option<String> {
                None
            }
        }
        let viewport = Size {
            width: 100.0,
            height: 80.0,
        };
        let mut other = EngineWorker::spawn_live(
            viewport,
            || Ok(Browser::new(bundle("<p id='out'>still here</p>"))),
            Arc::new(|| {}),
        )
        .expect("spawn the other page");
        other
            .navigate("https://app.ceri.invalid/")
            .expect("send nav");
        let mut failing = EngineWorker::spawn_live(
            viewport,
            || {
                Ok(Browser::new(bundle(
                    "<script>
                    function hot(i) { if (i === 3000) alert('from compiled code'); return i; }
                    function drive() { let s = 0; for (let i = 0; i < 4000; i++) s += hot(i); return s; }
                    drive();
                    </script>",
                ))
                .with_script_dialogs(Rc::new(Panicking)))
            },
            Arc::new(|| {}),
        )
        .expect("spawn the failing page");
        failing
            .navigate("https://app.ceri.invalid/")
            .expect("send nav");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut failed = false;
        while !failed && std::time::Instant::now() < deadline {
            failed = failing.poll().iter().any(|event| {
                matches!(
                    event,
                    EngineWorkerEvent::Failed(NavigationError::Script(message))
                        if message.contains("alert from compiled code")
                )
            });
            thread::sleep(Duration::from_millis(10));
        }
        assert!(failed, "the failing page should report its panic");
        let request = other
            .evaluate("document.getElementById('out').textContent")
            .expect("send evaluate");
        let mut answer = None;
        while answer.is_none() && std::time::Instant::now() < deadline {
            answer = other.poll().into_iter().find_map(|event| match event {
                EngineWorkerEvent::Evaluated { id, result } if id == request => Some(result),
                _ => None,
            });
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(answer, Some(Ok("still here".to_string())));
        assert!(other.is_alive());
        other.shutdown();
    }

    #[test]
    fn worker_reports_panic_via_failed_event_and_clears_alive_flag() {
        let (tx, rx) = mpsc::channel();
        let panic_notify = Arc::new(move || {
            let _ = tx.send(());
        });
        struct PanicSite;
        impl ResourceProvider for PanicSite {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                panic!("boom inside worker");
            }
        }
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 100.0,
                height: 80.0,
            },
            || {
                Ok(Browser::with_resource_provider(
                    ResourceBundle::default(),
                    Rc::new(PanicSite),
                ))
            },
            panic_notify,
        )
        .expect("spawn panic worker");
        assert!(worker.is_alive());
        worker
            .navigate("https://app.ceri.invalid/missing")
            .expect("send nav");
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut events = Vec::new();
        while std::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let _ = rx.recv_timeout(remaining);
            events.extend(worker.poll());
            if events.iter().any(|ev| {
                matches!(
                    ev,
                    EngineWorkerEvent::Failed(NavigationError::Script(msg)) if msg.contains("boom inside worker")
                )
            }) {
                break;
            }
        }
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                EngineWorkerEvent::Failed(NavigationError::Script(msg)) if msg.contains("boom inside worker")
            )),
            "expected Failed event with panic message, got {events:?}"
        );
        for _ in 0..40 {
            if !worker.is_alive() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!worker.is_alive());
        assert_eq!(worker.render().unwrap_err(), "engine worker is unavailable");
    }

    #[test]
    fn wave6_live_worker_renders_first_frame_promptly_after_slow_nav() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        struct SlowSite;
        impl ResourceProvider for SlowSite {
            fn provide(&self, _url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                thread::sleep(Duration::from_millis(250));
                let html = r#"<!doctype html><html><body>
                <div id="ticks">0</div>
                <script>
                    let n = 0;
                    setInterval(() => {
                        n += 1;
                        document.getElementById("ticks").textContent = String(n);
                    }, 10);
                </script>
                </body></html>"#;
                Ok(Some(Resource::new("text/html", html.as_bytes().to_vec())))
            }
        }

        let (wake_tx, _wake_rx) = mpsc::channel();
        let notify = Arc::new(move || {
            let _ = wake_tx.send(());
        });
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 160.0,
                height: 120.0,
            },
            || {
                Ok(
                    Browser::with_resource_provider(ResourceBundle::default(), Rc::new(SlowSite))
                        .with_see_through(true),
                )
            },
            notify,
        )
        .expect("worker should start");

        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for Navigated");
            if worker
                .poll()
                .iter()
                .any(|e| matches!(e, EngineWorkerEvent::Navigated { .. }))
            {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        worker.render().expect("render");
        let frame = loop {
            assert!(Instant::now() < deadline, "timed out waiting for Frame");
            if let Some(frame) = worker.poll().into_iter().find_map(|e| match e {
                EngineWorkerEvent::Frame {
                    result: Ok(Some(frame)),
                    ..
                } => Some(frame),
                _ => None,
            }) {
                break frame;
            }
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(frame.viewport.width, 160.0);
        worker.shutdown();
    }

    // a page whose script keeps its thread busy while hundreds of requests are answered
    #[derive(Clone)]
    struct BusySite;

    impl ResourceProvider for BusySite {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            Ok(None)
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }

        fn provide_response(
            &self,
            request: &crate::ResourceRequest,
        ) -> Result<Option<crate::ResourceResponse>, NavigationError> {
            let (kind, body) = match request.url().path() {
                "/" => (
                    "text/html",
                    "<p>busy</p><script>
                    let got = 0;
                    setTimeout(() => {
                        for (let n = 0; n < 300; n++) fetch('/data' + n).then(() => got++);
                        const until = Date.now() + 1500;
                        while (Date.now() < until);
                    }, 0);
                    </script>",
                ),
                _ => ("text/plain", "data"),
            };
            let resource = Resource::new(kind, body.as_bytes().to_vec());
            Ok(Some(crate::ResourceResponse::from_resource(resource)))
        }
    }

    #[test]
    fn answers_from_other_threads_leave_room_for_what_the_window_asks() {
        let view = Size {
            width: 160.0,
            height: 120.0,
        };
        let page = || {
            let resources = ResourceBundle::default();
            Ok(Browser::with_resource_provider(resources, Rc::new(BusySite)).with_web_mode(true))
        };
        let mut worker = EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker");
        worker.navigate("https://busy.test/").expect("navigate");
        worker.render().expect("render");
        // the requests are all answered by now, and the script still has the thread
        thread::sleep(Duration::from_millis(1000));
        let mut asked = Vec::new();
        for _ in 0..20 {
            asked.push(worker.evaluate("got").expect("room in the queue"));
        }
        let started = Instant::now();
        let mut last = String::new();
        while last != "300" || !asked.is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{last} {asked:?}"
            );
            for event in worker.poll() {
                if let EngineWorkerEvent::Evaluated { id, result } = event {
                    asked.retain(|asked| *asked != id);
                    last = result.expect("a count");
                }
            }
            if asked.is_empty() && last != "300" {
                asked.push(worker.evaluate("got").expect("room in the queue"));
            }
            thread::sleep(Duration::from_millis(5));
        }
        worker.shutdown();
    }

    // a page with a script that takes a while and runs once the page is parsed
    struct DeferredSite;

    impl ResourceProvider for DeferredSite {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let (kind, body) = match url.path() {
                "/slow.js" => (
                    "text/javascript",
                    "log.push(document.readyState, document.body.style.color);
                    const until = Date.now() + 700;
                    while (Date.now() < until);
                    document.body.style.background = 'rgb(0, 0, 255)';
                    setTimeout(() => {
                        const until = Date.now() + 500;
                        while (Date.now() < until);
                        document.body.style.background = 'rgb(0, 255, 0)';
                    });",
                ),
                "/part.js" => (
                    "text/javascript",
                    "{ const until = Date.now() + 100; while (Date.now() < until); }
                    parts++;
                    document.body.style.background = `rgb(0, ${parts}, 0)`;",
                ),
                "/parts" => (
                    "text/html",
                    "<head><script>let parts = 0; let loaded = 0;
                    addEventListener('load', () => loaded = parts);
                    setTimeout(() => window.ticked = parts, 300);</script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    <script defer src='/part.js'></script><script defer src='/part.js'></script>
                    </head><body style='margin: 0; background: rgb(255, 0, 0)'>",
                ),
                _ => (
                    "text/html",
                    "<head><script>const log = [];
                    for (const kind of ['DOMContentLoaded', 'load'])
                        addEventListener(kind, () => log.push(kind));</script>
                    <script defer src='/slow.js'></script></head>
                    <body style='margin: 0; background: rgb(255, 0, 0)'>
                    <a href='/next' style='display: block; height: 50px'>next</a>
                    <script>document.body.style.color = 'red'</script>",
                ),
            };
            Ok(Some(Resource::new(kind, body.as_bytes().to_vec())))
        }
    }

    fn deferred_worker() -> EngineWorker {
        let view = Size {
            width: 100.0,
            height: 100.0,
        };
        let page = || {
            let resources = ResourceBundle::default();
            Ok(
                Browser::with_resource_provider(resources, Rc::new(DeferredSite))
                    .with_web_mode(true),
            )
        };
        EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker")
    }

    #[track_caller]
    fn wait_for<T>(worker: &mut EngineWorker, pick: impl Fn(EngineWorkerEvent) -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            assert!(started.elapsed() < Duration::from_secs(20), "no answer");
            if let Some(found) = worker.poll().into_iter().find_map(&pick) {
                return found;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn corner(event: EngineWorkerEvent) -> Option<[u8; 3]> {
        match event {
            EngineWorkerEvent::Frame {
                result: Ok(Some(frame)),
                ..
            } => {
                let pixels = frame.canvas.rgba_pixels();
                let at = pixels.len() - 4;
                Some([pixels[at], pixels[at + 1], pixels[at + 2]])
            }
            _ => None,
        }
    }

    #[test]
    fn reading_a_loading_page_keeps_its_timers_running_while_a_script_downloads() {
        #[derive(Clone)]
        struct Site(Arc<Mutex<mpsc::Receiver<()>>>);

        impl ResourceProvider for Site {
            fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
                Some(Arc::new(self.clone()))
            }

            fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
                let (kind, body) = if url.path() == "/story.js" {
                    let _ = self.0.lock().unwrap().recv_timeout(Duration::from_secs(5));
                    ("text/javascript", "document.title = 'story'")
                } else {
                    (
                        "text/html",
                        "<script>setTimeout(() => document.title = 'timer', 50)</script>
                    <script defer src='/story.js'></script><body>news",
                    )
                };
                Ok(Some(Resource::new(kind, body.as_bytes().to_vec())))
            }
        }

        let (send, receive) = mpsc::channel();
        let view = Size {
            width: 120.0,
            height: 100.0,
        };
        let page = move || {
            let site = Site(Arc::new(Mutex::new(receive)));
            Ok(
                Browser::with_resource_provider(Default::default(), Rc::new(site))
                    .with_web_mode(true),
            )
        };
        let mut worker = EngineWorker::spawn_live(view, page, Arc::new(|| {})).unwrap();
        worker.navigate("https://defer.test/").unwrap();
        worker.evaluate("document.readyState").unwrap();
        let read = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        });
        assert_eq!(read.as_deref(), Ok("interactive"));
        let title = |event| match event {
            EngineWorkerEvent::NavigationChanged { title, .. } => title,
            _ => None,
        };
        assert_eq!(wait_for(&mut worker, title), "timer");
        send.send(()).unwrap();
        assert_eq!(wait_for(&mut worker, title), "story");
        worker.shutdown();
    }

    #[test]
    fn a_page_is_drawn_before_its_deferred_scripts_run() {
        let mut worker = deferred_worker();
        worker.navigate("https://defer.test/").expect("navigate");
        worker.render().expect("render");
        assert_eq!(wait_for(&mut worker, corner), [255, 0, 0]);
        wait_for(&mut worker, |event| {
            matches!(event, EngineWorkerEvent::Invalidated).then_some(())
        });
        worker.render().expect("render");
        assert_eq!(wait_for(&mut worker, corner), [0, 0, 255]);
        worker.evaluate("log.join()").expect("evaluate");
        let log = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        });
        assert_eq!(log.as_deref(), Ok("interactive,red,DOMContentLoaded,load"));
        worker.shutdown();
    }

    #[test]
    fn a_page_is_drawn_and_its_timers_run_between_its_deferred_scripts() {
        let mut worker = deferred_worker();
        worker
            .navigate("https://defer.test/parts")
            .expect("navigate");
        worker.render().expect("render");
        assert_eq!(wait_for(&mut worker, corner), [255, 0, 0]);
        let mut greens = Vec::new();
        while greens.last() != Some(&12) {
            wait_for(&mut worker, |event| {
                matches!(event, EngineWorkerEvent::Invalidated).then_some(())
            });
            worker.render().expect("render");
            greens.push(wait_for(&mut worker, corner)[1]);
        }
        assert!(greens.len() > 1, "{greens:?}");
        worker
            .evaluate("[parts, loaded, ticked < 12].join()")
            .expect("evaluate");
        let read = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        });
        assert_eq!(read.as_deref(), Ok("12,12,true"));
        worker.shutdown();
    }

    #[test]
    fn reading_progress_does_not_run_the_rest_of_a_loading_page() {
        let mut worker = deferred_worker();
        worker.navigate("https://defer.test/parts").unwrap();
        worker.render().unwrap();
        worker
            .evaluate_current("parts < 12 && loaded === 0")
            .unwrap();
        let reply = |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        };
        assert_eq!(wait_for(&mut worker, reply).as_deref(), Ok("true"));
        worker.evaluate("[parts, loaded].join()").unwrap();
        assert_eq!(wait_for(&mut worker, reply).as_deref(), Ok("12,12"));
        worker.shutdown();
    }

    #[test]
    fn deferred_scripts_run_when_no_frame_is_asked_for_or_the_page_is_read() {
        let mut worker = deferred_worker();
        worker.navigate("https://defer.test/").expect("navigate");
        worker.evaluate("log.length").expect("evaluate");
        let read = |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        };
        assert_eq!(wait_for(&mut worker, read).as_deref(), Ok("4"));
        worker
            .navigate("https://defer.test/again")
            .expect("navigate");
        thread::sleep(Duration::from_millis(2500));
        let started = Instant::now();
        worker.evaluate("log.length").expect("evaluate");
        assert_eq!(wait_for(&mut worker, read).as_deref(), Ok("4"));
        assert!(started.elapsed() < Duration::from_millis(600));
        worker.shutdown();
    }

    struct CrowdedSite;

    impl ResourceProvider for CrowdedSite {
        fn provide(&self, _: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let page = "<body style='margin: 0; background: rgb(255, 0, 0)'><script>
                let left = 150;
                const work = () => {
                    const until = Date.now() + 20;
                    while (Date.now() < until);
                    left--;
                };
                for (let n = 0; n < 150; n++) setTimeout(work);
                </script>";
            Ok(Some(Resource::new("text/html", page.as_bytes().to_vec())))
        }
    }

    #[test]
    fn a_page_with_much_to_do_is_drawn_and_answers_in_between() {
        let page = || {
            let resources = ResourceBundle::default();
            Ok(
                Browser::with_resource_provider(resources, Rc::new(CrowdedSite))
                    .with_web_mode(true),
            )
        };
        let view = Size {
            width: 100.0,
            height: 100.0,
        };
        let mut worker = EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker");
        worker.navigate("https://busy.test/").expect("navigate");
        // the page is at work by the time its window asks
        thread::sleep(Duration::from_millis(600));
        worker.render().expect("render");
        assert_eq!(wait_for(&mut worker, corner), [255, 0, 0]);
        worker.evaluate("left > 0").expect("evaluate");
        let busy = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        });
        assert_eq!(busy.as_deref(), Ok("true"));
        worker.shutdown();
    }

    // a page whose font takes a while
    #[derive(Clone, Default)]
    struct FontSite(Arc<Mutex<usize>>);

    impl ResourceProvider for FontSite {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            let (kind, body) = match url.path() {
                "/slow.woff2" | "/other.woff2" => {
                    *self.0.lock().unwrap() += 1;
                    let font = include_bytes!("../tests/fixtures/fonts/ceri-test.woff2");
                    ("font/woff2", font.to_vec())
                }
                "/script" => ("text/html", b"<body></body>".to_vec()),
                "/block" | "/swap" | "/optional" => (
                    "text/html",
                    format!(
                        "<style>@font-face {{ font-family: Slow; font-display: {}; src: url(/slow.woff2) }}
                        body {{ margin: 0; background: white; color: black; font: 20px Slow }}</style>
                        <span id=letters>A A</span>",
                        &url.path()[1..]
                    )
                    .into_bytes(),
                ),
                "/" => (
                    "text/html",
                    b"<style>
                    @font-face { font-family: Slow; font-display: swap; src: url(/slow.woff2) }
                    @font-face { font-family: Slow; font-weight: 700; src: url(/slow.woff2) }
                    </style><body style='margin: 0; background: rgb(255, 0, 0)'>
                    <span id=text style='font: 20px Slow'>A A</span>
                    <script>
                    const width = () => text.getBoundingClientRect().width;
                    const log = [];
                    addEventListener('load', () => log.push('load', width()));
                    log.push(width(), document.fonts.status);
                    const face = Array.from(document.fonts)[0];
                    log.push(face.status);
                    let single, group;
                    const ready=document.fonts.ready;
                    const events=[];
                    document.fonts.onloading=e=>events.push(e.type,e.fontfaces.length);
                    document.fonts.addEventListener('loadingdone',e=>events.push(
                      e.type,e.fontfaces.length,e instanceof FontFaceSetLoadEvent,e.target===document.fonts,
                      Object.isFrozen(e.fontfaces),e.fontfaces.includes(face),document.fonts.status));
                    ready.then(() => log.push('ready', width()));
                    </script>"
                        .to_vec(),
                ),
                _ => return Ok(None),
            };
            Ok(Some(Resource::new(kind, body)))
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }
    }

    fn font_worker(site: FontSite) -> EngineWorker {
        let page = move || {
            let resources = ResourceBundle::default();
            Ok(Browser::with_resource_provider(resources, Rc::new(site)).with_web_mode(true))
        };
        let view = Size {
            width: 100.0,
            height: 100.0,
        };
        EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker")
    }

    fn worker_script(worker: &mut EngineWorker, script: &str) -> String {
        let sent = worker.evaluate(script).expect("evaluate");
        wait_for(worker, |event| match event {
            EngineWorkerEvent::Evaluated { id, result } if id == sent => Some(result),
            _ => None,
        })
        .expect("script result")
    }

    #[test]
    fn a_worker_reports_the_end_of_loading_after_the_page_is_shown() {
        let site = FontSite::default();
        let arrives = site.0.clone();
        let mut worker = font_worker(site);
        let blocked = arrives.lock().unwrap();
        let state = |event| match event {
            EngineWorkerEvent::PageLoading(loading) => Some(loading),
            _ => None,
        };
        worker.navigate("https://font.test/").unwrap();
        assert!(wait_for(&mut worker, state));
        assert_eq!(
            worker_script(&mut worker, "document.readyState"),
            "interactive"
        );
        drop(blocked);
        assert!(!wait_for(&mut worker, state));
        assert_eq!(
            worker_script(&mut worker, "document.readyState"),
            "complete"
        );
        worker.shutdown();
    }

    #[test]
    fn removing_a_sheet_does_not_strand_its_ready_promise() {
        let site = FontSite::default();
        let arrives = site.0.clone();
        let mut worker = font_worker(site);
        let blocked = arrives.lock().unwrap();
        worker.navigate("https://font.test/script").unwrap();
        let during = worker_script(
            &mut worker,
            r#"
          const el=document.createElement('span');
          el.style.font='20px Slow';el.textContent='AA';
          const style=document.createElement('style');
          document.head.append(style);document.body.append(el);
          const fs=document.fonts;
          const before=fs.ready;
          style.textContent='@font-face{font-family:Slow;src:url(/slow.woff2)}';
          const trace=[];
          const a=fs.ready;
          a.then(()=>trace.push('first'));
          style.remove();
          void el.offsetWidth;
          const b=fs.ready;
          b.then(()=>trace.push('second'));
          [before!==a,a===b].join()
        "#,
        );
        drop(blocked);
        assert_eq!(during, "true,true");
        let start = Instant::now();
        loop {
            let report = worker_script(&mut worker, "trace.join()");
            if report == "first,second" {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(12), "{report}");
            std::thread::yield_now();
        }
        worker.shutdown();
    }

    #[test]
    fn text_waits_for_its_font_as_font_display_asks() {
        // whether letters show while their font is on its way, and whether they are set in it when
        // that takes a fifth of a second
        for (display, shown, taken) in [
            ("block", false, true),
            ("swap", true, true),
            ("optional", true, false),
        ] {
            let site = FontSite::default();
            let arrives = site.0.clone();
            let mut worker = font_worker(site);
            let blocked = arrives.lock().unwrap();
            let started = Instant::now();
            let address = format!("https://font.test/{display}");
            worker.navigate(&address).expect("navigate");
            let width = "String(letters.offsetWidth)";
            let before = worker_script(&mut worker, width);
            let inked = |event| match event {
                EngineWorkerEvent::Frame {
                    result: Ok(frame), ..
                } => Some(frame.map(|frame| {
                    let (pixels, _) = frame.canvas.rgba_pixels().as_chunks::<4>();
                    pixels.iter().any(|pixel| pixel[0] < 128)
                })),
                _ => None,
            };
            worker.render().expect("render");
            let now = wait_for(&mut worker, inked);
            // after three seconds letters no longer wait unseen
            if started.elapsed() < Duration::from_millis(2500) {
                assert_eq!(now, Some(shown), "{display}");
            }
            thread::sleep(Duration::from_millis(200));
            drop(blocked);
            while worker_script(&mut worker, "document.fonts.status") != "loaded" {
                assert!(started.elapsed() < Duration::from_secs(20), "{display}");
            }
            let after = worker_script(&mut worker, width);
            assert_eq!(after != before, taken, "{display}");
            let mut now = now;
            while now != Some(true) {
                assert!(started.elapsed() < Duration::from_secs(20), "{display}");
                worker.render().expect("render");
                now = wait_for(&mut worker, inked).or(now);
            }
            worker.shutdown();
        }
    }

    #[test]
    fn text_is_drawn_while_its_font_is_on_its_way() {
        let site = FontSite::default();
        let arrives = site.0.clone();
        let mut worker = font_worker(site);
        let blocked = arrives.lock().unwrap();
        worker.navigate("https://font.test/").expect("navigate");
        let picture = |event| match event {
            EngineWorkerEvent::Frame {
                result: Ok(Some(frame)),
                ..
            } => Some(frame.canvas.rgba_pixels().to_vec()),
            _ => None,
        };
        let initial = worker_script(&mut worker, "log.join()");
        let pending = worker_script(
                &mut worker,
                "face.load().then(f => single = f === face);
                 document.fonts.load('20px Slow', 'A').then(fs => group = fs.length === 1 && fs[0] === face);
                 [face.status, document.fonts.status, single, group].join()",
        );
        // evaluating a script also requests a repaint, so draw after both reads
        worker.render().expect("render");
        let before = wait_for(&mut worker, picture);
        drop(blocked);
        assert_eq!(initial, "36,loading,loading");
        assert_eq!(pending, "loading,loading,,");
        let started = Instant::now();
        // the window may have been told of it before, so it asks until there is something new
        let drawn = |event| match event {
            EngineWorkerEvent::Frame {
                result: Ok(frame), ..
            } => Some(frame.map(|frame| frame.canvas.rgba_pixels().to_vec())),
            _ => None,
        };
        loop {
            worker.render().expect("render");
            let now = wait_for(&mut worker, drawn);
            if now.is_some_and(|now| now != before) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(20));
        }
        let log = loop {
            let log = worker_script(&mut worker, "log.join()");
            if log.contains("load,") && log.contains("ready,") {
                break log;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{log}");
        };
        assert_eq!(log, "36,loading,loading,load,30,ready,30");
        assert_eq!(
            worker_script(
                &mut worker,
                "events.concat(ready===document.fonts.ready).join()"
            ),
            "loading,0,loadingdone,1,true,true,true,true,loaded,true"
        );
        assert_eq!(
            worker_script(&mut worker, "[face.status, single, group].join()"),
            "loaded,true,true"
        );
        worker.shutdown();
    }

    #[test]
    fn script_fonts_can_finish_after_leaving_the_set_and_try_the_next_source() {
        let site = FontSite::default();
        let arrives = site.0.clone();
        let mut worker = font_worker(site);
        let blocked = arrives.lock().unwrap();
        worker.navigate("https://font.test/script").unwrap();
        let pending = worker_script(
            &mut worker,
            "const set = document.fonts;
             const face = new FontFace('Chosen', 'url(/slow.woff2)');
             const other = new FontFace('Other', 'url(/slow.woff2)', {sizeAdjust:'125%'});
             const spare = new FontFace('Spare', 'url(/missing), url(/other.woff2)');
             const chosen = [];
             set.add(face);
             const first = face.status;
             set.load('20px Chosen', 'A').then(pair => chosen.push(pair[0] === face));
             const same = face.loaded === face.load();
             set.delete(face);
             other.load().then(f => chosen.push(f === other));
             spare.load().then(f => chosen.push(f === spare));
             [first, same, set.size, face.status, spare.status].join()",
        );
        drop(blocked);
        assert_eq!(pending, "unloaded,true,0,loading,loading");
        let started = Instant::now();
        loop {
            let state = worker_script(&mut worker, "[face.status, spare.status, ...chosen].join()");
            if state == "loaded,loaded,true,true,true" {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "{state}");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(*arrives.lock().unwrap(), 2);
        worker.shutdown();
    }

    // a page with a video that comes once it is let through and turns out to be missing
    #[derive(Clone, Default)]
    struct VideoSite(Arc<AtomicBool>);

    impl ResourceProvider for VideoSite {
        fn provide(&self, url: &AppUrl) -> Result<Option<Resource>, NavigationError> {
            if url.path() != "/" {
                let asked = Instant::now();
                while !self.0.load(Ordering::Acquire) && asked.elapsed() < Duration::from_secs(10) {
                    thread::sleep(Duration::from_millis(5));
                }
                return Ok(None);
            }
            let body = "<video id=clip src='/clip.mp4'></video><script>
                let turns = 0;
                let failed = '';
                setInterval(() => turns++, 20);
                clip.onerror = () => failed = 'error ' + clip.error.code;
                </script>";
            let body = body.as_bytes().to_vec();
            Ok(Some(Resource::new("text/html", body)))
        }

        fn shared(&self) -> Option<Arc<dyn ResourceProvider + Send + Sync>> {
            Some(Arc::new(self.clone()))
        }
    }

    #[test]
    fn a_page_goes_on_while_its_video_is_on_its_way() {
        let site = VideoSite::default();
        let arrives = site.0.clone();
        let page = move || {
            let resources = ResourceBundle::default();
            Ok(Browser::with_resource_provider(resources, Rc::new(site)).with_web_mode(true))
        };
        let view = Size {
            width: 100.0,
            height: 100.0,
        };
        let mut worker = EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker");
        let started = Instant::now();
        worker.navigate("https://video.test/").expect("navigate");
        let mut wait_until = |script: &str| loop {
            worker.evaluate(script).expect("evaluate");
            let answer = wait_for(&mut worker, |event| match event {
                EngineWorkerEvent::Evaluated { result, .. } => Some(result),
                _ => None,
            });
            let answer = answer.expect("an answer");
            if !answer.is_empty() {
                break answer;
            }
            assert!(started.elapsed() < Duration::from_secs(20), "{script}");
            thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(wait_until("failed || (turns < 5 ? '' : 'runs')"), "runs");
        arrives.store(true, Ordering::Release);
        assert_eq!(wait_until("failed"), "error 4");
        worker.shutdown();
    }

    #[test]
    fn a_busy_page_runs_one_turn_a_frame() {
        let page = || {
            let mut resources = ResourceBundle::default();
            let body = "<body><script>
                let turns = 0;
                requestAnimationFrame(function turn() {
                    turns++;
                    const until = performance.now() + 30;
                    while (performance.now() < until);
                    document.body.style.background = `rgb(0, 0, ${turns})`;
                    requestAnimationFrame(turn);
                });
                </script>";
            resources.insert("/", "text/html", body).expect("a page");
            Ok(Browser::new(resources))
        };
        let view = Size {
            width: 100.0,
            height: 100.0,
        };
        let mut worker = EngineWorker::spawn_live(view, page, Arc::new(|| {})).expect("a worker");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        worker.render().expect("render");
        let started = Instant::now();
        let mut frames = 0;
        while started.elapsed() < Duration::from_millis(1500) {
            for event in worker.poll() {
                match event {
                    EngineWorkerEvent::Invalidated => {
                        worker.render().expect("render");
                    }
                    EngineWorkerEvent::Frame { .. } => frames += 1,
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
        worker.evaluate("turns").expect("evaluate");
        let turns = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { result, .. } => Some(result),
            _ => None,
        });
        let turns = turns.expect("a count").parse::<u32>().expect("a count");
        assert!(frames >= 5, "{frames}");
        assert!(turns <= frames + frames / 2 + 3, "{turns} {frames}");
        worker.shutdown();
    }

    #[test]
    fn one_wake_is_queued_however_much_work_arrives() {
        let (commands, queue) = mpsc::sync_channel(2);
        let wakes = Wakes::default();
        (0..5).for_each(|_| wakes.send(&commands));
        let wake = queue.try_recv().ok();
        assert!(matches!(wake, Some(EngineWorkerCommand::Wake)));
        assert!(queue.try_recv().is_err());
        assert!(wakes.take(wake.as_ref()));
        assert!(!wakes.take(None));
        // work that finds the queue full is seen with whichever command is taken next
        for request_id in 0..2 {
            commands
                .try_send(EngineWorkerCommand::Render { request_id })
                .expect("room");
        }
        wakes.send(&commands);
        assert!(wakes.take(queue.try_recv().ok().as_ref()));
        wakes.send(&commands);
        assert_eq!(queue.try_iter().count(), 2);
    }

    #[test]
    fn wave8_inspect_node_json_and_worker_event() {
        let mut resources = ResourceBundle::default();
        resources
            .insert(
                "/",
                "text/html",
                r#"<!doctype html><html><body style="margin:0"><div id="target" data-kind="box" style="margin:4px 8px; border:2px solid #000; padding:6px 10px; width:100px; height:40px; color:#ff0000">hi</div></body></html>"#,
            )
            .expect("insert");
        let mut browser = Browser::new(resources);
        browser.set_viewport(
            Size {
                width: 320.0,
                height: 200.0,
            },
            1.0,
        );
        browser.navigate("https://app.ceri.invalid/").expect("nav");
        let _ = browser.paint(Size {
            width: 320.0,
            height: 200.0,
        });
        let tree: serde_json::Value =
            serde_json::from_str(&browser.dom_tree_json(6)).expect("tree json");

        fn find_id(node: &serde_json::Value, target_id: &str) -> Option<u64> {
            if node["attrs"]["id"].as_str() == Some(target_id) {
                return node["id"].as_u64();
            }
            node["children"]
                .as_array()?
                .iter()
                .find_map(|child| find_id(child, target_id))
        }
        let target_node_id = find_id(&tree, "target").expect("target node id");
        let inspected: serde_json::Value =
            serde_json::from_str(&browser.inspect_node_json(target_node_id))
                .expect("inspected json");
        assert_eq!(inspected["id"].as_u64(), Some(target_node_id));
        assert_eq!(inspected["tag"].as_str(), Some("div"));
        assert_eq!(inspected["attrs"]["data-kind"].as_str(), Some("box"));
        assert_eq!(
            inspected["boxModel"]["margin"],
            serde_json::json!([4.0, 8.0, 4.0, 8.0])
        );
        assert_eq!(
            inspected["boxModel"]["border"],
            serde_json::json!([2.0, 2.0, 2.0, 2.0])
        );
        assert_eq!(
            inspected["boxModel"]["padding"],
            serde_json::json!([6.0, 10.0, 6.0, 10.0])
        );
        assert_eq!(inspected["boxModel"]["width"].as_f64(), Some(100.0));
        assert_eq!(inspected["boxModel"]["height"].as_f64(), Some(40.0));
        let computed = inspected["computed"].as_array().expect("computed array");
        assert!(computed.iter().any(|pair| {
            pair[0].as_str() == Some("display") && pair[1].as_str() == Some("block")
        }));
        assert_eq!(browser.inspect_node_json(u64::MAX), "null");

        let mut worker = EngineWorker::spawn(
            Size {
                width: 320.0,
                height: 200.0,
            },
            || {
                let mut res = ResourceBundle::default();
                res.insert(
                    "/",
                    "text/html",
                    "<html><body><p id='p'>ok</p></body></html>",
                )
                .expect("insert");
                Ok(Browser::new(res))
            },
        )
        .expect("worker");
        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let mut dom_id = None;
        for _ in 0..200 {
            for ev in worker.poll() {
                if matches!(ev, EngineWorkerEvent::Navigated { .. }) {
                    worker.query_dom(4).expect("query dom");
                } else if let EngineWorkerEvent::DomTree { json, .. } = ev {
                    let parsed: serde_json::Value = serde_json::from_str(&json).expect("dom json");
                    dom_id = find_id(&parsed, "p");
                }
            }
            if dom_id.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let p_id = dom_id.expect("p node id");
        let req = worker.inspect_node(p_id).expect("inspect request");
        let mut got = None;
        for _ in 0..200 {
            for ev in worker.poll() {
                if let EngineWorkerEvent::NodeInspected { id, json } = ev
                    && id == req
                {
                    got = Some(json);
                }
            }
            if got.is_some() {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let node_json: serde_json::Value =
            serde_json::from_str(&got.expect("NodeInspected")).expect("json");
        assert_eq!(node_json["tag"].as_str(), Some("p"));
        worker.shutdown();
    }

    #[test]
    fn live_worker_delivers_first_frame_before_zero_delay_timer() {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 240.0,
                height: 160.0,
            },
            || {
                let mut res = ResourceBundle::default();
                res.insert(
                    "/",
                    "text/html",
                    "<html><body><p id='p'>initial</p><script>setTimeout(() => { document.getElementById('p').textContent = 'updated'; }, 0);</script></body></html>",
                )
                .expect("insert");
                Ok(Browser::new(res))
            },
            Arc::new(|| {}),
        )
        .expect("spawn_live");
        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let mut got_first_frame = false;
        let mut saw_updated = false;
        for _ in 0..200 {
            for ev in worker.poll() {
                match ev {
                    EngineWorkerEvent::Navigated { .. } => {
                        let _ = worker.render();
                    }
                    EngineWorkerEvent::Invalidated => {
                        let _ = worker.render();
                    }
                    EngineWorkerEvent::Frame {
                        result: Ok(Some(_)),
                        ..
                    } => {
                        if !got_first_frame {
                            got_first_frame = true;
                            let _ = worker
                                .evaluate("document.getElementById('p').textContent".to_string());
                        }
                    }
                    EngineWorkerEvent::Evaluated {
                        result: Ok(text), ..
                    } if text == "updated" => {
                        saw_updated = true;
                    }
                    _ => {}
                }
            }
            if got_first_frame && saw_updated {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got_first_frame, "first frame must render without stalling");
        assert!(
            saw_updated,
            "zero-delay timer should still fire after first frame"
        );
        worker.shutdown();
    }

    #[test]
    fn a_live_tick_runs_animation_frames_once_and_timers_by_the_clock() {
        let mut host = EngineHost::new(
            Browser::new(bundle(
                "<script>globalThis.frames = 0; globalThis.timers = 0;\
                 const stamps = [];\
                 const frame = t => {\
                     frames++; stamps.push(t, document.timeline.currentTime);\
                     requestAnimationFrame(frame);\
                 };\
                 requestAnimationFrame(frame);\
                 requestAnimationFrame(t => { frames += 100; stamps.push(t); });\
                 setInterval(() => timers++, 20);</script>",
            )),
            Size {
                width: 160.0,
                height: 80.0,
            },
        );
        host.navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let seen = |host: &mut EngineHost| {
            host.browser_mut()
                .evaluate_script("frames + ',' + timers")
                .expect("the script should run")
        };
        host.tick(100).expect("a tick should run");
        assert_eq!(seen(&mut host), "101,5");
        assert_eq!(host.evaluate("stamps.join()").unwrap(), "100,100,100");
        // the frame requested during a late frame waits for the next refresh
        host.tick(1).expect("a tick should run");
        assert_eq!(seen(&mut host), "101,5");
        host.tick(15).expect("a tick should run");
        assert_eq!(seen(&mut host), "102,5");
        assert_eq!(
            host.evaluate("stamps.join()").unwrap(),
            "100,100,100,116,116"
        );
        host.input(InputEvent::AdvanceTime(100))
            .expect("the clock should advance");
        assert_eq!(seen(&mut host), "108,10");
    }

    #[test]
    fn a_timer_in_an_idle_window_fires_when_it_is_due_by_the_clocks_script_reads() {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 240.0,
                height: 160.0,
            },
            || {
                Ok(Browser::new(bundle(
                    "<p>idle</p><script>const now = performance.now(), date = Date.now(); let fired = 'waiting'; setTimeout(() => { fired = [performance.now() - now, Date.now() - date].map((gone) => gone >= 799 && gone < 1200).join(); }, 800);</script>",
                )))
            },
            Arc::new(|| {}),
        )
        .expect("a live worker");
        worker
            .navigate("https://app.ceri.invalid/")
            .expect("navigate");
        let mut asked = None;
        let mut answer = String::new();
        let began = std::time::Instant::now();
        while answer.is_empty() && began.elapsed().as_secs() < 10 {
            for event in worker.poll() {
                match event {
                    EngineWorkerEvent::Navigated { .. } => {
                        worker.render().expect("render");
                    }
                    EngineWorkerEvent::Evaluated {
                        id,
                        result: Ok(text),
                    } if Some(id) == asked => answer = text,
                    _ => {}
                }
            }
            // asking wakes the page, so it is asked once and after the timer is due
            if asked.is_none() && began.elapsed().as_millis() > 1500 {
                asked = worker.evaluate("fired".to_string()).ok();
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        worker.shutdown();
        assert_eq!(answer, "true,true");
    }

    #[test]
    fn advancing_a_live_worker_skips_intervals_missed_during_script_execution() {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 240.0,
                height: 160.0,
            },
            || Ok(Browser::new(bundle("<p>timers</p>"))),
            Arc::new(|| {}),
        )
        .unwrap();
        worker.navigate("https://app.ceri.invalid/").unwrap();
        wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Navigated { result, .. } => Some(result.unwrap()),
            _ => None,
        });
        worker
            .evaluate(
                "let ticks = 0, atTimeout = -1;
                 const timer = setInterval(() => ticks++, 1);
                 const until = performance.now() + 80;
                 while (performance.now() < until) {}
                 setTimeout(() => { clearInterval(timer); atTimeout = ticks; }, 0);",
            )
            .unwrap();
        worker.input(InputEvent::AdvanceTime(250)).unwrap();
        let asked = worker.evaluate("atTimeout").unwrap();
        let count = wait_for(&mut worker, |event| match event {
            EngineWorkerEvent::Evaluated { id, result } if id == asked => Some(result.unwrap()),
            _ => None,
        });
        worker.shutdown();
        assert_eq!(count, "1");
    }

    #[test]
    fn live_worker_explicit_advance_time_settles_delayed_timers_and_renders() {
        let mut worker = EngineWorker::spawn_live(
            Size {
                width: 240.0,
                height: 160.0,
            },
            || {
                let mut res = ResourceBundle::default();
                res.insert(
                    "/",
                    "text/html",
                    "<html><body><p id='p'>early</p><script>setTimeout(() => { document.getElementById('p').textContent = 'revealed'; }, 650);</script></body></html>",
                )
                .expect("insert");
                Ok(Browser::new(res))
            },
            Arc::new(|| {}),
        )
        .expect("spawn_live");
        worker.navigate("https://app.ceri.invalid/").expect("nav");
        let mut frame1 = false;
        let mut settled_req = None;
        let mut settled_frame = false;
        let mut eval_req = None;
        let mut revealed = false;
        for _ in 0..200 {
            for ev in worker.poll() {
                match ev {
                    EngineWorkerEvent::Navigated { .. } => {
                        let _ = worker.render();
                    }
                    EngineWorkerEvent::Frame {
                        request_id,
                        result: Ok(Some(_)),
                    } => {
                        if !frame1 {
                            frame1 = true;
                            for step in [250u64, 250, 250] {
                                let _ = worker.input(InputEvent::AdvanceTime(step));
                            }
                            settled_req = worker.render().ok();
                            eval_req = worker
                                .evaluate("document.getElementById('p').textContent".to_string())
                                .ok();
                        } else if Some(request_id) == settled_req {
                            settled_frame = true;
                        }
                    }
                    EngineWorkerEvent::Evaluated {
                        id,
                        result: Ok(text),
                    } if Some(id) == eval_req && text == "revealed" => {
                        revealed = true;
                    }
                    _ => {}
                }
            }
            if settled_frame && revealed {
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            frame1 && settled_frame,
            "initial and settled frames must land"
        );
        assert!(
            revealed,
            "explicit AdvanceTime steps should reach 650ms reveal"
        );
        worker.shutdown();
    }

    #[test]
    fn pages_nested_without_end_still_render() {
        let render = |source: String| {
            let mut host = EngineHost::new(
                Browser::new(bundle(&source)),
                Size {
                    width: 320.0,
                    height: 180.0,
                },
            );
            host.navigate("https://app.ceri.invalid/")
                .expect("page should load");
            host.render()
                .expect("the page should render")
                .expect("a frame should be present");
        };
        // the stack a page's own thread has
        thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(move || {
                render(
                    r#"<main></main><script>
                        let at = document.querySelector("main");
                        for (let i = 0; i < 3000; i++) at = at.appendChild(document.createElement("div"));
                    </script>"#
                        .to_string(),
                );
            })
            .expect("a thread should start")
            .join()
            .expect("the page should not end the thread");
    }
}
