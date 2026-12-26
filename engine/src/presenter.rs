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
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, HWND, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SHADER_MACRO, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_DEST_ALPHA, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
    D3D11_BLEND_OP_ADD, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_TEX2D_SRV, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11Device1, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::DirectComposition::{
    DCOMPOSITION_BITMAP_INTERPOLATION_MODE_LINEAR, DCOMPOSITION_BORDER_MODE_HARD,
    IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE, DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16_UNORM,
    DXGI_FORMAT_R16G16_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_PRESENT_PARAMETERS, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory1, IDXGIFactory2, IDXGIKeyedMutex,
    IDXGIOutput6, IDXGISwapChain1, IDXGISwapChain2, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{HMONITOR, MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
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
// keep enough staging capacity for a 1080p frame without reallocating every present
const STAGING_KEPT: usize = 16 << 20;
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

const MAX_FRAME_LATENCY: u32 = 1;
const FRAME_LATENCY_WAIT_MS: u32 = 20;

struct LatencyWaitableHandle(HANDLE);

impl Drop for LatencyWaitableHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // safety: handle was returned by getframelatencywaitableobject and owned exclusively here
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPresentPath {
    D3d11ZeroCopySrv,
    CpuFallback,
}

pub(crate) struct Presenter {
    hwnd: isize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    factory: IDXGIFactory2,
    // declared before swapchain so the waitable handle closes before swapchain release
    latency_waitable: Option<LatencyWaitableHandle>,
    swapchain: IDXGISwapChain1,
    swapchain_flags: DXGI_SWAP_CHAIN_FLAG,
    max_frame_latency: Option<u32>,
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
    // rects where inline gpu video overlays drew on the previous swapchain present
    last_overlay_boxes: Vec<[u32; 4]>,
    // number of frames presented via inline zero-readback gpu overlay compositing
    inline_overlay_presents: u64,
    // number of host-gpu textures presented via zero-copy shared d3d11 srv composition
    zero_copy_gpu_presents: u64,
    // upload, copy, and Present1 dirty rect counts from the most recent present
    last_plan_counts: (usize, usize, usize),
    // the page's canvas colour, swizzled, which fills the window past a frame made for a
    // smaller size
    edge: [u8; 4],
    // the uploaded box swizzled to BGRA, kept to avoid an allocation per frame
    staging: Vec<u8>,
    // decoder surfaces opened on this device, kept while the decoder's pool keeps them
    opened: Vec<OpenedSurface>,
    // a factory that sees the displays as they are now, and whether the window's is in HDR
    outputs: IDXGIFactory1,
    display: Option<(HMONITOR, bool)>,
    // set once an HDR10 frame could not be shared or its colour space was refused, after
    // which HDR video is shown as the decoder maps it to SDR, as on an SDR display
    sdr_only: bool,
    // lazily allocated hlsl nv12->bgra pipeline so windows without nv12 stay compact
    nv12: Option<Box<Nv12Converter>>,
    // lazily allocated gpu bilinear blit shader for zero-readback dpi scale transitions
    bgra_blit: Option<Box<BgraBlitPipeline>>,
}

type Nv12SrvPair = (ID3D11ShaderResourceView, ID3D11ShaderResourceView);
type ResolvedPlaneSrvs = (
    Option<Nv12SrvPair>,
    ID3D11ShaderResourceView,
    ID3D11ShaderResourceView,
);

struct OpenedSurface {
    surface: Weak<dyn VideoSurface>,
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    nv12_srvs: Option<Nv12SrvPair>,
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
pub(crate) struct PreparedPresenter(Box<Presenter>);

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
            .map(|presenter| PreparedPresenter(Box::new(presenter)))
    }

    pub(crate) fn attach_to(mut prepared: PreparedPresenter, hwnd: isize) -> Result<Self, String> {
        prepared.0.hwnd = hwnd;
        prepared.0.target = Some(prepared.0.attach()?);
        Ok(*prepared.0)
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
            let (swapchain, swapchain_flags, latency_waitable, max_frame_latency) =
                swapchain_for_canvas(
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
                latency_waitable,
                swapchain,
                swapchain_flags,
                max_frame_latency,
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
                last_overlay_boxes: Vec::new(),
                inline_overlay_presents: 0,
                zero_copy_gpu_presents: 0,
                last_plan_counts: (0, 0, 0),
                edge: [0, 0, 0, 255],
                staging: Vec::new(),
                opened: Vec::new(),
                outputs: create_dxgi_factory(api).map_err(failed("no DXGI factory"))?,
                display: None,
                sdr_only: false,
                nv12: None,
                bgra_blit: None,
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
        let surface = (surface.0.max(1), surface.1.max(1));
        let (columns, rows) = surface;
        let whole = [0, 0, columns, rows];
        let inline_planes = self.plan_inline_overlays(planes, surface);
        if inline_planes.is_some() {
            self.show_planes(&[])?;
        } else {
            self.show_planes(planes)?;
        }
        if surface != self.size {
            if let Some(nv12) = self.nv12.as_mut() {
                nv12.rtv_cache = None;
            }
            self.frame = None;
            self.shown = None;
            self.presented = false;
            self.last_boxes.clear();
            self.last_overlay_boxes.clear();
            // safety: no back buffer reference is held across the resize and original swapchain flags stay intact
            unsafe {
                self.swapchain.ResizeBuffers(
                    BUFFER_COUNT,
                    columns,
                    rows,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    self.swapchain_flags,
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
                self.last_overlay_boxes.clear();
                self.frame = Some(frame.clone());
                frame
            }
        };
        let prev_overlays = std::mem::take(&mut self.last_overlay_boxes);
        let curr_overlays: Vec<[u32; 4]> = inline_planes
            .as_ref()
            .map(|items| items.iter().map(|item| item.bounds).collect())
            .unwrap_or_default();
        let has_overlay_activity = !prev_overlays.is_empty() || !curr_overlays.is_empty();
        let mut plan = match plan_present(
            surface,
            (width, height),
            revision_id,
            base_revision,
            raw_boxes,
            self.shown,
            self.presented,
            &self.last_boxes,
        ) {
            PresentAction::Skip if !has_overlay_activity => return Ok(()),
            PresentAction::Skip => {
                let last_was_whole = self.last_boxes.is_empty()
                    || (self.last_boxes.len() == 1 && self.last_boxes[0] == whole);
                let mut combined = Vec::with_capacity(
                    self.last_boxes.len() + prev_overlays.len() + curr_overlays.len(),
                );
                combined.extend_from_slice(&prev_overlays);
                combined.extend_from_slice(&curr_overlays);
                let dirty_rects = if !self.presented {
                    Vec::new()
                } else {
                    let merged = coalesce_rects(&combined, surface);
                    if merged.len() == 1 && merged[0] == whole {
                        Vec::new()
                    } else {
                        merged
                    }
                };
                let copies = if !self.presented || last_was_whole {
                    vec![whole]
                } else {
                    combined.extend_from_slice(&self.last_boxes);
                    coalesce_rects(&combined, surface)
                };
                PresentPlan {
                    uploads: Vec::new(),
                    copies,
                    dirty_rects,
                }
            }
            PresentAction::Frame(plan) => plan,
        };
        if has_overlay_activity && !plan.uploads.is_empty() {
            if !(plan.copies.len() == 1 && plan.copies[0] == whole) {
                let mut combined = Vec::with_capacity(
                    plan.copies.len() + prev_overlays.len() + curr_overlays.len(),
                );
                combined.extend_from_slice(&plan.copies);
                combined.extend_from_slice(&prev_overlays);
                combined.extend_from_slice(&curr_overlays);
                plan.copies = coalesce_rects(&combined, surface);
            }
            if !plan.dirty_rects.is_empty() {
                let mut combined = Vec::with_capacity(
                    plan.dirty_rects.len() + prev_overlays.len() + curr_overlays.len(),
                );
                combined.extend_from_slice(&plan.dirty_rects);
                combined.extend_from_slice(&prev_overlays);
                combined.extend_from_slice(&curr_overlays);
                let merged = coalesce_rects(&combined, surface);
                plan.dirty_rects = if merged.len() == 1 && merged[0] == whole {
                    Vec::new()
                } else {
                    merged
                };
            }
        }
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
                        let px = u32::from_ne_bytes(*from);
                        *to = ((px & 0xFF00_FF00)
                            | ((px & 0x00FF_0000) >> 16)
                            | ((px & 0x0000_00FF) << 16))
                            .to_ne_bytes();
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
        let buffer: ID3D11Texture2D = unsafe {
            self.swapchain
                .GetBuffer(0)
                .map_err(|error| format!("no back buffer: {error}"))?
        };
        // safety: every copied box lies inside textures of surface size
        unsafe {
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
        }
        let mut drew_inline = false;
        if let Some(items) = inline_planes {
            for item in items {
                let texture = self.opened[item.opened_at].texture.clone();
                let mutex = self.opened[item.opened_at].mutex.clone();
                let cached_srvs = self.opened[item.opened_at].nv12_srvs.clone();
                // safety: keyed mutex serializes decoder writes and presenter shader reads on key 0
                let res = unsafe {
                    mutex
                        .AcquireSync(0, u32::MAX)
                        .map_err(failed("a video frame stayed locked"))?;
                    let drawn = self
                        .nv12
                        .get_or_insert_with(|| Box::new(Nv12Converter::default()))
                        .composite_gpu_texture_overlay(
                            &self.device,
                            &self.context,
                            &texture,
                            cached_srvs.as_ref(),
                            (item.coded, item.crop, item.space),
                            &buffer,
                            surface,
                            item.overlay,
                            false,
                        );
                    mutex
                        .ReleaseSync(0)
                        .map_err(failed("a video frame could not be unlocked"))?;
                    drawn
                };
                match res {
                    Ok((_, Some(srvs))) => {
                        self.opened[item.opened_at].nv12_srvs = Some(srvs);
                        drew_inline = true;
                    }
                    Ok((_, None)) => {
                        drew_inline = true;
                    }
                    Err(_) => {
                        // restore pure canvas and fall back to composition visuals if shader draw fails
                        drop(buffer);
                        self.show_planes(planes)?;
                        let fallback_buf: ID3D11Texture2D = unsafe {
                            self.swapchain
                                .GetBuffer(0)
                                .map_err(|error| format!("no back buffer: {error}"))?
                        };
                        unsafe {
                            self.context.CopyResource(&fallback_buf, &frame);
                            drop(fallback_buf);
                            self.swapchain
                                .Present(1, DXGI_PRESENT(0))
                                .ok()
                                .map_err(|error| {
                                    format!("the frame could not be presented: {error}")
                                })?;
                        }
                        self.presented = true;
                        self.shown = revision_id;
                        self.last_boxes = vec![whole];
                        self.last_overlay_boxes.clear();
                        return Ok(());
                    }
                }
            }
        }
        self.pace_attached_present();
        // safety: back buffer is released before present1 and dirty_rects outlives the call
        unsafe {
            drop(buffer);
            self.swapchain
                .Present1(1, DXGI_PRESENT(0), &params)
                .ok()
                .map_err(|error| format!("the frame could not be presented: {error}"))?;
        }
        if drew_inline {
            self.inline_overlay_presents = self.inline_overlay_presents.saturating_add(1);
        }
        self.presented = true;
        self.shown = revision_id;
        self.last_plan_counts = (
            plan.uploads.len(),
            plan.copies.len(),
            plan.dirty_rects.len(),
        );
        self.last_boxes = if has_overlay_activity {
            let mut next =
                Vec::with_capacity(plan.uploads.len() + prev_overlays.len() + curr_overlays.len());
            next.extend_from_slice(&plan.uploads);
            next.extend_from_slice(&prev_overlays);
            next.extend_from_slice(&curr_overlays);
            coalesce_rects(&next, surface)
        } else {
            plan.uploads
        };
        self.last_overlay_boxes = curr_overlays;
        Ok(())
    }

    // selects direct zero-readback swapchain compositing when every plane is an openable sdr nv12/p010 surface
    fn plan_inline_overlays(
        &mut self,
        planes: &[PlaneFrame],
        surface: (u32, u32),
    ) -> Option<Vec<InlineOverlayPlan>> {
        if planes.is_empty() {
            return None;
        }
        let force_cpu = self
            .nv12
            .as_ref()
            .is_some_and(|converter| converter.force_cpu);
        if force_cpu {
            return None;
        }
        let hdr =
            planes.iter().any(|(_, _, s)| s.is_some()) && !self.sdr_only && self.display_hdr();
        for (_, _, surf) in planes {
            if let Some(surf) = surf {
                surf.show_hdr(hdr);
            }
        }
        let mut items = Vec::with_capacity(planes.len());
        for (plane, _, surf) in planes {
            let surf = surf.as_ref()?;
            if hdr && surf.hdr10() {
                return None;
            }
            let nv12 = surf.nv12_info()?;
            let overlay =
                VideoOverlayRect::from_plane(plane.bounds, plane.origin, plane.scale, plane.size);
            if !overlay.eligible_for_gpu_overlay() {
                return None;
            }
            let bounds = overlay.clamped_pixel_bounds(surface)?;
            let opened_at = self.opened_at(surf)?;
            items.push(InlineOverlayPlan {
                opened_at,
                coded: nv12.coded,
                crop: Nv12Rect {
                    left: nv12.crop[0],
                    top: nv12.crop[1],
                    width: nv12.crop[2],
                    height: nv12.crop[3],
                },
                space: nv12.color_space.into(),
                overlay,
                bounds,
            });
        }
        // verify hlsl pipeline initializes before tearing down directcomposition visuals
        if self
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .ensure_pipeline(&self.device)
            .is_err()
        {
            return None;
        }
        Some(items)
    }

    // the colour the window takes past a frame of an earlier size: the page's canvas colour
    pub(crate) fn set_edge(&mut self, [red, green, blue]: [u8; 3]) {
        self.edge = [blue, green, red, 255];
    }

    fn wait_for_frame_slot(&self, timeout_ms: u32) -> bool {
        let Some(waitable) = &self.latency_waitable else {
            return true;
        };
        // safety: waitable handle is valid for the lifetime of self
        unsafe { WaitForSingleObjectEx(waitable.0, timeout_ms, false) == WAIT_OBJECT_0 }
    }

    // paces attached non-minimized presents without ever blocking idle sleep or detached swapchains
    fn pace_attached_present(&self) {
        if self.target.is_none() || self.hwnd == 0 || self.latency_waitable.is_none() {
            return;
        }
        // safety: hwnd is the window attached to this presenter
        if unsafe { IsIconic(HWND(self.hwnd as *mut _)).as_bool() } {
            return;
        }
        let _ = self.wait_for_frame_slot(FRAME_LATENCY_WAIT_MS);
    }

    // keeps the window covered as it resizes, before a frame of the new size is made: the
    // last frame stays where it was and the rest takes its edge colour, where the window
    // would otherwise show through blank
    #[cfg_attr(not(test), allow(dead_code))]
    // presents a host-gpu rgba8 or bgra8 texture via zero-copy d3d11 shared srv blit when backed
    // by d3d11, falling back to cpu upload only for software gpu devices
    #[cfg_attr(debug_assertions, inline(never))]
    pub(crate) fn present_gpu_texture(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        revision_id: Option<u64>,
    ) -> Result<GpuPresentPath, String> {
        self.present_gpu_texture_with_alpha(device, texture, revision_id, false)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[cfg_attr(debug_assertions, inline(never))]
    fn present_gpu_texture_with_alpha(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        revision_id: Option<u64>,
        force_opaque: bool,
    ) -> Result<GpuPresentPath, String> {
        if texture.sample_count() != 1 {
            return Err("present_gpu_texture requires a single-sampled texture".to_string());
        }
        if !matches!(
            texture.format(),
            crate::host::GpuTextureFormat::Rgba8Unorm | crate::host::GpuTextureFormat::Bgra8Unorm
        ) {
            return Err(format!(
                "present_gpu_texture requires Rgba8Unorm or Bgra8Unorm, got {:?}",
                texture.format()
            ));
        }
        if let Some(shared) = device.export_shared_d3d11_texture(texture)? {
            // cross-adapter shared handles (e.g. hardware gpu texture on a warp presenter) fall
            // back cleanly to cpu upload rather than failing the present
            let opened_shared: Option<ID3D11Texture2D> =
                self.device.cast::<ID3D11Device1>().ok().and_then(|dev1| {
                    // safety: shared handle is owned by `shared` for the full scope of this call
                    unsafe { dev1.OpenSharedResource1(HANDLE(shared.raw_handle() as *mut _)) }.ok()
                });
            if let Some(shared_tex) = opened_shared {
                let surface = (shared.width.max(1), shared.height.max(1));
                self.show_planes(&[])?;
                if surface != self.size {
                    if let Some(nv12) = self.nv12.as_mut() {
                        nv12.rtv_cache = None;
                    }
                    self.frame = None;
                    self.shown = None;
                    self.presented = false;
                    self.last_boxes.clear();
                    self.last_overlay_boxes.clear();
                    // safety: no back buffer reference is held across resize
                    unsafe {
                        self.swapchain.ResizeBuffers(
                            BUFFER_COUNT,
                            surface.0,
                            surface.1,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            self.swapchain_flags,
                        )
                    }
                    .map_err(|error| format!("the swapchain could not resize: {error}"))?;
                    self.size = surface;
                }
                let frame = match &self.frame {
                    Some(frame) => frame.clone(),
                    None => {
                        let frame = self.frame_texture(surface)?;
                        self.frame = Some(frame.clone());
                        frame
                    }
                };
                let mutex: IDXGIKeyedMutex = shared_tex
                    .cast()
                    .map_err(failed("shared host gpu texture missing keyed mutex"))?;
                // safety: keyed mutex key 0 serializes producer gpu copy and presenter srv blit
                unsafe {
                    mutex
                        .AcquireSync(0, 1000)
                        .map_err(failed("shared host gpu texture AcquireSync failed"))?;
                }
                let blitted = self
                    .bgra_blit
                    .get_or_insert_with(|| Box::new(BgraBlitPipeline::default()))
                    .blit_with_alpha(
                        &self.device,
                        &self.context,
                        &shared_tex,
                        &frame,
                        surface,
                        (1.0, 1.0),
                        force_opaque,
                    );
                // safety: always release key 0 before propagating any blit error
                unsafe {
                    let _ = mutex.ReleaseSync(0);
                }
                blitted?;
                let buffer: ID3D11Texture2D = unsafe {
                    self.swapchain
                        .GetBuffer(0)
                        .map_err(|error| format!("no back buffer: {error}"))?
                };
                self.pace_attached_present();
                let params = DXGI_PRESENT_PARAMETERS::default();
                // safety: frame and backbuffer share identical surface dimensions and format
                unsafe {
                    self.context.CopyResource(&buffer, &frame);
                    drop(buffer);
                    self.swapchain
                        .Present1(1, DXGI_PRESENT(0), &params)
                        .ok()
                        .map_err(|error| {
                            format!("the gpu frame could not be presented: {error}")
                        })?;
                }
                self.presented = true;
                self.shown = revision_id;
                self.last_boxes = vec![[0, 0, surface.0, surface.1]];
                self.last_overlay_boxes.clear();
                self.last_plan_counts = (0, 1, 0);
                self.zero_copy_gpu_presents = self.zero_copy_gpu_presents.saturating_add(1);
                return Ok(GpuPresentPath::D3d11ZeroCopySrv);
            }
        }

        let mut pixels = device.read_texture(texture)?;
        if texture.format() == crate::host::GpuTextureFormat::Bgra8Unorm {
            for px in pixels.as_chunks_mut::<4>().0 {
                px.swap(0, 2);
                if force_opaque {
                    px[3] = 255;
                }
            }
        } else if force_opaque {
            for px in pixels.as_chunks_mut::<4>().0 {
                px[3] = 255;
            }
        }
        let size = (texture.width(), texture.height());
        self.present_with_damage(&pixels, size, size, revision_id, None, None, &[])?;
        Ok(GpuPresentPath::CpuFallback)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    #[cfg_attr(debug_assertions, inline(never))]
    pub(crate) fn present_canvas_surface(
        &mut self,
        surface: &mut crate::host::gpu::GpuCanvasSurface,
    ) -> Result<GpuPresentPath, String> {
        let texture = surface.present_texture()?;
        let next_rev = surface.frame_revision().wrapping_add(1).max(1);
        let force_opaque = surface.alpha_mode() == crate::host::gpu::GpuCanvasAlphaMode::Opaque;
        let path = self.present_gpu_texture_with_alpha(
            surface.device(),
            texture,
            Some(next_rev),
            force_opaque,
        )?;
        surface.mark_presented();
        Ok(path)
    }

    pub(crate) fn extend(&mut self, surface: (u32, u32)) -> Result<(), String> {
        self.extend_scaled(surface, 1.0)
    }

    // preserves previous frame content across resize and dpi transitions without corner-shrink flashes
    pub(crate) fn extend_scaled(
        &mut self,
        surface: (u32, u32),
        dpi_ratio: f32,
    ) -> Result<(), String> {
        let surface = (surface.0.max(1), surface.1.max(1));
        let ratio = if dpi_ratio.is_finite() && (0.25..=4.0).contains(&dpi_ratio) {
            dpi_ratio
        } else {
            1.0
        };
        let Some(old) = self.frame.clone() else {
            return Ok(());
        };
        let scaling_dpi = (ratio - 1.0).abs() > 1e-3;
        if surface == self.size && !scaling_dpi {
            return Ok(());
        }
        let frame = self.frame_texture(surface)?;
        let (columns, rows) = surface;
        let kept = if scaling_dpi {
            let target_w = ((self.size.0 as f32 * ratio).round().max(1.0) as u32).min(columns);
            let target_h = ((self.size.1 as f32 * ratio).round().max(1.0) as u32).min(rows);
            let uv_max = (
                (target_w as f32 / (self.size.0 as f32 * ratio)).clamp(1e-4, 1.0),
                (target_h as f32 / (self.size.1 as f32 * ratio)).clamp(1e-4, 1.0),
            );
            let blitted = self
                .bgra_blit
                .get_or_insert_with(|| Box::new(BgraBlitPipeline::default()))
                .blit(
                    &self.device,
                    &self.context,
                    &old,
                    &frame,
                    (target_w, target_h),
                    uv_max,
                )
                .is_ok();
            if blitted {
                [0, 0, target_w, target_h]
            } else {
                let copy_w = self.size.0.min(columns);
                let copy_h = self.size.1.min(rows);
                // safety: copy box lies inside both old and frame textures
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
                            right: copy_w,
                            bottom: copy_h,
                            back: 1,
                        }),
                    );
                }
                [0, 0, copy_w, copy_h]
            }
        } else {
            let kept = [0, 0, self.size.0.min(columns), self.size.1.min(rows)];
            // safety: kept box lies inside both old and frame textures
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
            }
            kept
        };
        // safety: no back buffer reference is held across resize and original swapchain flags stay intact
        unsafe {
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
            if surface != self.size {
                self.swapchain
                    .ResizeBuffers(
                        BUFFER_COUNT,
                        columns,
                        rows,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        self.swapchain_flags,
                    )
                    .map_err(|error| format!("the swapchain could not resize: {error}"))?;
            }
            // drain a signaled latency token without stalling live drag-resize frames
            let _ = self.wait_for_frame_slot(0);
            let buffer: ID3D11Texture2D = self
                .swapchain
                .GetBuffer(0)
                .map_err(|error| format!("no back buffer: {error}"))?;
            self.context.CopyResource(&buffer, &frame);
            drop(buffer);
            self.swapchain
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| format!("the frame could not be presented: {error}"))?;
        }
        self.size = surface;
        if let Some(nv12) = self.nv12.as_mut() {
            nv12.rtv_cache = None;
        }
        self.frame = Some(frame);
        // the frame no longer holds any canvas revision, and both back buffers need it whole
        self.shown = None;
        self.presented = true;
        self.last_boxes = vec![[0, 0, columns, rows]];
        self.last_overlay_boxes.clear();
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
                (Some(at), Some(nv12)) if !hdr10 && !force_cpu => {
                    let texture = self.opened[at].texture.clone();
                    let mutex = self.opened[at].mutex.clone();
                    let cached_srvs = self.opened[at].nv12_srvs.clone();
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
                        .convert_gpu_texture_scaled(
                            &self.device,
                            &self.context,
                            &texture,
                            cached_srvs.as_ref(),
                            (nv12.coded, crop, nv12.color_space.into()),
                            &buffer,
                            (width, height),
                        );
                    mutex
                        .ReleaseSync(0)
                        .map_err(failed("a video frame could not be unlocked"))?;
                    match converted {
                        Ok(Some(srvs)) => self.opened[at].nv12_srvs = Some(srvs),
                        Ok(None) => {}
                        Err(_) => {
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
                }
                (Some(at), None) => {
                    let opened = &self.opened[at];
                    // windows-rs turns a timeout into success, so the wait is unbounded
                    opened
                        .mutex
                        .AcquireSync(0, u32::MAX)
                        .map_err(failed("a video frame stayed locked"))?;
                    self.context.CopyResource(&buffer, &opened.texture);
                    opened
                        .mutex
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
        self.opened.retain(|kept| kept.surface.strong_count() > 0);
        let known = self
            .opened
            .iter()
            .position(|kept| std::ptr::addr_eq(kept.surface.as_ptr(), Arc::as_ptr(surface)));
        known.or_else(|| {
            let opened = self.open_surface(surface)?;
            self.opened.push(opened);
            Some(self.opened.len() - 1)
        })
    }

    fn open_surface(&self, surface: &Arc<dyn VideoSurface>) -> Option<OpenedSurface> {
        // SAFETY: the handle stays open while the surface lives, which outlasts the call
        unsafe {
            let texture: ID3D11Texture2D = self
                .device
                .cast::<ID3D11Device1>()
                .ok()?
                .OpenSharedResource1(HANDLE(surface.shared_handle() as *mut _))
                .ok()?;
            let mutex = texture.cast().ok()?;
            Some(OpenedSurface {
                surface: Arc::downgrade(surface),
                texture,
                mutex,
                nv12_srvs: None,
            })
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
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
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
        self.present_nv12_scaled(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            coded,
            crop,
            space,
            (crop.width, crop.height),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_nv12_scaled(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        validate_nv12_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
        if target_size.0 == 0 || target_size.1 == 0 {
            return Err("nv12 target size must be non-zero".to_string());
        }
        self.ensure_surface_ready(target_size)?;
        let frame = self
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let backend = self
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .convert_planes_scaled(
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
                target_size,
            )?;
        self.present_frame_texture(&frame, target_size)?;
        Ok(backend)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn present_p010_scaled(
        &mut self,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        validate_p010_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
        if target_size.0 == 0 || target_size.1 == 0 {
            return Err("p010 target size must be non-zero".to_string());
        }
        self.ensure_surface_ready(target_size)?;
        let frame = self
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let backend = self
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .convert_p010_planes_scaled(
                &self.device,
                &self.context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                peak_nits,
                &frame,
                target_size,
            )?;
        self.present_frame_texture(&frame, target_size)?;
        Ok(backend)
    }

    fn ensure_surface_ready(&mut self, surface: (u32, u32)) -> Result<(), String> {
        let surface = (surface.0.max(1), surface.1.max(1));
        if surface != self.size {
            if let Some(nv12) = self.nv12.as_mut() {
                nv12.rtv_cache = None;
            }
            self.frame = None;
            self.shown = None;
            self.presented = false;
            self.last_boxes.clear();
            self.last_overlay_boxes.clear();
            // safety: no back buffer reference is held across resize and original swapchain flags stay intact
            unsafe {
                self.swapchain.ResizeBuffers(
                    BUFFER_COUNT,
                    surface.0,
                    surface.1,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    self.swapchain_flags,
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
            self.last_overlay_boxes.clear();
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
        self.last_overlay_boxes.clear();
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

type CanvasSwapchain = (
    IDXGISwapChain1,
    DXGI_SWAP_CHAIN_FLAG,
    Option<LatencyWaitableHandle>,
    Option<u32>,
);

fn swapchain_for_canvas(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    alpha: DXGI_ALPHA_MODE,
) -> Result<CanvasSwapchain, String> {
    let waitable_flag = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    if let Ok(swapchain) =
        swapchain_for_with_flags(factory, device, size, format, alpha, waitable_flag)
    {
        // safety: plain com calls on the swapchain just created with waitable flag
        let (waitable, latency) = unsafe {
            if let Ok(sc2) = swapchain.cast::<IDXGISwapChain2>() {
                let _ = sc2.SetMaximumFrameLatency(MAX_FRAME_LATENCY);
                let actual = sc2.GetMaximumFrameLatency().ok();
                let handle = sc2.GetFrameLatencyWaitableObject();
                let owned = (!handle.is_invalid()).then_some(LatencyWaitableHandle(handle));
                (owned, actual)
            } else {
                (None, None)
            }
        };
        return Ok((swapchain, waitable_flag, waitable, latency));
    }
    let swapchain = swapchain_for(factory, device, size, format, alpha)?;
    Ok((swapchain, DXGI_SWAP_CHAIN_FLAG(0), None, None))
}

fn swapchain_for(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    alpha: DXGI_ALPHA_MODE,
) -> Result<IDXGISwapChain1, String> {
    swapchain_for_with_flags(
        factory,
        device,
        size,
        format,
        alpha,
        DXGI_SWAP_CHAIN_FLAG(0),
    )
}

fn swapchain_for_with_flags(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    alpha: DXGI_ALPHA_MODE,
    flags: DXGI_SWAP_CHAIN_FLAG,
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
        Flags: flags.0 as u32,
        ..Default::default()
    };
    // safety: the description outlives the call
    unsafe { factory.CreateSwapChainForComposition(device, &description, None) }
        .map_err(failed("the composition swapchain could not be created"))
}

const BGRA_BLIT_HLSL: &str = "
Texture2D src_tex : register(t0);
SamplerState linear_samp : register(s0);
cbuffer BlitParams : register(b0) { float4 uv_scale; };
struct VsOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VsOut vs_blit(uint id : SV_VertexID) {
    float2 uv = float2((id << 1) & 2, id & 2);
    VsOut o;
    o.pos = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    o.uv = uv * uv_scale.xy;
    return o;
}
float4 ps_blit(VsOut i) : SV_Target {
    float4 c = src_tex.Sample(linear_samp, i.uv);
    return float4(c.rgb, lerp(c.a, 1.0, uv_scale.z));
}
";

#[derive(Default)]
struct BgraBlitPipeline {
    vs: Option<ID3D11VertexShader>,
    ps: Option<ID3D11PixelShader>,
    sampler: Option<ID3D11SamplerState>,
    cbuffer: Option<ID3D11Buffer>,
    failed: bool,
}

impl BgraBlitPipeline {
    fn ensure(&mut self, device: &ID3D11Device) -> Result<(), String> {
        if self.vs.is_some() {
            return Ok(());
        }
        if self.failed {
            return Err("bgra blit shader unavailable".to_string());
        }
        let compiled = (|| -> Result<(), String> {
            let vs_bytes = compile_hlsl(BGRA_BLIT_HLSL, s!("vs_blit"), s!("vs_4_0"))?;
            let ps_bytes = compile_hlsl(BGRA_BLIT_HLSL, s!("ps_blit"), s!("ps_4_0"))?;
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
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            // safety: bytecode and descriptor structs remain valid for the com calls
            unsafe {
                device
                    .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
                    .map_err(failed("bgra blit vertex shader failed"))?;
                device
                    .CreatePixelShader(&ps_bytes, None, Some(&mut ps))
                    .map_err(failed("bgra blit pixel shader failed"))?;
                device
                    .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                    .map_err(failed("bgra blit sampler failed"))?;
                device
                    .CreateBuffer(&cb_desc, None, Some(&mut cbuffer))
                    .map_err(failed("bgra blit cbuffer failed"))?;
            }
            self.vs = vs;
            self.ps = ps;
            self.sampler = sampler;
            self.cbuffer = cbuffer;
            Ok(())
        })();
        if compiled.is_err() {
            self.failed = true;
        }
        compiled
    }

    fn blit(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
        dst_size: (u32, u32),
        uv_max: (f32, f32),
    ) -> Result<(), String> {
        self.blit_with_alpha(device, context, src, dst, dst_size, uv_max, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn blit_with_alpha(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src: &ID3D11Texture2D,
        dst: &ID3D11Texture2D,
        dst_size: (u32, u32),
        uv_max: (f32, f32),
        force_opaque: bool,
    ) -> Result<(), String> {
        self.ensure(device)?;
        let (Some(vs), Some(ps), Some(sampler), Some(cbuffer)) =
            (&self.vs, &self.ps, &self.sampler, &self.cbuffer)
        else {
            return Err("bgra blit pipeline incomplete".to_string());
        };
        let mut srv = None;
        let mut rtv = None;
        let params: [f32; 4] = [
            uv_max.0,
            uv_max.1,
            if force_opaque { 1.0 } else { 0.0 },
            0.0,
        ];
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: dst_size.0 as f32,
            Height: dst_size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // safety: src has shader_resource bind flag and dst has render_target bind flag
        unsafe {
            device
                .CreateShaderResourceView(src, None, Some(&mut srv))
                .map_err(failed("bgra blit srv failed"))?;
            device
                .CreateRenderTargetView(dst, None, Some(&mut rtv))
                .map_err(failed("bgra blit rtv failed"))?;
            context.UpdateSubresource(cbuffer, 0, None, params.as_ptr().cast(), 0, 0);
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(cbuffer.clone())]));
            context.PSSetShader(ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(cbuffer.clone())]));
            context.PSSetShaderResources(0, Some(&[srv]));
            context.PSSetSamplers(0, Some(&[Some(sampler.clone())]));
            context.OMSetBlendState(None, None, 0xffff_ffff);
            context.OMSetRenderTargets(Some(&[rtv]), None);
            context.RSSetViewports(Some(&[viewport]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(Some(&[None]), None);
        }
        Ok(())
    }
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
    Bt2020PqLimited,
    Bt2020PqFull,
    Bt2020HlgLimited,
    Bt2020HlgFull,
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
            VideoColorSpace::Bt2020PqLimited => Self::Bt2020PqLimited,
            VideoColorSpace::Bt2020PqFull => Self::Bt2020PqFull,
            VideoColorSpace::Bt2020HlgLimited => Self::Bt2020HlgLimited,
            VideoColorSpace::Bt2020HlgFull => Self::Bt2020HlgFull,
        }
    }
}

const DEFAULT_HDR_PEAK_NITS: f32 = 1000.0;
const SDR_WHITE_NITS: f32 = 203.0;
const NV12_CBUFFER_ROWS: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoOverlayBlend {
    // composites video over the existing swapchain pixels using rounded clip coverage and opacity
    SourceOver,
    // composites video beneath a premultiplied canvas that already punched a transparent hole
    UnderCanvas,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoOverlayRect {
    // destination rectangle [left, top, right, bottom] in target surface pixels
    pub dst: [f32; 4],
    // hard clip rectangle [left, top, right, bottom] in target surface pixels
    pub clip: [f32; 4],
    // rounded corner radii [top_left, top_right, bottom_right, bottom_left] in target pixels
    pub radii: [f32; 4],
    pub opacity: f32,
    pub blend: VideoOverlayBlend,
    pub has_filter: bool,
    pub occluded: bool,
    pub screenshot_capture: bool,
}

impl VideoOverlayRect {
    pub fn new(dst: [f32; 4]) -> Self {
        Self {
            dst,
            clip: dst,
            radii: [0.0; 4],
            opacity: 1.0,
            blend: VideoOverlayBlend::SourceOver,
            has_filter: false,
            occluded: false,
            screenshot_capture: false,
        }
    }

    pub fn from_plane(
        bounds: [u32; 4],
        origin: (f32, f32),
        scale: (f32, f32),
        size: (u32, u32),
    ) -> Self {
        let dst = [
            origin.0,
            origin.1,
            origin.0 + size.0 as f32 * scale.0,
            origin.1 + size.1 as f32 * scale.1,
        ];
        Self {
            dst,
            clip: bounds.map(|edge| edge as f32),
            radii: [0.0; 4],
            opacity: 1.0,
            blend: VideoOverlayBlend::UnderCanvas,
            has_filter: false,
            occluded: false,
            screenshot_capture: false,
        }
    }

    pub fn with_clip(mut self, clip: [f32; 4]) -> Self {
        self.clip = clip;
        self
    }

    pub fn with_radii(mut self, radii: [f32; 4]) -> Self {
        self.radii = radii;
        self
    }

    pub fn with_opacity(mut self, opacity: f32) -> Self {
        self.opacity = opacity;
        self
    }

    pub fn with_blend(mut self, blend: VideoOverlayBlend) -> Self {
        self.blend = blend;
        self
    }

    pub fn fallback_reason(&self) -> Option<VideoOverlayFallback> {
        if self.screenshot_capture {
            return Some(VideoOverlayFallback::ScreenshotCapture);
        }
        if self.has_filter {
            return Some(VideoOverlayFallback::CssFilter);
        }
        if self.occluded {
            return Some(VideoOverlayFallback::Occluded);
        }
        None
    }

    pub fn eligible_for_gpu_overlay(&self) -> bool {
        self.fallback_reason().is_none()
            && self.opacity.is_finite()
            && (0.0..=1.0).contains(&self.opacity)
            && self.dst.iter().all(|v| v.is_finite())
            && self.clip.iter().all(|v| v.is_finite())
            && self.radii.iter().all(|r| r.is_finite() && *r >= 0.0)
            && self.dst[2] > self.dst[0]
            && self.dst[3] > self.dst[1]
            && self.clip[2] > self.clip[0]
            && self.clip[3] > self.clip[1]
    }

    fn clamped_pixel_bounds(&self, surface: (u32, u32)) -> Option<[u32; 4]> {
        if !self.dst.iter().all(|v| v.is_finite()) || !self.clip.iter().all(|v| v.is_finite()) {
            return None;
        }
        if self.dst[2] <= self.dst[0] || self.dst[3] <= self.dst[1] {
            return None;
        }
        let left = self.dst[0].max(self.clip[0]).floor().max(0.0) as u32;
        let top = self.dst[1].max(self.clip[1]).floor().max(0.0) as u32;
        let right = self.dst[2].min(self.clip[2]).ceil().max(0.0) as u32;
        let bottom = self.dst[3].min(self.clip[3]).ceil().max(0.0) as u32;
        let left = left.min(surface.0);
        let top = top.min(surface.1);
        let right = right.min(surface.0);
        let bottom = bottom.min(surface.1);
        (left < right && top < bottom).then_some([left, top, right, bottom])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoOverlayFallback {
    ForcedCpu,
    CssFilter,
    Occluded,
    ScreenshotCapture,
    UnopenableSurface,
    ShaderUnavailable,
    NonNv12Surface,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoOverlayResult {
    pub backend: Nv12ConvertBackend,
    pub zero_readback: bool,
    pub fallback: Option<VideoOverlayFallback>,
}

struct InlineOverlayPlan {
    opened_at: usize,
    coded: (u32, u32),
    crop: Nv12Rect,
    space: Nv12ColorSpace,
    overlay: VideoOverlayRect,
    bounds: [u32; 4],
}

fn normalize_radii(clip: [f32; 4], radii: [f32; 4]) -> [f32; 4] {
    let w = (clip[2] - clip[0]).max(0.0);
    let h = (clip[3] - clip[1]).max(0.0);
    let mut r = radii.map(|v| if v.is_finite() && v > 0.0 { v } else { 0.0 });
    let mut factor = 1.0f32;
    for (sum, span) in [
        (r[0] + r[1], w),
        (r[2] + r[3], w),
        (r[0] + r[3], h),
        (r[1] + r[2], h),
    ] {
        if sum > span && sum > 0.0 {
            factor = factor.min(span / sum);
        }
    }
    if factor < 1.0 {
        for v in &mut r {
            *v *= factor;
        }
    }
    r
}

fn rounded_rect_coverage_cpu(px: f32, py: f32, clip: [f32; 4], radii: [f32; 4]) -> f32 {
    let cx = 0.5 * (clip[0] + clip[2]);
    let cy = 0.5 * (clip[1] + clip[3]);
    let hx = 0.5 * (clip[2] - clip[0]);
    let hy = 0.5 * (clip[3] - clip[1]);
    let qx = px - cx;
    let qy = py - cy;
    let rad = if qx < 0.0 {
        if qy < 0.0 { radii[0] } else { radii[3] }
    } else if qy < 0.0 {
        radii[1]
    } else {
        radii[2]
    };
    let dx = qx.abs() - (hx - rad);
    let dy = qy.abs() - (hy - rad);
    let ox = dx.max(0.0);
    let oy = dy.max(0.0);
    let dist = (ox * ox + oy * oy).sqrt() + dx.max(dy).min(0.0) - rad;
    (0.5 - dist).clamp(0.0, 1.0)
}

fn blend_bgra_overlay_cpu(
    canvas_bgra: &mut [u8],
    surface: (u32, u32),
    video_bgra: &[u8],
    src_size: (u32, u32),
    overlay: VideoOverlayRect,
) -> Option<[u32; 4]> {
    let bounds = overlay.clamped_pixel_bounds(surface)?;
    if src_size.0 == 0 || src_size.1 == 0 {
        return None;
    }
    let opacity = overlay.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        return Some(bounds);
    }
    let norm_radii = normalize_radii(overlay.clip, overlay.radii);
    let dst_w = (overlay.dst[2] - overlay.dst[0]).max(1e-6);
    let dst_h = (overlay.dst[3] - overlay.dst[1]).max(1e-6);
    let sx_scale = src_size.0 as f32 / dst_w;
    let sy_scale = src_size.1 as f32 / dst_h;
    let max_x = (src_size.0 - 1) as f32;
    let max_y = (src_size.1 - 1) as f32;
    let surf_w = surface.0 as usize;
    let src_w = src_size.0 as usize;
    let [left, top, right, bottom] = bounds;

    for y in top..bottom {
        let py = y as f32 + 0.5;
        if py < overlay.clip[1] || py > overlay.clip[3] {
            continue;
        }
        let fy = ((py - overlay.dst[1]) * sy_scale - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_size.1 as usize - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * src_w * 4;
        let row1 = y1 * src_w * 4;
        for x in left..right {
            let px = x as f32 + 0.5;
            if px < overlay.clip[0] || px > overlay.clip[2] {
                continue;
            }
            let cov = rounded_rect_coverage_cpu(px, py, overlay.clip, norm_radii);
            let alpha = opacity * cov;
            if alpha <= 0.0 {
                continue;
            }
            let fx = ((px - overlay.dst[0]) * sx_scale - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w - 1);
            let wx = fx - x0 as f32;
            let p00 = &video_bgra[row0 + x0 * 4..row0 + x0 * 4 + 4];
            let p10 = &video_bgra[row0 + x1 * 4..row0 + x1 * 4 + 4];
            let p01 = &video_bgra[row1 + x0 * 4..row1 + x0 * 4 + 4];
            let p11 = &video_bgra[row1 + x1 * 4..row1 + x1 * 4 + 4];
            let mut sample = [0.0f32; 3];
            for c in 0..3 {
                let top_c = f32::from(p00[c]) * (1.0 - wx) + f32::from(p10[c]) * wx;
                let bot_c = f32::from(p01[c]) * (1.0 - wx) + f32::from(p11[c]) * wx;
                sample[c] = (top_c * (1.0 - wy) + bot_c * wy) / 255.0;
            }
            let at = (y as usize * surf_w + x as usize) * 4;
            let dst = [
                f32::from(canvas_bgra[at]) / 255.0,
                f32::from(canvas_bgra[at + 1]) / 255.0,
                f32::from(canvas_bgra[at + 2]) / 255.0,
                f32::from(canvas_bgra[at + 3]) / 255.0,
            ];
            let src = [sample[0] * alpha, sample[1] * alpha, sample[2] * alpha];
            let out = match overlay.blend {
                VideoOverlayBlend::SourceOver => {
                    let inv = 1.0 - alpha;
                    [
                        src[0] + dst[0] * inv,
                        src[1] + dst[1] * inv,
                        src[2] + dst[2] * inv,
                        alpha + dst[3] * inv,
                    ]
                }
                VideoOverlayBlend::UnderCanvas => {
                    let inv = 1.0 - dst[3];
                    [
                        src[0] * inv + dst[0],
                        src[1] * inv + dst[1],
                        src[2] * inv + dst[2],
                        alpha * inv + dst[3],
                    ]
                }
            };
            for c in 0..4 {
                canvas_bgra[at + c] = (out[c].clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
    }
    Some(bounds)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HdrTransfer {
    Sdr,
    Pq,
    Hlg,
}

// smpte st 2094-50 reference white hermite log2 gain curve matching chromium's sdr tone map
fn sdr_tone_curve(peak_nits: f32) -> [[f32; 4]; 9] {
    let mut curve = [[0.0; 4]; 9];
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits
    } else {
        DEFAULT_HDR_PEAK_NITS
    };
    let headroom = (peak / SDR_WHITE_NITS).log2().min(6.0);
    if headroom.is_nan() || headroom <= 0.0 {
        return curve;
    }
    let white = 1.0 - 0.5 * (headroom / (1000.0f32 / SDR_WHITE_NITS).log2()).min(1.0);
    let kappa = 0.65;
    let (knee, top) = ((1.0, white), (headroom.exp2(), 1.0f32));
    let middle = (
        (1.0 - kappa) * knee.0 + kappa * knee.0 * top.1 / knee.1,
        (1.0 - kappa) * knee.1 + kappa * top.1,
    );
    let a = (
        knee.0 - 2.0 * middle.0 + top.0,
        knee.1 - 2.0 * middle.1 + top.1,
    );
    let b = (2.0 * (middle.0 - knee.0), 2.0 * (middle.1 - knee.1));
    for (index, point) in curve[..8].iter_mut().enumerate() {
        let t = index as f32 / 7.0;
        let x = knee.0 + t * (b.0 + t * a.0);
        let y = knee.1 + t * (b.1 + t * a.1);
        let slope = (2.0 * a.1 * t + b.1) / (2.0 * a.0 * t + b.0);
        *point = [
            x,
            (y / x).log2(),
            (x * slope - y) / (std::f32::consts::LN_2 * x * y),
            0.0,
        ];
    }
    curve[8][0] = 8.0;
    curve
}

fn eval_tone_gain(curve: &[[f32; 4]; 9], x: f32) -> f32 {
    let count = curve[8][0] as usize;
    if count == 0 || x <= 0.0 {
        return 0.0;
    }
    let last = (count - 1).min(7);
    if x <= curve[0][0] {
        return curve[0][1];
    }
    if x >= curve[last][0] {
        return curve[last][1] + (curve[last][0] / x).log2();
    }
    let mut i = 0;
    for (j, point) in curve.iter().enumerate().take(last).skip(1) {
        if x >= point[0] {
            i = j;
        }
    }
    let a = curve[i];
    let b = curve[i + 1];
    let h = b[0] - a[0];
    let ma = a[2] * h;
    let mb = b[2] * h;
    let t = (x - a[0]) / h;
    let c3 = 2.0 * a[1] + ma - 2.0 * b[1] + mb;
    let c2 = -3.0 * a[1] + 3.0 * b[1] - 2.0 * ma - mb;
    ((c3 * t + c2) * t + ma) * t + a[1]
}

fn pq_eotf(v: f32) -> f32 {
    const M1: f32 = 2610.0 / 16_384.0;
    const M2: f32 = 2523.0 / 32.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 128.0;
    const C3: f32 = 2392.0 / 128.0;
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0 {
        return 0.0;
    }
    let e = v.powf(1.0 / M2);
    let num = (e - C1).max(0.0);
    let den = (C2 - C3 * e).max(1e-6);
    if num <= 0.0 {
        return 0.0;
    }
    (num / den).powf(1.0 / M1) * (10_000.0 / SDR_WHITE_NITS)
}

fn hlg_inv_oetf(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.5 {
        (v * v) / 3.0
    } else {
        (((v - 0.559_910_7) / 0.178_832_77).exp() + 0.284_668_92) / 12.0
    }
}

fn hlg_eotf_rgb(rgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
    let s = [
        hlg_inv_oetf(rgb[0]),
        hlg_inv_oetf(rgb[1]),
        hlg_inv_oetf(rgb[2]),
    ];
    let ys = (0.2627 * s[0] + 0.6780 * s[1] + 0.0593 * s[2]).max(0.0);
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits
    } else {
        DEFAULT_HDR_PEAK_NITS
    };
    let gamma = (1.2 + 0.42 * (peak / 1000.0).log10()).clamp(1.0, 1.5);
    let ootf = if ys > 0.0 { ys.powf(gamma - 1.0) } else { 0.0 };
    let scale = (peak / SDR_WHITE_NITS) * ootf;
    [s[0] * scale, s[1] * scale, s[2] * scale]
}

fn linear_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

fn tone_map_hdr_rgb_to_srgb_bgra(
    rgb: [f32; 3],
    transfer: HdrTransfer,
    curve: &[[f32; 4]; 9],
    peak_nits: f32,
    gamut_2020: bool,
) -> [u8; 4] {
    let mut c = match transfer {
        HdrTransfer::Sdr => rgb,
        HdrTransfer::Pq => [pq_eotf(rgb[0]), pq_eotf(rgb[1]), pq_eotf(rgb[2])],
        HdrTransfer::Hlg => hlg_eotf_rgb(rgb, peak_nits),
    };
    if transfer != HdrTransfer::Sdr {
        let max_rgb = c[0].max(c[1]).max(c[2]);
        if curve[8][0] > 0.5 && max_rgb > 0.0 {
            let scale = eval_tone_gain(curve, max_rgb).exp2();
            c[0] *= scale;
            c[1] *= scale;
            c[2] *= scale;
        }
        if gamut_2020 {
            c = [
                1.660_491 * c[0] - 0.587_641 * c[1] - 0.072_85 * c[2],
                -0.124_55 * c[0] + 1.132_9 * c[1] - 0.008_349 * c[2],
                -0.018_151 * c[0] - 0.100_579 * c[1] + 1.118_73 * c[2],
            ];
        }
        c = [
            linear_to_srgb(c[0]),
            linear_to_srgb(c[1]),
            linear_to_srgb(c[2]),
        ];
    }
    [
        (c[2].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[1].clamp(0.0, 1.0) * 255.0).round() as u8,
        (c[0].clamp(0.0, 1.0) * 255.0).round() as u8,
        255,
    ]
}

impl Nv12ColorSpace {
    fn transfer(self) -> HdrTransfer {
        match self {
            Self::Bt2020PqLimited | Self::Bt2020PqFull => HdrTransfer::Pq,
            Self::Bt2020HlgLimited | Self::Bt2020HlgFull => HdrTransfer::Hlg,
            _ => HdrTransfer::Sdr,
        }
    }

    fn is_bt2020_gamut(self) -> bool {
        matches!(
            self,
            Self::Bt2020PqLimited
                | Self::Bt2020PqFull
                | Self::Bt2020HlgLimited
                | Self::Bt2020HlgFull
        )
    }

    // 3x4 ycbcr-to-rgb matrix rows plus frame, scale, luma/chroma clamp, hdr params, and tone curve
    fn shader_constants(
        self,
        crop: Nv12Rect,
        coded: (u32, u32),
        target: (u32, u32),
        ten_bit_p010: bool,
        peak_nits: f32,
    ) -> [[f32; 4]; NV12_CBUFFER_ROWS] {
        let (kr, kb, studio) = match self {
            Self::Bt601Limited => (0.299, 0.114, true),
            Self::Bt601Full => (0.299, 0.114, false),
            Self::Bt709Limited => (0.2126, 0.0722, true),
            Self::Bt709Full => (0.2126, 0.0722, false),
            Self::Bt2020Limited | Self::Bt2020PqLimited | Self::Bt2020HlgLimited => {
                (0.2627, 0.0593, true)
            }
            Self::Bt2020Full | Self::Bt2020PqFull | Self::Bt2020HlgFull => (0.2627, 0.0593, false),
        };
        let kg = 1.0 - kr - kb;
        // p010 places 10-bit values in the top bits of u16, normalized by 65535 when bound as r16_unorm
        let (luma, chroma, black, neutral) = match (ten_bit_p010, studio) {
            (false, true) => (255.0 / 219.0, 255.0 / 224.0, 16.0 / 255.0, 128.0 / 255.0),
            (false, false) => (1.0, 1.0, 0.0, 128.0 / 255.0),
            (true, true) => (
                65_535.0 / (876.0 * 64.0),
                65_535.0 / (896.0 * 64.0),
                (64.0 * 64.0) / 65_535.0,
                (512.0 * 64.0) / 65_535.0,
            ),
            (true, false) => (
                65_535.0 / (1023.0 * 64.0),
                65_535.0 / (1023.0 * 64.0),
                0.0,
                (512.0 * 64.0) / 65_535.0,
            ),
        };
        let row = |u: f32, v: f32| {
            [
                luma,
                u * chroma,
                v * chroma,
                -black * luma - neutral * chroma * (u + v),
            ]
        };
        let scaled = target != (crop.width, crop.height);
        let scale_x = crop.width as f32 / target.0.max(1) as f32;
        let scale_y = crop.height as f32 / target.1.max(1) as f32;
        let min_x = crop.left as f32 + 0.5;
        let min_y = crop.top as f32 + 0.5;
        let max_x = (crop.left as f32 + crop.width as f32 - 0.5).max(min_x);
        let max_y = (crop.top as f32 + crop.height as f32 - 0.5).max(min_y);
        let uv_min_x = ((crop.left / 2) * 2 + 1) as f32;
        let uv_min_y = ((crop.top / 2) * 2 + 1) as f32;
        let uv_max_x = (((crop.left + crop.width - 1) / 2) * 2 + 1) as f32;
        let uv_max_y = (((crop.top + crop.height - 1) / 2) * 2 + 1) as f32;
        let transfer = self.transfer();
        let effective_peak = if peak_nits.is_finite() && peak_nits > 0.0 {
            peak_nits
        } else {
            DEFAULT_HDR_PEAK_NITS
        };
        let curve = if transfer == HdrTransfer::Sdr {
            [[0.0; 4]; 9]
        } else {
            sdr_tone_curve(effective_peak)
        };
        let transfer_id = match transfer {
            HdrTransfer::Sdr => 0.0,
            HdrTransfer::Pq => 1.0,
            HdrTransfer::Hlg => 2.0,
        };
        let mut out = [[0.0; 4]; NV12_CBUFFER_ROWS];
        out[0] = row(0.0, 2.0 * (1.0 - kr));
        out[1] = row(-2.0 * (1.0 - kb) * kb / kg, -2.0 * (1.0 - kr) * kr / kg);
        out[2] = row(2.0 * (1.0 - kb), 0.0);
        out[3] = [
            crop.left as f32,
            crop.top as f32,
            coded.0 as f32,
            coded.1 as f32,
        ];
        out[4] = [scale_x, scale_y, if scaled { 1.0 } else { 0.0 }, 0.0];
        out[5] = [min_x, min_y, max_x, max_y];
        out[6] = [
            uv_min_x,
            uv_min_y,
            uv_max_x.max(uv_min_x),
            uv_max_y.max(uv_min_y),
        ];
        out[7] = [
            transfer_id,
            effective_peak,
            curve[8][0],
            if self.is_bt2020_gamut() { 1.0 } else { 0.0 },
        ];
        out[8..16].copy_from_slice(&curve[..8]);
        out
    }

    fn shader_constants_overlay(
        self,
        crop: Nv12Rect,
        coded: (u32, u32),
        overlay: VideoOverlayRect,
        ten_bit_p010: bool,
        peak_nits: f32,
    ) -> [[f32; 4]; NV12_CBUFFER_ROWS] {
        let mut out = self.shader_constants(
            crop,
            coded,
            (crop.width, crop.height),
            ten_bit_p010,
            peak_nits,
        );
        let dst_w = (overlay.dst[2] - overlay.dst[0]).max(1e-6);
        let dst_h = (overlay.dst[3] - overlay.dst[1]).max(1e-6);
        let scale_x = crop.width as f32 / dst_w;
        let scale_y = crop.height as f32 / dst_h;
        let scaled = (dst_w - crop.width as f32).abs() > 1e-3
            || (dst_h - crop.height as f32).abs() > 1e-3
            || overlay.dst[0].fract().abs() > 1e-3
            || overlay.dst[1].fract().abs() > 1e-3;
        out[4] = [scale_x, scale_y, if scaled { 1.0 } else { 0.0 }, 0.0];
        out[16] = overlay.dst;
        out[17] = overlay.clip;
        out[18] = normalize_radii(overlay.clip, overlay.radii);
        out[19] = [overlay.opacity.clamp(0.0, 1.0), 1.0, 0.0, 0.0];
        out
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
    GpuP010,
    GpuSplitPlanes,
    CpuFallback,
}

const NV12_TO_BGRA_HLSL: &str = r"
cbuffer Matrix : register(b0) {
    float4 red;
    float4 green;
    float4 blue;
    float4 frame;
    float4 scale;
    float4 clamp_box;
    float4 uv_clamp;
    float4 hdr_params;
    float4 curve[8];
    float4 dst_rect;
    float4 clip_rect;
    float4 radii;
    float4 overlay_opt;
};
Texture2D<float> luma : register(t0);
Texture2D<float2> chroma : register(t1);
SamplerState between : register(s0);

float4 vertices(uint id : SV_VertexID) : SV_Position {
    float2 at = float2((id << 1) & 2, id & 2);
    return float4(at * float2(2, -2) + float2(-1, 1), 0, 1);
}

float rounded_rect_coverage(float2 p, float4 box, float4 r) {
    float2 center = 0.5 * (box.xy + box.zw);
    float2 half_size = 0.5 * (box.zw - box.xy);
    float2 q = p - center;
    float rad = (q.x < 0.0)
        ? ((q.y < 0.0) ? r.x : r.w)
        : ((q.y < 0.0) ? r.y : r.z);
    float2 d = abs(q) - (half_size - rad);
    float dist = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - rad;
    return saturate(0.5 - dist);
}

float hdr_gain(float x) {
    int count = (int)hdr_params.z;
    if (count <= 0 || x <= 0.0) return 0.0;
    int last = count - 1;
    if (x <= curve[0].x) return curve[0].y;
    if (x >= curve[last].x) return curve[last].y + log2(curve[last].x / x);
    int i = 0;
    [unroll] for (int j = 1; j < 7; j++) if (j < last && x >= curve[j].x) i = j;
    float4 a = curve[i];
    float4 b = curve[i + 1];
    float h = b.x - a.x;
    float ma = a.z * h;
    float mb = b.z * h;
    float t = (x - a.x) / h;
    float c3 = 2.0 * a.y + ma - 2.0 * b.y + mb;
    float c2 = -3.0 * a.y + 3.0 * b.y - 2.0 * ma - mb;
    return ((c3 * t + c2) * t + ma) * t + a.y;
}

float safe_pow(float base, float exp_val) {
    return base > 0.0 ? pow(max(base, 1e-12), exp_val) : 0.0;
}

float pq_eotf_ch(float v) {
    float e = safe_pow(saturate(v), 1.0 / 78.84375);
    float num = max(e - 0.8359375, 0.0);
    float den = max(18.8515625 - 18.6875 * e, 1e-6);
    return safe_pow(num / den, 1.0 / 0.1593017578125) * (10000.0 / 203.0);
}

float hlg_inv_oetf_ch(float v) {
    v = saturate(v);
    if (v <= 0.5) return (v * v) / 3.0;
    return (exp((v - 0.55991073) / 0.17883277) + 0.28466892) / 12.0;
}

float4 pixels(float4 at : SV_Position) : SV_Target {
    float2 local = at.xy;
    if (overlay_opt.y > 0.5) {
        if (at.x < clip_rect.x || at.x > clip_rect.z || at.y < clip_rect.y || at.y > clip_rect.w) {
            discard;
        }
        local = at.xy - dst_rect.xy;
    }
    float2 spot = local * scale.xy + frame.xy;
    float y_sample;
    if (scale.z > 0.5) {
        float2 clamped = clamp(spot, clamp_box.xy, clamp_box.zw);
        y_sample = luma.SampleLevel(between, clamped / frame.zw, 0);
    } else {
        y_sample = luma.Load(int3(spot, 0));
    }
    float2 uv_spot = clamp(spot, uv_clamp.xy, uv_clamp.zw);
    float3 yuv = float3(
        y_sample,
        chroma.SampleLevel(between, uv_spot / frame.zw, 0)
    );
    float3 rgb = saturate(float3(
        dot(red.xyz, yuv) + red.w,
        dot(green.xyz, yuv) + green.w,
        dot(blue.xyz, yuv) + blue.w
    ));
    if (hdr_params.x > 0.5) {
        float3 c;
        if (hdr_params.x < 1.5) {
            c = float3(pq_eotf_ch(rgb.r), pq_eotf_ch(rgb.g), pq_eotf_ch(rgb.b));
        } else {
            float3 s = float3(
                hlg_inv_oetf_ch(rgb.r),
                hlg_inv_oetf_ch(rgb.g),
                hlg_inv_oetf_ch(rgb.b)
            );
            float ys = max(0.2627 * s.r + 0.6780 * s.g + 0.0593 * s.b, 0.0);
            float gamma = clamp(1.2 + 0.42 * log10(max(hdr_params.y, 1.0) / 1000.0), 1.0, 1.5);
            float ootf = safe_pow(ys, gamma - 1.0);
            c = s * ((hdr_params.y / 203.0) * ootf);
        }
        float peak = max(max(c.r, c.g), c.b);
        if (hdr_params.z > 0.5 && peak > 0.0) {
            c *= exp2(hdr_gain(peak));
        }
        if (hdr_params.w > 0.5) {
            c = mul(float3x3(
                1.660491, -0.587641, -0.072850,
                -0.124550, 1.132900, -0.008349,
                -0.018151, -0.100579, 1.118730), c);
        }
        c = saturate(c);
        rgb = float3(
            c.r <= 0.0031308 ? 12.92 * c.r : 1.055 * pow(c.r, 1.0 / 2.4) - 0.055,
            c.g <= 0.0031308 ? 12.92 * c.g : 1.055 * pow(c.g, 1.0 / 2.4) - 0.055,
            c.b <= 0.0031308 ? 12.92 * c.b : 1.055 * pow(c.b, 1.0 / 2.4) - 0.055
        );
    }
    if (overlay_opt.y > 0.5) {
        float alpha = saturate(overlay_opt.x) * rounded_rect_coverage(at.xy, clip_rect, radii);
        if (alpha <= 0.0) discard;
        return float4(rgb * alpha, alpha);
    }
    return float4(rgb, 1);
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

fn validate_p010_planes(
    y_plane: &[u16],
    y_stride: usize,
    uv_plane: &[u16],
    uv_stride: usize,
    coded: (u32, u32),
    crop: Nv12Rect,
) -> Result<(), String> {
    let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
    if cw == 0 || ch == 0 || coded.0 & 1 != 0 || coded.1 & 1 != 0 {
        return Err("p010 coded dimensions must be positive even integers".to_string());
    }
    if y_stride < coded.0 as usize || uv_stride < cw * 2 {
        return Err("p010 stride is narrower than the coded plane".to_string());
    }
    if crop.width == 0 || crop.height == 0 {
        return Err("p010 crop rectangle is empty".to_string());
    }
    if crop.left.saturating_add(crop.width) > coded.0
        || crop.top.saturating_add(crop.height) > coded.1
    {
        return Err("p010 crop rectangle exceeds coded dimensions".to_string());
    }
    let y_needed = (coded.1 as usize - 1)
        .checked_mul(y_stride)
        .and_then(|v| v.checked_add(coded.0 as usize))
        .ok_or_else(|| "p010 luma size overflowed".to_string())?;
    let uv_needed = (ch - 1)
        .checked_mul(uv_stride)
        .and_then(|v| v.checked_add(cw * 2))
        .ok_or_else(|| "p010 chroma size overflowed".to_string())?;
    if y_plane.len() < y_needed || uv_plane.len() < uv_needed {
        return Err("p010 plane buffer is truncated".to_string());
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
    let rows = space.shader_constants(
        crop,
        coded,
        (crop.width, crop.height),
        false,
        DEFAULT_HDR_PEAK_NITS,
    );
    let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
    let (left, top) = (crop.left as usize, crop.top as usize);
    let (width, height) = (crop.width as usize, crop.height as usize);
    let (cx_min, cx_max) = (left / 2, ((left + width - 1) / 2).min(cw - 1));
    let (cy_min, cy_max) = (top / 2, ((top + height - 1) / 2).min(ch - 1));
    let mut bgra = vec![0u8; width * height * 4];
    let mut uv_row = vec![0u16; cw * 2];

    let transfer = space.transfer();
    if transfer != HdrTransfer::Sdr {
        let curve = sdr_tone_curve(DEFAULT_HDR_PEAK_NITS);
        let gamut_2020 = space.is_bt2020_gamut();
        let inv_y = 1.0 / 255.0;
        let inv_uv = 1.0 / (255.0 * 16.0);
        for row in 0..height {
            let sy = top + row;
            let cy0 = sy / 2;
            let cy1 = if sy & 1 == 0 {
                cy0.saturating_sub(1).max(cy_min)
            } else {
                (cy0 + 1).min(cy_max)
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
                    cx0.saturating_sub(1).max(cx_min)
                } else {
                    (cx0 + 1).min(cx_max)
                };
                let y = f32::from(y_byte) * inv_y;
                let u = (f32::from(uv_row[cx0 * 2]) * 3.0 + f32::from(uv_row[cx1 * 2])) * inv_uv;
                let v = (f32::from(uv_row[cx0 * 2 + 1]) * 3.0 + f32::from(uv_row[cx1 * 2 + 1]))
                    * inv_uv;
                let rgb = [
                    (rows[0][0] * y + rows[0][1] * u + rows[0][2] * v + rows[0][3]).clamp(0.0, 1.0),
                    (rows[1][0] * y + rows[1][1] * u + rows[1][2] * v + rows[1][3]).clamp(0.0, 1.0),
                    (rows[2][0] * y + rows[2][1] * u + rows[2][2] * v + rows[2][3]).clamp(0.0, 1.0),
                ];
                *pixel = tone_map_hdr_rgb_to_srgb_bgra(
                    rgb,
                    transfer,
                    &curve,
                    DEFAULT_HDR_PEAK_NITS,
                    gamut_2020,
                );
            }
        }
        return Ok(bgra);
    }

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

    for row in 0..height {
        let sy = top + row;
        let cy0 = sy / 2;
        let cy1 = if sy & 1 == 0 {
            cy0.saturating_sub(1).max(cy_min)
        } else {
            (cy0 + 1).min(cy_max)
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
                cx0.saturating_sub(1).max(cx_min)
            } else {
                (cx0 + 1).min(cx_max)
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

// centered-chroma bilinear cpu 10-bit p010->bgra converter matching the d3d11 hlsl shader
#[allow(clippy::too_many_arguments)]
pub fn convert_p010_to_bgra_cpu(
    y_plane: &[u16],
    y_stride: usize,
    uv_plane: &[u16],
    uv_stride: usize,
    coded: (u32, u32),
    crop: Nv12Rect,
    space: Nv12ColorSpace,
    peak_nits: f32,
) -> Result<Vec<u8>, String> {
    validate_p010_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
    let effective_peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits
    } else {
        DEFAULT_HDR_PEAK_NITS
    };
    let rows = space.shader_constants(crop, coded, (crop.width, crop.height), true, effective_peak);
    let transfer = space.transfer();
    let curve = if transfer == HdrTransfer::Sdr {
        [[0.0; 4]; 9]
    } else {
        sdr_tone_curve(effective_peak)
    };
    let gamut_2020 = space.is_bt2020_gamut();
    let (cw, ch) = ((coded.0 / 2) as usize, (coded.1 / 2) as usize);
    let (left, top) = (crop.left as usize, crop.top as usize);
    let (width, height) = (crop.width as usize, crop.height as usize);
    let (cx_min, cx_max) = (left / 2, ((left + width - 1) / 2).min(cw - 1));
    let (cy_min, cy_max) = (top / 2, ((top + height - 1) / 2).min(ch - 1));
    let mut bgra = vec![0u8; width * height * 4];
    let mut uv_row = vec![0u32; cw * 2];
    let inv_y = 1.0 / 65_535.0;
    let inv_uv = 1.0 / (65_535.0 * 16.0);
    for row in 0..height {
        let sy = top + row;
        let cy0 = sy / 2;
        let cy1 = if sy & 1 == 0 {
            cy0.saturating_sub(1).max(cy_min)
        } else {
            (cy0 + 1).min(cy_max)
        };
        let uv0 = &uv_plane[cy0 * uv_stride..cy0 * uv_stride + cw * 2];
        let uv1 = &uv_plane[cy1 * uv_stride..cy1 * uv_stride + cw * 2];
        for i in 0..cw * 2 {
            uv_row[i] = u32::from(uv0[i]) * 3 + u32::from(uv1[i]);
        }
        let y_line = &y_plane[sy * y_stride + left..sy * y_stride + left + width];
        let out = &mut bgra[row * width * 4..(row + 1) * width * 4];
        for (col, (&y_word, pixel)) in y_line
            .iter()
            .zip(out.as_chunks_mut::<4>().0.iter_mut())
            .enumerate()
        {
            let sx = left + col;
            let cx0 = sx / 2;
            let cx1 = if sx & 1 == 0 {
                cx0.saturating_sub(1).max(cx_min)
            } else {
                (cx0 + 1).min(cx_max)
            };
            let y = f32::from(y_word) * inv_y;
            let u = (uv_row[cx0 * 2] * 3 + uv_row[cx1 * 2]) as f32 * inv_uv;
            let v = (uv_row[cx0 * 2 + 1] * 3 + uv_row[cx1 * 2 + 1]) as f32 * inv_uv;
            let rgb = [
                (rows[0][0] * y + rows[0][1] * u + rows[0][2] * v + rows[0][3]).clamp(0.0, 1.0),
                (rows[1][0] * y + rows[1][1] * u + rows[1][2] * v + rows[1][3]).clamp(0.0, 1.0),
                (rows[2][0] * y + rows[2][1] * u + rows[2][2] * v + rows[2][3]).clamp(0.0, 1.0),
            ];
            *pixel =
                tone_map_hdr_rgb_to_srgb_bgra(rgb, transfer, &curve, effective_peak, gamut_2020);
        }
    }
    Ok(bgra)
}

fn scale_bgra_bilinear_into(
    src: &[u8],
    (src_w, src_h): (u32, u32),
    (dst_w, dst_h): (u32, u32),
    out: &mut Vec<u8>,
) {
    let dst_len = dst_w as usize * dst_h as usize * 4;
    out.resize(dst_len, 0);
    if (src_w, src_h) == (dst_w, dst_h) {
        out.copy_from_slice(&src[..dst_len]);
        return;
    }
    let sx_scale = src_w as f32 / dst_w as f32;
    let sy_scale = src_h as f32 / dst_h as f32;
    let max_x = (src_w - 1) as f32;
    let max_y = (src_h - 1) as f32;
    for y in 0..dst_h as usize {
        let fy = ((y as f32 + 0.5) * sy_scale - 0.5).clamp(0.0, max_y);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(src_h as usize - 1);
        let wy = fy - y0 as f32;
        let row0 = y0 * src_w as usize * 4;
        let row1 = y1 * src_w as usize * 4;
        let dst_row = &mut out[y * dst_w as usize * 4..(y + 1) * dst_w as usize * 4];
        for (x, px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let fx = ((x as f32 + 0.5) * sx_scale - 0.5).clamp(0.0, max_x);
            let x0 = fx.floor() as usize;
            let x1 = (x0 + 1).min(src_w as usize - 1);
            let wx = fx - x0 as f32;
            let p00 = &src[row0 + x0 * 4..row0 + x0 * 4 + 4];
            let p10 = &src[row0 + x1 * 4..row0 + x1 * 4 + 4];
            let p01 = &src[row1 + x0 * 4..row1 + x0 * 4 + 4];
            let p11 = &src[row1 + x1 * 4..row1 + x1 * 4 + 4];
            for c in 0..3 {
                let top = f32::from(p00[c]) * (1.0 - wx) + f32::from(p10[c]) * wx;
                let bot = f32::from(p01[c]) * (1.0 - wx) + f32::from(p11[c]) * wx;
                px[c] = (top * (1.0 - wy) + bot * wy).round().clamp(0.0, 255.0) as u8;
            }
            px[3] = 255;
        }
    }
}

struct Nv12GpuPipeline {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    cbuffer: ID3D11Buffer,
    blend_source_over: ID3D11BlendState,
    blend_under_canvas: ID3D11BlendState,
}

impl Nv12GpuPipeline {
    fn create(device: &ID3D11Device) -> Result<Self, String> {
        let vs_bytes = compile_hlsl(NV12_TO_BGRA_HLSL, s!("vertices"), s!("vs_4_0"))?;
        let ps_bytes = compile_hlsl(NV12_TO_BGRA_HLSL, s!("pixels"), s!("ps_4_0"))?;
        let mut vs = None;
        let mut ps = None;
        let mut sampler = None;
        let mut cbuffer = None;
        let mut blend_source_over = None;
        let mut blend_under_canvas = None;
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
            ByteWidth: (size_of::<[[f32; 4]; NV12_CBUFFER_ROWS]>()) as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let make_blend = |src, dst| {
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: src,
                DestBlend: dst,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: src,
                DestBlendAlpha: dst,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            desc
        };
        let over_desc = make_blend(D3D11_BLEND_ONE, D3D11_BLEND_INV_SRC_ALPHA);
        let under_desc = make_blend(D3D11_BLEND_INV_DEST_ALPHA, D3D11_BLEND_ONE);
        // safety: bytecode slices and descriptor structs outlive each direct3d create call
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
            device
                .CreateBlendState(&over_desc, Some(&mut blend_source_over))
                .map_err(failed("nv12 source-over blend state creation failed"))?;
            device
                .CreateBlendState(&under_desc, Some(&mut blend_under_canvas))
                .map_err(failed("nv12 under-canvas blend state creation failed"))?;
        }
        Ok(Self {
            vs: vs.ok_or_else(|| "Direct3D returned no vertex shader".to_string())?,
            ps: ps.ok_or_else(|| "Direct3D returned no pixel shader".to_string())?,
            sampler: sampler.ok_or_else(|| "Direct3D returned no sampler".to_string())?,
            cbuffer: cbuffer.ok_or_else(|| "Direct3D returned no constant buffer".to_string())?,
            blend_source_over: blend_source_over
                .ok_or_else(|| "Direct3D returned no source-over blend state".to_string())?,
            blend_under_canvas: blend_under_canvas
                .ok_or_else(|| "Direct3D returned no under-canvas blend state".to_string())?,
        })
    }

    fn draw_rtv(
        &self,
        context: &ID3D11DeviceContext,
        (y_srv, uv_srv): (&ID3D11ShaderResourceView, &ID3D11ShaderResourceView),
        rows: &[[f32; 4]; NV12_CBUFFER_ROWS],
        rtv: &ID3D11RenderTargetView,
        (width, height): (u32, u32),
    ) {
        self.draw_rtv_rect(
            context,
            (y_srv, uv_srv),
            rows,
            rtv,
            [0, 0, width, height],
            None,
        );
    }

    fn draw_rtv_rect(
        &self,
        context: &ID3D11DeviceContext,
        (y_srv, uv_srv): (&ID3D11ShaderResourceView, &ID3D11ShaderResourceView),
        rows: &[[f32; 4]; NV12_CBUFFER_ROWS],
        rtv: &ID3D11RenderTargetView,
        viewport_rect: [u32; 4],
        blend: Option<VideoOverlayBlend>,
    ) {
        let [left, top, right, bottom] = viewport_rect;
        if left >= right || top >= bottom {
            return;
        }
        let blend_state = match blend {
            Some(VideoOverlayBlend::SourceOver) => Some(&self.blend_source_over),
            Some(VideoOverlayBlend::UnderCanvas) => Some(&self.blend_under_canvas),
            None => None,
        };
        // safety: rtv is a valid render target view and shader resources stay bound only during draw
        unsafe {
            context.UpdateSubresource(&self.cbuffer, 0, None, rows.as_ptr().cast(), 0, 0);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.IASetInputLayout(None);
            context.VSSetShader(&self.vs, None);
            context.PSSetShader(&self.ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.cbuffer.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(y_srv.clone()), Some(uv_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.OMSetBlendState(blend_state, None, 0xffff_ffff);
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: left as f32,
                TopLeftY: top as f32,
                Width: (right - left) as f32,
                Height: (bottom - top) as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            context.Draw(3, 0);
            context.OMSetBlendState(None, None, 0xffff_ffff);
            context.PSSetShaderResources(0, Some(&[None, None]));
            context.OMSetRenderTargets(None, None);
        }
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
    SingleP010 {
        coded: (u32, u32),
        texture: ID3D11Texture2D,
        y_srv: ID3D11ShaderResourceView,
        uv_srv: ID3D11ShaderResourceView,
        packed: Vec<u16>,
    },
    SplitP010 {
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
    rtv_cache: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
    cpu_scaled: Vec<u8>,
    rtv_cache_hits: u64,
    srv_cache_hits: u64,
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

    fn resolve_rtv(
        &mut self,
        device: &ID3D11Device,
        target: &ID3D11Texture2D,
        cache: bool,
    ) -> Result<ID3D11RenderTargetView, String> {
        if cache
            && let Some((cached_tex, cached_rtv)) = &self.rtv_cache
            && cached_tex.as_raw() == target.as_raw()
        {
            self.rtv_cache_hits = self.rtv_cache_hits.saturating_add(1);
            return Ok(cached_rtv.clone());
        }
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        // safety: target is a valid b8g8r8a8 render-target texture living across view creation
        unsafe {
            device
                .CreateRenderTargetView(target, None, Some(&mut rtv))
                .map_err(failed("nv12 render target view creation failed"))?;
        }
        let rtv = rtv.ok_or_else(|| "Direct3D returned no render target view".to_string())?;
        if cache {
            self.rtv_cache = Some((target.clone(), rtv.clone()));
        }
        Ok(rtv)
    }

    fn ensure_upload_cache(
        &mut self,
        device: &ID3D11Device,
        coded: (u32, u32),
    ) -> Result<&mut Nv12UploadCache, String> {
        let matches = match &self.upload {
            Some(Nv12UploadCache::SingleNv12 { coded: c, .. })
            | Some(Nv12UploadCache::SplitPlanes { coded: c, .. }) => *c == coded,
            _ => false,
        };
        if !matches {
            // prefer native single nv12 texture when driver supports r8/r8g8 srvs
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

    fn ensure_p010_upload_cache(
        &mut self,
        device: &ID3D11Device,
        coded: (u32, u32),
    ) -> Result<&mut Nv12UploadCache, String> {
        let matches = match &self.upload {
            Some(Nv12UploadCache::SingleP010 { coded: c, .. })
            | Some(Nv12UploadCache::SplitP010 { coded: c, .. }) => *c == coded,
            _ => false,
        };
        if !matches {
            // prefer native single p010 texture when driver supports r16/r16g16 srvs
            let single = create_srv_texture(device, coded, DXGI_FORMAT_P010).and_then(|texture| {
                let y_srv = create_plane_srv(device, &texture, DXGI_FORMAT_R16_UNORM)?;
                let uv_srv = create_plane_srv(device, &texture, DXGI_FORMAT_R16G16_UNORM)?;
                Ok(Nv12UploadCache::SingleP010 {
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
                    let y_tex = create_srv_texture(device, coded, DXGI_FORMAT_R16_UNORM)?;
                    let uv_tex = create_srv_texture(
                        device,
                        (coded.0 / 2, coded.1 / 2),
                        DXGI_FORMAT_R16G16_UNORM,
                    )?;
                    let y_srv = create_plane_srv(device, &y_tex, DXGI_FORMAT_R16_UNORM)?;
                    let uv_srv = create_plane_srv(device, &uv_tex, DXGI_FORMAT_R16G16_UNORM)?;
                    Nv12UploadCache::SplitP010 {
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
        Ok(self.upload.as_mut().expect("p010 upload cache initialized"))
    }

    // zero-copy conversion and optional direct scaling of a gpu nv12/p010 texture into a bgra target
    #[allow(clippy::too_many_arguments)]
    fn convert_gpu_texture_scaled(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_nv12: &ID3D11Texture2D,
        cached_srvs: Option<&(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        (coded, crop, space): ((u32, u32), Nv12Rect, Nv12ColorSpace),
        target: &ID3D11Texture2D,
        target_size: (u32, u32),
    ) -> Result<Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>, String> {
        self.convert_gpu_texture_inner(
            device,
            context,
            source_nv12,
            cached_srvs,
            (coded, crop, space),
            target,
            target_size,
            false,
        )
        .map(|(_, srvs)| srvs)
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_gpu_texture_inner(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_nv12: &ID3D11Texture2D,
        cached_srvs: Option<&(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        (coded, crop, space): ((u32, u32), Nv12Rect, Nv12ColorSpace),
        target: &ID3D11Texture2D,
        target_size: (u32, u32),
        cache_rtv: bool,
    ) -> Result<
        (
            Nv12ConvertBackend,
            Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        ),
        String,
    > {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // safety: reads immutable texture metadata into a local struct
        unsafe { source_nv12.GetDesc(&mut desc) };
        let is_p010 = desc.Format == DXGI_FORMAT_P010;
        let rows = space.shader_constants(crop, coded, target_size, is_p010, DEFAULT_HDR_PEAK_NITS);
        let (newly_created, y_srv, uv_srv) =
            self.resolve_gpu_plane_srvs(device, source_nv12, cached_srvs, is_p010)?;
        let rtv = self.resolve_rtv(device, target, cache_rtv)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv(context, (&y_srv, &uv_srv), &rows, &rtv, target_size);
        let backend = if is_p010 {
            Nv12ConvertBackend::GpuP010
        } else {
            Nv12ConvertBackend::GpuNv12
        };
        Ok((backend, newly_created))
    }

    // renders a gpu nv12 or p010 texture straight onto a destination rect inside target with zero readback
    #[allow(clippy::too_many_arguments)]
    fn composite_gpu_texture_overlay(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source_nv12: &ID3D11Texture2D,
        cached_srvs: Option<&(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        (coded, crop, space): ((u32, u32), Nv12Rect, Nv12ColorSpace),
        target: &ID3D11Texture2D,
        surface: (u32, u32),
        overlay: VideoOverlayRect,
        cache_rtv: bool,
    ) -> Result<
        (
            Nv12ConvertBackend,
            Option<(ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
        ),
        String,
    > {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // safety: reads immutable texture metadata into a local struct
        unsafe { source_nv12.GetDesc(&mut desc) };
        let is_p010 = desc.Format == DXGI_FORMAT_P010;
        let backend = if is_p010 {
            Nv12ConvertBackend::GpuP010
        } else {
            Nv12ConvertBackend::GpuNv12
        };
        let Some(viewport_rect) = overlay.clamped_pixel_bounds(surface) else {
            return Ok((backend, None));
        };
        let rows =
            space.shader_constants_overlay(crop, coded, overlay, is_p010, DEFAULT_HDR_PEAK_NITS);
        let (newly_created, y_srv, uv_srv) =
            self.resolve_gpu_plane_srvs(device, source_nv12, cached_srvs, is_p010)?;
        let rtv = self.resolve_rtv(device, target, cache_rtv)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv_rect(
            context,
            (&y_srv, &uv_srv),
            &rows,
            &rtv,
            viewport_rect,
            Some(overlay.blend),
        );
        Ok((backend, newly_created))
    }

    fn resolve_gpu_plane_srvs(
        &mut self,
        device: &ID3D11Device,
        source_nv12: &ID3D11Texture2D,
        cached_srvs: Option<&Nv12SrvPair>,
        is_p010: bool,
    ) -> Result<ResolvedPlaneSrvs, String> {
        if let Some((y, uv)) = cached_srvs {
            self.srv_cache_hits = self.srv_cache_hits.saturating_add(1);
            return Ok((None, y.clone(), uv.clone()));
        }
        let (y_fmt, uv_fmt) = if is_p010 {
            (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM)
        } else {
            (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM)
        };
        let y_srv = create_plane_srv(device, source_nv12, y_fmt)?;
        let uv_srv = create_plane_srv(device, source_nv12, uv_fmt)?;
        Ok((Some((y_srv.clone(), uv_srv.clone())), y_srv, uv_srv))
    }

    #[allow(clippy::too_many_arguments)]
    fn composite_nv12_planes_overlay(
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
        surface: (u32, u32),
        overlay: VideoOverlayRect,
    ) -> Result<VideoOverlayResult, String> {
        let reason = overlay
            .fallback_reason()
            .or(self.force_cpu.then_some(VideoOverlayFallback::ForcedCpu));
        if reason.is_none() {
            match self.try_composite_nv12_planes_gpu(
                device, context, y_plane, y_stride, uv_plane, uv_stride, coded, crop, space,
                target, surface, overlay,
            ) {
                Ok(backend) => {
                    return Ok(VideoOverlayResult {
                        backend,
                        zero_readback: true,
                        fallback: None,
                    });
                }
                Err(_) => {
                    let bgra = convert_nv12_to_bgra_cpu(
                        y_plane, y_stride, uv_plane, uv_stride, coded, crop, space,
                    )?;
                    composite_bgra_onto_texture_cpu(
                        device,
                        context,
                        target,
                        surface,
                        &bgra,
                        (crop.width, crop.height),
                        overlay,
                    )?;
                    return Ok(VideoOverlayResult {
                        backend: Nv12ConvertBackend::CpuFallback,
                        zero_readback: false,
                        fallback: Some(VideoOverlayFallback::ShaderUnavailable),
                    });
                }
            }
        }
        let bgra =
            convert_nv12_to_bgra_cpu(y_plane, y_stride, uv_plane, uv_stride, coded, crop, space)?;
        composite_bgra_onto_texture_cpu(
            device,
            context,
            target,
            surface,
            &bgra,
            (crop.width, crop.height),
            overlay,
        )?;
        Ok(VideoOverlayResult {
            backend: Nv12ConvertBackend::CpuFallback,
            zero_readback: false,
            fallback: reason,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_composite_nv12_planes_gpu(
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
        surface: (u32, u32),
        overlay: VideoOverlayRect,
    ) -> Result<Nv12ConvertBackend, String> {
        let _ = self.ensure_pipeline(device)?;
        let Some(viewport_rect) = overlay.clamped_pixel_bounds(surface) else {
            return Ok(Nv12ConvertBackend::GpuNv12);
        };
        let rows =
            space.shader_constants_overlay(crop, coded, overlay, false, DEFAULT_HDR_PEAK_NITS);
        let (backend, y_srv, uv_srv) = self.upload_nv12_planes(
            device, context, y_plane, y_stride, uv_plane, uv_stride, coded,
        )?;
        let rtv = self.resolve_rtv(device, target, true)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv_rect(
            context,
            (&y_srv, &uv_srv),
            &rows,
            &rtv,
            viewport_rect,
            Some(overlay.blend),
        );
        Ok(backend)
    }

    #[allow(clippy::too_many_arguments)]
    fn composite_p010_planes_overlay(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target: &ID3D11Texture2D,
        surface: (u32, u32),
        overlay: VideoOverlayRect,
    ) -> Result<VideoOverlayResult, String> {
        let reason = overlay
            .fallback_reason()
            .or(self.force_cpu.then_some(VideoOverlayFallback::ForcedCpu));
        if reason.is_none() {
            match self.try_composite_p010_planes_gpu(
                device, context, y_plane, y_stride, uv_plane, uv_stride, coded, crop, space,
                peak_nits, target, surface, overlay,
            ) {
                Ok(backend) => {
                    return Ok(VideoOverlayResult {
                        backend,
                        zero_readback: true,
                        fallback: None,
                    });
                }
                Err(_) => {
                    let bgra = convert_p010_to_bgra_cpu(
                        y_plane, y_stride, uv_plane, uv_stride, coded, crop, space, peak_nits,
                    )?;
                    composite_bgra_onto_texture_cpu(
                        device,
                        context,
                        target,
                        surface,
                        &bgra,
                        (crop.width, crop.height),
                        overlay,
                    )?;
                    return Ok(VideoOverlayResult {
                        backend: Nv12ConvertBackend::CpuFallback,
                        zero_readback: false,
                        fallback: Some(VideoOverlayFallback::ShaderUnavailable),
                    });
                }
            }
        }
        let bgra = convert_p010_to_bgra_cpu(
            y_plane, y_stride, uv_plane, uv_stride, coded, crop, space, peak_nits,
        )?;
        composite_bgra_onto_texture_cpu(
            device,
            context,
            target,
            surface,
            &bgra,
            (crop.width, crop.height),
            overlay,
        )?;
        Ok(VideoOverlayResult {
            backend: Nv12ConvertBackend::CpuFallback,
            zero_readback: false,
            fallback: reason,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_composite_p010_planes_gpu(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target: &ID3D11Texture2D,
        surface: (u32, u32),
        overlay: VideoOverlayRect,
    ) -> Result<Nv12ConvertBackend, String> {
        let _ = self.ensure_pipeline(device)?;
        let Some(viewport_rect) = overlay.clamped_pixel_bounds(surface) else {
            return Ok(Nv12ConvertBackend::GpuP010);
        };
        let rows = space.shader_constants_overlay(crop, coded, overlay, true, peak_nits);
        let (backend, y_srv, uv_srv) = self.upload_p010_planes(
            device, context, y_plane, y_stride, uv_plane, uv_stride, coded,
        )?;
        let rtv = self.resolve_rtv(device, target, true)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv_rect(
            context,
            (&y_srv, &uv_srv),
            &rows,
            &rtv,
            viewport_rect,
            Some(overlay.blend),
        );
        Ok(backend)
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_nv12_planes(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
    ) -> Result<
        (
            Nv12ConvertBackend,
            ID3D11ShaderResourceView,
            ID3D11ShaderResourceView,
        ),
        String,
    > {
        let cache = self.ensure_upload_cache(device, coded)?;
        Ok(match cache {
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
                // safety: packed holds tightly-packed y followed immediately by uv at pitch coded.0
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
            Nv12UploadCache::SingleP010 { .. } | Nv12UploadCache::SplitP010 { .. } => {
                unreachable!("ensure_upload_cache selects 8-bit nv12 cache")
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn upload_p010_planes(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
    ) -> Result<
        (
            Nv12ConvertBackend,
            ID3D11ShaderResourceView,
            ID3D11ShaderResourceView,
        ),
        String,
    > {
        let cache = self.ensure_p010_upload_cache(device, coded)?;
        Ok(match cache {
            Nv12UploadCache::SingleP010 {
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
                // safety: packed holds tightly-packed u16 y followed by uv at pitch coded.0 * 2
                unsafe {
                    context.UpdateSubresource(
                        &*texture,
                        0,
                        None,
                        packed.as_ptr().cast(),
                        coded.0 * 2,
                        0,
                    );
                }
                (Nv12ConvertBackend::GpuP010, y_srv.clone(), uv_srv.clone())
            }
            Nv12UploadCache::SplitP010 {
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
                        (y_stride * 2) as u32,
                        0,
                    );
                    context.UpdateSubresource(
                        &*uv_tex,
                        0,
                        None,
                        uv_plane.as_ptr().cast(),
                        (uv_stride * 2) as u32,
                        0,
                    );
                }
                (
                    Nv12ConvertBackend::GpuSplitPlanes,
                    y_srv.clone(),
                    uv_srv.clone(),
                )
            }
            Nv12UploadCache::SingleNv12 { .. } | Nv12UploadCache::SplitPlanes { .. } => {
                unreachable!("ensure_p010_upload_cache selects 10-bit p010 cache")
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_planes_scaled(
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
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        if !self.force_cpu
            && let Ok(backend) = self.try_convert_planes_gpu(
                device,
                context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                target,
                target_size,
            )
        {
            return Ok(backend);
        }
        let bgra =
            convert_nv12_to_bgra_cpu(y_plane, y_stride, uv_plane, uv_stride, coded, crop, space)?;
        let upload_slice: &[u8] = if target_size == (crop.width, crop.height) {
            &bgra
        } else {
            scale_bgra_bilinear_into(
                &bgra,
                (crop.width, crop.height),
                target_size,
                &mut self.cpu_scaled,
            );
            &self.cpu_scaled
        };
        // safety: target matches target_size in b8g8r8a8 unorm format
        unsafe {
            context.UpdateSubresource(
                target,
                0,
                None,
                upload_slice.as_ptr().cast(),
                target_size.0 * 4,
                0,
            );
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
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        // initialize pipeline before allocating upload textures so shader failures exit early
        let _ = self.ensure_pipeline(device)?;
        let rows = space.shader_constants(crop, coded, target_size, false, DEFAULT_HDR_PEAK_NITS);
        let (backend, y_srv, uv_srv) = self.upload_nv12_planes(
            device, context, y_plane, y_stride, uv_plane, uv_stride, coded,
        )?;
        let rtv = self.resolve_rtv(device, target, true)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv(context, (&y_srv, &uv_srv), &rows, &rtv, target_size);
        Ok(backend)
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_p010_planes_scaled(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target: &ID3D11Texture2D,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        if !self.force_cpu
            && let Ok(backend) = self.try_convert_p010_planes_gpu(
                device,
                context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                peak_nits,
                target,
                target_size,
            )
        {
            return Ok(backend);
        }
        let bgra = convert_p010_to_bgra_cpu(
            y_plane, y_stride, uv_plane, uv_stride, coded, crop, space, peak_nits,
        )?;
        let upload_slice: &[u8] = if target_size == (crop.width, crop.height) {
            &bgra
        } else {
            scale_bgra_bilinear_into(
                &bgra,
                (crop.width, crop.height),
                target_size,
                &mut self.cpu_scaled,
            );
            &self.cpu_scaled
        };
        // safety: target matches target_size in b8g8r8a8 unorm format
        unsafe {
            context.UpdateSubresource(
                target,
                0,
                None,
                upload_slice.as_ptr().cast(),
                target_size.0 * 4,
                0,
            );
        }
        Ok(Nv12ConvertBackend::CpuFallback)
    }

    #[allow(clippy::too_many_arguments)]
    fn try_convert_p010_planes_gpu(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target: &ID3D11Texture2D,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        let _ = self.ensure_pipeline(device)?;
        let rows = space.shader_constants(crop, coded, target_size, true, peak_nits);
        let (backend, y_srv, uv_srv) = self.upload_p010_planes(
            device, context, y_plane, y_stride, uv_plane, uv_stride, coded,
        )?;
        let rtv = self.resolve_rtv(device, target, true)?;
        let pipeline = self.ensure_pipeline(device)?;
        pipeline.draw_rtv(context, (&y_srv, &uv_srv), &rows, &rtv, target_size);
        Ok(backend)
    }
}

fn composite_bgra_onto_texture_cpu(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    target: &ID3D11Texture2D,
    surface: (u32, u32),
    video_bgra: &[u8],
    src_size: (u32, u32),
    overlay: VideoOverlayRect,
) -> Result<(), String> {
    let mut canvas = readback_texture_bgra(device, context, target, surface)?;
    let Some([left, top, right, bottom]) =
        blend_bgra_overlay_cpu(&mut canvas, surface, video_bgra, src_size, overlay)
    else {
        return Ok(());
    };
    let row_bytes = (right - left) as usize * 4;
    let surf_stride = surface.0 as usize * 4;
    let mut patch = vec![0u8; row_bytes * (bottom - top) as usize];
    for (dst_row, y) in patch.chunks_exact_mut(row_bytes).zip(top..bottom) {
        let start = y as usize * surf_stride + left as usize * 4;
        dst_row.copy_from_slice(&canvas[start..start + row_bytes]);
    }
    let region = D3D11_BOX {
        left,
        top,
        front: 0,
        right,
        bottom,
        back: 1,
    };
    // safety: patch holds contiguous bgra rows matching region bounds inside target
    unsafe {
        context.UpdateSubresource(
            target,
            0,
            Some(&region),
            patch.as_ptr().cast(),
            row_bytes as u32,
            0,
        );
    }
    Ok(())
}

// window-backed D3D11 DirectComposition presenter for hosts that manage their own HWND
pub struct WindowD3d11Presenter(Presenter);

impl WindowD3d11Presenter {
    pub fn new(hwnd: isize, width: u32, height: u32) -> Result<Self, String> {
        Presenter::on_device(hwnd, width, height, false)
            .or_else(|_| Presenter::on_device(hwnd, width, height, true))
            .map(Self)
    }

    pub fn set_edge(&mut self, rgb: [u8; 3]) {
        self.0.set_edge(rgb);
    }

    pub fn size(&self) -> (u32, u32) {
        self.0.size
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_rgba(
        &mut self,
        rgba: &[u8],
        canvas: (u32, u32),
        surface: (u32, u32),
        revision_id: Option<u64>,
        base_revision: Option<u64>,
        dirty: Option<&[[u32; 4]]>,
    ) -> Result<(), String> {
        self.0.present_with_damage(
            rgba,
            canvas,
            surface,
            revision_id,
            base_revision,
            dirty,
            &[],
        )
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

    pub fn size(&self) -> (u32, u32) {
        self.0.size
    }

    pub fn frame_latency_waitable_active(&self) -> bool {
        self.0.latency_waitable.is_some()
            && self.0.swapchain_flags == DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
    }

    pub fn max_frame_latency(&self) -> Option<u32> {
        self.0.max_frame_latency
    }

    pub fn try_wait_frame_slot(&self, timeout_ms: u32) -> bool {
        self.0.wait_for_frame_slot(timeout_ms)
    }

    pub fn extend_scaled(&mut self, surface: (u32, u32), dpi_ratio: f32) -> Result<(), String> {
        self.0.extend_scaled(surface, dpi_ratio)
    }

    pub fn set_nv12_cpu_fallback(&mut self, force_cpu: bool) {
        self.0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .force_cpu = force_cpu;
    }

    pub fn nv12_cache_hits(&self) -> (u64, u64) {
        self.0.nv12.as_ref().map_or((0, 0), |converter| {
            (converter.rtv_cache_hits, converter.srv_cache_hits)
        })
    }

    // presents a decoder video surface directly through nv12 converter when its shared handle is
    // openable nv12, scaling directly to size and falling back automatically to cpu readback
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
            && let Some(at) = self.0.opened_at(surface)
        {
            let texture = self.0.opened[at].texture.clone();
            let mutex = self.0.opened[at].mutex.clone();
            let cached_srvs = self.0.opened[at].nv12_srvs.clone();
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
                    .convert_gpu_texture_inner(
                        &self.0.device,
                        &self.0.context,
                        &texture,
                        cached_srvs.as_ref(),
                        (nv12.coded, crop, nv12.color_space.into()),
                        &frame,
                        size,
                        true,
                    );
                mutex
                    .ReleaseSync(0)
                    .map_err(failed("a video frame could not be unlocked"))?;
                res
            };
            match converted {
                Ok((backend, Some(srvs))) => {
                    self.0.opened[at].nv12_srvs = Some(srvs);
                    backend
                }
                Ok((backend, None)) => backend,
                Err(_) => {
                    self.upload_surface_cpu_fallback(
                        surface,
                        Some((crop.width, crop.height)),
                        &frame,
                        size,
                    )?;
                    Nv12ConvertBackend::CpuFallback
                }
            }
        } else {
            let src_size = surface.nv12_info().map(|info| (info.crop[2], info.crop[3]));
            self.upload_surface_cpu_fallback(surface, src_size, &frame, size)?;
            Nv12ConvertBackend::CpuFallback
        };
        self.0.present_frame_texture(&frame, size)?;
        Ok(backend)
    }

    // composites a hardware video surface directly onto the current swapchain canvas frame rect
    // without cpu pixel readback whenever unoccluded, falling back automatically otherwise
    pub fn composite_video_surface_overlay(
        &mut self,
        surface: &Arc<dyn VideoSurface>,
        overlay: VideoOverlayRect,
    ) -> Result<VideoOverlayResult, String> {
        let size = self.0.size;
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
        let fallback_reason = overlay.fallback_reason().or_else(|| {
            if force_cpu {
                Some(VideoOverlayFallback::ForcedCpu)
            } else if surface.nv12_info().is_none() {
                Some(VideoOverlayFallback::NonNv12Surface)
            } else {
                None
            }
        });
        let result = if fallback_reason.is_none()
            && let Some(nv12) = surface.nv12_info()
        {
            if let Some(at) = self.0.opened_at(surface) {
                let texture = self.0.opened[at].texture.clone();
                let mutex = self.0.opened[at].mutex.clone();
                let cached_srvs = self.0.opened[at].nv12_srvs.clone();
                let crop = Nv12Rect {
                    left: nv12.crop[0],
                    top: nv12.crop[1],
                    width: nv12.crop[2],
                    height: nv12.crop[3],
                };
                // safety: keyed mutex serializes decoder writes and presenter shader reads on key 0
                let drawn = unsafe {
                    mutex
                        .AcquireSync(0, u32::MAX)
                        .map_err(failed("a video frame stayed locked"))?;
                    let res = self
                        .0
                        .nv12
                        .get_or_insert_with(|| Box::new(Nv12Converter::default()))
                        .composite_gpu_texture_overlay(
                            &self.0.device,
                            &self.0.context,
                            &texture,
                            cached_srvs.as_ref(),
                            (nv12.coded, crop, nv12.color_space.into()),
                            &frame,
                            size,
                            overlay,
                            true,
                        );
                    mutex
                        .ReleaseSync(0)
                        .map_err(failed("a video frame could not be unlocked"))?;
                    res
                };
                match drawn {
                    Ok((backend, Some(srvs))) => {
                        self.0.opened[at].nv12_srvs = Some(srvs);
                        VideoOverlayResult {
                            backend,
                            zero_readback: true,
                            fallback: None,
                        }
                    }
                    Ok((backend, None)) => VideoOverlayResult {
                        backend,
                        zero_readback: true,
                        fallback: None,
                    },
                    Err(_) => {
                        self.composite_surface_overlay_cpu_fallback(
                            surface,
                            Some((crop.width, crop.height)),
                            &frame,
                            size,
                            overlay,
                        )?;
                        VideoOverlayResult {
                            backend: Nv12ConvertBackend::CpuFallback,
                            zero_readback: false,
                            fallback: Some(VideoOverlayFallback::ShaderUnavailable),
                        }
                    }
                }
            } else {
                self.composite_surface_overlay_cpu_fallback(
                    surface,
                    Some((nv12.crop[2], nv12.crop[3])),
                    &frame,
                    size,
                    overlay,
                )?;
                VideoOverlayResult {
                    backend: Nv12ConvertBackend::CpuFallback,
                    zero_readback: false,
                    fallback: Some(VideoOverlayFallback::UnopenableSurface),
                }
            }
        } else {
            let src_size = surface.nv12_info().map(|info| (info.crop[2], info.crop[3]));
            self.composite_surface_overlay_cpu_fallback(surface, src_size, &frame, size, overlay)?;
            VideoOverlayResult {
                backend: Nv12ConvertBackend::CpuFallback,
                zero_readback: false,
                fallback: fallback_reason,
            }
        };
        self.0.present_frame_texture(&frame, size)?;
        Ok(result)
    }

    fn composite_surface_overlay_cpu_fallback(
        &mut self,
        surface: &Arc<dyn VideoSurface>,
        src_size: Option<(u32, u32)>,
        frame: &ID3D11Texture2D,
        surface_size: (u32, u32),
        overlay: VideoOverlayRect,
    ) -> Result<(), String> {
        let bgra = surface.read()?;
        let src_dim = src_size.unwrap_or_else(|| {
            let w = (overlay.dst[2] - overlay.dst[0]).round().max(1.0) as u32;
            let h = (overlay.dst[3] - overlay.dst[1]).round().max(1.0) as u32;
            (w, h)
        });
        let expected_src = src_dim.0 as usize * src_dim.1 as usize * 4;
        if bgra.len() < expected_src {
            return Err("a video frame is short of its size".to_string());
        }
        composite_bgra_onto_texture_cpu(
            &self.0.device,
            &self.0.context,
            frame,
            surface_size,
            &bgra,
            src_dim,
            overlay,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn composite_nv12_overlay(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        overlay: VideoOverlayRect,
    ) -> Result<VideoOverlayResult, String> {
        validate_nv12_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
        let size = self.0.size;
        self.0.ensure_surface_ready(size)?;
        let frame = self
            .0
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let result = self
            .0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .composite_nv12_planes_overlay(
                &self.0.device,
                &self.0.context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                &frame,
                size,
                overlay,
            )?;
        self.0.present_frame_texture(&frame, size)?;
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn composite_p010_overlay(
        &mut self,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        overlay: VideoOverlayRect,
    ) -> Result<VideoOverlayResult, String> {
        validate_p010_planes(y_plane, y_stride, uv_plane, uv_stride, coded, crop)?;
        let size = self.0.size;
        self.0.ensure_surface_ready(size)?;
        let frame = self
            .0
            .frame
            .as_ref()
            .ok_or_else(|| "no frame texture available".to_string())?
            .clone();
        let result = self
            .0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .composite_p010_planes_overlay(
                &self.0.device,
                &self.0.context,
                y_plane,
                y_stride,
                uv_plane,
                uv_stride,
                coded,
                crop,
                space,
                peak_nits,
                &frame,
                size,
                overlay,
            )?;
        self.0.present_frame_texture(&frame, size)?;
        Ok(result)
    }

    pub fn inline_overlay_presents(&self) -> u64 {
        self.0.inline_overlay_presents
    }

    pub fn dcomp_plane_count(&self) -> usize {
        self.0.planes.len()
    }

    fn upload_surface_cpu_fallback(
        &mut self,
        surface: &Arc<dyn VideoSurface>,
        src_size: Option<(u32, u32)>,
        frame: &ID3D11Texture2D,
        size: (u32, u32),
    ) -> Result<(), String> {
        let bgra = surface.read()?;
        let src_dim = src_size.unwrap_or(size);
        let expected_src = src_dim.0 as usize * src_dim.1 as usize * 4;
        if bgra.len() < expected_src {
            return Err("a video frame is short of its size".to_string());
        }
        let converter = self
            .0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()));
        let upload_slice: &[u8] = if src_dim == size {
            &bgra
        } else {
            scale_bgra_bilinear_into(&bgra, src_dim, size, &mut converter.cpu_scaled);
            &converter.cpu_scaled
        };
        // safety: frame matches size in b8g8r8a8 unorm format
        unsafe {
            self.0.context.UpdateSubresource(
                frame,
                0,
                None,
                upload_slice.as_ptr().cast(),
                size.0 * 4,
                0,
            );
        }
        Ok(())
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

    #[allow(clippy::too_many_arguments)]
    pub fn present_nv12_scaled(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        self.0.present_nv12_scaled(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            coded,
            crop,
            space,
            target_size,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_p010(
        &mut self,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
    ) -> Result<Nv12ConvertBackend, String> {
        self.0.present_p010_scaled(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            coded,
            crop,
            space,
            peak_nits,
            (crop.width, crop.height),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn present_p010_scaled(
        &mut self,
        y_plane: &[u16],
        y_stride: usize,
        uv_plane: &[u16],
        uv_stride: usize,
        coded: (u32, u32),
        crop: Nv12Rect,
        space: Nv12ColorSpace,
        peak_nits: f32,
        target_size: (u32, u32),
    ) -> Result<Nv12ConvertBackend, String> {
        self.0.present_p010_scaled(
            y_plane,
            y_stride,
            uv_plane,
            uv_stride,
            coded,
            crop,
            space,
            peak_nits,
            target_size,
        )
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

    // presents a rendered host-gpu rgba8 or bgra8 texture through the presenter swapchain seam
    pub fn present_gpu_texture(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        revision_id: Option<u64>,
    ) -> Result<GpuPresentPath, String> {
        self.0.present_gpu_texture(device, texture, revision_id)
    }

    pub fn present_canvas_surface(
        &mut self,
        surface: &mut crate::host::gpu::GpuCanvasSurface,
    ) -> Result<GpuPresentPath, String> {
        self.0.present_canvas_surface(surface)
    }

    pub fn zero_copy_gpu_presents(&self) -> u64 {
        self.0.zero_copy_gpu_presents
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
        let (backend, srvs) = presenter
            .0
            .nv12
            .get_or_insert_with(|| Box::new(Nv12Converter::default()))
            .convert_gpu_texture_inner(
                &presenter.0.device,
                &presenter.0.context,
                &nv12_tex,
                None,
                (coded, crop, Nv12ColorSpace::Bt709Limited),
                &target,
                (crop.width, crop.height),
                true,
            )
            .expect("zero-copy nv12 texture convert");
        assert_eq!(backend, Nv12ConvertBackend::GpuNv12);
        let srvs = srvs.expect("initial srvs created");
        // second draw reuses both cached rtv and cached plane srvs
        let (reused_backend, reused) = presenter
            .0
            .nv12
            .as_mut()
            .expect("nv12")
            .convert_gpu_texture_inner(
                &presenter.0.device,
                &presenter.0.context,
                &nv12_tex,
                Some(&srvs),
                (coded, crop, Nv12ColorSpace::Bt709Limited),
                &target,
                (crop.width, crop.height),
                true,
            )
            .expect("cached zero-copy nv12 convert");
        assert_eq!(reused_backend, Nv12ConvertBackend::GpuNv12);
        assert!(reused.is_none());
        let (rtv_hits, srv_hits) = presenter.nv12_cache_hits();
        assert!(
            rtv_hits >= 1 && srv_hits >= 1,
            "rtv={rtv_hits} srv={srv_hits}"
        );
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
    fn headless_d3d11_warp_nv12_direct_scaled_output_and_view_cache_reuse() {
        let coded = (16u32, 16u32);
        // surround crop with bright-red coded padding to prove scaled sampling clamps inside crop
        let mut y_plane = vec![235u8; 16 * 16];
        let mut uv_plane = vec![128u8; 16 * 8];
        for row in 0..8 {
            for col in 0..8 {
                uv_plane[row * 16 + col * 2] = 60;
                uv_plane[row * 16 + col * 2 + 1] = 240;
            }
        }
        // interior crop [2..14, 2..14] is a smooth neutral grey gradient
        for y in 2..14 {
            for x in 2..14 {
                y_plane[y * 16 + x] = (40 + (x - 2) * 12) as u8;
            }
        }
        for cy in 1..7 {
            for cx in 1..7 {
                uv_plane[cy * 16 + cx * 2] = 128;
                uv_plane[cy * 16 + cx * 2 + 1] = 128;
            }
        }
        let crop = Nv12Rect {
            left: 2,
            top: 2,
            width: 12,
            height: 12,
        };
        let mut presenter = HeadlessD3d11Presenter::new(24, 24).expect("warp presenter");

        // 2x upscale (12x12 -> 24x24) and 0.5x downscale (12x12 -> 6x6)
        for target in [(24u32, 24u32), (6u32, 6u32)] {
            presenter.set_nv12_cpu_fallback(false);
            let backend = presenter
                .present_nv12_scaled(
                    &y_plane,
                    16,
                    &uv_plane,
                    16,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt709Limited,
                    target,
                )
                .expect("scaled gpu nv12");
            assert_ne!(backend, Nv12ConvertBackend::CpuFallback);
            // repeat on the same target size to verify cached rtv hit
            let hits_before = presenter.nv12_cache_hits().0;
            presenter
                .present_nv12_scaled(
                    &y_plane,
                    16,
                    &uv_plane,
                    16,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt709Limited,
                    target,
                )
                .expect("second scaled gpu nv12");
            assert!(
                presenter.nv12_cache_hits().0 > hits_before,
                "repeated scaled present should reuse cached rtv"
            );
            let gpu_bgra = presenter
                .readback_frame_bgra()
                .expect("readback scaled gpu");
            assert_eq!(gpu_bgra.len(), (target.0 * target.1 * 4) as usize);

            // neutral grey interior must have zero red padding bleed at all borders
            for px in gpu_bgra.as_chunks::<4>().0 {
                assert!(
                    px[2].abs_diff(px[0]) <= 3 && px[1].abs_diff(px[0]) <= 3,
                    "coded padding bled into scaled output for {target:?}: {px:?}"
                );
            }

            // cpu scaled fallback must agree with gpu shader within tight tolerance
            presenter.set_nv12_cpu_fallback(true);
            let fb_backend = presenter
                .present_nv12_scaled(
                    &y_plane,
                    16,
                    &uv_plane,
                    16,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt709Limited,
                    target,
                )
                .expect("scaled cpu fallback");
            assert_eq!(fb_backend, Nv12ConvertBackend::CpuFallback);
            let cpu_bgra = presenter
                .readback_frame_bgra()
                .expect("readback scaled cpu");
            let max_diff = gpu_bgra
                .iter()
                .zip(&cpu_bgra)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            assert!(
                max_diff <= 2,
                "scaled gpu vs cpu fallback differed by {max_diff} for {target:?}"
            );
        }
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

    #[test]
    fn headless_d3d11_warp_p010_and_nv12_hdr_pq_hlg_tone_mapping_matches_cpu() {
        // 8 upright bands matching tests/fixtures/pq.mp4: 0.1, 1, 10, 100, 203, 400, 1000, 4000 nits
        let coded = (64u32, 16u32);
        let crop = Nv12Rect {
            left: 0,
            top: 0,
            width: 64,
            height: 16,
        };
        let pq_luma_10bit: [u16; 8] = [118, 195, 333, 509, 572, 635, 722, 854];
        let mut pq_y = vec![0u16; 64 * 16];
        for row in 0..16 {
            for (band, &luma) in pq_luma_10bit.iter().enumerate() {
                for col in 0..8 {
                    pq_y[row * 64 + band * 8 + col] = luma << 6;
                }
            }
        }
        let neutral_uv = vec![512u16 << 6; 64 * 8];
        let mut presenter = HeadlessD3d11Presenter::new(64, 16).expect("warp presenter");

        // 10-bit p010 pq (st.2084) gpu hlsl vs cpu fallback and chromium reference
        let pq_backend = presenter
            .present_p010(
                &pq_y,
                64,
                &neutral_uv,
                64,
                coded,
                crop,
                Nv12ColorSpace::Bt2020PqLimited,
                1000.0,
            )
            .expect("p010 pq gpu present");
        assert_ne!(pq_backend, Nv12ConvertBackend::CpuFallback);
        let pq_gpu = presenter.readback_frame_bgra().expect("readback p010 pq");
        let pq_cpu = convert_p010_to_bgra_cpu(
            &pq_y,
            64,
            &neutral_uv,
            64,
            coded,
            crop,
            Nv12ColorSpace::Bt2020PqLimited,
            1000.0,
        )
        .expect("cpu p010 pq");
        let pq_diff = pq_gpu
            .iter()
            .zip(&pq_cpu)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(pq_diff <= 1, "p010 pq gpu vs cpu diff {pq_diff}");

        let chromium = [1u8, 8, 45, 135, 185, 223, 254, 255];
        for (band, &expected) in chromium.iter().enumerate() {
            let at = (8 * 64 + band * 8 + 4) * 4;
            let px = [pq_gpu[at + 2], pq_gpu[at + 1], pq_gpu[at]];
            assert!(
                px.iter().all(|&c| c.abs_diff(expected) <= 3),
                "p010 pq band {band} expected ~{expected}, got {px:?}"
            );
            assert_eq!(pq_gpu[at + 3], 255);
        }

        // higher 4000-nit mastering peak rolls off 1000-nit band below 4000-nit peak
        let pq_4000 = convert_p010_to_bgra_cpu(
            &pq_y,
            64,
            &neutral_uv,
            64,
            coded,
            crop,
            Nv12ColorSpace::Bt2020PqLimited,
            4000.0,
        )
        .expect("cpu p010 pq 4000");
        let b1000 = pq_4000[(8 * 64 + 6 * 8 + 4) * 4 + 2];
        let b4000 = pq_4000[(8 * 64 + 7 * 8 + 4) * 4 + 2];
        assert!(
            b1000 < b4000 && b4000 >= 253,
            "4000-nit peak should separate 1000-nit ({b1000}) from 4000-nit ({b4000})"
        );

        // 10-bit p010 hlg (arib std-b67) ramp: black, 25%, 50%, 75% (203 nits), 100%
        let hlg_luma_10bit: [u16; 8] = [64, 174, 283, 393, 502, 612, 721, 940];
        let mut hlg_y = vec![0u16; 64 * 16];
        for row in 0..16 {
            for (band, &luma) in hlg_luma_10bit.iter().enumerate() {
                for col in 0..8 {
                    hlg_y[row * 64 + band * 8 + col] = luma << 6;
                }
            }
        }
        let hlg_backend = presenter
            .present_p010(
                &hlg_y,
                64,
                &neutral_uv,
                64,
                coded,
                crop,
                Nv12ColorSpace::Bt2020HlgLimited,
                1000.0,
            )
            .expect("p010 hlg gpu present");
        assert_ne!(hlg_backend, Nv12ConvertBackend::CpuFallback);
        let hlg_gpu = presenter.readback_frame_bgra().expect("readback p010 hlg");
        let hlg_cpu = convert_p010_to_bgra_cpu(
            &hlg_y,
            64,
            &neutral_uv,
            64,
            coded,
            crop,
            Nv12ColorSpace::Bt2020HlgLimited,
            1000.0,
        )
        .expect("cpu p010 hlg");
        let hlg_diff = hlg_gpu
            .iter()
            .zip(&hlg_cpu)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(hlg_diff <= 1, "p010 hlg gpu vs cpu diff {hlg_diff}");

        let hlg_vals: Vec<u8> = (0..8)
            .map(|band| {
                let at = (8 * 64 + band * 8 + 4) * 4;
                assert!(
                    hlg_gpu[at].abs_diff(hlg_gpu[at + 1]) <= 1
                        && hlg_gpu[at].abs_diff(hlg_gpu[at + 2]) <= 1,
                    "neutral hlg band {band} drifted from grey: {:?}",
                    &hlg_gpu[at..at + 4]
                );
                hlg_gpu[at + 2]
            })
            .collect();
        assert_eq!(hlg_vals[0], 0, "hlg black should stay 0: {hlg_vals:?}");
        assert!(
            hlg_vals.windows(2).all(|w| w[0] < w[1]),
            "hlg ramp should be strictly monotonic: {hlg_vals:?}"
        );
        assert!(
            (180..=195).contains(&hlg_vals[6]),
            "75% hlg reference white expected ~188, got {hlg_vals:?}"
        );
        assert!(
            hlg_vals[7] >= 253,
            "100% hlg peak expected ~255, got {hlg_vals:?}"
        );

        // scaled p010 gpu vs cpu fallback parity (2x upscale and 0.5x downscale)
        for target in [(128u32, 32u32), (32u32, 8u32)] {
            presenter.set_nv12_cpu_fallback(false);
            let sb = presenter
                .present_p010_scaled(
                    &pq_y,
                    64,
                    &neutral_uv,
                    64,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt2020PqLimited,
                    1000.0,
                    target,
                )
                .expect("scaled p010 gpu");
            assert_ne!(sb, Nv12ConvertBackend::CpuFallback);
            let s_gpu = presenter.readback_frame_bgra().expect("scaled p010 gpu rb");
            presenter.set_nv12_cpu_fallback(true);
            let fb = presenter
                .present_p010_scaled(
                    &pq_y,
                    64,
                    &neutral_uv,
                    64,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt2020PqLimited,
                    1000.0,
                    target,
                )
                .expect("scaled p010 cpu");
            assert_eq!(fb, Nv12ConvertBackend::CpuFallback);
            let s_cpu = presenter.readback_frame_bgra().expect("scaled p010 cpu rb");
            let s_diff = s_gpu
                .iter()
                .zip(&s_cpu)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            // scaling in nonlinear pq vs srgb differs only at the sharp band edges; verify interior
            let interior_max = (0..target.1 as usize)
                .flat_map(|y| {
                    let w = target.0 as usize;
                    let step = w / 8;
                    (0..8).map(move |band| (y * w + band * step + step / 2) * 4)
                })
                .map(|at| {
                    (0..3)
                        .map(|c| s_gpu[at + c].abs_diff(s_cpu[at + c]))
                        .max()
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(u8::MAX);
            assert!(
                interior_max <= 2,
                "scaled p010 interior diff {interior_max} (overall {s_diff}) for {target:?}"
            );
        }

        // 8-bit nv12 pq and hlg gpu hlsl vs cpu fallback parity
        presenter.set_nv12_cpu_fallback(false);
        let y8: Vec<u8> = pq_y.iter().map(|&w| (w >> 8) as u8).collect();
        let uv8 = vec![128u8; 64 * 8];
        for space in [
            Nv12ColorSpace::Bt2020PqLimited,
            Nv12ColorSpace::Bt2020PqFull,
            Nv12ColorSpace::Bt2020HlgLimited,
            Nv12ColorSpace::Bt2020HlgFull,
        ] {
            let b = presenter
                .present_nv12(&y8, 64, &uv8, 64, coded, crop, space)
                .expect("8-bit hdr nv12 gpu");
            assert_ne!(b, Nv12ConvertBackend::CpuFallback);
            let gpu = presenter.readback_frame_bgra().expect("8-bit hdr rb");
            let cpu = convert_nv12_to_bgra_cpu(&y8, 64, &uv8, 64, coded, crop, space)
                .expect("8-bit hdr cpu");
            let diff = gpu
                .iter()
                .zip(&cpu)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            assert!(diff <= 1, "8-bit nv12 hdr diff {diff} for {space:?}");
        }
    }

    #[test]
    fn headless_d3d11_warp_nv12_and_p010_overlay_composite_preserves_rounded_clip_opacity_and_fallback()
     {
        let surface = (64u32, 48u32);
        let bg_rgba = [20u8, 40, 180, 255];
        let bg_bgra = [180u8, 40, 20, 255];
        let mut canvas = Vec::with_capacity(64 * 48 * 4);
        for _ in 0..(64 * 48) {
            canvas.extend_from_slice(&bg_rgba);
        }

        // build a colorful 32x24 nv12 frame
        let coded = (32u32, 24u32);
        let crop = Nv12Rect {
            left: 0,
            top: 0,
            width: 32,
            height: 24,
        };
        let mut y_plane = vec![0u8; 32 * 24];
        let mut uv_plane = vec![128u8; 32 * 12];
        for row in 0..24 {
            for col in 0..32 {
                y_plane[row * 32 + col] = (50 + col * 5 + row * 2).min(230) as u8;
            }
        }
        for cy in 0..12 {
            for cx in 0..16 {
                uv_plane[cy * 32 + cx * 2] = 75;
                uv_plane[cy * 32 + cx * 2 + 1] = 215;
            }
        }

        let overlay = VideoOverlayRect::new([10.0, 6.0, 54.0, 42.0])
            .with_radii([8.0, 4.0, 10.0, 6.0])
            .with_opacity(0.75);

        let mut presenter = HeadlessD3d11Presenter::new(surface.0, surface.1).expect("warp");
        presenter
            .present_damage(&canvas, surface, surface, Some(1), None, None)
            .expect("canvas bg");
        let gpu_res = presenter
            .composite_nv12_overlay(
                &y_plane,
                32,
                &uv_plane,
                32,
                coded,
                crop,
                Nv12ColorSpace::Bt709Limited,
                overlay,
            )
            .expect("gpu nv12 overlay");
        assert_ne!(gpu_res.backend, Nv12ConvertBackend::CpuFallback);
        assert!(gpu_res.zero_readback);
        assert_eq!(gpu_res.fallback, None);
        let gpu_bgra = presenter.readback_frame_bgra().expect("gpu overlay rb");

        // outside pixels and clipped top-left rounded corner stay pure canvas background
        assert_eq!(&gpu_bgra[0..4], &bg_bgra);
        let tl_corner = (6 * 64 + 10) * 4;
        assert_eq!(&gpu_bgra[tl_corner..tl_corner + 4], &bg_bgra);
        let center = (24 * 64 + 32) * 4;
        assert_ne!(&gpu_bgra[center..center + 4], &bg_bgra);

        // cpu fallback on identical canvas must match gpu rounded + opacity blend within 2 lsb
        presenter
            .present_damage(&canvas, surface, surface, Some(2), None, None)
            .expect("canvas bg 2");
        presenter.set_nv12_cpu_fallback(true);
        let cpu_res = presenter
            .composite_nv12_overlay(
                &y_plane,
                32,
                &uv_plane,
                32,
                coded,
                crop,
                Nv12ColorSpace::Bt709Limited,
                overlay,
            )
            .expect("cpu nv12 overlay");
        assert_eq!(cpu_res.backend, Nv12ConvertBackend::CpuFallback);
        assert!(!cpu_res.zero_readback);
        assert_eq!(cpu_res.fallback, Some(VideoOverlayFallback::ForcedCpu));
        let cpu_bgra = presenter.readback_frame_bgra().expect("cpu overlay rb");
        let diff = gpu_bgra
            .iter()
            .zip(&cpu_bgra)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(diff <= 2, "nv12 overlay gpu vs cpu diff {diff}");

        // verify under-canvas mode blends cleanly behind a hole-punched canvas with subtitle strip
        let mut hole_canvas = canvas.clone();
        for y in 8..40 {
            for x in 12..52 {
                let at = (y * 64 + x) * 4;
                if (30..36).contains(&y) {
                    // semi-transparent premultiplied subtitle bar
                    hole_canvas[at..at + 4].copy_from_slice(&[120, 120, 120, 128]);
                } else {
                    hole_canvas[at..at + 4].copy_from_slice(&[0, 0, 0, 0]);
                }
            }
        }
        let under = VideoOverlayRect::new([12.0, 8.0, 52.0, 40.0])
            .with_blend(VideoOverlayBlend::UnderCanvas);
        presenter.set_nv12_cpu_fallback(false);
        presenter
            .present_damage(&hole_canvas, surface, surface, Some(3), None, None)
            .expect("hole canvas gpu");
        let under_gpu_res = presenter
            .composite_nv12_overlay(
                &y_plane,
                32,
                &uv_plane,
                32,
                coded,
                crop,
                Nv12ColorSpace::Bt709Limited,
                under,
            )
            .expect("under gpu");
        assert!(under_gpu_res.zero_readback);
        let under_gpu = presenter.readback_frame_bgra().expect("under gpu rb");

        presenter.set_nv12_cpu_fallback(true);
        presenter
            .present_damage(&hole_canvas, surface, surface, Some(4), None, None)
            .expect("hole canvas cpu");
        presenter
            .composite_nv12_overlay(
                &y_plane,
                32,
                &uv_plane,
                32,
                coded,
                crop,
                Nv12ColorSpace::Bt709Limited,
                under,
            )
            .expect("under cpu");
        let under_cpu = presenter.readback_frame_bgra().expect("under cpu rb");
        let under_diff = under_gpu
            .iter()
            .zip(&under_cpu)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(under_diff <= 2, "under-canvas overlay diff {under_diff}");

        // verify 10-bit p010 hdr10 pq overlay composite over sdr canvas matches cpu
        let p010_y = vec![572u16 << 6; 32 * 24];
        let p010_uv = vec![512u16 << 6; 32 * 12];
        presenter.set_nv12_cpu_fallback(false);
        presenter
            .present_damage(&canvas, surface, surface, Some(5), None, None)
            .expect("p010 canvas gpu");
        let p010_gpu_res = presenter
            .composite_p010_overlay(
                &p010_y,
                32,
                &p010_uv,
                32,
                coded,
                crop,
                Nv12ColorSpace::Bt2020PqLimited,
                1000.0,
                overlay,
            )
            .expect("p010 gpu overlay");
        assert_ne!(p010_gpu_res.backend, Nv12ConvertBackend::CpuFallback);
        assert!(p010_gpu_res.zero_readback);
        let p010_gpu = presenter.readback_frame_bgra().expect("p010 gpu rb");

        // trigger automatic fallback flags and verify each reports its exact fallback reason
        for (mut flagged, expected_reason) in [
            (overlay, VideoOverlayFallback::CssFilter),
            (overlay, VideoOverlayFallback::Occluded),
            (overlay, VideoOverlayFallback::ScreenshotCapture),
        ] {
            match expected_reason {
                VideoOverlayFallback::CssFilter => flagged.has_filter = true,
                VideoOverlayFallback::Occluded => flagged.occluded = true,
                VideoOverlayFallback::ScreenshotCapture => flagged.screenshot_capture = true,
                _ => {}
            }
            presenter
                .present_damage(&canvas, surface, surface, Some(6), None, None)
                .expect("p010 canvas fallback");
            let fb = presenter
                .composite_p010_overlay(
                    &p010_y,
                    32,
                    &p010_uv,
                    32,
                    coded,
                    crop,
                    Nv12ColorSpace::Bt2020PqLimited,
                    1000.0,
                    flagged,
                )
                .expect("p010 fallback");
            assert_eq!(fb.backend, Nv12ConvertBackend::CpuFallback);
            assert!(!fb.zero_readback);
            assert_eq!(fb.fallback, Some(expected_reason));
            let fb_bgra = presenter.readback_frame_bgra().expect("p010 fb rb");
            let p010_diff = p010_gpu
                .iter()
                .zip(&fb_bgra)
                .map(|(a, b)| a.abs_diff(*b))
                .max()
                .unwrap_or(u8::MAX);
            assert!(
                p010_diff <= 2,
                "p010 overlay gpu vs {expected_reason:?} diff {p010_diff}"
            );
        }
    }

    #[test]
    fn headless_d3d11_warp_shared_nv12_and_p010_zero_readback_inline_overlay_composite() {
        use crate::video::{Nv12SurfaceInfo, VideoColorSpace};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
        };
        use windows::Win32::Graphics::Dxgi::{
            DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1,
        };
        use windows::core::PCWSTR;

        struct SharedCountingSurface {
            _texture: ID3D11Texture2D,
            handle: HANDLE,
            info: Nv12SurfaceInfo,
            cpu_bgra: Vec<u8>,
            reads: Arc<AtomicUsize>,
        }

        // safety: d3d11 texture and shared nt handle are owned exclusively by this test surface
        unsafe impl Send for SharedCountingSurface {}
        unsafe impl Sync for SharedCountingSurface {}

        impl Drop for SharedCountingSurface {
            fn drop(&mut self) {
                // safety: handle came from create_shared_handle and closes once on drop
                let _ = unsafe { CloseHandle(self.handle) };
            }
        }

        impl VideoSurface for SharedCountingSurface {
            fn shared_handle(&self) -> isize {
                self.handle.0 as isize
            }

            fn nv12_info(&self) -> Option<Nv12SurfaceInfo> {
                Some(self.info)
            }

            fn read(&self) -> Result<Vec<u8>, String> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(self.cpu_bgra.clone())
            }
        }

        let make_shared = |device: &ID3D11Device,
                           context: &ID3D11DeviceContext,
                           coded: (u32, u32),
                           format: DXGI_FORMAT,
                           bytes: &[u8],
                           pitch: u32,
                           space: VideoColorSpace,
                           cpu_bgra: Vec<u8>|
         -> Option<(Arc<dyn VideoSurface>, Arc<AtomicUsize>)> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: coded.0,
                Height: coded.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0
                    | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
                ..Default::default()
            };
            let mut tex = None;
            // safety: creates a shared keyed-mutex test texture on the warp device
            unsafe {
                device.CreateTexture2D(&desc, None, Some(&mut tex)).ok()?;
                let tex = tex?;
                let mutex: IDXGIKeyedMutex = tex.cast().ok()?;
                mutex.AcquireSync(0, u32::MAX).ok()?;
                context.UpdateSubresource(&tex, 0, None, bytes.as_ptr().cast(), pitch, 0);
                mutex.ReleaseSync(0).ok()?;
                let handle = tex
                    .cast::<IDXGIResource1>()
                    .ok()?
                    .CreateSharedHandle(
                        None,
                        DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                        PCWSTR::null(),
                    )
                    .ok()?;
                let reads = Arc::new(AtomicUsize::new(0));
                let surface: Arc<dyn VideoSurface> = Arc::new(SharedCountingSurface {
                    _texture: tex,
                    handle,
                    info: Nv12SurfaceInfo {
                        coded,
                        crop: [0, 0, coded.0, coded.1],
                        color_space: space,
                    },
                    cpu_bgra,
                    reads: reads.clone(),
                });
                Some((surface, reads))
            }
        };

        let surface_size = (64u32, 48u32);
        let mut presenter =
            HeadlessD3d11Presenter::new(surface_size.0, surface_size.1).expect("warp presenter");

        // create shared nv12 texture on warp device
        let coded = (16u32, 16u32);
        let y8 = vec![180u8; 16 * 16];
        let mut uv8 = vec![0u8; 16 * 8];
        for px in uv8.as_chunks_mut::<2>().0 {
            px[0] = 90;
            px[1] = 220;
        }
        let mut packed_nv12 = y8.clone();
        packed_nv12.extend_from_slice(&uv8);
        let crop = Nv12Rect {
            left: 0,
            top: 0,
            width: 16,
            height: 16,
        };
        let expected_nv12 =
            convert_nv12_to_bgra_cpu(&y8, 16, &uv8, 16, coded, crop, Nv12ColorSpace::Bt709Limited)
                .expect("cpu nv12");
        let (nv12_surface, nv12_reads) = make_shared(
            &presenter.0.device,
            &presenter.0.context,
            coded,
            DXGI_FORMAT_NV12,
            &packed_nv12,
            16,
            VideoColorSpace::Bt709Limited,
            expected_nv12.clone(),
        )
        .expect("warp supports shared keyed-mutex nv12");

        // hole-punched blue canvas with a 32x24 transparent video box at [16, 12, 48, 36]
        let mut hole_rgba = vec![0u8; 64 * 48 * 4];
        for y in 0..48usize {
            for x in 0..64usize {
                let at = (y * 64 + x) * 4;
                if (16..48).contains(&x) && (12..36).contains(&y) {
                    hole_rgba[at..at + 4].copy_from_slice(&[0, 0, 0, 0]);
                } else {
                    hole_rgba[at..at + 4].copy_from_slice(&[15, 30, 190, 255]);
                }
            }
        }
        let plane = Plane {
            node: crate::dom::Document::new().root(),
            size: (16, 16),
            bounds: [16, 12, 48, 36],
            origin: (16.0, 12.0),
            scale: (2.0, 1.5),
        };
        let empty_img = Arc::new(Image::new(16, 16));
        let planes = vec![(plane, empty_img, Some(nv12_surface.clone()))];

        // present two frames so both flip-model swapchain backbuffers receive the inline overlay
        presenter
            .0
            .present_with_damage(
                &hole_rgba,
                surface_size,
                surface_size,
                Some(1),
                None,
                None,
                &planes,
            )
            .expect("inline plane frame 1");
        presenter
            .0
            .present_with_damage(
                &hole_rgba,
                surface_size,
                surface_size,
                Some(1),
                None,
                None,
                &planes,
            )
            .expect("inline plane frame 2");
        assert_eq!(
            presenter.dcomp_plane_count(),
            0,
            "inline gpu overlay must not allocate extra directcomposition swapchains"
        );
        assert_eq!(presenter.inline_overlay_presents(), 2);
        assert_eq!(
            nv12_reads.load(Ordering::SeqCst),
            0,
            "inline gpu overlay must perform zero cpu surface reads"
        );
        let backbuf = presenter
            .readback_backbuffer_bgra()
            .expect("readback inline swapchain backbuffer");
        // border stays blue canvas bgra [190, 30, 15, 255]
        assert_eq!(&backbuf[0..4], &[190, 30, 15, 255]);
        // center inside hole matches expected nv12 color within 2 lsb
        let center_at = (24 * 64 + 32) * 4;
        for c in 0..3 {
            assert!(
                backbuf[center_at + c].abs_diff(expected_nv12[c]) <= 2,
                "channel {c}: got {}, expected {}",
                backbuf[center_at + c],
                expected_nv12[c]
            );
        }
        assert_eq!(backbuf[center_at + 3], 255);

        // removing planes scrubs stale video pixels off both flip-model backbuffers
        let solid_rgba = [15u8, 30, 190, 255].repeat(64 * 48);
        presenter
            .0
            .present_with_damage(
                &solid_rgba,
                surface_size,
                surface_size,
                Some(2),
                None,
                None,
                &[],
            )
            .expect("clear planes 1");
        presenter
            .0
            .present_with_damage(
                &solid_rgba,
                surface_size,
                surface_size,
                Some(3),
                Some(2),
                Some(&[[0, 0, 2, 2]]),
                &[],
            )
            .expect("clear planes 2");
        let clean_buf = presenter
            .readback_backbuffer_bgra()
            .expect("readback cleaned backbuffer");
        assert_eq!(&clean_buf[center_at..center_at + 4], &[190, 30, 15, 255]);

        // direct composite_video_surface_overlay zero-readback + automatic fallback verification
        let overlay = VideoOverlayRect::new([8.0, 8.0, 40.0, 32.0])
            .with_radii([6.0; 4])
            .with_opacity(0.8);
        presenter
            .present_damage(&solid_rgba, surface_size, surface_size, Some(4), None, None)
            .expect("solid canvas");
        let direct = presenter
            .composite_video_surface_overlay(&nv12_surface, overlay)
            .expect("direct shared nv12 overlay");
        assert_eq!(direct.backend, Nv12ConvertBackend::GpuNv12);
        assert!(direct.zero_readback);
        assert_eq!(direct.fallback, None);
        assert_eq!(nv12_reads.load(Ordering::SeqCst), 0);
        let direct_bgra = presenter.readback_frame_bgra().expect("direct rb");

        let mut filtered = overlay;
        filtered.has_filter = true;
        presenter
            .present_damage(&solid_rgba, surface_size, surface_size, Some(5), None, None)
            .expect("solid canvas 2");
        let fb = presenter
            .composite_video_surface_overlay(&nv12_surface, filtered)
            .expect("filtered fallback");
        assert_eq!(fb.backend, Nv12ConvertBackend::CpuFallback);
        assert!(!fb.zero_readback);
        assert_eq!(fb.fallback, Some(VideoOverlayFallback::CssFilter));
        assert_eq!(nv12_reads.load(Ordering::SeqCst), 1);
        let fb_bgra = presenter.readback_frame_bgra().expect("fb rb");
        let diff = direct_bgra
            .iter()
            .zip(&fb_bgra)
            .map(|(a, b)| a.abs_diff(*b))
            .max()
            .unwrap_or(u8::MAX);
        assert!(diff <= 2, "shared nv12 overlay gpu vs fallback diff {diff}");

        // verify shared 10-bit p010 surface composites directly on gpu with zero readback
        let y10 = vec![572u16 << 6; 16 * 16];
        let uv10 = vec![512u16 << 6; 16 * 8];
        let mut packed_p010 = Vec::with_capacity((y10.len() + uv10.len()) * 2);
        for &w in y10.iter().chain(&uv10) {
            packed_p010.extend_from_slice(&w.to_le_bytes());
        }
        let expected_p010 = convert_p010_to_bgra_cpu(
            &y10,
            16,
            &uv10,
            16,
            coded,
            crop,
            Nv12ColorSpace::Bt2020PqLimited,
            1000.0,
        )
        .expect("cpu p010");
        if let Some((p010_surface, p010_reads)) = make_shared(
            &presenter.0.device,
            &presenter.0.context,
            coded,
            DXGI_FORMAT_P010,
            &packed_p010,
            16 * 2,
            VideoColorSpace::Bt2020PqLimited,
            expected_p010,
        ) {
            presenter
                .present_damage(&solid_rgba, surface_size, surface_size, Some(6), None, None)
                .expect("solid canvas p010");
            let p010_res = presenter
                .composite_video_surface_overlay(&p010_surface, overlay)
                .expect("shared p010 overlay");
            assert_eq!(p010_res.backend, Nv12ConvertBackend::GpuP010);
            assert!(p010_res.zero_readback);
            assert_eq!(p010_res.fallback, None);
            assert_eq!(p010_reads.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn headless_d3d11_warp_waitable_latency_and_flicker_free_resize_dpi_preservation() {
        let mut presenter = HeadlessD3d11Presenter::new(16, 12).expect("warp presenter");
        assert!(presenter.frame_latency_waitable_active());
        assert_eq!(presenter.max_frame_latency(), Some(1));
        assert!(presenter.try_wait_frame_slot(0));
        presenter.set_edge([20, 40, 60]);

        // paint left half red and right half green at 16x12
        let mut rgba = vec![0u8; 16 * 12 * 4];
        for y in 0..12 {
            for x in 0..16 {
                let at = (y * 16 + x) * 4;
                if x < 8 {
                    rgba[at..at + 4].copy_from_slice(&[220, 30, 10, 255]);
                } else {
                    rgba[at..at + 4].copy_from_slice(&[20, 200, 40, 255]);
                }
            }
        }
        presenter
            .present_damage(&rgba, (16, 12), (16, 12), Some(1), None, None)
            .expect("initial frame");

        // 1:1 resize keeps top-left content crisp and fills newly exposed edge strips
        presenter.extend((24, 18)).expect("1:1 extend");
        assert_eq!(presenter.size(), (24, 18));
        assert!(presenter.frame_latency_waitable_active());
        let resized = presenter.readback_frame_bgra().expect("readback 1:1");
        let px = |buf: &[u8], w: usize, x: usize, y: usize| -> [u8; 4] {
            let at = (y * w + x) * 4;
            [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]
        };
        // preserved red & green inside original 16x12
        assert_eq!(px(&resized, 24, 3, 4), [10, 30, 220, 255]);
        assert_eq!(px(&resized, 24, 12, 4), [40, 200, 20, 255]);
        // exposed right and bottom strips hold swizzled edge [60, 40, 20, 255]
        assert_eq!(px(&resized, 24, 20, 4), [60, 40, 20, 255]);
        assert_eq!(px(&resized, 24, 4, 15), [60, 40, 20, 255]);

        // reset back to crisp 16x12 frame then simulate a 2x dpi transition to 32x24
        presenter
            .present_damage(&rgba, (16, 12), (16, 12), Some(2), None, None)
            .expect("reset 16x12");
        presenter
            .extend_scaled((32, 24), 2.0)
            .expect("2x dpi scaled extend");
        assert_eq!(presenter.size(), (32, 24));
        let dpi2x = presenter.readback_frame_bgra().expect("readback 2x dpi");
        // red half now spans x in 0..16 and green half spans x in 16..32 across full height
        assert_eq!(px(&dpi2x, 32, 4, 18), [10, 30, 220, 255]);
        assert_eq!(px(&dpi2x, 32, 26, 18), [40, 200, 20, 255]);

        // repeated detached presents must never block on the waitable latency handle
        let start = std::time::Instant::now();
        for rev in 3..8 {
            presenter
                .present_damage(&rgba, (16, 12), (16, 12), Some(rev), None, None)
                .expect("detached repeat present");
        }
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn host_gpu_warp_render_target_presents_through_headless_presenter() {
        use crate::host::{
            GpuAdapterOptions, GpuBackendKind, GpuBlendState, GpuLoadOp, GpuPrimitiveTopology,
            GpuRenderPassColorAttachment, GpuRenderPipelineDescriptor, GpuRenderProgram,
            GpuShaderSource, GpuStoreOp, GpuTextureDescriptor, GpuTextureDimension,
            GpuTextureFormat, GpuTextureUsage, HostGpu,
        };

        let adapter = HostGpu::request_adapter(&GpuAdapterOptions::warp()).expect("warp adapter");
        assert_eq!(adapter.info().backend, GpuBackendKind::D3d11Warp);
        let (device, queue) = adapter.request_device().expect("warp device");
        let rt = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("presenter-seam".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Rgba8Unorm,
                // omit COPY_SRC to prove zero-copy shared srv path never falls back to cpu readback
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rt");
        let shader = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [0.2, 0.6, 0.8, 1.0],
            )))
            .expect("shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: shader,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("pipeline");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit");

        let mut presenter = HeadlessD3d11Presenter::new(16, 16).expect("presenter");
        let path = presenter
            .present_gpu_texture(&device, rt, Some(1))
            .expect("present gpu texture");
        assert_eq!(path, GpuPresentPath::D3d11ZeroCopySrv);
        assert_eq!(presenter.zero_copy_gpu_presents(), 1);
        assert_eq!(presenter.last_plan_counts(), (0, 1, 0));
        let bgra = presenter.readback_frame_bgra().expect("readback");
        // presenter stores bgra8: expect b~=204, g~=153, r~=51, a=255
        let at = (8 * 16 + 8) * 4;
        assert!(bgra[at].abs_diff(204) <= 2, "{:?}", &bgra[at..at + 4]);
        assert!(bgra[at + 1].abs_diff(153) <= 2, "{:?}", &bgra[at..at + 4]);
        assert!(bgra[at + 2].abs_diff(51) <= 2, "{:?}", &bgra[at..at + 4]);
        assert_eq!(bgra[at + 3], 255);

        // verify bgra8 zero-copy shared srv presentation + dynamic resize on the same presenter
        let rt_bgra = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("presenter-seam-bgra".to_string()),
                width: 24,
                height: 20,
                format: GpuTextureFormat::Bgra8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rt bgra");
        let shader2 = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [0.9, 0.4, 0.1, 1.0],
            )))
            .expect("shader2");
        let pipe2 = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: shader2,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Bgra8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("pipeline2");
        let mut enc2 = device.create_command_encoder();
        {
            let mut pass = enc2.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt_bgra,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe2);
            pass.draw(3, 0);
        }
        queue.submit(&[enc2.finish()]).expect("submit2");
        let path2 = presenter
            .present_gpu_texture(&device, rt_bgra, Some(2))
            .expect("present bgra gpu texture");
        assert_eq!(path2, GpuPresentPath::D3d11ZeroCopySrv);
        assert_eq!(presenter.zero_copy_gpu_presents(), 2);
        let bgra2 = presenter.readback_frame_bgra().expect("readback2");
        let at2 = (10 * 24 + 12) * 4;
        assert!(bgra2[at2].abs_diff(26) <= 2, "{:?}", &bgra2[at2..at2 + 4]);
        assert!(
            bgra2[at2 + 1].abs_diff(102) <= 2,
            "{:?}",
            &bgra2[at2..at2 + 4]
        );
        assert!(
            bgra2[at2 + 2].abs_diff(230) <= 2,
            "{:?}",
            &bgra2[at2..at2 + 4]
        );
        assert_eq!(bgra2[at2 + 3], 255);

        // software gpu backend falls back through the cpu path
        let sw_adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("sw adapter");
        let (sw_dev, sw_q) = sw_adapter.request_device().expect("sw device");
        let sw_rt = sw_dev
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 12,
                height: 12,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("sw rt");
        let sw_sh = sw_dev
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [0.1, 0.8, 0.3, 1.0],
            )))
            .expect("sw sh");
        let sw_pipe = sw_dev
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: sw_sh,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("sw pipe");
        let mut sw_enc = sw_dev.create_command_encoder();
        {
            let mut pass = sw_enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: sw_rt,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(sw_pipe);
            pass.draw(3, 0);
        }
        sw_q.submit(&[sw_enc.finish()]).expect("sw submit");
        let sw_path = presenter
            .present_gpu_texture(&sw_dev, sw_rt, Some(3))
            .expect("present sw texture");
        assert_eq!(sw_path, GpuPresentPath::CpuFallback);
        let sw_bgra = presenter.readback_frame_bgra().expect("sw readback");
        let sw_at = (6 * 12 + 6) * 4;
        assert!(
            sw_bgra[sw_at].abs_diff(77) <= 2,
            "{:?}",
            &sw_bgra[sw_at..sw_at + 4]
        );
        assert!(
            sw_bgra[sw_at + 1].abs_diff(204) <= 2,
            "{:?}",
            &sw_bgra[sw_at..sw_at + 4]
        );
        assert!(
            sw_bgra[sw_at + 2].abs_diff(26) <= 2,
            "{:?}",
            &sw_bgra[sw_at..sw_at + 4]
        );
        assert_eq!(sw_bgra[sw_at + 3], 255);

        // multisampled and depth textures are rejected cleanly without mutating presenter state
        let msaa_rt = sw_dev
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa rt");
        assert!(
            presenter
                .present_gpu_texture(&sw_dev, msaa_rt, None)
                .is_err()
        );
        let depth_rt = sw_dev
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth24Plus,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("depth rt");
        assert!(
            presenter
                .present_gpu_texture(&sw_dev, depth_rt, None)
                .is_err()
        );
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn render_solid_canvas_frame(
        surface: &mut crate::host::gpu::GpuCanvasSurface,
        queue: &crate::host::GpuQueue,
        rgba: [f32; 4],
    ) -> crate::host::GpuTexture {
        let tex = surface.get_current_texture().expect("current texture");
        let device = surface.device();
        let sh = device
            .create_shader_module(crate::host::GpuShaderSource::Render(
                crate::host::GpuRenderProgram::FullscreenSolid(rgba),
            ))
            .expect("solid shader");
        let pipe = device
            .create_render_pipeline(&crate::host::GpuRenderPipelineDescriptor {
                label: None,
                module: sh,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: tex.format(),
                topology: crate::host::GpuPrimitiveTopology::TriangleList,
                blend: crate::host::GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("solid pipeline");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(crate::host::GpuRenderPassColorAttachment {
                texture: tex,
                resolve_target: None,
                load_op: crate::host::GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: crate::host::GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit canvas frame");
        tex
    }

    #[test]
    fn headless_d3d11_presenter_presents_gpu_canvas_surface_across_zero_copy_and_fallback() {
        use crate::host::{GpuAdapterOptions, GpuTextureFormat, HostGpu};

        let mut presenter = HeadlessD3d11Presenter::new(16, 16).expect("warp presenter");

        // d3d11 warp canvas surface presents via zero-copy shared srv and rotates slots
        let warp_adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::warp()).expect("warp adapter");
        let (warp_dev, warp_q) = warp_adapter.request_device().expect("warp device");
        let mut warp_surface = warp_dev.create_canvas_surface(Some("warp-canvas"));
        warp_surface
            .configure_default(16, 16)
            .expect("configure warp surface");
        assert_eq!(
            warp_surface.configuration().unwrap().format,
            GpuTextureFormat::Bgra8Unorm
        );
        // presenting before acquiring a frame fails without incrementing revision
        assert!(presenter.present_canvas_surface(&mut warp_surface).is_err());
        assert_eq!(warp_surface.frame_revision(), 0);

        let slot0 = render_solid_canvas_frame(&mut warp_surface, &warp_q, [0.9, 0.3, 0.1, 1.0]);
        let path0 = presenter
            .present_canvas_surface(&mut warp_surface)
            .expect("present warp slot 0");
        assert_eq!(path0, GpuPresentPath::D3d11ZeroCopySrv);
        assert_eq!(warp_surface.frame_revision(), 1);
        let bgra0 = presenter.readback_frame_bgra().expect("readback slot 0");
        let px0 = &bgra0[(8 * 16 + 8) * 4..(8 * 16 + 8) * 4 + 4];
        assert!(px0[0].abs_diff(26) <= 2 && px0[1].abs_diff(77) <= 2 && px0[2].abs_diff(230) <= 2);

        let slot1 = render_solid_canvas_frame(&mut warp_surface, &warp_q, [0.1, 0.7, 0.9, 1.0]);
        assert_ne!(slot0.id(), slot1.id());
        let path1 = presenter
            .present_canvas_surface(&mut warp_surface)
            .expect("present warp slot 1");
        assert_eq!(path1, GpuPresentPath::D3d11ZeroCopySrv);
        assert_eq!(warp_surface.frame_revision(), 2);
        let bgra1 = presenter.readback_frame_bgra().expect("readback slot 1");
        let px1 = &bgra1[(8 * 16 + 8) * 4..(8 * 16 + 8) * 4 + 4];
        assert!(px1[0].abs_diff(230) <= 2 && px1[1].abs_diff(179) <= 2 && px1[2].abs_diff(26) <= 2);

        // software canvas surface uses cpu fallback cleanly
        let sw_adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("sw adapter");
        let (sw_dev, sw_q) = sw_adapter.request_device().expect("sw device");
        let mut sw_surface = sw_dev.create_canvas_surface(Some("sw-canvas"));
        sw_surface
            .configure_default(12, 12)
            .expect("configure sw surface");
        let _ = render_solid_canvas_frame(&mut sw_surface, &sw_q, [0.2, 0.8, 0.4, 1.0]);
        let sw_path = presenter
            .present_canvas_surface(&mut sw_surface)
            .expect("present sw surface");
        assert_eq!(sw_path, GpuPresentPath::CpuFallback);
        assert_eq!(sw_surface.frame_revision(), 1);
        let sw_bgra = presenter.readback_frame_bgra().expect("sw readback");
        let spx = &sw_bgra[(6 * 12 + 6) * 4..(6 * 12 + 6) * 4 + 4];
        assert!(spx[0].abs_diff(102) <= 2 && spx[1].abs_diff(204) <= 2 && spx[2].abs_diff(51) <= 2);

        // opaque alpha mode forces readback alpha to 255 on both d3d11 zero-copy and cpu fallback
        // while premultiplied preserves source alpha
        let usage = crate::host::GpuTextureUsage::RENDER_ATTACHMENT
            | crate::host::GpuTextureUsage::COPY_SRC;
        for (surf, q, fmt, expect_path) in [
            (
                &mut warp_surface,
                &warp_q,
                GpuTextureFormat::Bgra8Unorm,
                GpuPresentPath::D3d11ZeroCopySrv,
            ),
            (
                &mut sw_surface,
                &sw_q,
                GpuTextureFormat::Rgba8Unorm,
                GpuPresentPath::CpuFallback,
            ),
        ] {
            surf.configure(crate::host::gpu::GpuCanvasConfiguration {
                width: 8,
                height: 8,
                format: fmt,
                usage,
                alpha_mode: crate::host::gpu::GpuCanvasAlphaMode::Opaque,
            })
            .expect("configure opaque");
            let _ = render_solid_canvas_frame(surf, q, [0.4, 0.2, 0.8, 0.25]);
            assert_eq!(
                presenter
                    .present_canvas_surface(surf)
                    .expect("opaque present"),
                expect_path
            );
            let op_bgra = presenter.readback_frame_bgra().expect("opaque readback");
            assert_eq!(op_bgra[(4 * 8 + 4) * 4 + 3], 255);

            surf.configure(crate::host::gpu::GpuCanvasConfiguration {
                width: 8,
                height: 8,
                format: fmt,
                usage,
                alpha_mode: crate::host::gpu::GpuCanvasAlphaMode::Premultiplied,
            })
            .expect("configure premul");
            let _ = render_solid_canvas_frame(surf, q, [0.2, 0.1, 0.2, 0.25]);
            assert_eq!(
                presenter
                    .present_canvas_surface(surf)
                    .expect("premul present"),
                expect_path
            );
            let pm_bgra = presenter.readback_frame_bgra().expect("premul readback");
            assert!(
                pm_bgra[(4 * 8 + 4) * 4 + 3].abs_diff(64) <= 2,
                "expected premultiplied alpha ~64, got {}",
                pm_bgra[(4 * 8 + 4) * 4 + 3]
            );
        }
    }
}
