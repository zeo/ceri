// frames reach the screen through a DirectComposition swapchain: the part of the software
// canvas that changed is uploaded into a texture holding the whole frame, copied into the
// premultiplied BGRA back buffer and presented on the display's vsync; video frames go to
// swapchains of their own in visuals under the canvas, which the GPU scales into the boxes
// the canvas leaves transparent, and a frame the decoder left on the GPU is copied there
// through a shared texture without reaching memory; while the window is on a display in HDR,
// frames of HDR video reach theirs as HDR10, as Chromium shows them

use crate::image::Image;
use crate::paint::{Plane, PlaneFrame, Revision};
use crate::video::{VideoColorSpace, VideoSurface};
use std::ffi::c_void;
use std::sync::{Arc, OnceLock, Weak};
use windows::Win32::Foundation::{HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SHADER_MACRO, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG,
    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11Buffer,
    ID3D11Device, ID3D11Device1, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCOMPOSITION_BORDER_MODE_HARD,
    IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE, DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory1,
    IDXGIFactory2, IDXGIKeyedMutex, IDXGIOutput6, IDXGISwapChain1, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{GUID, HRESULT, Interface, PCSTR, s, w};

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
type CompileShaderFn = unsafe extern "system" fn(
    *const c_void,
    usize,
    PCSTR,
    *const D3D_SHADER_MACRO,
    *mut c_void,
    PCSTR,
    PCSTR,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> HRESULT;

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
    // lazily allocated hlsl nv12->bgra pipeline so windows without nv12 stay compact
    nv12: Option<Box<Nv12Converter>>,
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
                nv12: None,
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
            let force_cpu = self
                .nv12
                .as_ref()
                .is_some_and(|converter| converter.force_cpu);
            match (at, surface.nv12_info()) {
                (Some(at), Some(nv12))
                    if !hdr10 && !force_cpu && nv12.crop[2] == width && nv12.crop[3] == height =>
                {
                    let (_, texture, mutex) = &self.opened[at];
                    let texture = texture.clone();
                    let mutex = mutex.clone();
                    let crop = Nv12Rect {
                        left: nv12.crop[0],
                        top: nv12.crop[1],
                        width: nv12.crop[2],
                        height: nv12.crop[3],
                    };
                    // windows-rs turns a timeout into success, so the wait is unbounded
                    mutex
                        .AcquireSync(0, u32::MAX)
                        .map_err(failed("a video frame stayed locked"))?;
                    let converted = self
                        .nv12
                        .get_or_insert_with(|| Box::new(Nv12Converter::default()))
                        .convert_gpu_texture(
                            &self.device,
                            &self.context,
                            &texture,
                            (nv12.coded, crop, nv12.color_space.into()),
                            &buffer,
                        );
                    mutex
                        .ReleaseSync(0)
                        .map_err(failed("a video frame could not be unlocked"))?;
                    if converted.is_err() {
                        // fall back automatically to cpu unpack/readback when shader unpack fails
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
                (Some(at), None) => {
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
                _ => {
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
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_nv12(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
    ) -> Result<Nv12ConvertBackend, String> {
        validate_nv12_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
        let surface = (crop.width, crop.height);
        self.ensure_surface_ready(surface)?;
        let frame = self
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let backend = self
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .convert_planes(
                &self.device,
                &self.context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                &frame,
            )?;
        self.present_frame_texture(&frame, surface)?;
        Ok(backend)
    }

    fn ensure_surface_ready(&mut self, surface: (u32, u32)) -> Result<(), String> {
        let surface = (surface.0.max(1), surface.1.max(1));
        if surface != self.size {
            self.frame = None;
            self.shown = None;
            self.presented = false;
            self.last_boxes.clear();
            // safety: no back buffer reference is held across the resize
            unsafe {
                self.swapchain.ResizeBuffers(
                    BUFFER_COUNT,
                    surface.0,
                    surface.1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            }
            .map_err(|error| format!("the swapchain could not resize: {error}"))?;
            self.size = surface;
        }
        if self.frame.is_none() {
            let frame = self.frame_texture(surface)?;
            self.shown = None;
            self.presented = false;
            self.last_boxes = vec![[0, 0, surface.0, surface.1]];
            self.frame = Some(frame);
        }
        Ok(())
    }

    fn present_frame_texture(
        &mut self,
        frame: &ID3D11Texture2D,
        surface: (u32, u32),
    ) -> Result<(), String> {
        // safety: back buffer and frame have identical dimensions and B8G8R8A8_UNORM format
        unsafe {
            let buffer: ID3D11Texture2D = self
                .swapchain
                .GetBuffer(0)
                .map_err(|error| format!("no back buffer: {error}"))?;
            self.context.CopyResource(&buffer, frame);
            drop(buffer);
            self.swapchain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| format!("the frame could not be presented: {error}"))?;
        }
        self.presented = true;
        self.shown = None;
        self.last_boxes = vec![[0, 0, surface.0, surface.1]];
        self.last_plan_counts = (1, 1, 0);
        Ok(())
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nv12ColorSpace {
    Bt601Limited,
    Bt601Full,
    Bt709Limited,
    Bt709Full,
    Bt2020Limited,
    Bt2020Full,
}

impl From<VideoColorSpace> for Nv12ColorSpace {
    fn from(space: VideoColorSpace) -> Self {
        match space {
            VideoColorSpace::Bt601Limited => Self::Bt601Limited,
            VideoColorSpace::Bt601Full => Self::Bt601Full,
            VideoColorSpace::Bt709Limited => Self::Bt709Limited,
            VideoColorSpace::Bt709Full => Self::Bt709Full,
            VideoColorSpace::Bt2020Limited => Self::Bt2020Limited,
            VideoColorSpace::Bt2020Full => Self::Bt2020Full,
        }
    }
}

impl Nv12ColorSpace {
    // 3x4 ycbcr-to-rgb matrix rows plus [crop.left, crop.top, coded.w, coded.h]
    fn ycbcr_rows(self, crop: Nv12Rect, coded: (u32, u32)) -> [[f32; 4]; 4] {
        let (kr, kb, studio) = match self {
            Self::Bt601Limited => (0.299, 0.114, true),
            Self::Bt601Full => (0.299, 0.114, false),
            Self::Bt709Limited => (0.2126, 0.0722, true),
            Self::Bt709Full => (0.2126, 0.0722, false),
            Self::Bt2020Limited => (0.2627, 0.0593, true),
            Self::Bt2020Full => (0.2627, 0.0593, false),
        };
        let kg = 1.0 - kr - kb;
        let (luma, chroma, black) = if studio {
            (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0)
        } else {
            (1.0, 1.0, 0.0)
        };
        let row = |u: f32, v: f32| {
            [
                luma,
                u * chroma,
                v * chroma,
                -black * luma - 128.0 / 255.0 * chroma * (u + v),
            ]
        };
        [
            row(0.0, 2.0 * (1.0 - kr)),
            row(-2.0 * (1.0 - kb) * kb / kg, -2.0 * (1.0 - kr) * kr / kg),
            row(2.0 * (1.0 - kb), 0.0),
            [
                crop.left as f32,
                crop.top as f32,
                coded.0 as f32,
                coded.1 as f32,
            ],
        ]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Nv12Rect {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nv12ConvertBackend {
    GpuNv12,
    GpuSplitPlanes,
    CpuFallback,
}

const NV12_TO_BGRA_HLSL: &str = r"
cbuffer Matrix : register(b0) {
    float4 red;
    float4 green;
    float4 blue;
    float4 frame;
};
Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState between : register(s0);

float4 vertices(uint id : SV_VertexID) : SV_Position {
    float2 at = float2((id << 1) & 2, id & 2);
    return float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 pixels(float4 at : SV_Position) : SV_Target {
    float2 spot = at.xy + frame.xy;
    float3 yuv = float3(
        luma.Load(int3(spot, 0)),
        chroma.SampleLevel(between, spot / frame.zw, 0)
    );
    return float4(saturate(float3(
        dot(red.xyz, yuv) + red.w,
        dot(green.xyz, yuv) + green.w,
        dot(blue.xyz, yuv) + blue.w
    )), 1);
}
";

fn d3d_compile() -> Result<CompileShaderFn, String> {
    static FN: OnceLock<Result<CompileShaderFn, String>> = OnceLock::new();
    FN.get_or_init(|| {
        // safety: d3dcompiler_47 stays loaded for the process lifetime and matches sdk abi
        unsafe {
            let module = LoadLibraryW(w!("d3dcompiler_47.dll"))
                .map_err(failed("d3dcompiler_47.dll failed to load"))?;
            let proc = GetProcAddress(module, s!("D3DCompile"))
                .ok_or_else(|| "D3DCompile was not found".to_string())?;
            Ok(std::mem::transmute::<FarProc, CompileShaderFn>(proc))
        }
    })
    .as_ref()
    .copied()
    .map_err(Clone::clone)
}

fn compile_hlsl(source: &str, entry: PCSTR, target: PCSTR) -> Result<Vec<u8>, String> {
    let compile = d3d_compile()?;
    let mut raw_code: *mut c_void = std::ptr::null_mut();
    let mut raw_errors: *mut c_void = std::ptr::null_mut();
    // safety: source, entry, target, and out-pointers live across the D3DCompile call
    let status = unsafe {
        compile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            entry,
            target,
            0,
            0,
            &mut raw_code,
            &mut raw_errors,
        )
        .ok()
    };
    // safety: non-null out pointers own freshly allocated COM blobs even on error
    let code = (!raw_code.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_code) });
    let errors = (!raw_errors.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_errors) });
    let blob_bytes = |blob: &ID3DBlob| unsafe {
        std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
            .to_vec()
    };
    match (status, code) {
        (Ok(()), Some(code)) => Ok(blob_bytes(&code)),
        (status, _) => Err(errors.as_ref().map_or_else(
            || {
                status
                    .err()
                    .map(failed("hlsl compile failed"))
                    .unwrap_or_else(|| "hlsl compile returned no bytecode".to_string())
            },
            |errors| String::from_utf8_lossy(&blob_bytes(errors)).into_owned(),
        )),
    }
}

fn validate_nv12_planes(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    coded: (u32, u32),
    crop: Nv12Rect,
) -> Result<(), String> {
    let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
    if cw == 0 || ch == 0 || coded.0 & 1 != 0 || coded.1 & 1 != 0 {
        return Err("nv12 coded dimensions must be positive even integers".to_string());
    }
    if y_stride < coded.0 as usize || uv_stride < cw * 2 {
        return Err("nv12 stride is narrower than the coded plane".to_string());
    }
    if crop.width == 0 || crop.height == 0 {
        return Err("nv12 crop rectangle is empty".to_string());
    }
    if crop.left.saturating_add(crop.width) > coded.0
        || crop.top.saturating_add(crop.height) > coded.1
    {
        return Err("nv12 crop rectangle exceeds coded dimensions".to_string());
    }
    let y_needed = (coded.1 as usize - 1)
        .checked_mul(y_stride)
        .and_then(|v| v.checked_add(coded.0 as usize))
        .ok_or_else(|| "nv12 luma size overflowed".to_string())?;
    let uv_needed = (ch - 1)
        .checked_mul(uv_stride)
        .and_then(|v| v.checked_add(cw * 2))
        .ok_or_else(|| "nv12 chroma size overflowed".to_string())?;
    if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
        return Err("nv12 plane buffer is truncated".to_string());
    }
    Ok(())
}

// centered-chroma bilinear cpu nv12->bgra converter matching the d3d11 hlsl shader
pub fn convert_nv12_to_bgra_cpu(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    coded: (u32, u32),
    crop: Nv12Rect,
    space: Nv12ColorSpace,
) -> Result<Vec<u8>, String> {
    validate_nv12_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
    let rows = space.ycbcr_rows(crop, coded);
    const SCALE: f32 = 16_384.0;
    const CHROMA: f32 = SCALE / 16.0;
    let bias = |offset: f32| (offset * 255.0 * SCALE).round() as i32 + (SCALE as i32 / 2);
    let ly = (rows[0][0] * SCALE).round() as i32;
    let rv = (rows[0][2] * CHROMA).round() as i32;
    let rb = bias(rows[0][3]);
    let gu = (rows[1][1] * CHROMA).round() as i32;
    let gv = (rows[1][2] * CHROMA).round() as i32;
    let gb = bias(rows[1][3]);
    let bu = (rows[2][1] * CHROMA).round() as i32;
    let bb = bias(rows[2][3]);

    let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
    let (left, top) = (crop.left as usize, crop.top as usize);
    let (width, height) = (crop.width as usize, crop.height as usize);
    let mut bgra = vec![0u8; width * height * 4];
    let mut uv_row = vec![0u16; cw * 2];
    for row in 0..height {
        let sy = top + row;
        let cy0 = sy / 2;
        let cy1 = if sy & 1 == 0 {
            cy0.saturating_sub(1)
        } else {
            (cy0 + 1).min(ch - 1)
        };
        let uv0 = &uv_plane[cy0 * uv_stride..cy0 * uv_stride + cw * 2];
        let uv1 = &uv_plane[cy1 * uv_stride..cy1 * uv_stride + cw * 2];
        for i in 0..cw * 2 {
            uv_row[i] = u16::from(uv0[i]) * 3 + u16::from(uv1[i]);
        }
        let y_line = &y_plane[sy * y_stride + left..sy * y_stride + left + width];
        let out = &mut bgra[row * width * 4..(row + 1) * width * 4];
        for (col, (&y_byte, pixel)) in y_line
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
            .enumerate()
        {
            let sx = left + col;
            let cx0 = sx / 2;
            let cx1 = if sx & 1 == 0 {
                cx0.saturating_sub(1)
            } else {
                (cx0 + 1).min(cw - 1)
            };
            let u16 = i32::from(uv_row[cx0 * 2]) * 3 + i32::from(uv_row[cx1 * 2]);
            let v16 = i32::from(uv_row[cx0 * 2 + 1]) * 3 + i32::from(uv_row[cx1 * 2 + 1]);
            let y_term = ly * i32::from(y_byte);
            pixel[0] = ((y_term + bu * u16 + bb) >> 14).clamp(0, 255) as u8;
            pixel[1] = ((y_term + gu * u16 + gv * v16 + gb) >> 14).clamp(0, 255) as u8;
            pixel[2] = ((y_term + rv * v16 + rb) >> 14).clamp(0, 255) as u8;
            pixel[3] = 255;
        }
    }
    Ok(bgra)
}

struct Nv12GpuPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
}

impl Nv12GpuPipeline {
    fn create(device: &ID3D11Device) -> Result<Self, String> {
        let vs_bytes = compile_hlsl(NV12_TO_BGRA_HLSL, s!("vertices"), s!("vs_4_0"))?;
        let ps_bytes = compile_hlsl(NV12_TO_BGRA_HLSL, s!("pixels"), s!("ps_4_0"))?;
        let mut vs = None;
        let mut ps = None;
        let mut sampler = None;
        let mut cbuffer = None;
        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let cbuf_desc = D3D11_BUFFER_DESC {
            ByteWidth: (size_of::<[[f32; 4]; 4]>()) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        // safety: bytecode slices and descriptor structs outlive each Direct3D create call
        unsafe {
            device
                .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
                .map_err(failed("nv12 vertex shader creation failed"))?;
            device
                .CreatePixelShader(&ps_bytes, None, Some(&mut ps))
                .map_err(failed("nv12 pixel shader creation failed"))?;
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .map_err(failed("nv12 sampler creation failed"))?;
            device
                .CreateBuffer(&cbuf_desc, None, Some(&mut cbuffer))
                .map_err(failed("nv12 constant buffer creation failed"))?;
        }
        Ok(Self {
            vs: vs.ok_or_else(|| "Direct3D returned no vertex shader".to_string())?,
            ps: ps.ok_or_else(|| "Direct3D returned no pixel shader".to_string())?,
            sampler: sampler.ok_or_else(|| "Direct3D returned no sampler".to_string())?,
            cbuffer: cbuffer.ok_or_else(|| "Direct3D returned no constant buffer".to_string())?,
        })
    }

    fn draw(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        (y_srv, uv_srv): (&ID3D11ShaderResourceView, &ID3D11ShaderResourceView),
        rows: &[[f32; 4]; 4],
        target: &ID3D11Texture2D,
        (width, height): (u32, u32),
    ) -> Result<(), String> {
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        // safety: target is a valid B8G8R8A8 render-target texture and shader resources stay bound only during Draw
        unsafe {
            device
                .CreateRenderTargetView(target, None, Some(&mut rtv))
                .map_err(failed("nv12 render target view creation failed"))?;
            let rtv = rtv.ok_or_else(|| "Direct3D returned no render target view".to_string())?;
            context.UpdateSubresource(&self.cbuffer, 0, None, rows.as_ptr().cast(), 0, 0);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(y_srv.clone()), Some(uv_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.OMSetRenderTargets(Some(&[Some(rtv)]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: width as f32,
                Height: height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

enum Nv12UploadCache {
    SingleNv12 {
        coded: (u32, u32),
        texture: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
        packed: Vec<u8>,
    },
    SplitPlanes {
        coded: (u32, u32),
        y_tex: ID3D11Texture2D,
        uv_tex: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
    },
}

fn create_plane_srv(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut view = None;
    // safety: texture and desc remain live during CreateShaderResourceView
    unsafe {
        device
            .CreateShaderResourceView(texture, Some(&desc), Some(&mut view))
            .map_err(failed("nv12 shader resource view creation failed"))?;
    }
    view.ok_or_else(|| "Direct3D returned no shader resource view".to_string())
}

fn create_srv_texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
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
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let mut tex = None;
    // safety: desc and out-pointer outlive CreateTexture2D
    unsafe {
        device
            .CreateTexture2D(&desc, None, Some(&mut tex))
            .map_err(failed("nv12 upload texture creation failed"))?;
    }
    tex.ok_or_else(|| "Direct3D returned no upload texture".to_string())
}

#[derive(Default)]
struct Nv12Converter {
    pipeline: Option<Result<Nv12GpuPipeline, String>>,
    upload: Option<Nv12UploadCache>,
    force_cpu: bool,
}

impl Nv12Converter {
    fn ensure_pipeline(&mut self, device: &ID3D11Device) -> Result<&Nv12GpuPipeline, String> {
        if self.force_cpu {
            return Err("nv12 gpu conversion disabled by cpu fallback mode".to_string());
        }
        let state = self
            .pipeline
            .get_or_insert_with(|| Nv12GpuPipeline::create(device));
        state.as_ref().map_err(Clone::clone)
    }

    fn ensure_upload_cache(
        &mut self,
        device: &ID3D11Device,
        coded: (u32, u32),
    ) -> Result<&mut Nv12UploadCache, String> {
        let matches = match &self.upload {
            Some(Nv12UploadCache::SingleNv12 { coded: c, .. })
            | Some(Nv12UploadCache::SplitPlanes { coded: c, .. }) => *c == coded,
            None => false,
        };
        if !matches {
            // prefer native single DXGI_FORMAT_NV12 texture when driver supports R8/R8G8 SRVs
            let single = create_srv_texture(device, coded, DXGI_FORMAT_NV12).and_then(|texture| {
                let y_srv = create_plane_srv(device, &texture, DXGI_FORMAT_R8_UNORM)?;
                let uv_srv = create_plane_srv(device, &texture, DXGI_FORMAT_R8G8_UNORM)?;
                Ok(Nv12UploadCache::SingleNv12 {
                    coded,
                    texture,
                    y_srv,
                    uv_srv,
                    packed: Vec::new(),
                })
            });
            let cache = match single {
                Ok(cache) => cache,
                Err(_) => {
                    let y_tex = create_srv_texture(device, coded, DXGI_FORMAT_R8_UNORM)?;
                    let uv_tex = create_srv_texture(
                        device,
                        (coded.0 / 2, coded.1 / 2),
                        DXGI_FORMAT_R8G8_UNORM,
                    )?;
                    let y_srv = create_plane_srv(device, &y_tex, DXGI_FORMAT_R8_UNORM)?;
                    let uv_srv = create_plane_srv(device, &uv_tex, DXGI_FORMAT_R8G8_UNORM)?;
                    Nv12UploadCache::SplitPlanes {
                        coded,
                        y_tex,
                        uv_tex,
                        y_srv,
                        uv_srv,
                    }
                }
            };
            self.upload = Some(cache);
        }
        Ok(self.upload.as_mut().expect("upload cache initialized"))
    }

    // zero-copy conversion of an existing GPU DXGI_FORMAT_NV12 texture into a BGRA render target
    fn convert_gpu_texture(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_nv12: &ID3D11Texture2D,
        (coded, crop, space): ((u32, u32), Nv12Rect, Nv12ColorSpace),
        target: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let rows = space.ycbcr_rows(crop, coded);
        let y_srv = create_plane_srv(device, source_nv12, DXGI_FORMAT_R8_UNORM)?;
        let uv_srv = create_plane_srv(device, source_nv12, DXGI_FORMAT_R8G8_UNORM)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw(
            device,
            context,
            (&y_srv, &uv_srv),
            &rows,
            target,
            (crop.width, crop.height),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_planes(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        target: &ID3D11Texture2D,
    ) -> Result<Nv12ConvertBackend, String> {
        if !self.force_cpu
            && let Ok(backend) = self.try_convert_planes_gpu(
                device, context, y_plane, y_stride, uv_plane, uv_stride, coded, crop, space, target,
            )
        {
            return Ok(backend);
        }
        let bgra =
            convert_nv12_to_bgra_cpu(y_plane, y_stride, uv_plane, uv_stride, coded, crop, space)?;
        // safety: target has dimensions (crop.width, crop.height) and B8G8R8A8_UNORM format
        unsafe {
            context.UpdateSubresource(target, 0, None, bgra.as_ptr().cast(), crop.width * 4, 0);
        }
        Ok(Nv12ConvertBackend::CpuFallback)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_convert_planes_gpu(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        target: &ID3D11Texture2D,
    ) -> Result<Nv12ConvertBackend, String> {
        // initialize pipeline before allocating upload textures so shader failures exit early
        let _ = self.ensure_pipeline(device)?;
        let rows = space.ycbcr_rows(crop, coded);
        let (backend, y_srv, uv_srv) = {
            let cache = self.ensure_upload_cache(device, coded)?;
            match cache {
                Nv12UploadCache::SingleNv12 {
                    texture,
                    y_srv,
                    uv_srv,
                    packed,
                    ..
                } => {
                    let w = coded.0 as usize;
                    let h = coded.1 as usize;
                    let uv_h = h / 2;
                    let total = w * (h + uv_h);
                    packed.clear();
                    packed.reserve(total);
                    for row in 0..h {
                        packed.extend_from_slice(&y_plane[row * y_stride..row * y_stride + w]);
                    }
                    for row in 0..uv_h {
                        packed.extend_from_slice(&uv_plane[row * uv_stride..row * uv_stride + w]);
                    }
                    // safety: packed holds tightly-packed Y followed immediately by UV at pitch coded.0
                    unsafe {
                        context.UpdateSubresource(
                            &*texture,
                            0,
                            None,
                            packed.as_ptr().cast(),
                            coded.0,
                            0,
                        );
                    }
                    (Nv12ConvertBackend::GpuNv12, y_srv.clone(), uv_srv.clone())
                }
                Nv12UploadCache::SplitPlanes {
                    y_tex,
                    uv_tex,
                    y_srv,
                    uv_srv,
                    ..
                } => {
                    // safety: y_plane and uv_plane were validated against coded dimensions and strides
                    unsafe {
                        context.UpdateSubresource(
                            &*y_tex,
                            0,
                            None,
                            y_plane.as_ptr().cast(),
                            y_stride as u32,
                            0,
                        );
                        context.UpdateSubresource(
                            &*uv_tex,
                            0,
                            None,
                            uv_plane.as_ptr().cast(),
                            uv_stride as u32,
                            0,
                        );
                    }
                    (
                        Nv12ConvertBackend::GpuSplitPlanes,
                        y_srv.clone(),
                        uv_srv.clone(),
                    )
                }
            }
        };
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw(
            device,
            context,
            (&y_srv, &uv_srv),
            &rows,
            target,
            (crop.width, crop.height),
        )?;
        Ok(backend)
    }
}

// detached D3D11 WARP presenter for presenting rgba damage rects without creating an HWND
pub struct HeadlessD3d11Presenter(Presenter);

impl HeadlessD3d11Presenter {
    pub fn new(width: u32, height: u32) -> Result<Self, String> {
        Presenter::build_detached(width, height, true).map(Self)
    }

    // opens on the hardware d3d11 adapter when available so shared dxgi nv12 surfaces can bind
    // zero-copy, falling back cleanly to warp otherwise
    pub fn new_hardware_or_warp(width: u32, height: u32) -> Result<Self, String> {
        Presenter::build_detached(width, height, false)
            .or_else(|_| Presenter::build_detached(width, height, true))
            .map(Self)
    }

    pub fn set_edge(&mut self, rgb: [u8; 3]) {
        self.0.set_edge(rgb);
    }

    pub fn set_nv12_cpu_fallback(&mut self, force_cpu: bool) {
        self.0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .force_cpu = force_cpu;
    }

    // presents a decoder video surface directly through nv12 converter when its shared handle is
    // openable nv12, falling back automatically to cpu readback otherwise
    pub fn present_video_surface(
        &mut self,
        surface: &Arc<dyn VideoSurface>,
        size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        self.0.ensure_surface_ready(size)?;
        let frame = self
            .0
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let force_cpu = self
            .0
            .nv12
            .as_ref()
            .is_some_and(|converter| converter.force_cpu);
        let backend = if let Some(nv12) = surface.nv12_info()
            && !force_cpu
            && nv12.crop[2] == size.0
            && nv12.crop[3] == size.1
            && let Some(at) = self.0.opened_at(surface)
        {
            let (_, texture, mutex) = &self.0.opened[at];
            let texture = texture.clone();
            let mutex = mutex.clone();
            let crop = Nv12Rect {
                left: nv12.crop[0],
                top: nv12.crop[1],
                width: nv12.crop[2],
                height: nv12.crop[3],
            };
            // safety: keyed mutex serializes decoder writes and presenter shader reads on key 0
            let converted = unsafe {
                mutex
                    .AcquireSync(0, u32::MAX)
                    .map_err(failed("a video frame stayed locked"))?;
                let res = self
                    .0
                    .nv12
                    .get_or_insert_with(|| Box::new(Nv12Converter::default()))
                    .convert_gpu_texture(
                        &self.0.device,
                        &self.0.context,
                        &texture,
                        (nv12.coded, crop, nv12.color_space.into()),
                        &frame,
                    );
                mutex
                    .ReleaseSync(0)
                    .map_err(failed("a video frame could not be unlocked"))?;
                res
            };
            if converted.is_ok() {
                Nv12ConvertBackend::GpuNv12
            } else {
                let bgra = surface.read()?;
                if bgra.len() < size.0 as usize * size.1 as usize * 4 {
                    return Err("a video frame is short of its size".to_string());
                }
                // safety: frame matches size in b8g8r8a8 unorm format
                unsafe {
                    self.0.context.UpdateSubresource(
                        &frame,
                        0,
                        None,
                        bgra.as_ptr().cast(),
                        size.0 * 4,
                        0,
                    );
                }
                Nv12ConvertBackend::CpuFallback
            }
        } else {
            let bgra = surface.read()?;
            if bgra.len() < size.0 as usize * size.1 as usize * 4 {
                return Err("a video frame is short of its size".to_string());
            }
            // safety: frame matches size in b8g8r8a8 unorm format
            unsafe {
                self.0.context.UpdateSubresource(
                    &frame,
                    0,
                    None,
                    bgra.as_ptr().cast(),
                    size.0 * 4,
                    0,
                );
            }
            Nv12ConvertBackend::CpuFallback
        };
        self.0.present_frame_texture(&frame, size)?;
        Ok(backend)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_nv12(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
    ) -> Result<Nv12ConvertBackend, String> {
        self.0
            .present_nv12(y_plane, y_stride, uv_plane, uv_stride, coded, crop, space)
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

    #[test]
    fn headless_d3d11_warp_nv12_hlsl_matches_cpu_across_color_spaces_and_crops() {
        let coded = (32u32, 24u32);
        let y_stride = 48usize;
        let uv_stride = 40usize;
        let mut y_plane = vec![0u8; y_stride * coded.1 as usize];
        let mut uv_plane = vec![128u8; uv_stride * (coded.1 as usize / 2)];
        for sy in 0..coded.1 as usize {
            for sx in 0..coded.0 as usize {
                y_plane[sy * y_stride + sx] = (16 + sx * 6 + sy * 2).min(235) as u8;
            }
        }
        // quadrant chroma pattern exercises centered bilinear boundary interpolation
        for cy in 0..(coded.1 / 2) as usize {
            for cx in 0..(coded.0 / 2) as usize {
                let (u, v) = match (cx < 8, cy < 6) {
                    (true, true) => (70u8, 225u8),
                    (false, true) => (220u8, 90u8),
                    (true, false) => (95u8, 105u8),
                    (false, false) => (180u8, 200u8),
                };
                uv_plane[cy * uv_stride + cx * 2] = u;
                uv_plane[cy * uv_stride + cx * 2 + 1] = v;
            }
        }
        let crop = Nv12Rect {
            left: 4,
            top: 2,
            width: 24,
            height: 18,
        };
        let mut presenter =
            HeadlessD3d11Presenter::new(crop.width, crop.height).expect("WARP presenter");

        for space in [
            Nv12ColorSpace::Bt601Limited,
            Nv12ColorSpace::Bt601Full,
            Nv12ColorSpace::Bt709Limited,
            Nv12ColorSpace::Bt709Full,
            Nv12ColorSpace::Bt2020Limited,
            Nv12ColorSpace::Bt2020Full,
        ] {
            let backend = presenter
                .present_nv12(&y_plane, y_stride, &uv_plane, uv_stride, coded, crop, space)
                .expect("nv12 gpu present");
            assert_ne!(
                backend,
                Nv12ConvertBackend::CpuFallback,
                "WARP with d3dcompiler_47 should execute the HLSL GPU path for {space:?}"
            );
            let gpu_bgra = presenter.readback_frame_bgra().expect("readback nv12 gpu");
            let cpu_bgra = convert_nv12_to_bgra_cpu(
                &y_plane, y_stride, &uv_plane, uv_stride, coded, crop, space,
            )
            .expect("cpu reference");
            assert_eq!(gpu_bgra.len(), cpu_bgra.len());
            let max_diff = gpu_bgra
                .iter()
                .zip(&cpu_bgra)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            assert!(
                max_diff <= 1,
                "GPU HLSL vs CPU NV12 diff {max_diff} exceeded 1 LSB for {space:?}"
            );
        }

        // resize crop dynamically and verify cached shader pipeline handles new target dimensions
        let full_crop = Nv12Rect {
            left: 0,
            top: 0,
            width: coded.0,
            height: coded.1,
        };
        let backend = presenter
            .present_nv12(
                &y_plane,
                y_stride,
                &uv_plane,
                uv_stride,
                coded,
                full_crop,
                Nv12ColorSpace::Bt709Limited,
            )
            .expect("resized nv12 present");
        assert_ne!(backend, Nv12ConvertBackend::CpuFallback);
        let gpu_full = presenter.readback_frame_bgra().expect("readback full");
        let cpu_full = convert_nv12_to_bgra_cpu(
            &y_plane,
            y_stride,
            &uv_plane,
            uv_stride,
            coded,
            full_crop,
            Nv12ColorSpace::Bt709Limited,
        )
        .expect("cpu full");
        let full_diff = gpu_full
            .iter()
            .zip(&cpu_full)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(full_diff <= 1, "resized diff {full_diff}");
    }

    #[test]
    fn headless_d3d11_warp_nv12_cpu_fallback_and_zero_copy_texture_path() {
        let coded = (16u32, 16u32);
        let y_plane: Vec<u8> = (0..16 * 16).map(|i| (20 + (i % 200)) as u8).collect();
        let uv_plane: Vec<u8> = (0..16 * 8)
            .map(|i| if i % 2 == 0 { 96u8 } else { 210u8 })
            .collect();
        let crop = Nv12Rect {
            left: 2,
            top: 2,
            width: 12,
            height: 12,
        };
        let mut presenter =
            HeadlessD3d11Presenter::new(crop.width, crop.height).expect("WARP presenter");

        // verify automatic CPU fallback mode produces bit-exact BGRA
        presenter.set_nv12_cpu_fallback(true);
        let fallback = presenter
            .present_nv12(
                &y_plane,
                coded.0 as usize,
                &uv_plane,
                coded.0 as usize,
                coded,
                crop,
                Nv12ColorSpace::Bt709Limited,
            )
            .expect("cpu fallback present");
        assert_eq!(fallback, Nv12ConvertBackend::CpuFallback);
        let fb_bgra = presenter.readback_frame_bgra().expect("readback fallback");
        let expected = convert_nv12_to_bgra_cpu(
            &y_plane,
            coded.0 as usize,
            &uv_plane,
            coded.0 as usize,
            coded,
            crop,
            Nv12ColorSpace::Bt709Limited,
        )
        .expect("cpu ref");
        assert_eq!(fb_bgra, expected);

        // verify zero-copy GPU DXGI_FORMAT_NV12 texture conversion directly into presenter frame
        presenter.set_nv12_cpu_fallback(false);
        let nv12_tex =
            create_srv_texture(&presenter.0.device, coded, DXGI_FORMAT_NV12).expect("nv12 tex");
        let mut packed = Vec::with_capacity(y_plane.len() + uv_plane.len());
        packed.extend_from_slice(&y_plane);
        packed.extend_from_slice(&uv_plane);
        // safety: packed holds contiguous Y + UV at row pitch coded.0
        unsafe {
            presenter.0.context.UpdateSubresource(
                &nv12_tex,
                0,
                None,
                packed.as_ptr().cast(),
                coded.0,
                0,
            );
        }
        let target = presenter.0.frame.as_ref().expect("frame").clone();
        presenter
            .0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .convert_gpu_texture(
                &presenter.0.device,
                &presenter.0.context,
                &nv12_tex,
                (coded, crop, Nv12ColorSpace::Bt709Limited),
                &target,
            )
            .expect("zero-copy nv12 texture convert");
        let zc_bgra = presenter.readback_frame_bgra().expect("readback zero-copy");
        let max_diff = zc_bgra
            .iter()
            .zip(&expected)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(max_diff <= 1, "zero-copy nv12 diff {max_diff}");
    }

    #[test]
    fn headless_d3d11_present_video_surface_falls_back_cleanly_on_unopenable_nv12_handle() {
        use crate::video::{Nv12SurfaceInfo, VideoColorSpace};

        struct MockNv12Surface {
            info: Nv12SurfaceInfo,
            fallback_bgra: Vec<u8>,
        }

        impl VideoSurface for MockNv12Surface {
            fn shared_handle(&self) -> isize {
                0
            }

            fn nv12_info(&self) -> Option<Nv12SurfaceInfo> {
                Some(self.info)
            }

            fn read(&self) -> Result<Vec<u8>, String> {
                Ok(self.fallback_bgra.clone())
            }
        }

        let fallback_bgra = [40u8, 120, 210, 255].repeat(16 * 12);
        let surface: Arc<dyn VideoSurface> = Arc::new(MockNv12Surface {
            info: Nv12SurfaceInfo {
                coded: (16, 16),
                crop: [0, 0, 16, 12],
                color_space: VideoColorSpace::Bt709Limited,
            },
            fallback_bgra: fallback_bgra.clone(),
        });
        let mut presenter = HeadlessD3d11Presenter::new(16, 12).expect("warp presenter");
        let backend = presenter
            .present_video_surface(&surface, (16, 12))
            .expect("present unopenable nv12 via fallback");
        assert_eq!(backend, Nv12ConvertBackend::CpuFallback);
        assert_eq!(
            presenter.readback_frame_bgra().expect("readback"),
            fallback_bgra
        );
    }
}
