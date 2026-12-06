// frames reach the screen through a DirectComposition swapchain: the part of the software
// canvas that changed is uploaded into a texture holding the whole frame, copied into the
// premultiplied BGRA back buffer and presented on the display's vsync; video frames go to
// swapchains of their own in visuals under the canvas, which the GPU scales into the boxes
// the canvas leaves transparent, and a frame the decoder left on the GPU is copied there
// through a shared texture without reaching memory; while the window is on a display in HDR,
// frames of HDR video reach theirs as HDR10, as Chromium shows them

use crate::image::Image;
use crate::paint::{Plane, PlaneFrame, Revision};
use crate::video::VideoSurface;
use std::ffi::c_void;
use std::sync::{Arc, OnceLock, Weak};
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device, ID3D11Device1, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCOMPOSITION_BORDER_MODE_HARD,
    IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE, DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory1,
    IDXGIFactory2, IDXGIKeyedMutex, IDXGIOutput6, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT, Interface, s, w};

type FarProc = unsafe extern "system" fn() -> isize;
type CreateDeviceFn = unsafe extern "system" fn(
    *mut c_void,
    D3D_DRIVER_TYPE,
    HMODULE,
    D3D11_CREATE_DEVICE_FLAG,
    *const D3D_FEATURE_LEVEL,
    u32,
    u32,
    *mut *mut c_void,
    *mut D3D_FEATURE_LEVEL,
    *mut *mut c_void,
) -> HRESULT;
type CreateCompositionFn =
    unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT;
type CreateDxgiFactoryFn = unsafe extern "system" fn(*const GUID, *mut *mut c_void) -> HRESULT;

struct GraphicsApi {
    create_device: CreateDeviceFn,
    create_composition: CreateCompositionFn,
    create_factory: CreateDxgiFactoryFn,
}

// loaded on first DirectComposition use so processes without video never pull in d3d11/dcomp/dxgi
fn graphics_api() -> Result<&'static GraphicsApi, String> {
    static API: OnceLock<Result<GraphicsApi, String>> = OnceLock::new();
    API.get_or_init(|| {
        // safety: dlls stay loaded for the process lifetime and exports match windows sdk signatures
        unsafe {
            let d3d11 =
                LoadLibraryW(w!("d3d11.dll")).map_err(failed("d3d11.dll failed to load"))?;
            let dcomp =
                LoadLibraryW(w!("dcomp.dll")).map_err(failed("dcomp.dll failed to load"))?;
            let dxgi = LoadLibraryW(w!("dxgi.dll")).map_err(failed("dxgi.dll failed to load"))?;
            let create_device = GetProcAddress(d3d11, s!("D3D11CreateDevice"))
                .ok_or_else(|| "D3D11CreateDevice was not found".to_string())?;
            let create_composition = GetProcAddress(dcomp, s!("DCompositionCreateDevice"))
                .ok_or_else(|| "DCompositionCreateDevice was not found".to_string())?;
            let create_factory = GetProcAddress(dxgi, s!("CreateDXGIFactory1"))
                .ok_or_else(|| "CreateDXGIFactory1 was not found".to_string())?;
            Ok(GraphicsApi {
                create_device: std::mem::transmute::<FarProc, CreateDeviceFn>(create_device),
                create_composition: std::mem::transmute::<FarProc, CreateCompositionFn>(
                    create_composition,
                ),
                create_factory: std::mem::transmute::<FarProc, CreateDxgiFactoryFn>(create_factory),
            })
        }
    })
    .as_ref()
    .map_err(Clone::clone)
}

unsafe fn create_dxgi_factory(api: &GraphicsApi) -> windows::core::Result<IDXGIFactory1> {
    let mut raw: *mut c_void = std::ptr::null_mut();
    // safety: raw receives an owning IDXGIFactory1 interface pointer on success
    unsafe {
        (api.create_factory)(&IDXGIFactory1::IID, &mut raw).ok()?;
        Ok(IDXGIFactory1::from_raw(raw))
    }
}

const BUFFER_COUNT: u32 = 2;
// the most bytes of upload buffer kept from one present to the next
const STAGING_KEPT: usize = 4 << 20;
// collapse to a full-frame present once dirty rects exceed this count or 70% of surface area
const MAX_DIRTY_RECTS: usize = 16;
const FULL_PRESENT_NUM: u64 = 7;
const FULL_PRESENT_DEN: u64 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PresentPlan {
    pub(crate) uploads: Vec<[u32; 4]>,
    pub(crate) copies: Vec<[u32; 4]>,
    // empty means full-frame present (DirtyRectsCount = 0, pDirtyRects = NULL)
    pub(crate) dirty_rects: Vec<[u32; 4]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PresentAction {
    Skip,
    Frame(PresentPlan),
}

fn rects_can_coalesce(a: [u32; 4], b: [u32; 4]) -> bool {
    let overlap = a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3];
    let touch_h = (a[2] == b[0] || b[2] == a[0]) && a[1] == b[1] && a[3] == b[3];
    let touch_v = (a[3] == b[1] || b[3] == a[1]) && a[0] == b[0] && a[2] == b[2];
    overlap || touch_h || touch_v
}

// clamps boxes to surface bounds, merges overlapping/aligned-adjacent boxes, and collapses to
// full surface when damage covers most of the frame or fragments into too many rects
pub(crate) fn coalesce_rects(rects: &[[u32; 4]], surface: (u32, u32)) -> Vec<[u32; 4]> {
    let (columns, rows) = surface;
    let mut out: Vec<[u32; 4]> = rects
        .iter()
        .filter_map(|&[l, t, r, b]| {
            let l = l.min(columns);
            let t = t.min(rows);
            let r = r.min(columns);
            let b = b.min(rows);
            (l < r && t < b).then_some([l, t, r, b])
        })
        .collect();
    if out.is_empty() {
        return out;
    }
    let mut merged = true;
    while merged {
        merged = false;
        'outer: for i in 0..out.len() {
            for j in (i + 1)..out.len() {
                if rects_can_coalesce(out[i], out[j]) {
                    let b = out.swap_remove(j);
                    out[i] = [
                        out[i][0].min(b[0]),
                        out[i][1].min(b[1]),
                        out[i][2].max(b[2]),
                        out[i][3].max(b[3]),
                    ];
                    merged = true;
                    break 'outer;
                }
            }
        }
    }
    let surface_area = u64::from(columns) * u64::from(rows);
    let dirty_area: u64 = out
        .iter()
        .map(|[l, t, r, b]| u64::from(r - l) * u64::from(b - t))
        .sum();
    if out.len() > MAX_DIRTY_RECTS
        || (surface_area > 0 && dirty_area * FULL_PRESENT_DEN >= surface_area * FULL_PRESENT_NUM)
    {
        return vec![[0, 0, columns, rows]];
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_present(
    surface: (u32, u32),
    canvas: (u32, u32),
    revision_id: Option<u64>,
    base_revision: Option<u64>,
    raw_boxes: Option<&[[u32; 4]]>,
    shown: Option<u64>,
    presented: bool,
    last_boxes: &[[u32; 4]],
) -> PresentAction {
    if presented && revision_id.is_some() && shown == revision_id {
        return PresentAction::Skip;
    }
    let (columns, rows) = surface;
    let (width, height) = canvas;
    let whole = [0, 0, columns, rows];
    let uploads = match (base_revision, raw_boxes) {
        (Some(base), Some(boxes)) if shown == Some(base) => {
            let expanded: Vec<[u32; 4]> = boxes
                .iter()
                .map(|&[left, top, right, bottom]| {
                    // a box reaching the canvas edge covers edge pixels repeated past it
                    let right = if right >= width { columns } else { right };
                    let bottom = if bottom >= height { rows } else { bottom };
                    [left, top, right, bottom]
                })
                .collect();
            let coalesced = coalesce_rects(&expanded, surface);
            if coalesced.is_empty() {
                if presented {
                    return PresentAction::Skip;
                }
                vec![whole]
            } else {
                coalesced
            }
        }
        _ => vec![whole],
    };

    let full_upload = uploads.len() == 1 && uploads[0] == whole;
    let last_was_whole = last_boxes.is_empty() || (last_boxes.len() == 1 && last_boxes[0] == whole);
    let copies = if !presented || full_upload || last_was_whole {
        vec![whole]
    } else {
        let mut combined = Vec::with_capacity(uploads.len() + last_boxes.len());
        combined.extend_from_slice(&uploads);
        combined.extend_from_slice(last_boxes);
        coalesce_rects(&combined, surface)
    };
    // dxgi flip-model swapchains require a full present first and after every resize
    let dirty_rects = if !presented || full_upload {
        Vec::new()
    } else {
        uploads.clone()
    };

    PresentAction::Frame(PresentPlan {
        uploads,
        copies,
        dirty_rects,
    })
}

fn failed(step: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |error| format!("{step}: {error}")
}

pub(crate) struct Presenter {
    hwnd: isize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    factory: IDXGIFactory2,
    swapchain: IDXGISwapChain1,
    composition: IDCompositionDevice,
    // the target keeps the tree on the window; its root holds the planes under the canvas
    target: Option<IDCompositionTarget>,
    // a window starts on WARP and may move to the GPU's own device once, with its first
    // video, so a process that shows none never loads the vendor's driver, which stays
    // loaded and holds its memory once it has been
    may_move: bool,
    root: IDCompositionVisual,
    _canvas: IDCompositionVisual,
    planes: Vec<ShownPlane>,
    size: (u32, u32),
    // the whole frame at the surface size, which a back buffer copies from
    frame: Option<ID3D11Texture2D>,
    // the canvas revision the frame texture holds
    shown: Option<u64>,
    // true once at least one full present succeeded on the current swapchain size
    presented: bool,
    // boxes changed by the previous present, copied again into the two-frame-old back buffer
    last_boxes: Vec<[u32; 4]>,
    // upload, copy, and Present1 dirty rect counts from the most recent present
    last_plan_counts: (usize, usize, usize),
    // the page's canvas colour, swizzled, which fills the window past a frame made for a
    // smaller size
    edge: [u8; 4],
    // the uploaded box swizzled to BGRA, kept to avoid an allocation per frame
    staging: Vec<u8>,
    // decoder surfaces opened on this device, kept while the decoder's pool keeps them
    opened: Vec<(Weak<dyn VideoSurface>, ID3D11Texture2D, IDXGIKeyedMutex)>,
    // a factory that sees the displays as they are now, and whether the window's is in HDR
    outputs: IDXGIFactory1,
    display: Option<(HMONITOR, bool)>,
    // set once an HDR10 frame could not be shared or its colour space was refused, after
    // which HDR video is shown as the decoder maps it to SDR, as on an SDR display
    sdr_only: bool,
}

// a video frame's swapchain, in a visual that places and scales it inside one that clips it
// to the box it shows in
struct ShownPlane {
    clip: IDCompositionVisual,
    content: IDCompositionVisual,
    swapchain: IDXGISwapChain1,
    plane: Plane,
    frame: Arc<Image>,
    format: DXGI_FORMAT,
}

// heavy d3d11, dxgi and directcomposition setup built off the ui thread before hwnd attach
pub(crate) struct PreparedPresenter(Presenter);

// safety: d3d11, dxgi and directcomposition objects are free-threaded before hwnd attach,
// and ownership moves exclusively to the ui thread before attach_to or present runs
unsafe impl Send for PreparedPresenter {}

impl Presenter {
    pub(crate) fn new(hwnd: isize, width: u32, height: u32) -> Result<Self, String> {
        Self::on_device(hwnd, width, height, true)
            .or_else(|_| Self::on_device(hwnd, width, height, false))
    }

    pub(crate) fn prepare_for_video(width: u32, height: u32) -> Result<PreparedPresenter, String> {
        Self::build_detached(width, height, false)
            .or_else(|_| Self::build_detached(width, height, true))
            .map(PreparedPresenter)
    }

    pub(crate) fn attach_to(mut prepared: PreparedPresenter, hwnd: isize) -> Result<Self, String> {
        prepared.0.hwnd = hwnd;
        prepared.0.target = Some(prepared.0.attach()?);
        Ok(prepared.0)
    }

    // a decoder's frames are shared with the GPU's own device without a copy, so a window
    // moves there the first time it shows video and stays; if it cannot, it stays on WARP
    pub(crate) fn show_video(&mut self) {
        if !self.may_move {
            return;
        }
        self.may_move = false;
        // a window takes one composition target, so this one goes before the next is made
        self.target = None;
        match Self::on_device(self.hwnd, self.size.0, self.size.1, false) {
            Ok(moved) => {
                let edge = self.edge;
                *self = moved;
                self.edge = edge;
            }
            Err(error) => {
                eprintln!("ceri: video stays on the software device, {error}");
                self.target = self.attach().ok();
            }
        }
    }

    // puts the visual tree on the window
    fn attach(&self) -> Result<IDCompositionTarget, String> {
        // SAFETY: plain COM calls on interfaces this presenter owns
        unsafe {
            let target = self
                .composition
                .CreateTargetForHwnd(HWND(self.hwnd as *mut _), true)
                .map_err(failed("the window refused a composition target"))?;
            target
                .SetRoot(&self.root)
                .map_err(failed("the visual could not be attached"))?;
            self.composition
                .Commit()
                .map_err(failed("the composition could not be committed"))?;
            Ok(target)
        }
    }

    fn on_device(hwnd: isize, width: u32, height: u32, warp: bool) -> Result<Self, String> {
        let mut presenter = Self::build_detached(width, height, warp)?;
        presenter.hwnd = hwnd;
        presenter.target = Some(presenter.attach()?);
        Ok(presenter)
    }

    fn build_detached(width: u32, height: u32, warp: bool) -> Result<Self, String> {
        let api = graphics_api()?;
        let (width, height) = (width.max(1), height.max(1));
        let mut raw_device: *mut c_void = std::ptr::null_mut();
        let mut raw_context: *mut c_void = std::ptr::null_mut();
        // safety: the out pointers refer to live locals for the duration of the call
        unsafe {
            (api.create_device)(
                std::ptr::null_mut(),
                if warp {
                    D3D_DRIVER_TYPE_WARP
                } else {
                    D3D_DRIVER_TYPE_HARDWARE
                },
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                std::ptr::null(),
                0,
                D3D11_SDK_VERSION,
                &mut raw_device,
                std::ptr::null_mut(),
                &mut raw_context,
            )
            .ok()
        }
        .map_err(failed("the Direct3D device could not be created"))?;
        let device = (!raw_device.is_null())
            .then(|| unsafe { ID3D11Device::from_raw(raw_device) })
            .ok_or("Direct3D returned no device")?;
        let context = (!raw_context.is_null())
            .then(|| unsafe { ID3D11DeviceContext::from_raw(raw_context) })
            .ok_or("Direct3D returned no device context")?;
        // safety: plain COM calls on interfaces this function owns
        unsafe {
            let dxgi: IDXGIDevice = device.cast().map_err(failed("no DXGI device"))?;
            let factory: IDXGIFactory2 = dxgi
                .GetAdapter()
                .and_then(|adapter| adapter.GetParent())
                .map_err(failed("no DXGI factory"))?;
            let swapchain = swapchain_for(
                &factory,
                &device,
                (width, height),
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_ALPHA_MODE_PREMULTIPLIED,
            )?;
            let mut raw_comp: *mut c_void = std::ptr::null_mut();
            (api.create_composition)(dxgi.as_raw(), &IDCompositionDevice::IID, &mut raw_comp)
                .ok()
                .map_err(failed("no composition device"))?;
            let composition = (!raw_comp.is_null())
                .then(|| IDCompositionDevice::from_raw(raw_comp))
                .ok_or("no composition device")?;
            let root = composition
                .CreateVisual()
                .map_err(failed("no composition visual"))?;
            let canvas = composition
                .CreateVisual()
                .map_err(failed("no composition visual"))?;
            canvas
                .SetContent(&swapchain)
                .map_err(failed("the swapchain could not be shown"))?;
            root.AddVisual(&canvas, false, None)
                .map_err(failed("the canvas visual could not be attached"))?;
            Ok(Self {
                hwnd: 0,
                device,
                context,
                factory,
                swapchain,
                composition,
                target: None,
                may_move: warp,
                root,
                _canvas: canvas,
                planes: Vec::new(),
                size: (width, height),
                frame: None,
                shown: None,
                presented: false,
                last_boxes: vec![[0, 0, width, height]],
                last_plan_counts: (0, 0, 0),
                edge: [0, 0, 0, 255],
                staging: Vec::new(),
                opened: Vec::new(),
                outputs: create_dxgi_factory(api).map_err(failed("no DXGI factory"))?,
                display: None,
                sdr_only: false,
            })
        }
    }

    // uploads premultiplied RGBA pixels and presents them on the next vsync; with the canvas
    // revision only the boxes changed since the shown one are uploaded
    pub(crate) fn present(
        &mut self,
        rgba: &[u8],
        canvas: (u32, u32),
        surface: (u32, u32),
        revision: Option<Revision>,
        planes: &[PlaneFrame],
    ) -> Result<(), String> {
        let mut scratch: Vec<[u32; 4]> = Vec::new();
        let (revision_id, base_revision, raw_boxes) = match revision {
            Some(Revision { id, changed }) => match changed {
                Some((base, boxes)) => {
                    scratch.extend(boxes.iter());
                    (Some(id), Some(base), Some(scratch.as_slice()))
                }
                None => (Some(id), None, None),
            },
            None => (None, None, None),
        };
        self.present_with_damage(
            rgba,
            canvas,
            surface,
            revision_id,
            base_revision,
            raw_boxes,
            planes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_with_damage(
        &mut self,
        rgba: &[u8],
        (width, height): (u32, u32),
        surface: (u32, u32),
        revision_id: Option<u64>,
        base_revision: Option<u64>,
        raw_boxes: Option<&[[u32; 4]]>,
        planes: &[PlaneFrame],
    ) -> Result<(), String> {
        self.show_planes(planes)?;
        let surface = (surface.0.max(1), surface.1.max(1));
        let (columns, rows) = surface;
        let whole = [0, 0, columns, rows];
        if surface != self.size {
            self.frame = None;
            self.shown = None;
            self.presented = false;
            self.last_boxes.clear();
            // SAFETY: no back buffer reference is held across the resize
            unsafe {
                self.swapchain.ResizeBuffers(
                    BUFFER_COUNT,
                    columns,
                    rows,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
            .map_err(|error| format!("the swapchain could not resize: {error}"))?;
            self.size = surface;
        }
        if width == 0 || height == 0 || rgba.len() < width as usize * height as usize * 4 {
            return Err("the frame has no pixels to present".to_string());
        }
        let frame = match &self.frame {
            Some(frame) => frame.clone(),
            None => {
                let frame = self.frame_texture(surface)?;
                self.shown = None;
                self.presented = false;
                self.last_boxes = vec![whole];
                self.frame = Some(frame.clone());
                frame
            }
        };
        let plan = match plan_present(
            surface,
            (width, height),
            revision_id,
            base_revision,
            raw_boxes,
            self.shown,
            self.presented,
            &self.last_boxes,
        ) {
            PresentAction::Skip => return Ok(()),
            PresentAction::Frame(plan) => plan,
        };
        let region = |[left, top, right, bottom]: [u32; 4]| D3D11_BOX {
            left,
            top,
            front: 0,
            right,
            bottom,
            back: 1,
        };
        let source_stride = width as usize * 4;
        for &[left, top, right, bottom] in &plan.uploads {
            let row_bytes = (right - left) as usize * 4;
            self.staging.clear();
            self.staging.resize(row_bytes * (bottom - top) as usize, 0);
            if right <= width && bottom <= height {
                let start_col = left as usize * 4;
                let end_col = right as usize * 4;
                for (row, target) in (top..bottom).zip(self.staging.chunks_exact_mut(row_bytes)) {
                    let source = &rgba[row as usize * source_stride + start_col
                        ..row as usize * source_stride + end_col];
                    for (from, to) in source
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(target.as_chunks_mut::<4>().0.iter_mut())
                    {
                        *to = [from[2], from[1], from[0], from[3]];
                    }
                }
            } else {
                // a canvas a pixel short of the surface after rounding repeats its edge, since
                // flip model back buffers start undefined
                for (row, target) in (top..bottom).zip(self.staging.chunks_exact_mut(row_bytes)) {
                    let source_row = row.min(height - 1) as usize * source_stride;
                    let source = &rgba[source_row..source_row + source_stride];
                    for (column, to) in (left..right).zip(target.as_chunks_mut::<4>().0.iter_mut())
                    {
                        let from = &source[column.min(width - 1) as usize * 4..][..4];
                        *to = [from[2], from[1], from[0], from[3]];
                    }
                }
            }
            // SAFETY: the staging buffer holds the boxed rows at row_bytes each, and the box
            // lies inside the frame texture, which has the surface size
            unsafe {
                self.context.UpdateSubresource(
                    &frame,
                    0,
                    Some(&region([left, top, right, bottom])),
                    self.staging.as_ptr().cast(),
                    row_bytes as u32,
                    0,
                );
            }
        }
        // a whole upload leaves a buffer the size of the frame, which the boxes that follow
        // have no use for
        if self.staging.capacity() > STAGING_KEPT {
            self.staging = Vec::new();
        }
        let mut dirty_rects: Vec<RECT> = plan
            .dirty_rects
            .iter()
            .map(|&[left, top, right, bottom]| RECT {
                left: left as i32,
                top: top as i32,
                right: right as i32,
                bottom: bottom as i32,
            })
            .collect();
        let params = if dirty_rects.is_empty() {
            DXGI_PRESENT_PARAMETERS::default()
        } else {
            DXGI_PRESENT_PARAMETERS {
                DirtyRectsCount: dirty_rects.len() as u32,
                pDirtyRects: dirty_rects.as_mut_ptr(),
                pScrollRect: std::ptr::null_mut(),
                pScrollOffset: std::ptr::null_mut(),
            }
        };
        // safety: every copied box lies inside textures of surface size, and dirty_rects
        // outlives Present1
        unsafe {
            let buffer: ID3D11Texture2D = self
                .swapchain
                .GetBuffer(0)
                .map_err(|error| format!("no back buffer: {error}"))?;
            if plan.copies.len() == 1 && plan.copies[0] == whole {
                self.context.CopyResource(&buffer, &frame);
            } else {
                for &copied in &plan.copies {
                    self.context.CopySubresourceRegion(
                        &buffer,
                        0,
                        copied[0],
                        copied[1],
                        0,
                        &frame,
                        0,
                        Some(&region(copied)),
                    );
                }
            }
            self.swapchain
                .Present1(1, DXGI_PRESENT(0), &params)
                .ok()
                .map_err(|error| format!("the frame could not be presented: {error}"))?;
        }
        self.presented = true;
        self.shown = revision_id;
        self.last_plan_counts = (
            plan.uploads.len(),
            plan.copies.len(),
            plan.dirty_rects.len(),
        );
        self.last_boxes = plan.uploads;
        Ok(())
    }

    // the colour the window takes past a frame of an earlier size: the page's canvas colour
    pub(crate) fn set_edge(&mut self, [red, green, blue]: [u8; 3]) {
        self.edge = [blue, green, red, 255];
    }

    // keeps the window covered as it resizes, before a frame of the new size is made: the
    // last frame stays where it was and the rest takes its edge colour, where the window
    // would otherwise show through blank
    pub(crate) fn extend(&mut self, surface: (u32, u32)) -> Result<(), String> {
        let surface = (surface.0.max(1), surface.1.max(1));
        let Some(old) = self.frame.clone() else {
            return Ok(());
        };
        if surface == self.size {
            return Ok(());
        }
        let kept = [0, 0, self.size.0.min(surface.0), self.size.1.min(surface.1)];
        let frame = self.frame_texture(surface)?;
        let (columns, rows) = surface;
        // SAFETY: no back buffer reference is held across the resize, every box lies inside
        // the textures it names, and the staging rows hold the boxes they are copied into
        unsafe {
            self.context.CopySubresourceRegion(
                &frame,
                0,
                0,
                0,
                0,
                &old,
                0,
                Some(&D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: kept[2],
                    bottom: kept[3],
                    back: 1,
                }),
            );
            for [left, top, right, bottom] in
                [[kept[2], 0, columns, rows], [0, kept[3], kept[2], rows]]
            {
                if left >= right || top >= bottom {
                    continue;
                }
                let row_bytes = (right - left) as usize * 4;
                self.staging.clear();
                self.staging.extend(
                    std::iter::repeat_n(self.edge, row_bytes / 4 * (bottom - top) as usize)
                        .flatten(),
                );
                self.context.UpdateSubresource(
                    &frame,
                    0,
                    Some(&D3D11_BOX {
                        left,
                        top,
                        front: 0,
                        right,
                        bottom,
                        back: 1,
                    }),
                    self.staging.as_ptr().cast(),
                    row_bytes as u32,
                    0,
                );
            }
            self.swapchain
                .ResizeBuffers(
                    BUFFER_COUNT,
                    columns,
                    rows,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
                .map_err(|error| format!("the swapchain could not resize: {error}"))?;
            let buffer: ID3D11Texture2D = self
                .swapchain
                .GetBuffer(0)
                .map_err(|error| format!("no back buffer: {error}"))?;
            self.context.CopyResource(&buffer, &frame);
            drop(buffer);
            self.swapchain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| format!("the frame could not be presented: {error}"))?;
        }
        self.size = surface;
        self.frame = Some(frame);
        // the frame no longer holds any canvas revision, and both back buffers need it whole
        self.shown = None;
        self.presented = true;
        self.last_boxes = vec![[0, 0, columns, rows]];
        self.last_plan_counts = (1, 1, 0);
        if self.staging.capacity() > STAGING_KEPT {
            self.staging = Vec::new();
        }
        Ok(())
    }

    // the visuals follow the planes, each new frame is uploaded whole and presented, and the
    // tree is committed when a visual came, went or moved
    fn show_planes(&mut self, planes: &[PlaneFrame]) -> Result<(), String> {
        let surfaces = || planes.iter().filter_map(|(_, _, surface)| surface.as_ref());
        let hdr = surfaces().next().is_some() && !self.sdr_only && self.display_hdr();
        for surface in surfaces() {
            surface.show_hdr(hdr);
        }
        let mut moved = false;
        let mut kept = Vec::with_capacity(planes.len());
        for (at, shown) in std::mem::take(&mut self.planes).into_iter().enumerate() {
            if planes.get(at).is_some_and(|(plane, _, surface)| {
                plane.size == shown.plane.size && format_of(surface.as_ref(), hdr) == shown.format
            }) {
                kept.push(shown);
            } else {
                // SAFETY: the clip visual is a child of the root
                unsafe { self.root.RemoveVisual(&shown.clip) }
                    .map_err(failed("a video visual could not be removed"))?;
                moved = true;
            }
        }
        self.planes = kept;
        for (at, (plane, frame, surface)) in planes.iter().enumerate() {
            let fresh = at >= self.planes.len();
            if fresh {
                let format = format_of(surface.as_ref(), hdr);
                let shown = self.plane_visual(plane, frame.clone(), format)?;
                self.planes.push(shown);
            }
            let shown = &mut self.planes[at];
            if fresh || shown.plane != *plane {
                place(shown, plane)?;
                shown.plane = plane.clone();
                moved = true;
            }
            if fresh || !Arc::ptr_eq(&shown.frame, frame) {
                shown.frame = frame.clone();
                let (swapchain, format) = (shown.swapchain.clone(), shown.format);
                match surface {
                    Some(surface) => self.copy_surface(&swapchain, format, surface, plane.size)?,
                    None => upload(&self.context, &swapchain, frame)?,
                }
            }
        }
        if moved {
            // SAFETY: a plain COM call on the device this presenter owns
            unsafe { self.composition.Commit() }
                .map_err(failed("the composition could not be committed"))?;
        }
        Ok(())
    }

    // whether the display holding most of the window is in HDR, looked up again when the
    // window reaches another display or DXGI says the displays changed
    fn display_hdr(&mut self) -> bool {
        // SAFETY: plain calls on the window this presenter draws into and a factory it owns
        unsafe {
            let monitor = MonitorFromWindow(HWND(self.hwnd as *mut _), MONITOR_DEFAULTTONEAREST);
            if !self.outputs.IsCurrent().as_bool() {
                let Ok(api) = graphics_api() else {
                    return false;
                };
                let Ok(outputs) = create_dxgi_factory(api) else {
                    return false;
                };
                self.outputs = outputs;
                self.display = None;
            }
            if let Some((known, hdr)) = self.display
                && known == monitor
            {
                return hdr;
            }
            let hdr = (0..)
                .map_while(|at| self.outputs.EnumAdapters1(at).ok())
                .flat_map(|adapter| (0..).map_while(move |at| adapter.EnumOutputs(at).ok()))
                .filter_map(|output| output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok())
                .any(|output| {
                    output.Monitor == monitor
                        && output.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                });
            self.display = Some((monitor, hdr));
            hdr
        }
    }

    // the surface's texture goes to the back buffer on the GPU; when this device cannot open
    // it, or it is HDR10 and the swapchain is not, the decoder reads it back in SDR and its
    // rows are uploaded instead
    fn copy_surface(
        &mut self,
        swapchain: &IDXGISwapChain1,
        format: DXGI_FORMAT,
        surface: &Arc<dyn VideoSurface>,
        (width, height): (u32, u32),
    ) -> Result<(), String> {
        let hdr10 = format == DXGI_FORMAT_R10G10B10A2_UNORM;
        let at = if surface.hdr10() == hdr10 {
            self.opened_at(surface)
        } else {
            None
        };
        if at.is_none() && hdr10 {
            // the frame is dropped and the next ones go to a BGRA swapchain
            self.sdr_only = true;
            return Ok(());
        }
        // SAFETY: the back buffer and the opened texture are both the frame's size in one
        // format, and the keyed mutex is held while the copy is queued
        unsafe {
            let buffer: ID3D11Texture2D = swapchain
                .GetBuffer(0)
                .map_err(failed("no video back buffer"))?;
            match at {
                Some(at) => {
                    let (_, texture, mutex) = &self.opened[at];
                    // windows-rs turns a timeout into success, so the wait is unbounded
                    mutex
                        .AcquireSync(0, u32::MAX)
                        .map_err(failed("a video frame stayed locked"))?;
                    self.context.CopyResource(&buffer, texture);
                    mutex
                        .ReleaseSync(0)
                        .map_err(failed("a video frame could not be unlocked"))?;
                }
                None => {
                    let bgra = surface.read()?;
                    if bgra.len() < width as usize * height as usize * 4 {
                        return Err("a video frame is short of its size".to_string());
                    }
                    self.context.UpdateSubresource(
                        &buffer,
                        0,
                        None,
                        bgra.as_ptr().cast(),
                        width * 4,
                        0,
                    );
                }
            }
            swapchain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(failed("a video frame could not be presented"))
        }
    }

    fn opened_at(&mut self, surface: &Arc<dyn VideoSurface>) -> Option<usize> {
        self.opened.retain(|(kept, ..)| kept.strong_count() > 0);
        let known = self
            .opened
            .iter()
            .position(|(kept, ..)| std::ptr::addr_eq(kept.as_ptr(), Arc::as_ptr(surface)));
        known.or_else(|| {
            let opened = self.open_surface(surface)?;
            self.opened.push(opened);
            Some(self.opened.len() - 1)
        })
    }

    fn open_surface(
        &self,
        surface: &Arc<dyn VideoSurface>,
    ) -> Option<(Weak<dyn VideoSurface>, ID3D11Texture2D, IDXGIKeyedMutex)> {
        // SAFETY: the handle stays open while the surface lives, which outlasts the call
        unsafe {
            let texture: ID3D11Texture2D = self
                .device
                .cast::<ID3D11Device1>()
                .ok()?
                .OpenSharedResource1(HANDLE(surface.shared_handle() as *mut _))
                .ok()?;
            let mutex = texture.cast().ok()?;
            Some((Arc::downgrade(surface), texture, mutex))
        }
    }

    fn plane_visual(
        &mut self,
        plane: &Plane,
        frame: Arc<Image>,
        format: DXGI_FORMAT,
    ) -> Result<ShownPlane, String> {
        let mut format = format;
        let mut swapchain = swapchain_for(
            &self.factory,
            &self.device,
            plane.size,
            format,
            DXGI_ALPHA_MODE_IGNORE,
        )?;
        // RGB10 swapchains count as sRGB until told otherwise, and some drivers refuse HDR10
        if format == DXGI_FORMAT_R10G10B10A2_UNORM && !shows_hdr10(&swapchain) {
            self.sdr_only = true;
            format = DXGI_FORMAT_B8G8R8A8_UNORM;
            swapchain = swapchain_for(
                &self.factory,
                &self.device,
                plane.size,
                format,
                DXGI_ALPHA_MODE_IGNORE,
            )?;
        }
        // SAFETY: plain COM calls on interfaces this presenter owns or just made
        unsafe {
            let clip = self
                .composition
                .CreateVisual()
                .map_err(failed("no composition visual"))?;
            let content = self
                .composition
                .CreateVisual()
                .map_err(failed("no composition visual"))?;
            content
                .SetContent(&swapchain)
                .map_err(failed("a video swapchain could not be shown"))?;
            content
                .SetBitmapInterpolationMode(DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR)
                .map_err(failed("a video visual refused its filtering"))?;
            // hard edges clamp the frame where it meets its box, as the canvas does
            clip.SetBorderMode(DCOMPOSITION_BORDER_MODE_HARD)
                .map_err(failed("a video visual refused its edges"))?;
            clip.AddVisual(&content, false, None)
                .map_err(failed("a video visual could not be attached"))?;
            // above no sibling, so under the canvas
            self.root
                .AddVisual(&clip, true, None)
                .map_err(failed("a video visual could not be attached"))?;
            Ok(ShownPlane {
                clip,
                content,
                swapchain,
                plane: plane.clone(),
                frame,
                format,
            })
        }
    }

    fn frame_texture(&self, (width, height): (u32, u32)) -> Result<ID3D11Texture2D, String> {
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            ..Default::default()
        };
        let mut frame = None;
        // SAFETY: the description and out pointer refer to live locals for the call
        unsafe {
            self.device
                .CreateTexture2D(&description, None, Some(&mut frame))
        }
        .map_err(failed("the frame texture could not be created"))?;
        frame.ok_or_else(|| "Direct3D returned no frame texture".to_string())
    }
}

// pixels come as RGBA and decoder surfaces as BGRA, or as HDR10 for a swapchain to match
// while the display shows HDR
fn format_of(surface: Option<&Arc<dyn VideoSurface>>, hdr: bool) -> DXGI_FORMAT {
    match surface {
        None => DXGI_FORMAT_R8G8B8A8_UNORM,
        Some(surface) if surface.hdr10() && hdr => DXGI_FORMAT_R10G10B10A2_UNORM,
        Some(_) => DXGI_FORMAT_B8G8R8A8_UNORM,
    }
}

fn shows_hdr10(swapchain: &IDXGISwapChain1) -> bool {
    // SAFETY: plain COM calls on a swapchain the caller owns
    unsafe {
        swapchain.cast::<IDXGISwapChain3>().is_ok_and(|swapchain| {
            swapchain
                .CheckColorSpaceSupport(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
                .is_ok_and(|support| {
                    support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 != 0
                })
                && swapchain
                    .SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
                    .is_ok()
        })
    }
}

fn swapchain_for(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    alpha: DXGI_ALPHA_MODE,
) -> Result<IDXGISwapChain1, String> {
    let description = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: alpha,
        ..Default::default()
    };
    // SAFETY: the description outlives the call
    unsafe { factory.CreateSwapChainForComposition(device, &description, None) }
        .map_err(failed("the composition swapchain could not be created"))
}

// the clip visual takes the device box and the content visual maps frame pixels onto the
// device pixels the canvas fitted them to
fn place(shown: &ShownPlane, plane: &Plane) -> Result<(), String> {
    let [left, top, right, bottom] = plane.bounds.map(|edge| edge as f32);
    let matrix = [
        plane.scale.0,
        0.0,
        0.0,
        plane.scale.1,
        plane.origin.0,
        plane.origin.1,
    ];
    // SAFETY: the matrix is six f32s in the row order of a repr(C) Matrix3x2, and both live
    // for the calls
    unsafe {
        shown
            .clip
            .SetClip2(&D2D_RECT_F {
                left,
                top,
                right,
                bottom,
            })
            .map_err(failed("a video visual refused its clip"))?;
        shown
            .content
            .SetTransform2(matrix.as_ptr().cast())
            .map_err(failed("a video visual refused its transform"))
    }
}

// colours are four bytes in red, green, blue, alpha order, the swapchain's own layout
fn upload(
    context: &ID3D11DeviceContext,
    swapchain: &IDXGISwapChain1,
    frame: &Image,
) -> Result<(), String> {
    if frame.pixels.len() < frame.width as usize * frame.height as usize {
        return Err("a video frame is short of its size".to_string());
    }
    // SAFETY: the back buffer is the frame's size, and its pixels hold height rows of width
    // four-byte colours
    unsafe {
        let buffer: ID3D11Texture2D = swapchain
            .GetBuffer(0)
            .map_err(failed("no video back buffer"))?;
        context.UpdateSubresource(
            &buffer,
            0,
            None,
            frame.pixels.as_ptr().cast(),
            frame.width * 4,
            0,
        );
        swapchain
            .Present(1, DXGI_PRESENT(0))
            .ok()
            .map_err(failed("a video frame could not be presented"))
    }
}

fn readback_texture_bgra(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
    (width, height): (u32, u32),
) -> Result<Vec<u8>, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    // safety: desc and staging out-pointer live for the call, and map/unmap are paired
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .map_err(failed("staging readback texture could not be created"))?;
        let staging = staging.ok_or_else(|| "Direct3D returned no staging texture".to_string())?;
        context.CopyResource(&staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(failed("staging readback texture could not be mapped"))?;
        let row_bytes = width as usize * 4;
        let mut out = vec![0u8; row_bytes * height as usize];
        let src = mapped.pData.cast::<u8>();
        let pitch = mapped.RowPitch as usize;
        for row in 0..height as usize {
            std::ptr::copy_nonoverlapping(
                src.add(row * pitch),
                out.as_mut_ptr().add(row * row_bytes),
                row_bytes,
            );
        }
        context.Unmap(&staging, 0);
        Ok(out)
    }
}

// detached D3D11 WARP presenter for presenting rgba damage rects without creating an HWND
pub struct HeadlessD3d11Presenter(Presenter);

impl HeadlessD3d11Presenter {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        Presenter::build_detached(width, height, true).map(Self)
    }

    pub fn set_edge(&mut self, rgb: [u8; 3]) {
        self.0.set_edge(rgb);
    }

    pub fn present_damage(
        &mut self,
        rgba: &[u8],
        canvas: (u32, u32),
        surface: (u32, u32),
        revision_id: Option<u64>,
        base_revision: Option<u64>,
        dirty_rects: Option<&[[u32; 4]]>,
    ) -> Result<(), String> {
        self.0.present_with_damage(
            rgba,
            canvas,
            surface,
            revision_id,
            base_revision,
            dirty_rects,
            &[],
        )
    }

    pub fn extend(&mut self, surface: (u32, u32)) -> Result<(), String> {
        self.0.extend(surface)
    }

    // (upload_rects, copy_rects, present1_dirty_rects) from the most recent present
    pub fn last_plan_counts(&self) -> (usize, usize, usize) {
        self.0.last_plan_counts
    }

    pub fn readback_frame_bgra(&self) -> Result<Vec<u8>, String> {
        let frame = self
            .0
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture has been presented yet".to_string())?;
        readback_texture_bgra(&self.0.device, &self.0.context, frame, self.0.size)
    }

    #[cfg(test)]
    fn readback_backbuffer_bgra(&self) -> Result<Vec<u8>, String> {
        // safety: swapchain is alive and GetBuffer(0) returns a COM-referenced back buffer
        let buffer: ID3D11Texture2D = unsafe {
            self.0
                .swapchain
                .GetBuffer(0)
                .map_err(failed("no back buffer"))?
        };
        readback_texture_bgra(&self.0.device, &self.0.context, &buffer, self.0.size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_present_tracks_first_full_and_disjoint_multi_rect_damage() {
        let surface = (100, 100);
        let whole = [0, 0, 100, 100];

        // first present must upload whole, copy whole, and signal full Present1 (empty dirty_rects)
        let first = plan_present(surface, surface, Some(1), None, None, None, false, &[]);
        assert_eq!(
            first,
            PresentAction::Frame(PresentPlan {
                uploads: vec![whole],
                copies: vec![whole],
                dirty_rects: Vec::new(),
            })
        );

        // unchanged revision skips work completely
        assert_eq!(
            plan_present(
                surface,
                surface,
                Some(1),
                Some(1),
                Some(&[[0, 0, 10, 10]]),
                Some(1),
                true,
                &[whole],
            ),
            PresentAction::Skip
        );

        // second present after full initializes the second flip buffer (copies = whole) while
        // uploading and reporting only the two small disjoint rects to Present1
        let r1 = [4, 4, 14, 14];
        let r2 = [80, 80, 96, 96];
        let second = plan_present(
            surface,
            surface,
            Some(2),
            Some(1),
            Some(&[r1, r2]),
            Some(1),
            true,
            &[whole],
        );
        assert_eq!(
            second,
            PresentAction::Frame(PresentPlan {
                uploads: vec![r1, r2],
                copies: vec![whole],
                dirty_rects: vec![r1, r2],
            })
        );

        // third present copies previous + current disjoint boxes individually without collapsing
        // into a full-screen bounding box
        let r3 = [40, 40, 50, 50];
        let third = plan_present(
            surface,
            surface,
            Some(3),
            Some(2),
            Some(&[r3]),
            Some(2),
            true,
            &[r1, r2],
        );
        assert_eq!(
            third,
            PresentAction::Frame(PresentPlan {
                uploads: vec![r3],
                copies: vec![r3, r1, r2],
                dirty_rects: vec![r3],
            })
        );

        // damage covering >= 70% of surface collapses cleanly to full present
        let big = plan_present(
            surface,
            surface,
            Some(4),
            Some(3),
            Some(&[[0, 0, 100, 75]]),
            Some(3),
            true,
            &[r3],
        );
        assert_eq!(
            big,
            PresentAction::Frame(PresentPlan {
                uploads: vec![whole],
                copies: vec![whole],
                dirty_rects: Vec::new(),
            })
        );
    }

    #[test]
    fn coalesce_rects_merges_overlaps_and_keeps_disjoint_boxes() {
        let surface = (100, 100);
        let merged = coalesce_rects(
            &[[10, 10, 25, 25], [20, 20, 35, 35], [70, 70, 80, 80]],
            surface,
        );
        assert_eq!(merged, vec![[10, 10, 35, 35], [70, 70, 80, 80]]);
    }

    #[test]
    fn headless_d3d11_warp_presenter_uploads_disjoint_dirty_rects_accurately() {
        let mut presenter = HeadlessD3d11Presenter::new(64, 48).expect("WARP presenter");
        let paint_solid = |w: usize, h: usize, rgba: [u8; 4]| -> Vec<u8> {
            let mut buf = Vec::with_capacity(w * h * 4);
            for _ in 0..(w * h) {
                buf.extend_from_slice(&rgba);
            }
            buf
        };
        let fill_rect = |buf: &mut [u8], w: usize, rect: [u32; 4], rgba: [u8; 4]| {
            for y in rect[1] as usize..rect[3] as usize {
                for x in rect[0] as usize..rect[2] as usize {
                    let at = (y * w + x) * 4;
                    buf[at..at + 4].copy_from_slice(&rgba);
                }
            }
        };
        let pixel_bgra = |bgra: &[u8], w: usize, x: usize, y: usize| -> [u8; 4] {
            let at = (y * w + x) * 4;
            [bgra[at], bgra[at + 1], bgra[at + 2], bgra[at + 3]]
        };

        // frame 1: full solid blue (RGBA [10, 20, 200, 255] -> BGRA [200, 20, 10, 255])
        let mut rgba = paint_solid(64, 48, [10, 20, 200, 255]);
        presenter
            .present_damage(&rgba, (64, 48), (64, 48), Some(1), None, None)
            .expect("frame 1");
        assert_eq!(presenter.last_plan_counts(), (1, 1, 0));

        // frame 2: two disjoint corners (red & green)
        let r1 = [4, 4, 16, 16];
        let r2 = [48, 32, 60, 44];
        fill_rect(&mut rgba, 64, r1, [220, 30, 40, 255]);
        fill_rect(&mut rgba, 64, r2, [30, 210, 50, 255]);
        presenter
            .present_damage(&rgba, (64, 48), (64, 48), Some(2), Some(1), Some(&[r1, r2]))
            .expect("frame 2");
        assert_eq!(presenter.last_plan_counts(), (2, 1, 2));

        // frame 3: third disjoint rect (white); copies must be 3 disjoint boxes, Present1 gets 1
        let r3 = [24, 18, 34, 28];
        fill_rect(&mut rgba, 64, r3, [250, 250, 250, 255]);
        presenter
            .present_damage(&rgba, (64, 48), (64, 48), Some(3), Some(2), Some(&[r3]))
            .expect("frame 3");
        assert_eq!(presenter.last_plan_counts(), (1, 3, 1));

        // verify GPU frame texture matches expected BGRA everywhere
        let frame_bgra = presenter.readback_frame_bgra().expect("readback frame");
        assert_eq!(pixel_bgra(&frame_bgra, 64, 0, 0), [200, 20, 10, 255]);
        assert_eq!(pixel_bgra(&frame_bgra, 64, 8, 8), [40, 30, 220, 255]);
        assert_eq!(pixel_bgra(&frame_bgra, 64, 52, 36), [50, 210, 30, 255]);
        assert_eq!(pixel_bgra(&frame_bgra, 64, 28, 22), [250, 250, 250, 255]);

        // frame 4 rotates flip buffer 0 back as GetBuffer(0), proving buffer 0 received r1, r2, r3
        let r4 = [4, 34, 14, 44];
        fill_rect(&mut rgba, 64, r4, [240, 200, 20, 255]);
        presenter
            .present_damage(&rgba, (64, 48), (64, 48), Some(4), Some(3), Some(&[r4]))
            .expect("frame 4");
        assert_eq!(presenter.last_plan_counts(), (1, 2, 1));
        let prev_buf = presenter
            .readback_backbuffer_bgra()
            .expect("readback rotated back buffer");
        assert_eq!(pixel_bgra(&prev_buf, 64, 0, 0), [200, 20, 10, 255]);
        assert_eq!(pixel_bgra(&prev_buf, 64, 8, 8), [40, 30, 220, 255]);
        assert_eq!(pixel_bgra(&prev_buf, 64, 52, 36), [50, 210, 30, 255]);
        assert_eq!(pixel_bgra(&prev_buf, 64, 28, 22), [250, 250, 250, 255]);

        // extend surface to 80x60 and verify edge color fill + subsequent partial present
        presenter.set_edge([12, 34, 56]);
        presenter.extend((80, 60)).expect("extend");
        let extended = presenter.readback_frame_bgra().expect("readback extended");
        assert_eq!(pixel_bgra(&extended, 80, 8, 8), [40, 30, 220, 255]);
        assert_eq!(pixel_bgra(&extended, 80, 75, 55), [56, 34, 12, 255]);
    }
}
