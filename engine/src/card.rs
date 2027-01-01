// windows whose parts the graphics card keeps and puts together. one thread has the card to
// itself: whoever makes pixels hands them over from a thread of its own, and a window is drawn
// again once its display is ready for another frame, so a page that moves reaches the screen
// while the rest of the program is busy. a picture that scrolls leaves its pixels where they are
// in the card's memory and only what came into view is sent there

use crate::paint::Moved;
use crate::presenter::{
    BUFFER_COUNT, LatencyWaitableHandle, coalesce_rects, compile_hlsl, composition_device,
    create_device, failed, swapchain_for_canvas,
};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, RECT, WAIT_EVENT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{IDCompositionDevice, IDCompositionTarget};
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateEventW, CreateWaitableTimerExW, INFINITE,
    SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{Interface, s};

type Box4 = [u32; 4];

// a handle to the card's thread, which ends with the last of them
#[derive(Clone)]
pub struct Card(Arc<Kept>);

struct Kept(Arc<Line>);

impl Drop for Kept {
    fn drop(&mut self) {
        self.0.send(Command::End);
    }
}

// what reaches the card's thread
struct Line {
    // known once the thread has one, or cannot have any
    device: OnceLock<Result<Device, String>>,
    // none once the thread is gone, after which everything has to be made again on another
    commands: Mutex<Option<VecDeque<Command>>>,
    sent: Waited,
    names: AtomicU64,
}

struct Device(ID3D11Device);

// safety: a device that was not made for a single thread can be called from any
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

// an event or a timer, which resets as a wait takes it
struct Waited(HANDLE);

// safety: a handle of the process is good on every thread
unsafe impl Send for Waited {}
unsafe impl Sync for Waited {}

impl Waited {
    fn event() -> Result<Self, String> {
        // safety: nothing is named or passed on
        unsafe { CreateEventW(None, false, false, None) }
            .map(Self)
            .map_err(failed("no event"))
    }

    fn timer() -> Result<Self, String> {
        let exact = CREATE_WAITABLE_TIMER_HIGH_RESOLUTION;
        // safety: nothing is named or passed on
        unsafe { CreateWaitableTimerExW(None, None, exact, TIMER_ALL_ACCESS.0) }
            .map(Self)
            .map_err(failed("no timer"))
    }
}

impl Drop for Waited {
    fn drop(&mut self) {
        // safety: the handle is this one's own
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

// what is called each time a window has shown something new of a picture
pub type PictureShown = Arc<dyn Fn() + Send + Sync>;
type FrameShown = Box<dyn Fn(Instant) + Send>;

enum Command {
    Keep(Picture, u64),
    Change {
        picture: u64,
        change: Change,
        sheet: SheetChange,
    },
    Forget(u64),
    Read(u64, SyncSender<Option<[Vec<u8>; 2]>>),
    Open {
        window: u64,
        place: Place,
        size: (u32, u32),
        told: FrameShown,
        opened: SyncSender<Result<(), String>>,
    },
    Show {
        window: u64,
        size: (u32, u32),
        parts: Vec<Part>,
    },
    Settle(u64, SyncSender<()>),
    Look(u64, SyncSender<Option<Vec<u8>>>),
    Close(u64, SyncSender<()>),
    End,
}

// safety: textures and views are made on any thread and then used by the card's thread alone
unsafe impl Send for Command {}

impl Line {
    fn commands(&self) -> MutexGuard<'_, Option<VecDeque<Command>>> {
        self.commands.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn send(&self, command: Command) {
        match &mut *self.commands() {
            Some(commands) => commands.push_back(command),
            None => return,
        }
        // safety: the event lives as long as this
        unsafe {
            let _ = SetEvent(self.sent.0);
        }
    }

    fn name(&self) -> u64 {
        self.names.fetch_add(1, Ordering::Relaxed)
    }
}

// pixels of a picture that go elsewhere in it, and after that the boxes that are replaced, whose
// rows come one after the other
#[derive(Clone, Debug, Default)]
pub struct Change {
    pub moved: Option<Moved>,
    pub boxes: Vec<[u32; 4]>,
    pub pixels: Vec<u8>,
}

// what becomes of the sheet that lies over a picture, which is as large and clear where nothing
// was put on it
#[derive(Clone, Debug, Default)]
pub enum SheetChange {
    #[default]
    Same,
    // there is none any longer
    Gone,
    // another one takes its place, or is the first
    New(Change),
    Changed(Change),
}

impl Change {
    fn fits(&self, (width, height): (u32, u32)) -> bool {
        let inside = |[left, top, right, bottom]: Box4| {
            left < right && top < bottom && right <= width && bottom <= height
        };
        self.boxes.iter().all(|boxed| inside(*boxed))
            && self
                .boxes
                .iter()
                .map(|boxed| area(*boxed) * 4)
                .sum::<usize>()
                == self.pixels.len()
            && self.moved.is_none_or(|moved| inside(moved.area))
    }

    // the boxes that look different after it
    fn touched(&self) -> impl Iterator<Item = Box4> {
        (self.boxes.iter().copied()).chain(self.moved.map(|moved| moved.area))
    }
}

// a picture the card keeps, until the last handle to it goes
#[derive(Clone)]
pub struct CardPicture(Arc<Handle>);

struct Handle {
    name: u64,
    size: (u32, u32),
    opaque: bool,
    line: Arc<Line>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.line.send(Command::Forget(self.name));
    }
}

impl PartialEq for CardPicture {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl std::fmt::Debug for CardPicture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CardPicture({}, {:?})", self.0.name, self.0.size)
    }
}

impl CardPicture {
    pub fn size(&self) -> (u32, u32) {
        self.0.size
    }

    // changes the picture and the sheet over it, which a window shows in the same frame, and says
    // whether they could be changed like that
    pub fn change(&self, change: Change, sheet: SheetChange) -> bool {
        let fits = change.fits(self.0.size)
            && match &sheet {
                SheetChange::Same | SheetChange::Gone => true,
                SheetChange::New(change) | SheetChange::Changed(change) => change.fits(self.0.size),
            };
        if fits {
            self.0.line.send(Command::Change {
                picture: self.0.name,
                change,
                sheet,
            });
        }
        fits
    }

    // its pixels with the sheet over them, as they are after every change so far, which takes the
    // card a while
    pub fn read(&self) -> Option<Vec<u8>> {
        let (reply, answer) = sync_channel(1);
        self.0.line.send(Command::Read(self.0.name, reply));
        let [mut pixels, sheet] = answer.recv().ok()??;
        let over = sheet.as_chunks::<4>().0;
        if !over.is_empty() {
            crate::blend::lay_over(pixels.as_chunks_mut::<4>().0, over, 256);
        }
        Some(pixels)
    }
}

// what a window shows, in device pixels from its corner, each part over the ones before it
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Color {
        place: [u32; 4],
        rgb: [u8; 3],
    },
    // as much of the picture as the place holds, from the picture's corner
    Picture {
        picture: CardPicture,
        place: [u32; 4],
    },
}

impl Part {
    fn place(&self) -> Box4 {
        match self {
            Self::Color { place, .. } => *place,
            Self::Picture { picture, place } => {
                let (width, height) = picture.size();
                [
                    place[0],
                    place[1],
                    place[2].min(place[0].saturating_add(width)),
                    place[3].min(place[1].saturating_add(height)),
                ]
            }
        }
    }

    fn is_opaque(&self) -> bool {
        match self {
            Self::Color { .. } => true,
            Self::Picture { picture, .. } => picture.0.opaque,
        }
    }
}

enum Place {
    Window(isize),
    // nowhere, at the pace of a display that refreshes this often, or as fast as it goes
    Nowhere(Option<Duration>),
}

// a window the card draws
pub struct CardWindow {
    name: u64,
    line: Arc<Line>,
}

impl Drop for CardWindow {
    fn drop(&mut self) {
        let (reply, answer) = sync_channel(1);
        self.line.send(Command::Close(self.name, reply));
        // the window can take another target once this one has let go of it
        let _ = answer.recv();
    }
}

impl CardWindow {
    pub fn show(&self, size: (u32, u32), parts: Vec<Part>) {
        self.line.send(Command::Show {
            window: self.name,
            size: (size.0.max(1), size.1.max(1)),
            parts,
        });
    }

    // waits until everything so far has been drawn
    pub fn settle(&self, within: Duration) -> bool {
        let (reply, answer) = sync_channel(1);
        self.line.send(Command::Settle(self.name, reply));
        answer.recv_timeout(within).is_ok()
    }

    // the pixels of a window that is nowhere
    pub fn read(&self) -> Option<Vec<u8>> {
        let (reply, answer) = sync_channel(1);
        self.line.send(Command::Look(self.name, reply));
        answer.recv().ok()?
    }
}

impl Card {
    // the graphics card, or else the processor in its place. `lost` is called when the card goes
    // away with everything on it
    pub fn start(lost: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        Self::on(&[false, true], lost)
    }

    pub fn software() -> Result<Self, String> {
        Self::on(&[true], || {})
    }

    fn on(software: &'static [bool], lost: impl FnOnce() + Send + 'static) -> Result<Self, String> {
        let line = Arc::new(Line {
            device: OnceLock::new(),
            commands: Mutex::new(Some(VecDeque::new())),
            sent: Waited::event()?,
            names: AtomicU64::new(1),
        });
        let own = line.clone();
        std::thread::Builder::new()
            .name("graphics card".into())
            .spawn(move || {
                let pen = || {
                    let mut made = Err(String::new());
                    for warp in software {
                        made = create_device(*warp)
                            .and_then(|(device, context)| Pen::new(&device, context));
                        if made.is_ok() {
                            break;
                        }
                    }
                    made
                };
                let made = pen().and_then(|pen| Thread::new(own.clone(), pen));
                let (thread, error) = match made {
                    Ok(thread) => (Some(thread), None),
                    Err(error) => (None, Some(error)),
                };
                let device = match (&thread, error) {
                    (Some(thread), _) => Ok(Device(thread.pen.device.clone())),
                    (None, error) => Err(error.unwrap_or_default()),
                };
                let _ = own.device.set(device);
                let ended = thread.map(|mut thread| thread.run());
                // whoever waits for an answer hears that there is none
                let left = own.commands().take();
                drop(left);
                if let Some(Err(error)) = ended {
                    eprintln!("ceri: the graphics card was lost, {error}");
                    lost();
                }
            })
            .map_err(|error| format!("no thread for the graphics card: {error}"))?;
        Ok(Self(Arc::new(Kept(line))))
    }

    pub fn is_lost(&self) -> bool {
        self.0.0.commands().is_none()
    }

    // makes a picture from premultiplied rgba pixels, on the thread that calls. nothing shows
    // through an opaque one. `shown` is called each time a window has shown something new of it
    pub fn picture(
        &self,
        size: (u32, u32),
        rgba: &[u8],
        opaque: bool,
        shown: Option<PictureShown>,
    ) -> Result<CardPicture, String> {
        let line = &self.0.0;
        let device = line.device.wait().as_ref().map_err(Clone::clone)?;
        let picture = Picture::new(&device.0, size, rgba, opaque, shown)?;
        let name = line.name();
        line.send(Command::Keep(picture, name));
        Ok(CardPicture(Arc::new(Handle {
            name,
            size,
            opaque,
            line: line.clone(),
        })))
    }

    // draws into a window of this process. `told` is called with the time of every frame
    pub fn window(
        &self,
        hwnd: isize,
        size: (u32, u32),
        told: impl Fn(Instant) + Send + 'static,
    ) -> Result<CardWindow, String> {
        self.open(Place::Window(hwnd), size, Box::new(told))
    }

    // a window that is nowhere, which shows a frame each time a display of this pace would
    pub fn hidden_window(
        &self,
        size: (u32, u32),
        refresh: Option<Duration>,
        told: impl Fn(Instant) + Send + 'static,
    ) -> Result<CardWindow, String> {
        self.open(Place::Nowhere(refresh), size, Box::new(told))
    }

    fn open(&self, place: Place, size: (u32, u32), told: FrameShown) -> Result<CardWindow, String> {
        let line = &self.0.0;
        let window = line.name();
        let (opened, answer) = sync_channel(1);
        line.send(Command::Open {
            window,
            place,
            size: (size.0.max(1), size.1.max(1)),
            told,
            opened,
        });
        answer
            .recv()
            .map_err(|_| "the graphics card is gone".to_string())??;
        Ok(CardWindow {
            name: window,
            line: line.clone(),
        })
    }
}

fn area([left, top, right, bottom]: Box4) -> usize {
    (right - left) as usize * (bottom - top) as usize
}

fn common(a: Box4, b: Box4) -> Option<Box4> {
    let both = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (both[0] < both[2] && both[1] < both[3]).then_some(both)
}

// what is left of a box around the part of it that is in another
fn around(boxed: Box4, hole: Box4) -> impl Iterator<Item = Box4> {
    let [left, top, right, bottom] = boxed;
    let inner = common(boxed, hole);
    let bands = match inner {
        None => [Some(boxed), None, None, None],
        Some(hole) => [
            (top < hole[1]).then_some([left, top, right, hole[1]]),
            (left < hole[0]).then_some([left, hole[1], hole[0], hole[3]]),
            (hole[2] < right).then_some([hole[2], hole[1], right, hole[3]]),
            (hole[3] < bottom).then_some([left, hole[3], right, bottom]),
        ],
    };
    bands.into_iter().flatten()
}

// an area whose pixels stay where they are in the texture as it scrolls: what shows at its corner
// is `turn` further in, and past the far edges it goes on at the near ones
#[derive(Clone, Copy, Debug)]
struct Rolled {
    area: Box4,
    turn: (u32, u32),
}

impl Rolled {
    // the parts of a box inside the area that lie together in the texture, and where each begins
    // there
    fn pieces(&self, boxed: Box4) -> impl Iterator<Item = (Box4, (u32, u32))> {
        let [left, top, right, bottom] = self.area;
        // where the near edges of the texture's area show
        let (across, down) = (right - self.turn.0, bottom - self.turn.1);
        let quarters = [
            [left, top, across, down],
            [across, top, right, down],
            [left, down, across, bottom],
            [across, down, right, bottom],
        ];
        quarters.into_iter().filter_map(move |quarter| {
            let piece = common(boxed, quarter)?;
            let kept = |at: u32, seam: u32, near: u32, turn: u32| match at < seam {
                true => at + turn,
                false => at - seam + near,
            };
            let from = (
                kept(piece[0], across, left, self.turn.0),
                kept(piece[1], down, top, self.turn.1),
            );
            Some((piece, from))
        })
    }
}

const TILE: u32 = 64;

// which squares of a picture have anything in them, as the clear ones need no drawing
struct Tiles {
    size: (u32, u32),
    columns: u32,
    filled: Vec<bool>,
}

impl Tiles {
    fn of(size: (u32, u32), rgba: &[u8]) -> Self {
        let mut tiles = Self::clear(size);
        tiles.note([0, 0, size.0, size.1], rgba);
        tiles
    }

    fn clear(size: (u32, u32)) -> Self {
        let columns = size.0.div_ceil(TILE);
        Self {
            size,
            columns,
            filled: vec![false; (columns * size.1.div_ceil(TILE)) as usize],
        }
    }

    fn touched(boxed: Box4) -> impl Iterator<Item = (u32, u32)> {
        let [left, top, right, bottom] = boxed;
        (top / TILE..bottom.div_ceil(TILE)).flat_map(move |row| {
            (left / TILE..right.div_ceil(TILE)).map(move |column| (column, row))
        })
    }

    // takes the pixels of a box. a square that is only partly in it stays filled if it was
    fn note(&mut self, boxed: Box4, pixels: &[u8]) {
        let stride = (boxed[2] - boxed[0]) as usize * 4;
        for (column, row) in Self::touched(boxed) {
            let square = [
                column * TILE,
                row * TILE,
                ((column + 1) * TILE).min(self.size.0),
                ((row + 1) * TILE).min(self.size.1),
            ];
            let Some(seen) = common(square, boxed) else {
                continue;
            };
            let columns = (seen[0] - boxed[0]) as usize * 4..(seen[2] - boxed[0]) as usize * 4;
            let any = (seen[1] - boxed[1]..seen[3] - boxed[1]).any(|y| {
                let line = &pixels[y as usize * stride..][columns.clone()];
                line.iter().fold(0, |all, byte| all | byte) != 0
            });
            let at = (row * self.columns + column) as usize;
            if any {
                self.filled[at] = true;
            } else if seen == square {
                self.filled[at] = false;
            }
        }
    }

    fn fill(&mut self, boxed: Box4) {
        for (column, row) in Self::touched(boxed) {
            self.filled[(row * self.columns + column) as usize] = true;
        }
    }

    // the filled parts of a box, as few boxes that do not overlap
    fn within(&self, boxed: Box4) -> Vec<Box4> {
        let mut found: Vec<Box4> = Vec::new();
        // the boxes that reach down to the row before
        let mut above: Range<usize> = 0..0;
        for row in boxed[1] / TILE..boxed[3].div_ceil(TILE) {
            let (top, bottom) = (row * TILE, (row + 1) * TILE);
            let start = found.len();
            let mut column = boxed[0] / TILE;
            let last = boxed[2].div_ceil(TILE);
            while column < last {
                let filled = |column: u32| self.filled[(row * self.columns + column) as usize];
                let from = column;
                while column < last && filled(column) == filled(from) {
                    column += 1;
                }
                if filled(from) {
                    found.push([from * TILE, top, column * TILE, bottom]);
                }
            }
            let same = found.len() - start == above.len()
                && above
                    .clone()
                    .zip(start..)
                    .all(|(a, b)| (found[a][0], found[a][2]) == (found[b][0], found[b][2]));
            if same && !above.is_empty() {
                found.truncate(start);
                for at in above.clone() {
                    found[at][3] = bottom;
                }
            } else {
                above = start..found.len();
            }
        }
        found
            .iter()
            .filter_map(|part| common(*part, boxed))
            .collect()
    }
}

struct Picture {
    size: (u32, u32),
    texture: ID3D11Texture2D,
    view: ID3D11ShaderResourceView,
    rolled: Option<Rolled>,
    // none if nothing shows through it anywhere
    tiles: Option<Tiles>,
    sheet: Option<Box<Picture>>,
    shown: Option<PictureShown>,
}

fn texture_of(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    binds: D3D11_BIND_FLAG,
    rgba: Option<&[u8]>,
) -> Result<ID3D11Texture2D, String> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: binds.0 as u32,
        ..Default::default()
    };
    if rgba.is_some_and(|rgba| rgba.len() != width as usize * height as usize * 4) {
        return Err("the pixels do not fit the picture".to_string());
    }
    let filled = rgba.map(|rgba| D3D11_SUBRESOURCE_DATA {
        pSysMem: rgba.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    });
    let mut texture = None;
    // safety: the description, the pixels and the out pointer live through the call, and the
    // pixels are as many as the description says
    unsafe {
        device.CreateTexture2D(
            &description,
            filled.as_ref().map(std::ptr::from_ref),
            Some(&mut texture),
        )
    }
    .map_err(failed("no texture"))?;
    texture.ok_or_else(|| "no texture".to_string())
}

fn cube([left, top, right, bottom]: Box4) -> D3D11_BOX {
    D3D11_BOX {
        left,
        top,
        front: 0,
        right,
        bottom,
        back: 1,
    }
}

impl Picture {
    fn new(
        device: &ID3D11Device,
        size: (u32, u32),
        rgba: &[u8],
        opaque: bool,
        shown: Option<PictureShown>,
    ) -> Result<Self, String> {
        let (texture, view) = Self::texture(device, size, Some(rgba))?;
        Ok(Self {
            size,
            texture,
            view,
            rolled: None,
            tiles: (!opaque).then(|| Tiles::of(size, rgba)),
            sheet: None,
            shown,
        })
    }

    // one with nothing on it
    fn clear(pen: &Pen, size: (u32, u32)) -> Result<Self, String> {
        let (texture, view) = Self::texture(&pen.device, size, None)?;
        let mut target = None;
        // safety: the texture can be drawn to, and the out pointer lives through the call
        unsafe {
            (pen.device)
                .CreateRenderTargetView(&texture, None, Some(&mut target))
                .map_err(failed("no view of a texture"))?;
            let target = target.ok_or("no view of a texture")?;
            pen.context.ClearRenderTargetView(&target, &[0.0; 4]);
        }
        Ok(Self {
            size,
            texture,
            view,
            rolled: None,
            tiles: Some(Tiles::clear(size)),
            sheet: None,
            shown: None,
        })
    }

    fn texture(
        device: &ID3D11Device,
        size: (u32, u32),
        rgba: Option<&[u8]>,
    ) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), String> {
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        let binds = D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET;
        let texture = texture_of(device, size, format, binds, rgba)?;
        let mut view = None;
        // safety: the texture can be read by shaders, and the out pointer lives through the call
        unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut view)) }
            .map_err(failed("no view of a texture"))?;
        let view = view.ok_or("no view of a texture")?;
        Ok((texture, view))
    }

    // the parts of a box with anything in them
    fn filled(&self, boxed: Box4) -> Vec<Box4> {
        match &self.tiles {
            Some(tiles) => tiles.within(boxed),
            None => vec![boxed],
        }
    }

    // the parts of a box that lie together in the texture: where each shows and where it is kept
    fn pieces(&self, boxed: Box4) -> Vec<(Box4, (u32, u32))> {
        let Some(rolled) = self.rolled else {
            return vec![(boxed, (boxed[0], boxed[1]))];
        };
        let still = around(boxed, rolled.area).map(|part| (part, (part[0], part[1])));
        let moving = common(boxed, rolled.area);
        still
            .chain(moving.into_iter().flat_map(|part| rolled.pieces(part)))
            .collect()
    }

    fn roll(&mut self, pen: &Pen, moved: Moved) -> Result<(), String> {
        if self.rolled.is_some_and(|rolled| rolled.area != moved.area) {
            // a texture has one area that is rolled, so the last goes back in order
            let (texture, view) = Self::texture(&pen.device, self.size, None)?;
            self.copy_to(pen, &texture, [0, 0, self.size.0, self.size.1]);
            (self.texture, self.view, self.rolled) = (texture, view, None);
        }
        let [left, top, right, bottom] = moved.area;
        let rolled = self.rolled.get_or_insert(Rolled {
            area: moved.area,
            turn: (0, 0),
        });
        let turn = |turn: u32, by: i32, length: u32| {
            (i64::from(turn) - i64::from(by)).rem_euclid(i64::from(length)) as u32
        };
        rolled.turn = (
            turn(rolled.turn.0, moved.by.0, right - left),
            turn(rolled.turn.1, moved.by.1, bottom - top),
        );
        if let Some(tiles) = &mut self.tiles {
            tiles.fill(moved.area);
        }
        Ok(())
    }

    // copies what shows in a box to the same place of another texture
    fn copy_to(&self, pen: &Pen, texture: &ID3D11Texture2D, boxed: Box4) {
        for (shown, (x, y)) in self.pieces(boxed) {
            let kept = [x, y, x + shown[2] - shown[0], y + shown[3] - shown[1]];
            // safety: both boxes lie inside their textures
            unsafe {
                pen.context.CopySubresourceRegion(
                    texture,
                    0,
                    shown[0],
                    shown[1],
                    0,
                    &self.texture,
                    0,
                    Some(&cube(kept)),
                );
            }
        }
    }

    fn change(&mut self, pen: &Pen, change: &Change) -> Result<(), String> {
        if let Some(moved) = change.moved {
            self.roll(pen, moved)?;
        }
        let mut rest = &*change.pixels;
        for &boxed in &change.boxes {
            let (own, next) = rest.split_at(area(boxed) * 4);
            rest = next;
            if let Some(tiles) = &mut self.tiles {
                tiles.note(boxed, own);
            }
            let stride = (boxed[2] - boxed[0]) as usize * 4;
            for (shown, (x, y)) in self.pieces(boxed) {
                let kept = [x, y, x + shown[2] - shown[0], y + shown[3] - shown[1]];
                let from =
                    (shown[1] - boxed[1]) as usize * stride + (shown[0] - boxed[0]) as usize * 4;
                // safety: the box lies inside the texture, and its rows inside the pixels from
                // there on
                unsafe {
                    pen.context.UpdateSubresource(
                        &self.texture,
                        0,
                        Some(&cube(kept)),
                        own[from..].as_ptr().cast(),
                        stride as u32,
                        0,
                    );
                }
            }
        }
        Ok(())
    }
}

// a rectangle of the window, the pixel of the picture at its corner, and its colour if it has none
#[repr(C)]
#[derive(Clone, Copy)]
struct Quad {
    place: [f32; 4],
    from: [f32; 2],
    rgb: [f32; 3],
}

const MOST_QUADS: usize = 1024;

const HLSL: &str = "
Texture2D picture : register(t0);
cbuffer Window : register(b0) { float2 scale; float2 unused; };
struct Quad { float4 place : PLACE; float2 from : FROM; float3 rgb : COLOR; };
struct Point { float4 at : SV_Position; float2 from : FROM; nointerpolation float3 rgb : COLOR; };
Point corner(Quad quad, uint id : SV_VertexID) {
    float2 at = lerp(quad.place.xy, quad.place.zw, float2(id & 1, id >> 1));
    Point point_;
    point_.at = float4(at.x * scale.x - 1.0, 1.0 - at.y * scale.y, 0.0, 1.0);
    point_.from = quad.from + at - quad.place.xy;
    point_.rgb = quad.rgb;
    return point_;
}
float4 of_picture(Point point_) : SV_Target { return picture.Load(int3(point_.from, 0)); }
float4 of_color(Point point_) : SV_Target { return float4(point_.rgb, 1.0); }
";

// what quads are drawn with
struct Pen {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    corner: ID3D11VertexShader,
    layout: ID3D11InputLayout,
    of_picture: ID3D11PixelShader,
    of_color: ID3D11PixelShader,
    over: ID3D11BlendState,
    scale: ID3D11Buffer,
    quads: ID3D11Buffer,
}

impl Pen {
    fn new(device: &ID3D11Device, context: ID3D11DeviceContext) -> Result<Self, String> {
        let corner_code = compile_hlsl(HLSL, s!("corner"), s!("vs_4_0"))?;
        let picture_code = compile_hlsl(HLSL, s!("of_picture"), s!("ps_4_0"))?;
        let color_code = compile_hlsl(HLSL, s!("of_color"), s!("ps_4_0"))?;
        let field = |name, format, offset| D3D11_INPUT_ELEMENT_DESC {
            SemanticName: name,
            SemanticIndex: 0,
            Format: format,
            InputSlot: 0,
            AlignedByteOffset: offset,
            InputSlotClass: D3D11_INPUT_PER_INSTANCE_DATA,
            InstanceDataStepRate: 1,
        };
        let fields = [
            field(s!("PLACE"), DXGI_FORMAT_R32G32B32A32_FLOAT, 0),
            field(s!("FROM"), DXGI_FORMAT_R32G32_FLOAT, 16),
            field(s!("COLOR"), DXGI_FORMAT_R32G32B32_FLOAT, 24),
        ];
        let mut over = D3D11_BLEND_DESC::default();
        over.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let buffer = |length: usize, binds: D3D11_BIND_FLAG| {
            let description = D3D11_BUFFER_DESC {
                ByteWidth: length as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: binds.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut buffer = None;
            // safety: the description and the out pointer live through the call
            unsafe { device.CreateBuffer(&description, None, Some(&mut buffer)) }
                .map_err(failed("no buffer"))?;
            buffer.ok_or_else(|| "no buffer".to_string())
        };
        let (mut corner, mut layout) = (None, None);
        let (mut of_picture, mut of_color, mut blend) = (None, None, None);
        // safety: the shaders' code, the descriptions and the out pointers live through the calls
        unsafe {
            device
                .CreateVertexShader(&corner_code, None, Some(&mut corner))
                .map_err(failed("no vertex shader"))?;
            device
                .CreateInputLayout(&fields, &corner_code, Some(&mut layout))
                .map_err(failed("no input layout"))?;
            device
                .CreatePixelShader(&picture_code, None, Some(&mut of_picture))
                .map_err(failed("no pixel shader"))?;
            device
                .CreatePixelShader(&color_code, None, Some(&mut of_color))
                .map_err(failed("no pixel shader"))?;
            device
                .CreateBlendState(&over, Some(&mut blend))
                .map_err(failed("no blending"))?;
        }
        let missing = || "Direct3D gave nothing back".to_string();
        Ok(Self {
            scale: buffer(16, D3D11_BIND_CONSTANT_BUFFER)?,
            quads: buffer(MOST_QUADS * size_of::<Quad>(), D3D11_BIND_VERTEX_BUFFER)?,
            device: device.clone(),
            context,
            corner: corner.ok_or_else(missing)?,
            layout: layout.ok_or_else(missing)?,
            of_picture: of_picture.ok_or_else(missing)?,
            of_color: of_color.ok_or_else(missing)?,
            over: blend.ok_or_else(missing)?,
        })
    }

    fn fill<T: Copy>(&self, buffer: &ID3D11Buffer, values: &[T]) -> Result<(), String> {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // safety: the buffer holds at least these values, and nothing else writes to it
        unsafe {
            self.context
                .Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(failed("a buffer stayed closed"))?;
            std::ptr::copy_nonoverlapping(values.as_ptr(), mapped.pData.cast(), values.len());
            self.context.Unmap(buffer, 0);
        }
        Ok(())
    }

    fn draw(
        &self,
        target: &ID3D11Texture2D,
        (width, height): (u32, u32),
        drawing: &Drawing,
        pictures: &HashMap<u64, Picture>,
    ) -> Result<(), String> {
        let mut view = None;
        // safety: the target can be drawn to, and the out pointer lives through the call
        unsafe { (self.device).CreateRenderTargetView(target, None, Some(&mut view)) }
            .map_err(failed("no view of a window"))?;
        self.fill(
            &self.scale,
            &[2.0 / width as f32, 2.0 / height as f32, 0.0, 0.0],
        )?;
        let viewport = D3D11_VIEWPORT {
            Width: width as f32,
            Height: height as f32,
            MaxDepth: 1.0,
            ..Default::default()
        };
        let context = &self.context;
        // safety: everything bound here lives until it is unbound or replaced
        unsafe {
            context.IASetInputLayout(&self.layout);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            let (stride, offset) = (size_of::<Quad>() as u32, 0);
            context.IASetVertexBuffers(
                0,
                1,
                Some(&Some(self.quads.clone())),
                Some(&stride),
                Some(&offset),
            );
            context.VSSetShader(&self.corner, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.scale.clone())]));
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetRenderTargets(Some(&[view]), None);
        }
        // a buffer full of quads at a time
        for (first, quads) in drawing.quads.chunks(MOST_QUADS).enumerate() {
            self.fill(&self.quads, quads)?;
            let held = first * MOST_QUADS..first * MOST_QUADS + quads.len();
            for (ink, range) in &drawing.runs {
                let run = range.start.max(held.start)..range.end.min(held.end);
                if run.is_empty() {
                    continue;
                }
                // safety: as above, and the run lies inside the buffer
                unsafe {
                    match ink {
                        Ink::Color => {
                            context.PSSetShader(&self.of_color, None);
                            context.OMSetBlendState(None, None, u32::MAX);
                        }
                        Ink::Picture { name, opaque } | Ink::Sheet { name, opaque } => {
                            let picture = pictures.get(name);
                            let picture = match ink {
                                Ink::Sheet { .. } => {
                                    picture.and_then(|under| under.sheet.as_deref())
                                }
                                _ => picture,
                            };
                            let Some(picture) = picture else {
                                continue;
                            };
                            context.PSSetShader(&self.of_picture, None);
                            context.PSSetShaderResources(0, Some(&[Some(picture.view.clone())]));
                            let over = (!opaque).then_some(&self.over);
                            context.OMSetBlendState(over, None, u32::MAX);
                        }
                    }
                    context.DrawInstanced(4, run.len() as u32, 0, (run.start - held.start) as u32);
                }
            }
        }
        // safety: unbinding needs nothing
        unsafe {
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(Some(&[None]), None);
        }
        Ok(())
    }

    fn read(
        &self,
        size: (u32, u32),
        fill: impl FnOnce(&ID3D11Texture2D),
    ) -> Result<Vec<u8>, String> {
        let (width, height) = size;
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut staging = None;
        // safety: the description and the out pointer live through the call
        unsafe { (self.device).CreateTexture2D(&description, None, Some(&mut staging)) }
            .map_err(failed("no texture to read"))?;
        let staging = staging.ok_or("no texture to read")?;
        fill(&staging);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let row = width as usize * 4;
        let mut pixels = Vec::with_capacity(row * height as usize);
        // safety: a mapped texture has its rows a pitch apart until it is let go of
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(failed("a texture could not be read"))?;
            for y in 0..height as usize {
                let line = (mapped.pData.cast::<u8>()).add(y * mapped.RowPitch as usize);
                pixels.extend_from_slice(std::slice::from_raw_parts(line, row));
            }
            self.context.Unmap(&staging, 0);
        }
        Ok(pixels)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Ink {
    Color,
    Picture { name: u64, opaque: bool },
    // what lies over the picture of this name
    Sheet { name: u64, opaque: bool },
}

#[derive(Default)]
struct Drawing {
    quads: Vec<Quad>,
    // which quads are drawn with what, one after the other
    runs: Vec<(Ink, Range<usize>)>,
}

impl Drawing {
    fn push(&mut self, ink: Ink, quad: Quad) {
        let at = self.quads.len();
        self.quads.push(quad);
        match self.runs.last_mut() {
            Some((last, run)) if *last == ink => run.end = at + 1,
            _ => self.runs.push((ink, at..at + 1)),
        }
    }

    // everything that shows in a region of a window, from the bottom up
    fn region(&mut self, region: Box4, parts: &[Part], pictures: &HashMap<u64, Picture>) {
        // from the top down, what no opaque part has covered yet
        let mut open = vec![region];
        let mut seen = Vec::new();
        for part in parts.iter().rev() {
            let place = part.place();
            seen.push((
                part,
                open.iter()
                    .filter_map(|open| common(*open, place))
                    .collect::<Vec<_>>(),
            ));
            if part.is_opaque() {
                open = open
                    .into_iter()
                    .flat_map(|open| around(open, place))
                    .collect();
            }
        }
        for place in open {
            self.color(place, [0; 3]);
        }
        for (part, places) in seen.into_iter().rev() {
            for shown in places {
                match part {
                    Part::Color { rgb, .. } => self.color(shown, *rgb),
                    Part::Picture { picture, place } => {
                        self.picture(picture, (place[0], place[1]), shown, pictures);
                    }
                }
            }
        }
    }

    fn color(&mut self, place: Box4, rgb: [u8; 3]) {
        let quad = Quad {
            place: place.map(|edge| edge as f32),
            from: [0.0; 2],
            rgb: rgb.map(|part| f32::from(part) / 255.0),
        };
        self.push(Ink::Color, quad);
    }

    // the part of a picture that shows in a box, when its corner is at `x` and `y`
    fn picture(
        &mut self,
        picture: &CardPicture,
        (x, y): (u32, u32),
        [left, top, right, bottom]: Box4,
        pictures: &HashMap<u64, Picture>,
    ) {
        let Some(kept) = pictures.get(&picture.0.name) else {
            return;
        };
        let own = [left - x, top - y, right - x, bottom - y];
        let (name, opaque) = (picture.0.name, picture.0.opaque);
        let over = (kept.sheet.as_deref()).map(|sheet| {
            (
                sheet,
                Ink::Sheet {
                    name,
                    opaque: false,
                },
            )
        });
        for (kept, ink) in [(kept, Ink::Picture { name, opaque })]
            .into_iter()
            .chain(over)
        {
            for (shown, from) in (kept.filled(own).into_iter()).flat_map(|part| kept.pieces(part)) {
                let place = [shown[0] + x, shown[1] + y, shown[2] + x, shown[3] + y];
                let quad = Quad {
                    place: place.map(|edge| edge as f32),
                    from: [from.0 as f32, from.1 as f32],
                    rgb: [0.0; 3],
                };
                self.push(ink, quad);
            }
        }
    }
}

enum Output {
    Screen {
        swapchain: IDXGISwapChain1,
        flags: DXGI_SWAP_CHAIN_FLAG,
        ready: Option<LatencyWaitableHandle>,
        _target: IDCompositionTarget,
    },
    Nowhere {
        texture: ID3D11Texture2D,
        refresh: Option<Duration>,
        // when a display of that pace is ready for the next frame
        next: Instant,
    },
}

struct Window {
    name: u64,
    output: Output,
    size: (u32, u32),
    parts: Vec<Part>,
    // what has changed since the last frame, and what that changed, which the buffer under it lacks
    damage: Vec<Box4>,
    last: Vec<Box4>,
    // whether the display can take a frame
    ready: bool,
    // the pictures that the next frame shows something new of
    changed: Vec<u64>,
    told: FrameShown,
    settled: Vec<SyncSender<()>>,
}

impl Window {
    fn whole(&self) -> Box4 {
        [0, 0, self.size.0, self.size.1]
    }

    fn damage(&mut self, boxed: Box4) {
        self.damage.extend(common(boxed, self.whole()));
        // a window that is not drawn for long would gather them without end
        if self.damage.len() > 64 {
            self.damage = coalesce_rects(&self.damage, self.size);
        }
    }

    fn show(
        &mut self,
        device: &ID3D11Device,
        size: (u32, u32),
        parts: Vec<Part>,
    ) -> Result<(), String> {
        if size != self.size {
            self.parts.clear();
            self.last = vec![[0, 0, size.0, size.1]];
            match &mut self.output {
                // safety: no buffer of the swap chain is held
                Output::Screen {
                    swapchain, flags, ..
                } => unsafe {
                    swapchain
                        .ResizeBuffers(
                            BUFFER_COUNT,
                            size.0,
                            size.1,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            *flags,
                        )
                        .map_err(failed("the window could not be resized"))?;
                },
                Output::Nowhere { texture, .. } => *texture = Output::hidden(device, size)?,
            }
            self.size = size;
        }
        if self.parts.is_empty() {
            self.damage = vec![self.whole()];
            self.first_shown(&parts);
            self.parts = parts;
            return Ok(());
        }
        // only what differs between the two is drawn anew
        let same = |(a, b): &(&Part, &Part)| a == b;
        let before = self.parts.iter().zip(&parts).take_while(same).count();
        let after = (self.parts[before..].iter().rev())
            .zip(parts[before..].iter().rev())
            .take_while(same)
            .count();
        let gone = before..self.parts.len() - after;
        let come = before..parts.len() - after;
        let places: Vec<Box4> = (self.parts[gone].iter())
            .chain(&parts[come.clone()])
            .map(Part::place)
            .collect();
        self.first_shown(&parts[come]);
        self.parts = parts;
        for place in places {
            self.damage(place);
        }
        Ok(())
    }

    fn first_shown(&mut self, parts: &[Part]) {
        for part in parts {
            if let Part::Picture { picture, .. } = part
                && !self.changed.contains(&picture.0.name)
            {
                self.changed.push(picture.0.name);
            }
        }
    }

    // notes where a picture that changed shows
    fn changed(&mut self, name: u64, boxes: &[Box4]) {
        let shown: Vec<Box4> = (self.parts.iter())
            .filter(|part| matches!(part, Part::Picture { picture, .. } if picture.0.name == name))
            .map(Part::place)
            .collect();
        for place in shown {
            for boxed in boxes {
                let at = [
                    boxed[0] + place[0],
                    boxed[1] + place[1],
                    boxed[2] + place[0],
                    boxed[3] + place[1],
                ];
                if let Some(seen) = common(at, place) {
                    self.damage(seen);
                }
            }
            if !self.changed.contains(&name) {
                self.changed.push(name);
            }
        }
    }

    // whether the display takes a frame now
    fn is_ready(&mut self) -> bool {
        if !self.ready {
            self.ready = match &self.output {
                Output::Screen { ready: None, .. } => true,
                // safety: the handle is the swap chain's own, and a wait takes its turn
                Output::Screen {
                    ready: Some(ready), ..
                } => unsafe { WaitForSingleObject(ready.0, 0) == WAIT_OBJECT_0 },
                Output::Nowhere { next, .. } => Instant::now() >= *next,
            };
        }
        self.ready
    }

    fn draw(&mut self, pen: &Pen, pictures: &HashMap<u64, Picture>) -> Result<(), String> {
        let fresh = coalesce_rects(&self.damage, self.size);
        let mut lacking = fresh.clone();
        lacking.extend_from_slice(&self.last);
        let mut drawing = Drawing::default();
        for region in coalesce_rects(&lacking, self.size) {
            drawing.region(region, &self.parts, pictures);
        }
        let whole = fresh == [self.whole()];
        match &mut self.output {
            Output::Screen { swapchain, .. } => {
                let mut dirty: Vec<RECT> = (fresh.iter().filter(|_| !whole))
                    .map(|[left, top, right, bottom]| RECT {
                        left: *left as i32,
                        top: *top as i32,
                        right: *right as i32,
                        bottom: *bottom as i32,
                    })
                    .collect();
                let mut told = DXGI_PRESENT_PARAMETERS::default();
                if !dirty.is_empty() {
                    told.DirtyRectsCount = dirty.len() as u32;
                    told.pDirtyRects = dirty.as_mut_ptr();
                }
                // safety: the buffer is let go of before it is presented, and the boxes outlive
                // the call
                unsafe {
                    let buffer: ID3D11Texture2D =
                        swapchain.GetBuffer(0).map_err(failed("no buffer"))?;
                    pen.draw(&buffer, self.size, &drawing, pictures)?;
                    drop(buffer);
                    swapchain
                        .Present1(1, DXGI_PRESENT(0), &told)
                        .ok()
                        .map_err(failed("a frame could not be presented"))?;
                }
                self.last = fresh;
            }
            Output::Nowhere {
                texture,
                refresh,
                next,
            } => {
                pen.draw(texture, self.size, &drawing, pictures)?;
                // safety: what was drawn starts on its way
                unsafe { pen.context.Flush() };
                if let Some(refresh) = refresh {
                    let late = next.elapsed().as_nanos() / refresh.as_nanos().max(1) + 1;
                    *next += *refresh * late as u32;
                }
                self.last.clear();
            }
        }
        self.damage.clear();
        self.ready = false;
        (self.told)(Instant::now());
        for picture in self.changed.drain(..) {
            if let Some(shown) = pictures
                .get(&picture)
                .and_then(|picture| picture.shown.as_ref())
            {
                shown();
            }
        }
        Ok(())
    }
}

impl Output {
    fn hidden(device: &ID3D11Device, size: (u32, u32)) -> Result<ID3D11Texture2D, String> {
        let format = DXGI_FORMAT_R8G8B8A8_UNORM;
        texture_of(device, size, format, D3D11_BIND_RENDER_TARGET, None)
    }
}

struct Thread {
    line: Arc<Line>,
    pen: Pen,
    // rings when a window that is nowhere takes its next frame
    timer: Waited,
    composition: Option<IDCompositionDevice>,
    pictures: HashMap<u64, Picture>,
    windows: Vec<Window>,
}

impl Thread {
    fn new(line: Arc<Line>, pen: Pen) -> Result<Self, String> {
        Ok(Self {
            line,
            pen,
            timer: Waited::timer()?,
            composition: None,
            pictures: HashMap::new(),
            windows: Vec::new(),
        })
    }

    // until the last handle is gone, or the card is
    fn run(&mut self) -> Result<(), String> {
        loop {
            let commands = self.line.commands().as_mut().map(std::mem::take);
            // what the card was told while no window has anything to draw is not sent on by itself,
            // and it keeps the memory of pictures that are gone until then
            let mut unsent = false;
            for command in commands.into_iter().flatten() {
                match command {
                    Command::End => return Ok(()),
                    Command::Change { .. } | Command::Forget(_) => unsent = true,
                    _ => {}
                }
                self.follow(command)?;
            }
            for window in &mut self.windows {
                if !window.damage.is_empty() && window.is_ready() {
                    window.draw(&self.pen, &self.pictures)?;
                    unsent = false;
                }
                if window.damage.is_empty() {
                    for settled in window.settled.drain(..) {
                        let _ = settled.send(());
                    }
                }
            }
            if unsent {
                // safety: it needs nothing
                unsafe { self.pen.context.Flush() };
            }
            self.wait();
        }
    }

    // until something was sent, or a window with something to draw can be drawn
    fn wait(&mut self) {
        let mut handles = vec![self.line.sent.0];
        let mut waiting = Vec::new();
        let mut next: Option<Instant> = None;
        for (at, window) in self.windows.iter().enumerate() {
            if window.damage.is_empty() {
                continue;
            }
            match &window.output {
                Output::Screen { ready, .. } => {
                    if let Some(ready) = ready {
                        handles.push(ready.0);
                        waiting.push(at);
                    }
                }
                Output::Nowhere { next: own, .. } => {
                    next = Some(next.map_or(*own, |next| next.min(*own)));
                }
            }
        }
        // safety: the handles live as long as what they belong to
        let WAIT_EVENT(woken) = unsafe {
            if let Some(next) = next {
                let left = next.saturating_duration_since(Instant::now());
                // in steps of 100 nanoseconds from now
                let due = -((left.as_nanos() / 100) as i64);
                let _ = SetWaitableTimer(self.timer.0, &due, 0, None, None, false);
                handles.push(self.timer.0);
            }
            WaitForMultipleObjects(&handles, false, INFINITE)
        };
        if let Some(window) = (woken as usize)
            .checked_sub(1)
            .and_then(|at| waiting.get(at))
        {
            self.windows[*window].ready = true;
        }
    }

    fn follow(&mut self, command: Command) -> Result<(), String> {
        match command {
            Command::Keep(picture, name) => {
                self.pictures.insert(name, picture);
            }
            Command::Change {
                picture: name,
                change,
                sheet,
            } => {
                let Some(picture) = self.pictures.get_mut(&name) else {
                    return Ok(());
                };
                let whole = [0, 0, picture.size.0, picture.size.1];
                let mut boxes: Vec<Box4> = change.touched().collect();
                picture.change(&self.pen, &change)?;
                match sheet {
                    SheetChange::Same => {}
                    SheetChange::Gone => {
                        let sheet = picture.sheet.take();
                        boxes.extend(sheet.iter().flat_map(|sheet| sheet.filled(whole)));
                    }
                    SheetChange::New(change) => {
                        let mut sheet = Box::new(Picture::clear(&self.pen, picture.size)?);
                        sheet.change(&self.pen, &change)?;
                        boxes.extend(change.touched());
                        let last = picture.sheet.replace(sheet);
                        boxes.extend(last.iter().flat_map(|last| last.filled(whole)));
                    }
                    SheetChange::Changed(change) => {
                        if let Some(sheet) = &mut picture.sheet {
                            sheet.change(&self.pen, &change)?;
                            boxes.extend(change.touched());
                        }
                    }
                }
                for window in &mut self.windows {
                    window.changed(name, &boxes);
                }
            }
            Command::Forget(name) => {
                self.pictures.remove(&name);
            }
            Command::Read(name, reply) => {
                let pixels = (self.pictures.get(&name)).map(|picture| {
                    let whole = [0, 0, picture.size.0, picture.size.1];
                    let read = |picture: &Picture| {
                        (self.pen).read(picture.size, |staging| {
                            picture.copy_to(&self.pen, staging, whole);
                        })
                    };
                    let sheet = picture.sheet.as_deref().map_or(Ok(Vec::new()), read)?;
                    Ok::<_, String>([read(picture)?, sheet])
                });
                let _ = reply.send(pixels.transpose()?);
            }
            Command::Open {
                window,
                place,
                size,
                told,
                opened,
            } => {
                let made = self.output(place, size);
                let _ = opened.send(made.map(|output| {
                    self.windows.push(Window {
                        name: window,
                        output,
                        size,
                        parts: Vec::new(),
                        damage: Vec::new(),
                        last: vec![[0, 0, size.0, size.1]],
                        ready: false,
                        changed: Vec::new(),
                        told,
                        settled: Vec::new(),
                    });
                }));
            }
            Command::Show {
                window,
                size,
                parts,
            } => {
                if let Some(window) = self.named(window) {
                    let device = window.1.clone();
                    window.0.show(&device, size, parts)?;
                }
            }
            Command::Settle(window, reply) => {
                if let Some((window, _)) = self.named(window) {
                    window.settled.push(reply);
                }
            }
            Command::Look(window, reply) => {
                let found = self.windows.iter_mut().find(|found| found.name == window);
                let pixels = match found {
                    Some(window) => {
                        if !window.damage.is_empty() {
                            window.draw(&self.pen, &self.pictures)?;
                        }
                        match &window.output {
                            Output::Nowhere { texture, .. } => {
                                Some(self.pen.read(window.size, |staging| {
                                    // safety: both textures have the window's size
                                    unsafe { self.pen.context.CopyResource(staging, texture) }
                                })?)
                            }
                            Output::Screen { .. } => None,
                        }
                    }
                    None => None,
                };
                let _ = reply.send(pixels);
            }
            Command::Close(window, reply) => {
                self.windows.retain(|open| open.name != window);
                let _ = reply.send(());
            }
            Command::End => {}
        }
        Ok(())
    }

    fn named(&mut self, name: u64) -> Option<(&mut Window, &ID3D11Device)> {
        let window = self.windows.iter_mut().find(|window| window.name == name)?;
        Some((window, &self.pen.device))
    }

    fn output(&mut self, place: Place, size: (u32, u32)) -> Result<Output, String> {
        let hwnd = match place {
            Place::Window(hwnd) => HWND(hwnd as *mut _),
            Place::Nowhere(refresh) => {
                return Ok(Output::Nowhere {
                    texture: Output::hidden(&self.pen.device, size)?,
                    refresh,
                    next: Instant::now(),
                });
            }
        };
        let device = &self.pen.device;
        let composition = match &self.composition {
            Some(composition) => composition.clone(),
            None => (self.composition)
                .insert(composition_device(device)?)
                .clone(),
        };
        // safety: plain COM calls on interfaces that live through them
        unsafe {
            let dxgi: IDXGIDevice = device.cast().map_err(failed("no DXGI device"))?;
            let factory: IDXGIFactory2 = dxgi
                .GetAdapter()
                .and_then(|adapter| adapter.GetParent())
                .map_err(failed("no DXGI factory"))?;
            let (swapchain, flags, ready, _) = swapchain_for_canvas(
                &factory,
                device,
                size,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_IGNORE,
            )?;
            let refused = || failed("the window refused its picture");
            let target = composition
                .CreateTargetForHwnd(hwnd, true)
                .map_err(refused())?;
            let visual = composition.CreateVisual().map_err(refused())?;
            visual.SetContent(&swapchain).map_err(refused())?;
            target.SetRoot(&visual).map_err(refused())?;
            composition.Commit().map_err(refused())?;
            Ok(Output::Screen {
                swapchain,
                flags,
                ready,
                _target: target,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // the same numbers every time
    struct Dice(u64);

    impl Dice {
        fn below(&mut self, end: u32) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 33) as u32 % end
        }

        fn box_in(&mut self, (width, height): (u32, u32)) -> Box4 {
            let (left, top) = (self.below(width), self.below(height));
            let (right, bottom) = (self.below(width - left), self.below(height - top));
            [left, top, left + right + 1, top + bottom + 1]
        }

        fn color(&mut self) -> [u8; 4] {
            let alpha = [0, 0, 90, 255][self.below(4) as usize];
            let part = |dice: &mut Self| dice.below(alpha + 1) as u8;
            [part(self), part(self), part(self), alpha as u8]
        }
    }

    // a picture as the processor keeps it
    #[derive(Clone)]
    struct Model {
        size: (u32, u32),
        pixels: Vec<[u8; 4]>,
    }

    impl Model {
        fn new(size: (u32, u32), color: [u8; 4]) -> Self {
            Self {
                size,
                pixels: vec![color; (size.0 * size.1) as usize],
            }
        }

        fn at(&mut self, x: u32, y: u32) -> &mut [u8; 4] {
            &mut self.pixels[(y * self.size.0 + x) as usize]
        }

        fn change(&mut self, moved: Option<Moved>, boxes: &[Box4], pixels: &[u8]) {
            if let Some(Moved { area, by }) = moved {
                let mut before = self.clone();
                for y in area[1]..area[3] {
                    for x in area[0]..area[2] {
                        let from = (
                            i64::from(x) - i64::from(by.0),
                            i64::from(y) - i64::from(by.1),
                        );
                        let inside = (i64::from(area[0])..i64::from(area[2])).contains(&from.0)
                            && (i64::from(area[1])..i64::from(area[3])).contains(&from.1);
                        if inside {
                            *self.at(x, y) = *before.at(from.0 as u32, from.1 as u32);
                        }
                    }
                }
            }
            let mut pixels = pixels.as_chunks::<4>().0.iter();
            for &[left, top, right, bottom] in boxes {
                for y in top..bottom {
                    for x in left..right {
                        *self.at(x, y) = *pixels.next().unwrap();
                    }
                }
            }
        }

        fn lay(&mut self, over: &mut Self, place: Box4) {
            let whole = [0, 0, self.size.0, self.size.1];
            let Some(seen) = common(place, whole) else {
                return;
            };
            for y in seen[1]..seen[3].min(place[1] + over.size.1) {
                for x in seen[0]..seen[2].min(place[0] + over.size.0) {
                    let top = *over.at(x - place[0], y - place[1]);
                    let under = self.at(x, y);
                    for (part, top_part) in under.iter_mut().zip(top) {
                        let through = f32::from(*part) * f32::from(255 - top[3]) / 255.0;
                        *part = (f32::from(top_part) + through).round() as u8;
                    }
                }
            }
        }
    }

    // a scroll as a page has it, which paints the strip that came into view, or other changes
    fn change(dice: &mut Dice, size: (u32, u32), areas: &[Box4]) -> (Option<Moved>, Vec<Box4>) {
        let mut boxes: Vec<Box4> = (0..dice.below(3)).map(|_| dice.box_in(size)).collect();
        if dice.below(3) == 0 {
            return (None, boxes);
        }
        let area = areas[dice.below(areas.len() as u32) as usize];
        let [left, top, right, bottom] = area;
        let (width, height) = (right - left, bottom - top);
        let by = (
            [0, 0, dice.below(width) as i32, -(dice.below(width) as i32)][dice.below(4) as usize],
            dice.below(2 * height) as i32 - height as i32,
        );
        let (x, y) = (
            by.0.unsigned_abs().min(width),
            by.1.unsigned_abs().min(height),
        );
        boxes.push(if by.0 > 0 {
            [left, top, left + x, bottom]
        } else {
            [right - x, top, right, bottom]
        });
        boxes.push(if by.1 > 0 {
            [left, top, right, top + y]
        } else {
            [left, bottom - y, right, bottom]
        });
        boxes.retain(|[left, top, right, bottom]| left < right && top < bottom);
        (Some(Moved { area, by }), boxes)
    }

    fn pixels_for(dice: &mut Dice, boxes: &[Box4], opaque: bool) -> Vec<u8> {
        let mut pixels = Vec::new();
        for boxed in boxes {
            let mut color = dice.color();
            for at in 0..area(*boxed) {
                if at % 7 == 0 && dice.below(5) == 0 {
                    color = dice.color();
                }
                if opaque {
                    color[3] = 255;
                }
                pixels.extend(color);
            }
        }
        pixels
    }

    #[test]
    fn a_picture_that_scrolls_shows_what_moving_its_pixels_would() {
        let card = Card::software().unwrap();
        let mut dice = Dice(0x9e37_79b9_7f4a_7c15);
        let size = (150, 190);
        let areas = [[0, 0, 150, 190], [10, 20, 140, 180], [0, 100, 90, 101]];
        let mut model = Model::new(size, [1, 2, 3, 255]);
        let picture = card
            .picture(size, model.pixels.as_flattened(), false, None)
            .unwrap();
        for step in 0..120 {
            let (moved, boxes) = change(&mut dice, size, &areas);
            let pixels = pixels_for(&mut dice, &boxes, false);
            model.change(moved, &boxes, &pixels);
            assert!(picture.change(
                Change {
                    moved,
                    boxes,
                    pixels
                },
                SheetChange::Same
            ));
            if step % 5 == 0 {
                assert!(
                    picture.read().unwrap() == model.pixels.as_flattened(),
                    "after {step}"
                );
            }
        }
    }

    #[test]
    fn a_window_shows_its_parts_over_each_other_as_they_change() {
        let card = Card::software().unwrap();
        let mut dice = Dice(0x2545_f491_4f6c_dd1d);
        let size = (300, 220);
        let window = card.hidden_window(size, None, |_| {}).unwrap();
        let areas = [[0, 0, 120, 200], [5, 30, 110, 190]];
        let mut pictures: Vec<(CardPicture, Model)> = [true, false, false]
            .map(|opaque| {
                let size = if opaque { (120, 200) } else { (300, 220) };
                let model = Model::new(size, if opaque { [9, 8, 7, 255] } else { [0; 4] });
                let pixels = model.pixels.as_flattened();
                (card.picture(size, pixels, opaque, None).unwrap(), model)
            })
            .into();
        let mut sheets: [Option<Model>; 3] = Default::default();
        let mut places = [[20, 15, 300, 220], [0, 0, 300, 220], [200, 100, 260, 170]];
        for step in 0..150 {
            for at in 0..pictures.len() {
                let (picture, model) = &mut pictures[at];
                let size = model.size;
                let mut change = |model: &mut Model, opaque| {
                    let (moved, boxes) = change(&mut dice, size, &areas);
                    let pixels = pixels_for(&mut dice, &boxes, opaque);
                    model.change(moved, &boxes, &pixels);
                    Change {
                        moved,
                        boxes,
                        pixels,
                    }
                };
                let own = change(model, picture.0.opaque);
                let sheet = match (step + at) % 9 {
                    0 => {
                        sheets[at] = None;
                        SheetChange::Gone
                    }
                    4 => {
                        let mut clear = Model::new(size, [0; 4]);
                        let change = change(&mut clear, false);
                        sheets[at] = Some(clear);
                        SheetChange::New(change)
                    }
                    5..8 if let Some(sheet) = &mut sheets[at] => {
                        SheetChange::Changed(change(sheet, false))
                    }
                    _ => SheetChange::Same,
                };
                assert!(picture.change(own, sheet));
            }
            if dice.below(4) == 0 {
                let moved = dice.box_in(size);
                places[2] = moved;
            }
            let base = [30, 60, dice.below(2) as u8 * 90];
            let mut parts = vec![Part::Color {
                place: [0, 0, 300, 220],
                rgb: base,
            }];
            let shown = 1 + dice.below(3) as usize;
            for ((picture, _), place) in pictures.iter().zip(places).take(shown) {
                parts.push(Part::Picture {
                    picture: picture.clone(),
                    place,
                });
            }
            window.show(size, parts);
            if step % 3 != 0 {
                assert!(window.settle(Duration::from_secs(20)));
                continue;
            }
            let mut model = Model::new(size, [base[0], base[1], base[2], 255]);
            let layers = pictures.iter_mut().zip(&mut sheets).zip(places).take(shown);
            for (((_, picture), sheet), place) in layers {
                model.lay(picture, place);
                if let Some(sheet) = sheet {
                    model.lay(sheet, place);
                }
            }
            let read = window.read().unwrap();
            let far = (read.iter().zip(model.pixels.as_flattened()))
                .position(|(a, b)| a.abs_diff(*b) > 2);
            let at = far.map(|at| (at as u32 / 4 % size.0, at as u32 / 4 / size.0));
            assert_eq!(at, None, "after {step}");
        }
    }

    #[test]
    fn a_change_that_does_not_fit_the_picture_is_refused() {
        let card = Card::software().unwrap();
        let picture = card.picture((4, 4), &[7; 64], true, None).unwrap();
        let moved = |area| {
            Some(Moved {
                area,
                by: (i32::MIN, i32::MAX),
            })
        };
        let change = |moved, boxes, pixels| Change {
            moved,
            boxes,
            pixels,
        };
        let changes = |change| {
            let sheet = picture.change(Change::default(), SheetChange::New(Change::clone(&change)));
            (picture.change(change, SheetChange::Same), sheet)
        };
        for wrong in [
            change(None, vec![[0, 0, 5, 1]], vec![0; 20]),
            change(None, vec![[2, 0, 2, 4]], vec![]),
            change(None, vec![[0, 0, 1, 1]], vec![0; 8]),
            change(moved([0, 0, 4, 5]), vec![], vec![]),
        ] {
            assert_eq!(changes(wrong), (false, false));
        }
        assert_eq!(
            changes(change(moved([0, 0, 4, 4]), vec![], vec![])),
            (true, true)
        );
        assert_eq!(picture.read().unwrap(), [7; 64]);
        assert!(card.picture((4, 4), &[7; 60], true, None).is_err());
    }

    #[test]
    fn only_shown_pictures_tell_of_it_and_a_window_keeps_the_pace_of_its_display() {
        let card = Card::software().unwrap();
        let counter = || {
            let count = Arc::new(AtomicU64::new(0));
            let own = count.clone();
            let tell: PictureShown = Arc::new(move || {
                own.fetch_add(1, Ordering::SeqCst);
            });
            (count, tell)
        };
        let ((shown, tell_shown), (hidden, tell_hidden)) = (counter(), counter());
        let first = card
            .picture((8, 8), &[255; 256], true, Some(tell_shown))
            .unwrap();
        let second = card
            .picture((8, 8), &[255; 256], true, Some(tell_hidden))
            .unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let own = frames.clone();
        let refresh = Duration::from_millis(20);
        let window = card
            .hidden_window((8, 8), Some(refresh), move |at| {
                own.lock().unwrap().push(at)
            })
            .unwrap();
        let part = Part::Picture {
            picture: first.clone(),
            place: [0, 0, 8, 8],
        };
        window.show((8, 8), vec![part]);
        assert!(window.settle(Duration::from_secs(20)));
        for _ in 0..30 {
            for picture in [&first, &second] {
                let change = Change {
                    moved: None,
                    boxes: vec![[0, 0, 1, 1]],
                    pixels: vec![9; 4],
                };
                assert!(picture.change(change, SheetChange::Same));
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        assert!(window.settle(Duration::from_secs(20)));
        let frames = frames.lock().unwrap();
        // each one after a refresh of its own, and none for a picture that is not in the window
        for pair in frames.windows(2) {
            assert!(pair[1] - pair[0] > refresh / 4, "{:?}", pair[1] - pair[0]);
        }
        assert!((3..=20).contains(&frames.len()), "{}", frames.len());
        assert_eq!(shown.load(Ordering::SeqCst), frames.len() as u64);
        assert_eq!(hidden.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_filled_squares_of_a_picture_are_few_boxes_that_hold_all_of_it() {
        let size = (300, 200);
        let mut tiles = Tiles::of(size, &vec![0; 300 * 200 * 4]);
        assert!(tiles.within([0, 0, 300, 200]).is_empty());
        tiles.note([0, 0, 300, 40], &vec![255; 300 * 40 * 4]);
        assert_eq!(tiles.within([0, 0, 300, 200]), [[0, 0, 300, 64]]);
        tiles.note([250, 30, 260, 180], &vec![1; 10 * 150 * 4]);
        assert_eq!(
            tiles.within([0, 0, 300, 200]),
            [[0, 0, 300, 64], [192, 64, 300, 192]]
        );
        assert_eq!(
            tiles.within([10, 10, 200, 100]),
            [[10, 10, 200, 64], [192, 64, 200, 100]]
        );
        // a square is clear again only once all of it was seen to be
        tiles.note([0, 0, 300, 50], &vec![0; 300 * 50 * 4]);
        assert_eq!(tiles.within([0, 0, 300, 64]), [[0, 0, 300, 64]]);
        tiles.note([0, 0, 300, 64], &vec![0; 300 * 64 * 4]);
        assert_eq!(tiles.within([0, 0, 300, 200]), [[192, 64, 300, 192]]);
    }
}
