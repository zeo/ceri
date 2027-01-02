use crate::bridge::Waker;
use crate::css::ColorScheme;
use crate::hashing::HashMap;
use crate::host::{
    EngineWorker, EngineWorkerEvent, Frame, InputEvent, KeyModifiers, PointerButton, RegionPress,
};
use crate::layout::Size;
use crate::navigation::{APP_ORIGIN, Browser, UserPreferences};
use softbuffer::{Context, Surface};
use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{
    DeviceEvent, DeviceId, ElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, EventLoop, EventLoopProxy, OwnedDisplayHandle};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{
    CursorGrabMode, CursorIcon, Fullscreen, ResizeDirection, Theme, UserAttentionType, Window,
    WindowId, WindowLevel,
};

type WindowSurface = Surface<OwnedDisplayHandle, Rc<Window>>;

const MAX_SOFTWARE_BUFFER_AGE: usize = 4;
const MAX_COMPOSITOR_DAMAGE_RECTS: usize = 16;

#[derive(Clone, Debug)]
struct PresentedFrameRecord {
    id: u64,
    boxes: Vec<[u32; 4]>,
}

#[derive(Clone, Debug, Default)]
struct SoftwareSurfaceState {
    surface_size: Option<(u32, u32)>,
    history_size: Option<(u32, u32)>,
    // newest presented frame at the back so double/triple buffered surfaces reuse dirty spans
    history: VecDeque<PresentedFrameRecord>,
}

impl SoftwareSurfaceState {
    fn is_same_frame(&self, id: u64, size: (u32, u32)) -> bool {
        self.history_size == Some(size) && self.history.back().is_some_and(|last| last.id == id)
    }

    fn invalidate_history(&mut self) {
        self.history.clear();
        self.history_size = None;
    }

    fn invalidate_all(&mut self) {
        self.surface_size = None;
        self.invalidate_history();
    }

    // advances the latest revision id without swapping buffers when clipped damage is empty
    fn skip_offscreen_damage(
        &mut self,
        revision_id: u64,
        damage: Option<&(u64, Vec<[u32; 4]>)>,
        canvas: (u32, u32),
        size: (u32, u32),
    ) -> bool {
        if self.history_size != Some(size) {
            return false;
        }
        let Some((base, boxes)) = damage else {
            return false;
        };
        if !expand_canvas_edge_damage(boxes, canvas, size).is_empty() {
            return false;
        }
        if let Some(last) = self.history.back_mut()
            && last.id == *base
        {
            last.id = revision_id;
            return true;
        }
        false
    }

    // computes (buffer copy spans, compositor damage rects) for single through quadruple buffering
    fn plan_damage(
        &self,
        revision_id: u64,
        damage: Option<&(u64, Vec<[u32; 4]>)>,
        canvas: (u32, u32),
        age: u8,
        size: (u32, u32),
    ) -> (Vec<[u32; 4]>, Vec<[u32; 4]>) {
        let _ = revision_id;
        let full = || {
            clip_box([0, 0, size.0, size.1], size)
                .into_iter()
                .collect::<Vec<_>>()
        };
        let present_boxes = match damage {
            Some((base, boxes))
                if self.history_size == Some(size)
                    && self.history.back().is_some_and(|last| last.id == *base) =>
            {
                let expanded = expand_canvas_edge_damage(boxes, canvas, size);
                cap_damage_rects(
                    coalesce_damage_boxes(&expanded, size),
                    MAX_COMPOSITOR_DAMAGE_RECTS,
                    size,
                )
            }
            _ => {
                let whole = full();
                return (whole.clone(), whole);
            }
        };
        let age = age as usize;
        if age == 0 || age > MAX_SOFTWARE_BUFFER_AGE || self.history.len() < age {
            return (full(), present_boxes);
        }
        if age == 1 {
            return (present_boxes.clone(), present_boxes);
        }
        let mut combined = Vec::with_capacity(present_boxes.len() + age * 2);
        combined.extend_from_slice(&present_boxes);
        // backbuffer holds the frame from `age` presents ago; replay the intervening deltas into it
        let start = self.history.len() - (age - 1);
        for record in self.history.iter().skip(start) {
            combined.extend_from_slice(&record.boxes);
        }
        let copy_boxes = cap_damage_rects(
            coalesce_damage_boxes(&combined, size),
            MAX_COMPOSITOR_DAMAGE_RECTS,
            size,
        );
        (copy_boxes, present_boxes)
    }

    #[cfg(test)]
    fn plan(
        &self,
        revision: crate::paint::Revision,
        age: u8,
        size: (u32, u32),
    ) -> (Vec<[u32; 4]>, Vec<[u32; 4]>) {
        let damage = revision
            .damage()
            .map(|(base, boxes)| (base, boxes.iter().collect::<Vec<_>>()));
        self.plan_damage(revision.id, damage.as_ref(), size, age, size)
    }

    fn record(&mut self, id: u64, size: (u32, u32), present_boxes: Vec<[u32; 4]>) {
        if self.history_size != Some(size) {
            self.history.clear();
            self.history_size = Some(size);
        }
        self.history.push_back(PresentedFrameRecord {
            id,
            boxes: present_boxes,
        });
        while self.history.len() > MAX_SOFTWARE_BUFFER_AGE {
            self.history.pop_front();
        }
    }

    // updates the latest presented revision id in place when a frame skips buffer swap
    fn advance_revision(&mut self, id: u64, size: (u32, u32)) {
        if self.history_size == Some(size)
            && let Some(last) = self.history.back_mut()
        {
            last.id = id;
        }
    }
}

// where a window's frames go: a software surface, a layered bitmap for undecorated transparent
// windows on windows, or a DirectComposition swapchain for decorated transparency or video
enum Output {
    #[cfg(target_os = "windows")]
    Composition(crate::presenter::Presenter),
    #[cfg(target_os = "windows")]
    Layered(LayeredSurface),
    Software(WindowSurface, SoftwareSurfaceState, Option<Frame>),
}

impl Output {
    fn composed(&self) -> bool {
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(_) => true,
            #[cfg(target_os = "windows")]
            Self::Layered(_) => false,
            Self::Software(..) => false,
        }
    }

    fn open(
        context: &mut SoftwareContext,
        window: &Rc<Window>,
        transparent: bool,
        decorations: bool,
    ) -> Result<Self, String> {
        #[cfg(not(target_os = "windows"))]
        let _ = (transparent, decorations);
        #[cfg(target_os = "windows")]
        if transparent {
            if !decorations {
                match LayeredSurface::new(window) {
                    Ok(layered) => return Ok(Self::Layered(layered)),
                    Err(error) => eprintln!("ceri: falling back to composition, {error}"),
                }
            }
            match Self::compose(window) {
                Ok(output) => return Ok(output),
                Err(error) => eprintln!("ceri: drawing in software, {error}"),
            }
        }
        Surface::new(context.get()?, window.clone())
            .map(|surface| Self::Software(surface, SoftwareSurfaceState::default(), None))
            .map_err(|error| format!("window surface creation failed: {error}"))
    }

    // a composition swapchain on the window, used directly for decorated transparency
    #[cfg(target_os = "windows")]
    fn compose(window: &Rc<Window>) -> Result<Self, String> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let size = window.inner_size();
        window
            .window_handle()
            .map_err(|error| error.to_string())
            .and_then(|handle| match handle.as_raw() {
                RawWindowHandle::Win32(handle) => {
                    crate::presenter::Presenter::new(handle.hwnd.get(), size.width, size.height)
                }
                _ => Err("the window has no Win32 handle".to_string()),
            })
            .map(Self::Composition)
    }

    #[cfg(target_os = "windows")]
    fn last_frame(&self) -> Option<Frame> {
        match self {
            Self::Composition(_) => None,
            Self::Layered(layered) => layered.last.clone(),
            Self::Software(_, _, last) => last.clone(),
        }
    }

    #[cfg(target_os = "windows")]
    fn sync_layered(&mut self) -> Result<(), String> {
        if let Self::Layered(layered) = self {
            layered.sync_style()?;
        }
        Ok(())
    }

    fn present(
        &mut self,
        frame: &Frame,
        damage: Option<&(u64, Vec<[u32; 4]>)>,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), String> {
        let revision_id = frame.canvas_revision();
        let canvas_size = (frame.canvas.width(), frame.canvas.height());
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => {
                if !frame.planes.is_empty() {
                    presenter.show_video();
                }
                presenter.set_edge(frame.background);
                let (base_revision, raw_boxes) = match damage {
                    Some((base, boxes)) => (Some(*base), Some(boxes.as_slice())),
                    None => (None, None),
                };
                presenter.present_with_damage(
                    frame.canvas.rgba_pixels(),
                    canvas_size,
                    (width.get(), height.get()),
                    Some(revision_id),
                    base_revision,
                    raw_boxes,
                    &frame.planes,
                )
            }
            #[cfg(target_os = "windows")]
            Self::Layered(layered) => layered.present(frame, damage, width, height),
            Self::Software(surface, state, last) => {
                let size = (width.get(), height.get());
                let has_planes = !frame.planes.is_empty();
                if !has_planes
                    && (state.is_same_frame(revision_id, size)
                        || state.skip_offscreen_damage(revision_id, damage, canvas_size, size))
                {
                    *last = Some(frame.clone());
                    return Ok(());
                }
                if state.surface_size != Some(size) {
                    if let Err(error) = surface.resize(width, height) {
                        state.invalidate_all();
                        return Err(format!("window surface resize failed: {error}"));
                    }
                    state.surface_size = Some(size);
                    state.invalidate_history();
                }
                let mut buffer = match surface.buffer_mut() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        state.invalidate_all();
                        return Err(format!("window surface buffer failed: {error}"));
                    }
                };
                let (copy_boxes, present_boxes) = if has_planes {
                    let whole = vec![[0, 0, size.0, size.1]];
                    (whole.clone(), whole)
                } else {
                    state.plan_damage(revision_id, damage, canvas_size, buffer.age(), size)
                };
                for changed in &copy_boxes {
                    present_frame(frame, size, *changed, &mut buffer);
                }
                let mut rects = Vec::with_capacity(present_boxes.len());
                for &[left, top, right, bottom] in &present_boxes {
                    if let (Some(columns), Some(rows)) =
                        (NonZeroU32::new(right - left), NonZeroU32::new(bottom - top))
                    {
                        rects.push(softbuffer::Rect {
                            x: left,
                            y: top,
                            width: columns,
                            height: rows,
                        });
                    }
                }
                if has_planes {
                    composite_planes_software(frame, size, &mut buffer);
                }
                if !rects.is_empty() {
                    if let Err(error) = buffer.present_with_damage(&rects) {
                        state.invalidate_all();
                        return Err(format!("window surface present failed: {error}"));
                    }
                    if has_planes {
                        state.invalidate_history();
                    } else {
                        state.record(revision_id, size, present_boxes);
                    }
                } else if !has_planes {
                    state.advance_revision(revision_id, size);
                }
                *last = Some(frame.clone());
                Ok(())
            }
        }
    }

    #[allow(dead_code)]
    fn present_canvas_surface(
        &mut self,
        surface: &mut crate::host::gpu::GpuCanvasSurface,
        background: [u8; 3],
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<u64, String> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => {
                presenter.set_edge(background);
                presenter.present_canvas_surface(surface)?;
                Ok(surface.frame_revision())
            }
            #[cfg(target_os = "windows")]
            Self::Layered(layered) => layered.present_canvas_surface(surface, width, height),
            Self::Software(soft_surface, state, _) => {
                let size = (width.get(), height.get());
                let next_rev = surface.frame_revision().wrapping_add(1).max(1);
                if state.surface_size != Some(size) {
                    if let Err(error) = soft_surface.resize(width, height) {
                        state.invalidate_all();
                        return Err(format!("window surface resize failed: {error}"));
                    }
                    state.surface_size = Some(size);
                    state.invalidate_history();
                }
                let mut buffer = match soft_surface.buffer_mut() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        state.invalidate_all();
                        return Err(format!("window surface buffer failed: {error}"));
                    }
                };
                state.invalidate_history();
                let presented_rev =
                    present_canvas_surface_to_xrgb(surface, size, background, &mut buffer)?;
                buffer
                    .present()
                    .map_err(|error| format!("window surface present failed: {error}"))?;
                state.record(next_rev, size, vec![[0, 0, size.0, size.1]]);
                Ok(presented_rev)
            }
        }
    }

    // presents a host-gpu texture via d3d11 shared srv, layered bgra, or software xrgb blit
    #[allow(dead_code)]
    fn present_gpu_texture(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        background: [u8; 3],
        width: NonZeroU32,
        height: NonZeroU32,
        revision_id: Option<u64>,
    ) -> Result<(), String> {
        self.present_gpu_texture_damage(
            device,
            texture,
            background,
            width,
            height,
            revision_id,
            None,
        )
    }

    // presents a host-gpu texture with optional dirty-rect damage tracking on software/shm paths
    #[allow(dead_code)]
    #[allow(clippy::too_many_arguments)]
    fn present_gpu_texture_damage(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        background: [u8; 3],
        width: NonZeroU32,
        height: NonZeroU32,
        revision_id: Option<u64>,
        damage: Option<&(u64, Vec<[u32; 4]>)>,
    ) -> Result<(), String> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => {
                presenter.set_edge(background);
                presenter
                    .present_gpu_texture(device, texture, revision_id)
                    .map(|_| ())
            }
            #[cfg(target_os = "windows")]
            Self::Layered(layered) => layered.present_gpu_texture(device, texture, width, height),
            Self::Software(surface, state, _) => {
                let size = (width.get(), height.get());
                let tex_size = (texture.width(), texture.height());
                if let Some(id) = revision_id
                    && state.is_same_frame(id, size)
                {
                    return Ok(());
                }
                if state.surface_size != Some(size) {
                    if let Err(error) = surface.resize(width, height) {
                        state.invalidate_all();
                        return Err(format!("window surface resize failed: {error}"));
                    }
                    state.surface_size = Some(size);
                    state.invalidate_history();
                }
                let mut buffer = match surface.buffer_mut() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        state.invalidate_all();
                        return Err(format!("window surface buffer failed: {error}"));
                    }
                };
                if let Some(id) = revision_id
                    && damage.is_some()
                {
                    let (copy_boxes, present_boxes) =
                        state.plan_damage(id, damage, tex_size, buffer.age(), size);
                    for &rect in &copy_boxes {
                        blit_gpu_texture_region_to_xrgb(
                            device,
                            texture,
                            size,
                            rect,
                            background,
                            &mut buffer,
                        )?;
                    }
                    let mut rects = Vec::with_capacity(present_boxes.len());
                    for &[left, top, right, bottom] in &present_boxes {
                        if let (Some(columns), Some(rows)) =
                            (NonZeroU32::new(right - left), NonZeroU32::new(bottom - top))
                        {
                            rects.push(softbuffer::Rect {
                                x: left,
                                y: top,
                                width: columns,
                                height: rows,
                            });
                        }
                    }
                    if !rects.is_empty() {
                        buffer
                            .present_with_damage(&rects)
                            .map_err(|error| format!("window surface present failed: {error}"))?;
                        state.record(id, size, present_boxes);
                    } else {
                        state.advance_revision(id, size);
                    }
                } else {
                    state.invalidate_history();
                    blit_gpu_texture_to_xrgb(device, texture, size, background, &mut buffer)?;
                    buffer
                        .present()
                        .map_err(|error| format!("window surface present failed: {error}"))?;
                    if let Some(id) = revision_id {
                        state.record(id, size, vec![[0, 0, size.0, size.1]]);
                    }
                }
                Ok(())
            }
        }
    }

    // a frame laid out for an earlier size, shown while the new size's frame is made: its
    // pixels where they fall inside the window, and past its edges the page's canvas colour
    // (or transparent on a layered window)
    fn present_stale(
        &mut self,
        frame: &Frame,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), String> {
        self.present_stale_scaled(frame, width, height, 1.0)
    }

    fn present_stale_scaled(
        &mut self,
        frame: &Frame,
        width: NonZeroU32,
        height: NonZeroU32,
        dpi_ratio: f32,
    ) -> Result<(), String> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => {
                let (columns, rows) = (width.get() as usize, height.get() as usize);
                let canvas = &frame.canvas;
                let pixels = canvas.rgba_pixels();
                let stride = canvas.bytes_per_row();
                let (canvas_columns, canvas_rows) =
                    (canvas.width() as usize, canvas.height() as usize);
                let [red, green, blue] = frame.background;
                let corner = [red, green, blue, 255];
                let mut padded = vec![0u8; columns * rows * 4];
                for (row, target) in padded.chunks_exact_mut(columns * 4).enumerate() {
                    let shared = if row < canvas_rows {
                        columns.min(canvas_columns)
                    } else {
                        0
                    };
                    if shared > 0 {
                        let source = &pixels[row * stride..row * stride + shared * 4];
                        target[..shared * 4].copy_from_slice(source);
                    }
                    for pixel in target[shared * 4..].as_chunks_mut::<4>().0 {
                        *pixel = corner;
                    }
                }
                presenter.present(
                    &padded,
                    (width.get(), height.get()),
                    (width.get(), height.get()),
                    None,
                    &frame.planes,
                )
            }
            #[cfg(target_os = "windows")]
            Self::Layered(layered) => layered.present_stale(frame, width, height),
            Self::Software(surface, state, _) => {
                let size = (width.get(), height.get());
                state.invalidate_history();
                if state.surface_size != Some(size) {
                    if let Err(error) = surface.resize(width, height) {
                        state.invalidate_all();
                        return Err(format!("window surface resize failed: {error}"));
                    }
                    state.surface_size = Some(size);
                }
                let mut buffer = match surface.buffer_mut() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        state.invalidate_all();
                        return Err(format!("window surface buffer failed: {error}"));
                    }
                };
                present_stale_software_scaled(frame, size, dpi_ratio, &mut buffer);
                if let Err(error) = buffer.present() {
                    state.invalidate_all();
                    return Err(format!("window surface present failed: {error}"));
                }
                Ok(())
            }
        }
    }

    // covers a window grown past its last frame or moved across dpi displays until a new frame arrives
    fn extend(&mut self, width: u32, height: u32, dpi_ratio: f32) -> Result<(), String> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => presenter.extend_scaled((width, height), dpi_ratio),
            #[cfg(target_os = "windows")]
            Self::Layered(layered) => layered.extend(width, height),
            Self::Software(_, _, last) => {
                let (Some(last), Some(width), Some(height)) = (
                    last.clone(),
                    NonZeroU32::new(width),
                    NonZeroU32::new(height),
                ) else {
                    return Ok(());
                };
                self.present_stale_scaled(&last, width, height, dpi_ratio)
            }
        }
    }

    // one colour over the whole window until its page paints
    fn fill(&mut self, rgb: [u8; 3], width: NonZeroU32, height: NonZeroU32) -> Result<(), String> {
        match self {
            // the presenter repeats a short canvas's last pixel to the surface edge
            #[cfg(target_os = "windows")]
            Self::Composition(presenter) => presenter.present(
                &[rgb[0], rgb[1], rgb[2], 255],
                (1, 1),
                (width.get(), height.get()),
                None,
                &[],
            ),
            #[cfg(target_os = "windows")]
            Self::Layered(_) => Ok(()),
            Self::Software(surface, state, _) => {
                let size = (width.get(), height.get());
                state.invalidate_history();
                if state.surface_size != Some(size) {
                    if let Err(error) = surface.resize(width, height) {
                        state.invalidate_all();
                        return Err(format!("window surface resize failed: {error}"));
                    }
                    state.surface_size = Some(size);
                }
                let mut buffer = match surface.buffer_mut() {
                    Ok(buffer) => buffer,
                    Err(error) => {
                        state.invalidate_all();
                        return Err(format!("window surface buffer failed: {error}"));
                    }
                };
                buffer.fill(u32::from(rgb[0]) << 16 | u32::from(rgb[1]) << 8 | u32::from(rgb[2]));
                if let Err(error) = buffer.present() {
                    state.invalidate_all();
                    return Err(format!("window surface present failed: {error}"));
                }
                Ok(())
            }
        }
    }
}

// per-pixel alpha transparency over a GDI DIB section and UpdateLayeredWindowIndirect, so
// undecorated transparent windows avoid loading Direct3D/DirectComposition unless video plays
#[cfg(target_os = "windows")]
struct LayeredSurface {
    hwnd: isize,
    dc: windows::Win32::Graphics::Gdi::HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    previous: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut u8,
    size: (u32, u32),
    presented: bool,
    shown: Option<(u64, (u32, u32))>,
    last: Option<Frame>,
}

#[cfg(target_os = "windows")]
impl LayeredSurface {
    fn new(window: &Rc<Window>) -> Result<Self, String> {
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, HBITMAP, HGDIOBJ};
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        let hwnd = match window
            .window_handle()
            .map_err(|error| error.to_string())?
            .as_raw()
        {
            RawWindowHandle::Win32(handle) => handle.hwnd.get(),
            _ => return Err("the window has no Win32 handle".to_string()),
        };
        ensure_layered_style(hwnd);
        // safety: creates a memory DC compatible with the screen, released in Drop
        let dc = unsafe { CreateCompatibleDC(None) };
        if dc.is_invalid() {
            return Err("layered memory DC creation failed".to_string());
        }
        Ok(Self {
            hwnd,
            dc,
            bitmap: HBITMAP::default(),
            previous: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            size: (0, 0),
            presented: false,
            shown: None,
            last: None,
        })
    }

    fn resize(&mut self, width: u32, height: u32) -> Result<bool, String> {
        use windows::Win32::Graphics::Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, DeleteObject,
            SelectObject,
        };

        if self.size == (width, height) && !self.bits.is_null() {
            return Ok(false);
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                // negative height selects a top-down DIB matching canvas row order
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        // safety: info describes a valid 32-bit top-down DIB and out pointer lives across the call
        let bitmap =
            unsafe { CreateDIBSection(Some(self.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .map_err(|error| format!("layered bitmap creation failed: {error}"))?;
        if bits.is_null() {
            // safety: bitmap is not selected into any DC
            unsafe {
                let _ = DeleteObject(bitmap.into());
            }
            return Err("layered bitmap returned no pixels".to_string());
        }
        // safety: swaps the DIB into self.dc and deletes any previous DIB owned by this surface
        unsafe {
            let replaced = SelectObject(self.dc, bitmap.into());
            if self.bitmap.is_invalid() {
                self.previous = replaced;
            } else {
                let _ = DeleteObject(self.bitmap.into());
            }
            std::ptr::write_bytes(bits.cast::<u8>(), 0, width as usize * height as usize * 4);
        }
        self.bitmap = bitmap;
        self.bits = bits.cast();
        self.size = (width, height);
        self.shown = None;
        self.presented = false;
        Ok(true)
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        let len = self.size.0 as usize * self.size.1 as usize * 4;
        // safety: bits points to a live width * height * 4 DIB section owned by self.bitmap
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn commit(&mut self, dirty: Option<[u32; 4]>) -> Result<(), String> {
        use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
        use windows::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, HDC};
        use windows::Win32::UI::WindowsAndMessaging::{
            ULW_ALPHA, UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect,
        };

        if ensure_layered_style(self.hwnd) {
            self.presented = false;
        }
        let full = !self.presented || dirty.is_none();
        let size = SIZE {
            cx: self.size.0 as i32,
            cy: self.size.1 as i32,
        };
        let source = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let rect = dirty.map(|[left, top, right, bottom]| RECT {
            left: left as i32,
            top: top as i32,
            right: right as i32,
            bottom: bottom as i32,
        });
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: std::ptr::null(),
            psize: &size,
            hdcSrc: self.dc,
            pptSrc: &source,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: if full {
                std::ptr::null()
            } else {
                rect.as_ref().map_or(std::ptr::null(), std::ptr::from_ref)
            },
        };
        // safety: info and all pointers inside it stay live across the call, and self.dc holds a
        // 32-bit DIB of `size`
        let ok = unsafe { UpdateLayeredWindowIndirect(HWND(self.hwnd as *mut _), &info) }.as_bool();
        if !ok {
            return Err(format!(
                "layered window update failed: {}",
                windows::core::Error::from_thread()
            ));
        }
        self.presented = true;
        Ok(())
    }

    // winit overwrites GWL_EXSTYLE on window flag changes, stripping WS_EX_LAYERED when
    // click-through is off; re-applying it discards the layered surface so the DIB is recommitted
    fn sync_style(&mut self) -> Result<(), String> {
        if ensure_layered_style(self.hwnd) {
            self.presented = false;
            if !self.bits.is_null() && self.size.0 > 0 && self.size.1 > 0 {
                self.commit(None)?;
            }
        }
        Ok(())
    }

    // leaves UpdateLayeredWindow mode before attaching a DirectComposition target for video
    fn release_for_composition(&self, click_through: bool) {
        use windows::Win32::Foundation::{COLORREF, HWND};
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongW, LWA_ALPHA, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPos,
            WS_EX_LAYERED, WS_EX_TRANSPARENT,
        };

        let hwnd = HWND(self.hwnd as *mut _);
        // safety: hwnd belongs to the live window on this thread
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let cleared = style & !WS_EX_LAYERED.0;
            SetWindowLongW(hwnd, GWL_EXSTYLE, cleared as i32);
            if click_through {
                SetWindowLongW(
                    hwnd,
                    GWL_EXSTYLE,
                    (cleared | WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as i32,
                );
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    fn present(
        &mut self,
        frame: &Frame,
        damage: Option<&(u64, Vec<[u32; 4]>)>,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), String> {
        let size = (width.get(), height.get());
        let revision_id = frame.canvas_revision();
        let canvas_size = (frame.canvas.width(), frame.canvas.height());
        let has_planes = !frame.planes.is_empty();
        if !has_planes
            && self.shown == Some((revision_id, size))
            && self.presented
            && has_layered_style(self.hwnd)
        {
            return Ok(());
        }
        let resized = self.resize(size.0, size.1)?;
        let boxes = if has_planes {
            vec![[0, 0, size.0, size.1]]
        } else {
            damage_boxes_from_damage(damage, self.shown, !resized, canvas_size, size)
        };
        let mut dirty: Option<[u32; 4]> = None;
        for changed in boxes {
            pack_layered_frame(frame, size, changed, self.pixels_mut());
            dirty = Some(match dirty {
                Some(all) => [
                    all[0].min(changed[0]),
                    all[1].min(changed[1]),
                    all[2].max(changed[2]),
                    all[3].max(changed[3]),
                ],
                None => changed,
            });
        }
        if has_planes {
            composite_planes_layered(frame, size, self.pixels_mut());
            self.commit(None)?;
        } else if let Some(changed) = dirty {
            let whole = changed == [0, 0, size.0, size.1];
            self.commit((!whole).then_some(changed))?;
        } else if !self.presented {
            self.commit(None)?;
        }
        self.shown = (!has_planes).then_some((revision_id, size));
        self.last = Some(frame.clone());
        Ok(())
    }

    fn present_stale(
        &mut self,
        frame: &Frame,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), String> {
        let size = (width.get(), height.get());
        self.shown = None;
        self.resize(size.0, size.1)?;
        pack_layered_frame(frame, size, [0, 0, size.0, size.1], self.pixels_mut());
        self.commit(None)
    }

    fn extend(&mut self, width: u32, height: u32) -> Result<(), String> {
        let (Some(last), Some(width), Some(height)) = (
            self.last.clone(),
            NonZeroU32::new(width),
            NonZeroU32::new(height),
        ) else {
            return Ok(());
        };
        self.present_stale(&last, width, height)
    }

    #[allow(dead_code)]
    fn present_gpu_texture(
        &mut self,
        device: &crate::host::GpuDevice,
        texture: crate::host::GpuTexture,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<(), String> {
        let size = (width.get(), height.get());
        self.shown = None;
        self.resize(size.0, size.1)?;
        blit_gpu_texture_to_premultiplied_bgra(device, texture, size, self.pixels_mut())?;
        self.commit(None)
    }

    #[allow(dead_code)]
    fn present_canvas_surface(
        &mut self,
        surface: &mut crate::host::gpu::GpuCanvasSurface,
        width: NonZeroU32,
        height: NonZeroU32,
    ) -> Result<u64, String> {
        let size = (width.get(), height.get());
        self.shown = None;
        self.resize(size.0, size.1)?;
        let rev = present_canvas_surface_to_premultiplied_bgra(surface, size, self.pixels_mut())?;
        self.commit(None)?;
        Ok(rev)
    }
}

#[cfg(target_os = "windows")]
impl Drop for LayeredSurface {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, SelectObject};
        // safety: restores the stock bitmap before deleting our DIB and memory DC
        unsafe {
            if !self.dc.is_invalid() {
                if !self.previous.is_invalid() {
                    SelectObject(self.dc, self.previous);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(self.bitmap.into());
                }
                let _ = DeleteDC(self.dc);
            }
        }
    }
}

#[cfg(target_os = "windows")]
fn has_layered_style(hwnd: isize) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, WS_EX_LAYERED, WS_EX_WINDOWEDGE,
        WS_OVERLAPPEDWINDOW, WS_POPUP,
    };
    let hwnd = HWND(hwnd as *mut _);
    // safety: reads window style bits on a live window handle owned by this thread
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        (style & WS_OVERLAPPEDWINDOW.0) == 0
            && (style & WS_POPUP.0) != 0
            && (ex & WS_EX_LAYERED.0) != 0
            && (ex & WS_EX_WINDOWEDGE.0) == 0
    }
}

// enforces WS_POPUP + WS_EX_LAYERED without frame bits that cause classic border artifacts over
// UpdateLayeredWindow surfaces; returns true if either style changed
#[cfg(target_os = "windows")]
fn ensure_layered_style(hwnd: isize) -> bool {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW, SetWindowPos, WS_EX_LAYERED, WS_EX_WINDOWEDGE,
        WS_OVERLAPPEDWINDOW, WS_POPUP,
    };
    let hwnd = HWND(hwnd as *mut _);
    // safety: updates window style bits on a live window handle owned by this thread
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let wanted_style = (style & !WS_OVERLAPPEDWINDOW.0) | WS_POPUP.0;
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let wanted_ex = (ex & !WS_EX_WINDOWEDGE.0) | WS_EX_LAYERED.0;
        let changed = style != wanted_style || ex != wanted_ex;
        if style != wanted_style {
            SetWindowLongW(hwnd, GWL_STYLE, wanted_style as i32);
        }
        if ex != wanted_ex {
            SetWindowLongW(hwnd, GWL_EXSTYLE, wanted_ex as i32);
        }
        if changed {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
        changed
    }
}

// sizes and positions are logical pixels unless a field says otherwise
#[derive(Clone, Debug)]
pub struct WindowConfig {
    // names the window to commands, capabilities and events; unique among open windows
    pub label: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub minimum_width: u32,
    pub minimum_height: u32,
    pub maximum_size: Option<(u32, u32)>,
    // from the desktop origin; the window is centred on the primary monitor without one
    pub position: Option<(i32, i32)>,
    pub start_url: String,
    // square RGBA pixels for the window and taskbar icon
    pub icon: Option<(Vec<u8>, u32)>,
    // where the window position, size and maximized state are remembered between launches
    pub geometry_path: Option<PathBuf>,
    // without decorations the page draws its own title bar, with app-region areas to drag it
    pub decorations: bool,
    pub resizable: bool,
    pub visible: bool,
    pub maximized: bool,
    pub fullscreen: bool,
    pub always_on_top: bool,
    // only Windows has a taskbar a window can leave
    pub skip_taskbar: bool,
    // the desktop shows wherever the page paints nothing, once the page clears the
    // backgrounds of its html and body
    pub transparent: bool,
    // the drop shadow Windows gives a window without decorations
    pub shadow: bool,
    // whether the window takes the keyboard when it opens
    pub focused: bool,
    // pointer input goes to whatever is beneath the window
    pub click_through: bool,
    // screen capture shows the window blank, on Windows and macOS
    pub content_protected: bool,
    // shown from the moment the window opens until its page paints
    pub background: [u8; 3],
    // the desktop entry the window belongs to on linux, as its wayland app_id and x11 class
    pub app_id: Option<String>,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            label: "main".to_string(),
            title: "Ceri".to_string(),
            width: 1120,
            height: 720,
            minimum_width: 480,
            minimum_height: 320,
            maximum_size: None,
            position: None,
            start_url: format!("{APP_ORIGIN}/"),
            icon: None,
            geometry_path: None,
            decorations: true,
            resizable: true,
            visible: true,
            maximized: false,
            fullscreen: false,
            always_on_top: false,
            skip_taskbar: false,
            transparent: false,
            shadow: true,
            focused: true,
            click_through: false,
            content_protected: false,
            background: [255, 255, 255],
            app_id: None,
        }
    }
}

// physical pixels, the normal bounds even while the window is maximized
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WindowGeometry {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

impl WindowGeometry {
    fn read(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let mut parts = text.split_whitespace();
        let mut next = || parts.next()?.parse::<i64>().ok();
        let (x, y, width, height) = (next()?, next()?, next()?, next()?);
        let maximized = next() == Some(1);
        if !(64..=32_768).contains(&width) || !(64..=32_768).contains(&height) {
            return None;
        }
        Some(Self {
            x: x.clamp(-32_768, 32_768) as i32,
            y: y.clamp(-32_768, 32_768) as i32,
            width: width as u32,
            height: height as u32,
            maximized,
        })
    }

    fn write(&self, path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(
            path,
            format!(
                "{} {} {} {} {}",
                self.x,
                self.y,
                self.width,
                self.height,
                u8::from(self.maximized)
            ),
        );
    }

    // a window is only put back where some monitor still shows the start of its title bar
    fn visible_on(&self, monitors: &[Monitor]) -> bool {
        monitors.iter().any(|monitor| {
            let (x, y) = (
                i64::from(self.x) + (60.0 * monitor.scale) as i64,
                i64::from(self.y) + (10.0 * monitor.scale) as i64,
            );
            let (left, top) = (i64::from(monitor.position.0), i64::from(monitor.position.1));
            (left..left + i64::from(monitor.size.0)).contains(&x)
                && (top..top + i64::from(monitor.size.1)).contains(&y)
        })
    }
}

// a display, in physical pixels
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Monitor {
    pub name: Option<String>,
    pub position: (i32, i32),
    pub size: (u32, u32),
    pub scale: f64,
    // the display new windows open on
    pub primary: bool,
    // the position and size of what a taskbar or dock leaves free, the whole display where
    // the platform does not say
    pub work_area: ((i32, i32), (u32, u32)),
}

// the platform's own handle for a window, for native code an app runs beside the page
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeHandle {
    Win32 { hwnd: isize },
    Xlib { window: u64 },
    Xcb { window: u32 },
    Wayland { surface: usize },
    // the NSView the page is drawn in
    AppKit { view: usize },
}

// what an open window looks like right now; position and size are physical pixels
#[derive(Clone, Debug, PartialEq)]
pub struct WindowState {
    pub position: (i32, i32),
    pub size: (u32, u32),
    pub scale: f64,
    pub zoom: f32,
    pub maximized: bool,
    pub minimized: bool,
    pub fullscreen: bool,
    pub focused: bool,
    pub visible: bool,
    pub handle: Option<NativeHandle>,
}

// sizes and positions are logical pixels
#[derive(Clone, Debug, PartialEq)]
pub enum WindowAction {
    Show,
    Hide,
    // shows, restores from the taskbar and brings the window to the front
    Focus,
    Minimize,
    Unminimize,
    Maximize,
    Unmaximize,
    ToggleMaximize,
    Fullscreen(bool),
    Title(String),
    Size(u32, u32),
    // the same in the display's own pixels, for a host that measured the page in them
    PhysicalSize(u32, u32),
    // the least the user can shrink the window to, as minimum_width and minimum_height
    MinimumSize(u32, u32),
    Position(i32, i32),
    Center,
    AlwaysOnTop(bool),
    SkipTaskbar(bool),
    ClickThrough(bool),
    ContentProtected(bool),
    // scales the page like a browser's zoom, from a quarter to five times
    Zoom(f32),
    RequestAttention,
    // moves or resizes the window with the pointer from a press the page received; a press
    // already over when the loop gets here ends at once
    Drag,
    ResizeDrag(ResizeDirection),
    // a close the user or app asks for goes to the page, which closes with Destroy unless
    // one of its listeners refuses
    InterceptClose(bool),
    Destroy,
}

// what the loop publishes for other threads to read without waiting on it
#[derive(Default)]
struct Published {
    windows: BTreeMap<String, WindowState>,
    monitors: Vec<Monitor>,
    // windows asked for that the loop has not opened yet
    opening: usize,
}

// opens and closes windows and passes events between them, from any thread
#[derive(Clone)]
pub struct WindowControl {
    proxy: EventLoopProxy<Request>,
    published: Arc<Mutex<Published>>,
}

enum Request {
    // a worker has events to poll
    Wake,
    // a closed window's worker has finished exiting, so main-thread caches can trim if idle
    Trim,
    // a background thread finished preparing directcomposition for a window's first video
    #[cfg(target_os = "windows")]
    Composed(
        WindowId,
        Result<crate::presenter::PreparedPresenter, String>,
    ),
    Open(Box<WindowConfig>),
    Close(String),
    Act(String, WindowAction),
    // an event for every window's listeners, or for one window's
    Emit {
        target: Option<String>,
        name: String,
        payload: String,
    },
    Run(Box<dyn FnOnce() + Send>),
    Exit,
}

impl WindowControl {
    // opens a window, or focuses the open one with the same label
    pub fn open(&self, config: WindowConfig) {
        self.published().opening += 1;
        if self
            .proxy
            .send_event(Request::Open(Box::new(config)))
            .is_err()
        {
            self.published().opening -= 1;
        }
    }

    // asks the window to close, as its close button does
    pub fn close(&self, label: &str) {
        let _ = self.proxy.send_event(Request::Close(label.to_string()));
    }

    pub fn act(&self, label: &str, action: WindowAction) {
        let _ = self
            .proxy
            .send_event(Request::Act(label.to_string(), action));
    }

    pub fn emit(&self, target: Option<&str>, name: &str, payload: &str) {
        let _ = self.proxy.send_event(Request::Emit {
            target: target.map(str::to_string),
            name: name.to_string(),
            payload: payload.to_string(),
        });
    }

    // runs a task on the loop's thread, which owns the native windows, for platform calls that
    // have to come from it, such as an OLE drag on Windows
    pub fn run_on_loop(&self, task: impl FnOnce() + Send + 'static) {
        let _ = self.proxy.send_event(Request::Run(Box::new(task)));
    }

    // closes every window without asking and ends the loop
    pub fn exit(&self) {
        let _ = self.proxy.send_event(Request::Exit);
    }

    pub fn state(&self, label: &str) -> Option<WindowState> {
        self.published().windows.get(label).cloned()
    }

    pub fn labels(&self) -> Vec<String> {
        self.published().windows.keys().cloned().collect()
    }

    pub fn monitors(&self) -> Vec<Monitor> {
        self.published().monitors.clone()
    }

    fn published(&self) -> std::sync::MutexGuard<'_, Published> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn waker(&self) -> Waker {
        let proxy = self.proxy.clone();
        Arc::new(move || {
            let _ = proxy.send_event(Request::Wake);
        })
    }

    fn trim_waker(&self) -> Waker {
        let proxy = self.proxy.clone();
        Arc::new(move || {
            let _ = proxy.send_event(Request::Trim);
        })
    }
}

// what a window's browser is built with
pub struct WindowContext {
    pub label: String,
    pub control: WindowControl,
}

pub type StartedHook = Box<dyn FnOnce(&WindowControl)>;
pub type CloseHook = Box<dyn FnMut(&WindowControl, &str) -> bool>;
pub type ClosedHook = Box<dyn FnMut(&WindowControl, &str)>;
pub type DropHook = Box<dyn FnMut(&WindowControl, &str, &[PathBuf])>;

pub trait WindowAccessibility: Send + Sync {
    fn rebind(&self, shared: Arc<crate::host::SharedAccessibility>);
    fn sync_focus(&self);
    fn update_bounds(&self, position: (i32, i32), size: (u32, u32), scale: f64);
    fn update_title(&self, title: &str);
    fn close(&self);
}

pub type AccessibilityHook = Box<
    dyn Fn(
        &str,
        &str,
        Option<NativeHandle>,
        Arc<crate::host::SharedAccessibility>,
    ) -> Option<Box<dyn WindowAccessibility>>,
>;

// the app's part in the loop; every hook runs on the loop's thread
#[derive(Default)]
pub struct Lifecycle {
    // keeps the loop running with no window open, for an app that lives in the tray
    pub keep_running: bool,
    // once the loop runs and the first windows are open
    pub started: Option<StartedHook>,
    // whether a window its user or app asked to close may close
    pub close_requested: Option<CloseHook>,
    pub closed: Option<ClosedHook>,
    // a window is open and its state, native handle included, can be read by its label
    pub opened: Option<ClosedHook>,
    // files let go over a window, before its page hears of them
    pub dropped: Option<DropHook>,
    // after the last window has gone, before run returns
    pub exiting: Option<Box<dyn FnOnce()>>,
    // fills in what a window's config leaves to the app, for launch windows and later ones alike
    pub prepare: Option<Box<dyn Fn(WindowConfig) -> WindowConfig>>,
    // optional platform accessibility bridge attached per opened window
    pub accessibility: Option<AccessibilityHook>,
}

// runs windows until the last one closes; the factory builds each window's browser on that
// window's own engine thread
pub fn run<F>(windows: Vec<WindowConfig>, factory: F) -> Result<(), String>
where
    F: Fn(&WindowContext) -> Result<Browser, String> + Send + Clone + 'static,
{
    run_with(windows, factory, Lifecycle::default())
}

pub fn run_with<F>(
    windows: Vec<WindowConfig>,
    factory: F,
    lifecycle: Lifecycle,
) -> Result<(), String>
where
    F: Fn(&WindowContext) -> Result<Browser, String> + Send + Clone + 'static,
{
    if windows.is_empty() && !lifecycle.keep_running && lifecycle.started.is_none() {
        return Err("an app needs at least one window".to_string());
    }
    let event_loop = EventLoop::<Request>::with_user_event()
        .build()
        .map_err(|error| error.to_string())?;
    let control = WindowControl {
        proxy: event_loop.create_proxy(),
        published: Arc::default(),
    };
    let context = SoftwareContext {
        display: event_loop.owned_display_handle(),
        context: None,
    };
    let mut app = App {
        context,
        factory,
        control,
        startup: Some(windows),
        windows: HashMap::default(),
        leaving: Vec::new(),
        lifecycle,
        #[cfg(target_os = "windows")]
        had_window: false,
        #[cfg(target_os = "windows")]
        tsf_suspended: false,
    };
    event_loop
        .run_app(&mut app)
        .map_err(|error| error.to_string())
}

// created on first software window open and dropped once no window stays open
struct SoftwareContext {
    display: OwnedDisplayHandle,
    context: Option<Context<OwnedDisplayHandle>>,
}

impl SoftwareContext {
    fn get(&mut self) -> Result<&Context<OwnedDisplayHandle>, String> {
        if self.context.is_none() {
            self.context =
                Some(Context::new(self.display.clone()).map_err(|error| error.to_string())?);
        }
        Ok(self.context.as_ref().expect("context was just created"))
    }

    fn clear(&mut self) {
        self.context = None;
    }
}

struct App<F> {
    context: SoftwareContext,
    factory: F,
    control: WindowControl,
    // the windows to open once the loop starts
    startup: Option<Vec<WindowConfig>>,
    windows: HashMap<WindowId, AppWindow>,
    // the engines of closed windows, each true until it has ended
    leaving: Vec<Arc<AtomicBool>>,
    lifecycle: Lifecycle,
    #[cfg(target_os = "windows")]
    had_window: bool,
    #[cfg(target_os = "windows")]
    tsf_suspended: bool,
}

type Spawn = Rc<dyn Fn(Size, Option<String>) -> Result<EngineWorker, String>>;

struct PendingFrame {
    frame: Frame,
    // chained (base_revision, rects) preserved across coalesced frames before redraw
    damage: Option<(u64, Vec<[u32; 4]>)>,
}

impl PendingFrame {
    fn replace(slot: &mut Option<Self>, next: Frame) {
        let next_damage = next.damage_rects();
        let coalesced = match slot.take() {
            Some(prev)
                if prev.frame.viewport == next.viewport
                    && prev.frame.canvas.width() == next.canvas.width()
                    && prev.frame.canvas.height() == next.canvas.height() =>
            {
                if next.canvas_revision() == prev.frame.canvas_revision() {
                    prev.damage
                } else if let (Some((prev_base, mut rects)), Some((next_base, next_rects))) =
                    (prev.damage, next_damage.clone())
                    && next_base == prev.frame.canvas_revision()
                {
                    rects.extend(next_rects);
                    let canvas_size = (next.canvas.width(), next.canvas.height());
                    Some((prev_base, coalesce_damage_boxes(&rects, canvas_size)))
                } else {
                    next_damage
                }
            }
            _ => next_damage,
        };
        *slot = Some(Self {
            frame: next,
            damage: coalesced,
        });
    }
}

// a window's place on the desktop, in physical pixels
type Place = (Option<PhysicalPosition<i32>>, PhysicalSize<u32>);

struct AppWindow {
    config: WindowConfig,
    // starts this window's engine, showing the recovery document with a reason
    spawn: Spawn,
    restarts: u8,
    worker: EngineWorker,
    navigation_pending: bool,
    render_request: Option<u64>,
    latest_frame: Option<PendingFrame>,
    // input the worker's queue had no room for, in order, sent as it frees up; pressing,
    // releasing and typing are never dropped while a long task keeps the page busy
    backlog: std::collections::VecDeque<InputEvent>,
    applied_title: Option<String>,
    // the fullscreen the page last asked for, so only its changes move the window
    page_fullscreen: bool,
    pointer_locked: bool,
    applied_cursor: Option<crate::css::Cursor>,
    viewport: Size,
    // the monitor's scale times the page zoom
    scale: f32,
    // pending scale ratio between a dpi change and its matching resize event
    pending_dpi_scale: Option<f32>,
    // the display's refresh rate in millihertz, once the engine was told
    refresh_rate: Option<u32>,
    // the last display the page was told of
    display: Option<InputEvent>,
    page_shown: bool,
    zoom: f32,
    // dropped before the native window so surfaces and uia subclass release before destroywindow
    output: Option<Output>,
    #[cfg(target_os = "windows")]
    uia: Option<crate::host::uia::WindowUiaBridge>,
    a11y: Option<AccessibilityGuard>,
    window: Option<Rc<Window>>,
    handle: Option<NativeHandle>,
    cursor: (f32, f32),
    cursor_inside: bool,
    // buttons the page saw go down and not yet up
    pressed: Vec<PointerButton>,
    // the resize edge under the pointer of a window without decorations
    edge: Option<ResizeDirection>,
    normal: Option<WindowGeometry>,
    // the outer frame on macos and whether the window was maximized in it
    zoomed: std::cell::Cell<Option<(Place, bool)>>,
    modifiers: ModifiersState,
    preferences: UserPreferences,
    // files are being held over the window, and the ones let go since the page last heard
    hovering: bool,
    // the files held over the window, and where the page last heard they were
    held: Vec<PathBuf>,
    held_at: Option<(f32, f32)>,
    dropped: Vec<PathBuf>,
    ime_composing: bool,
    applied_ime_area: Option<([i32; 2], [u32; 2])>,
    published: Arc<Mutex<Published>>,
    closing: bool,
    intercept_close: bool,
    // whether the page has answered the last question if it may be closed
    close_answered: Option<Arc<AtomicBool>>,
    #[cfg(target_os = "windows")]
    click_through: bool,
    proxy: EventLoopProxy<Request>,
    #[cfg(target_os = "windows")]
    composing: bool,
    #[cfg(target_os = "windows")]
    compose_failed: bool,
}

impl<F> App<F>
where
    F: Fn(&WindowContext) -> Result<Browser, String> + Send + Clone + 'static,
{
    fn open(&mut self, event_loop: &ActiveEventLoop, config: WindowConfig) {
        let config = match &self.lifecycle.prepare {
            Some(prepare) => prepare(config),
            None => config,
        };
        if let Some(open) = self
            .windows
            .values_mut()
            .find(|window| window.config.label == config.label)
        {
            open.act(WindowAction::Focus);
            return;
        }
        crate::resume_active_memory();
        #[cfg(target_os = "windows")]
        {
            self.had_window = true;
            if self.tsf_suspended && set_tsf_active(true) {
                self.tsf_suspended = false;
            }
        }
        let viewport = Size {
            width: config.width.max(1) as f32,
            height: config.height.max(1) as f32,
        };
        let factory = self.factory.clone();
        let label = config.label.clone();
        let see_through = config.transparent;
        let control = self.control.clone();
        let notify = control.waker();
        let on_exit = control.trim_waker();
        let spawn: Spawn = Rc::new(move |viewport, recovery: Option<String>| {
            let factory = factory.clone();
            let context = WindowContext {
                label: label.clone(),
                control: control.clone(),
            };
            EngineWorker::spawn_live_with_exit(
                viewport,
                move || {
                    let mut browser = factory(&context)?;
                    browser.set_see_through(see_through);
                    browser.set_pointer_lock(!background_mode());
                    if let Some(reason) = recovery {
                        browser.show_recovery(500, &reason);
                    }
                    Ok(browser)
                },
                notify.clone(),
                Some(on_exit.clone()),
            )
        });
        let worker = match spawn(viewport, None) {
            Ok(worker) => worker,
            Err(error) => {
                eprintln!(
                    "ceri: the {} window's engine did not start: {error}",
                    config.label
                );
                return;
            }
        };
        #[cfg(target_os = "windows")]
        let click_through = config.click_through;
        let mut this = AppWindow {
            config,
            spawn,
            restarts: 0,
            worker,
            navigation_pending: true,
            render_request: None,
            latest_frame: None,
            backlog: std::collections::VecDeque::new(),
            applied_title: None,
            page_fullscreen: false,
            pointer_locked: false,
            applied_cursor: None,
            viewport,
            scale: 1.0,
            pending_dpi_scale: None,
            refresh_rate: None,
            display: None,
            page_shown: true,
            zoom: 1.0,
            window: None,
            output: None,
            #[cfg(target_os = "windows")]
            uia: None,
            a11y: None,
            handle: None,
            cursor: (0.0, 0.0),
            cursor_inside: true,
            pressed: Vec::new(),
            edge: None,
            normal: None,
            zoomed: std::cell::Cell::new(None),
            modifiers: ModifiersState::empty(),
            preferences: UserPreferences::default(),
            hovering: false,
            held: Vec::new(),
            held_at: None,
            dropped: Vec::new(),
            ime_composing: false,
            applied_ime_area: None,
            published: self.control.published.clone(),
            closing: false,
            intercept_close: false,
            close_answered: None,
            #[cfg(target_os = "windows")]
            click_through,
            proxy: self.control.proxy.clone(),
            #[cfg(target_os = "windows")]
            composing: false,
            #[cfg(target_os = "windows")]
            compose_failed: false,
        };
        let monitors = self.control.monitors();
        let Some(id) = this.create(event_loop, &mut self.context, &monitors) else {
            this.worker.shutdown();
            return;
        };
        if let Some(hook) = &self.lifecycle.accessibility
            && let Some(bridge) = hook(
                &this.config.label,
                &this.config.title,
                this.handle,
                this.worker.accessibility(),
            )
        {
            if let Some(state) = this.published_state() {
                bridge.update_bounds(state.position, state.size, state.scale);
            }
            this.a11y = Some(AccessibilityGuard(bridge));
        }
        // the page starts once the window has published the state it may ask for
        if let Err(error) = this.worker.navigate(this.config.start_url.clone()) {
            eprintln!(
                "ceri: the {} window's engine did not start: {error}",
                this.config.label
            );
            this.worker.shutdown();
            self.control.published().windows.remove(&this.config.label);
            return;
        }
        let label = this.config.label.clone();
        self.windows.insert(id, this);
        if let Some(hook) = &mut self.lifecycle.opened {
            hook(&self.control, &label);
        }
    }

    // a close the user or app asked for, which the app may refuse
    fn request_close(&mut self, id: WindowId) {
        let Some(label) = self
            .windows
            .get(&id)
            .map(|window| window.config.label.clone())
        else {
            return;
        };
        let allowed = match &mut self.lifecycle.close_requested {
            Some(hook) => hook(&self.control, &label),
            None => true,
        };
        if allowed && let Some(window) = self.windows.get_mut(&id) {
            if window.intercept_close {
                window.deliver("window:close-requested", "{}");
            } else {
                window.ask_to_close();
            }
        }
    }

    fn refresh_monitors(&self, event_loop: &ActiveEventLoop) {
        let primary = event_loop.primary_monitor();
        let monitors = event_loop.available_monitors().map(|monitor| Monitor {
            primary: primary.as_ref() == Some(&monitor),
            ..monitor_of(&monitor)
        });
        self.control.published().monitors = monitors.collect();
    }

    // drops closed windows, and ends the loop with the last one
    fn sweep(&mut self, event_loop: &ActiveEventLoop) {
        let closed = self
            .windows
            .iter()
            .filter(|(_, window)| window.closing)
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();
        for id in closed {
            if let Some(window) = self.windows.remove(&id) {
                self.leaving.retain(|alive| alive.load(Ordering::Acquire));
                self.leaving.push(window.worker.shutdown());
                self.control
                    .published()
                    .windows
                    .remove(&window.config.label);
                if let Some(hook) = &mut self.lifecycle.closed {
                    hook(&self.control, &window.config.label);
                }
                // the windows still open hear which one went
                let payload = format!(
                    r#"{{"label":{}}}"#,
                    crate::script::json_quote(&window.config.label)
                );
                for open in self.windows.values_mut() {
                    open.deliver("window:closed", &payload);
                }
            }
        }
        let opening = self.control.published().opening;
        if self.windows.is_empty()
            && self.startup.is_none()
            && opening == 0
            && !self.lifecycle.keep_running
        {
            event_loop.exit();
        }
    }

    fn trim_if_idle(&mut self) {
        if self.windows.is_empty()
            && self.startup.is_none()
            && self.control.published().opening == 0
        {
            self.windows.shrink_to_fit();
            self.context.clear();
            #[cfg(target_os = "windows")]
            if self.had_window && !self.tsf_suspended && set_tsf_active(false) {
                self.tsf_suspended = true;
            }
            trim_idle_platform();
            crate::trim_idle_memory();
        }
    }
}

impl AppWindow {
    #[cfg_attr(debug_assertions, inline(never))]
    fn build_base_window_attributes(
        config: &WindowConfig,
        background: bool,
        remembered: Option<WindowGeometry>,
    ) -> Box<winit::window::WindowAttributes> {
        let mut attributes = Window::default_attributes()
            .with_title(config.title.clone())
            .with_min_inner_size(LogicalSize::new(
                config.minimum_width.max(1),
                config.minimum_height.max(1),
            ))
            .with_inner_size(match remembered {
                Some(geometry) => PhysicalSize::new(geometry.width, geometry.height).into(),
                None => winit::dpi::Size::Logical(LogicalSize::new(
                    config.width as f64,
                    config.height as f64,
                )),
            })
            .with_decorations(config.decorations)
            .with_resizable(config.resizable)
            .with_visible(config.visible)
            .with_active(config.focused && !background)
            .with_transparent(config.transparent)
            .with_maximized(
                !background
                    && (config.maximized || remembered.is_some_and(|known| known.maximized)),
            )
            .with_content_protected(config.content_protected);
        if let Some((width, height)) = config.maximum_size {
            attributes = attributes.with_max_inner_size(LogicalSize::new(width, height));
        }
        if config.fullscreen && !background {
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }
        if config.always_on_top && !background {
            attributes = attributes.with_window_level(WindowLevel::AlwaysOnTop);
        }
        Box::new(attributes)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn create_native_window(
        config: &WindowConfig,
        event_loop: &ActiveEventLoop,
        monitors: &[Monitor],
        background: bool,
        remembered: Option<WindowGeometry>,
    ) -> Option<Rc<Window>> {
        let mut attributes = *Self::build_base_window_attributes(config, background, remembered);
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowAttributesExtWindows;
            attributes = attributes
                .with_skip_taskbar(config.skip_taskbar || background)
                .with_undecorated_shadow(config.shadow)
                // undecorated transparent windows present through UpdateLayeredWindow, which
                // rejects WS_EX_NOREDIRECTIONBITMAP; decorated transparent windows keep DirectComposition
                .with_no_redirection_bitmap(config.transparent && config.decorations);
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(id) = &config.app_id {
            use winit::platform::wayland::WindowAttributesExtWayland;
            attributes = attributes.with_name(id, id);
        }
        let primary = event_loop
            .primary_monitor()
            .or_else(|| event_loop.available_monitors().next());
        let position = match (remembered, config.position) {
            (Some(geometry), _) if geometry.visible_on(monitors) => {
                Some(PhysicalPosition::new(geometry.x, geometry.y).into())
            }
            (_, Some((x, y))) => Some(LogicalPosition::new(x, y).into()),
            _ => primary.map(|monitor| {
                let size = match remembered {
                    Some(geometry) => (geometry.width, geometry.height),
                    None => {
                        let scale = monitor.scale_factor();
                        (
                            (f64::from(config.width) * scale) as u32,
                            (f64::from(config.height) * scale) as u32,
                        )
                    }
                };
                centred(&monitor_of(&monitor), size).into()
            }),
        };
        let position = if background {
            Some(PhysicalPosition::new(BACKGROUND_ORIGIN.0, BACKGROUND_ORIGIN.1).into())
        } else {
            position
        };
        if let Some(position) = position {
            attributes = attributes.with_position::<winit::dpi::Position>(position);
        }
        if let Some((rgba, size)) = config.icon.clone()
            && let Ok(icon) = winit::window::Icon::from_rgba(rgba, size, size)
        {
            attributes = attributes.with_window_icon(Some(icon));
        }
        match event_loop.create_window(attributes) {
            Ok(window) => Some(Rc::new(window)),
            Err(error) => {
                eprintln!("ceri: window creation failed: {error}");
                None
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn attach_created_window(
        &mut self,
        window: Rc<Window>,
        mut output: Output,
        remembered: Option<WindowGeometry>,
    ) -> WindowId {
        let size = window.inner_size();
        if !self.config.transparent
            && let (Some(width), Some(height)) =
                (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
            && let Err(error) = output.fill(self.config.background, width, height)
        {
            eprintln!("ceri: {error}");
        }
        if self.config.click_through {
            let _ = window.set_cursor_hittest(false);
        }
        #[cfg(target_os = "windows")]
        if let Err(error) = output.sync_layered() {
            eprintln!("ceri: {error}");
        }
        window.set_ime_allowed(true);
        self.handle = native_handle(&window);
        #[cfg(target_os = "windows")]
        if let Some(NativeHandle::Win32 { hwnd }) = self.handle {
            self.uia = crate::host::uia::WindowUiaBridge::attach(hwnd, self.worker.accessibility());
        }
        self.normal = remembered.map(|known| WindowGeometry {
            maximized: false,
            ..known
        });
        self.applied_title = Some(self.config.title.clone());
        let id = window.id();
        self.window = Some(window);
        self.output = Some(output);
        self.announce_planes();
        let scale = self.window_scale();
        if scale != self.scale {
            self.submit(InputEvent::ScaleChanged(scale));
        }
        self.follow_refresh_rate();
        let scheme = self.window_color_scheme();
        self.apply_preferences(scheme);
        self.publish();
        self.request_redraw();
        id
    }

    fn create(
        &mut self,
        event_loop: &ActiveEventLoop,
        context: &mut SoftwareContext,
        monitors: &[Monitor],
    ) -> Option<WindowId> {
        let background = background_mode();
        if background {
            disable_background_throttling();
            // the off-display place a run opens at is no place to remember
            self.config.geometry_path = None;
        }
        let remembered = self
            .config
            .geometry_path
            .as_deref()
            .and_then(WindowGeometry::read);
        let window =
            Self::create_native_window(&self.config, event_loop, monitors, background, remembered)?;
        let output = match Output::open(
            context,
            &window,
            self.config.transparent,
            self.config.decorations,
        ) {
            Ok(output) => output,
            Err(error) => {
                eprintln!("ceri: {error}");
                return None;
            }
        };
        Some(self.attach_created_window(window, output, remembered))
    }

    fn act(&mut self, action: WindowAction) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if background_mode() {
            match action {
                WindowAction::Show | WindowAction::Focus | WindowAction::Unminimize => {
                    show_inactive(&window);
                    self.show_page(true);
                    return;
                }
                // each of these would bring the window onto a display or into the user's way
                WindowAction::Maximize
                | WindowAction::ToggleMaximize
                | WindowAction::Fullscreen(_)
                | WindowAction::Position(..)
                | WindowAction::Center
                | WindowAction::AlwaysOnTop(_)
                | WindowAction::RequestAttention
                | WindowAction::Drag
                | WindowAction::ResizeDrag(_) => return,
                _ => {}
            }
        }
        match action {
            WindowAction::Show => {
                window.set_visible(true);
                self.show_page(true);
            }
            WindowAction::Hide => {
                window.set_visible(false);
                self.show_page(false);
            }
            WindowAction::Focus => {
                window.set_visible(true);
                window.set_minimized(false);
                window.focus_window();
            }
            WindowAction::Minimize => window.set_minimized(true),
            WindowAction::Unminimize => window.set_minimized(false),
            WindowAction::Maximize => window.set_maximized(true),
            WindowAction::Unmaximize => window.set_maximized(false),
            WindowAction::ToggleMaximize => window.set_maximized(!window.is_maximized()),
            WindowAction::Fullscreen(on) => {
                window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
            }
            WindowAction::Title(title) => {
                self.config.title = title;
                self.applied_title = None;
                if let Some(pending) = &self.latest_frame
                    && pending.frame.title.is_some()
                {
                    return;
                }
                window.set_title(&self.config.title);
                self.applied_title = Some(self.config.title.clone());
            }
            WindowAction::Size(width, height) => {
                let _ = window.request_inner_size(LogicalSize::new(width, height));
            }
            WindowAction::PhysicalSize(width, height) => {
                let _ = window.request_inner_size(PhysicalSize::new(width, height));
            }
            WindowAction::MinimumSize(width, height) => {
                window.set_min_inner_size(Some(LogicalSize::new(width.max(1), height.max(1))));
            }
            WindowAction::Position(x, y) => window.set_outer_position(LogicalPosition::new(x, y)),
            WindowAction::Center => {
                if let Some(monitor) = window
                    .current_monitor()
                    .or_else(|| window.primary_monitor())
                {
                    let size = window.outer_size();
                    window.set_outer_position(centred(
                        &monitor_of(&monitor),
                        (size.width, size.height),
                    ));
                }
            }
            WindowAction::AlwaysOnTop(on) => window.set_window_level(if on {
                WindowLevel::AlwaysOnTop
            } else {
                WindowLevel::Normal
            }),
            WindowAction::SkipTaskbar(skip) => {
                #[cfg(target_os = "windows")]
                {
                    use winit::platform::windows::WindowExtWindows;
                    window.set_skip_taskbar(skip);
                }
                #[cfg(not(target_os = "windows"))]
                let _ = skip;
            }
            WindowAction::ClickThrough(on) => {
                #[cfg(target_os = "windows")]
                {
                    self.click_through = on;
                }
                let _ = window.set_cursor_hittest(!on);
            }
            WindowAction::ContentProtected(on) => window.set_content_protected(on),
            WindowAction::Zoom(zoom) => {
                if zoom.is_finite() {
                    self.zoom = zoom.clamp(0.25, 5.0);
                    let scale = self.window_scale();
                    self.submit(InputEvent::ScaleChanged(scale));
                    self.request_redraw();
                }
            }
            WindowAction::RequestAttention => {
                window.request_user_attention(Some(UserAttentionType::Informational));
            }
            WindowAction::Drag => {
                let _ = window.drag_window();
            }
            WindowAction::ResizeDrag(direction) => {
                let _ = window.drag_resize_window(direction);
            }
            WindowAction::InterceptClose(on) => self.intercept_close = on,
            WindowAction::Destroy => {
                self.remember_geometry();
                self.closing = true;
            }
        }
        #[cfg(target_os = "windows")]
        if let Some(output) = &mut self.output
            && let Err(error) = output.sync_layered()
        {
            eprintln!("ceri: {error}");
        }
        self.publish();
    }

    // keeps the state other threads read in step with the window
    fn publish(&mut self) {
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let position = window
            .outer_position()
            .unwrap_or(PhysicalPosition::new(0, 0));
        let minimized = window.is_minimized().unwrap_or(false);
        // a minimized window reports what it returns to
        let maximized = match minimized {
            true => self.published_state().is_some_and(|state| state.maximized),
            false => self.maximized(window),
        };
        let state = WindowState {
            position: (position.x, position.y),
            size: (size.width, size.height),
            scale: window.scale_factor(),
            zoom: self.zoom,
            maximized,
            minimized,
            fullscreen: window.fullscreen().is_some(),
            focused: window.has_focus(),
            visible: window.is_visible().unwrap_or(true),
            handle: self.handle,
        };
        if !state.maximized && !state.minimized && !state.fullscreen && size.width > 0 {
            self.normal = Some(WindowGeometry {
                x: position.x,
                y: position.y,
                width: size.width,
                height: size.height,
                maximized: false,
            });
        }
        if let Some(a11y) = &self.a11y {
            a11y.update_bounds(state.position, state.size, state.scale);
        }
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .windows
            .insert(self.config.label.clone(), state);
    }

    // winit can only ask appkit about a window without decorations by giving it some for a moment.
    // that is reported as a new size, and asking again on every report would never end, so the
    // answer is kept for as long as the frame stays the same
    fn maximized(&self, window: &Window) -> bool {
        if !cfg!(target_os = "macos") || self.config.decorations {
            return window.is_maximized();
        }
        let frame = (window.outer_position().ok(), window.outer_size());
        if let Some((known, answer)) = self.zoomed.get()
            && known == frame
        {
            return answer;
        }
        let answer = window.is_maximized();
        self.zoomed.set(Some((frame, answer)));
        answer
    }

    // a window without decorations is resized from a thin band inside its edges
    fn resize_edge(&self, x: f64, y: f64) -> Option<ResizeDirection> {
        let window = self.window.as_ref()?;
        if self.config.decorations
            || !self.config.resizable
            || self.maximized(window)
            || window.fullscreen().is_some()
        {
            return None;
        }
        let size = window.inner_size();
        resize_direction(
            (f64::from(size.width), f64::from(size.height)),
            (x, y),
            window.scale_factor(),
        )
    }

    fn window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::Focused(focused) => {
                if focused {
                    // forced colours can come and go without the theme changing, and the
                    // window is told of neither while it is out of focus
                    let scheme = self.window_color_scheme();
                    self.apply_preferences(scheme);
                    self.submit(InputEvent::Focus);
                } else {
                    if self.edge.take().is_some() {
                        self.show_cursor();
                    }
                    // release stuck buttons on focus loss so linux wayland/x11 drags never wedge
                    let (x, y) = self.cursor;
                    let held = std::mem::take(&mut self.pressed);
                    for button in held {
                        self.submit(InputEvent::PointerUp { x, y, button });
                    }
                    if self.ime_composing {
                        self.ime_composing = false;
                        self.submit(InputEvent::CompositionCancel);
                    }
                    self.applied_ime_area = None;
                    self.hold_pointer(false);
                    self.submit(InputEvent::Blur);
                }
                self.publish();
            }
            WindowEvent::Moved(_) => {
                self.follow_refresh_rate();
                self.publish();
            }
            // one event comes for each file held or let go, so the page hears once of the hold
            WindowEvent::HoveredFile(path) => {
                record_dropped_path(&mut self.held, path);
                if !self.hovering {
                    self.hovering = true;
                    self.deliver("window:file-hover", r#"{"over":true}"#);
                }
            }
            WindowEvent::HoveredFileCancelled => {
                self.held.clear();
                if self.held_at.take().is_some() {
                    self.submit(InputEvent::FilesLeft);
                }
                if self.hovering {
                    self.hovering = false;
                    self.deliver("window:file-hover", r#"{"over":false}"#);
                }
            }
            WindowEvent::DroppedFile(path) => {
                if self.hovering {
                    self.hovering = false;
                    self.deliver("window:file-hover", r#"{"over":false}"#);
                }
                self.held.clear();
                if let Some(point) = self.point_under_drag() {
                    self.held_at = Some(point);
                }
                record_dropped_path(&mut self.dropped, path);
            }
            // an off-display window reads as covered, and a run wants its page live
            WindowEvent::Occluded(occluded) if !background_mode() => {
                self.show_page(!occluded);
                self.publish();
            }
            WindowEvent::CursorEntered { .. } => {
                self.cursor_inside = true;
                self.show_cursor();
            }
            WindowEvent::CursorLeft { .. } => {
                self.cursor_inside = false;
                let had_edge = self.edge.take().is_some();
                if had_edge || self.applied_cursor == Some(crate::css::Cursor::None) {
                    self.show_cursor();
                }
            }
            WindowEvent::Resized(size) => {
                if self.edge.is_some()
                    && self
                        .window
                        .as_ref()
                        .is_some_and(|w| self.maximized(w) || w.fullscreen().is_some())
                {
                    self.edge = None;
                    self.show_cursor();
                }
                // a minimized window reports no size, or on windows its caption's size, and its
                // page keeps the one it had, as in chromium, instead of laying out again twice
                let sized = size.width > 0 && size.height > 0 && !self.minimized();
                let dpi_ratio = if sized {
                    self.pending_dpi_scale.take().unwrap_or(1.0)
                } else {
                    1.0
                };
                if sized
                    && let Some(output) = &mut self.output
                    && let Err(error) = output.extend(size.width, size.height, dpi_ratio)
                {
                    eprintln!("ceri: {error}");
                }
                let viewport = layout_viewport(size.width, size.height, self.window_scale());
                if sized {
                    self.submit(InputEvent::Resize(viewport));
                }
                self.publish();
                if let Some(state) = self.published_state() {
                    let payload = format!(
                        "{{\"width\":{},\"height\":{},\"maximized\":{},\"minimized\":{},\"fullscreen\":{}}}",
                        viewport.width,
                        viewport.height,
                        state.maximized,
                        state.minimized,
                        state.fullscreen
                    );
                    self.deliver("window:resized", &payload);
                }
                self.request_redraw();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let prev_scale = self.scale;
                let scale = self.window_scale();
                if prev_scale > 0.0 && (scale - prev_scale).abs() > 1e-3 {
                    self.pending_dpi_scale = Some(scale / prev_scale);
                }
                self.submit(InputEvent::ScaleChanged(scale));
                self.publish();
                self.request_redraw();
            }
            WindowEvent::ThemeChanged(theme) => {
                let scheme = match theme {
                    Theme::Dark => ColorScheme::Dark,
                    Theme::Light => ColorScheme::Light,
                };
                self.apply_preferences(scheme);
                self.request_redraw();
            }
            WindowEvent::CursorMoved { position, .. } => {
                if !position.x.is_finite() || !position.y.is_finite() {
                    return;
                }
                let reentered = !self.cursor_inside;
                self.cursor_inside = true;
                if self.pointer_locked {
                    return;
                }
                let edge = self.resize_edge(position.x, position.y);
                if edge != self.edge || reentered {
                    self.edge = edge;
                    self.show_cursor();
                }
                if edge.is_some() {
                    return;
                }
                let scale = if self.scale.is_finite() && self.scale > 0.0 {
                    f64::from(self.scale)
                } else {
                    1.0
                };
                self.cursor = ((position.x / scale) as f32, (position.y / scale) as f32);
                self.submit(InputEvent::PointerMove {
                    x: self.cursor.0,
                    y: self.cursor.1,
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (x, y) = self.cursor;
                match delta {
                    MouseScrollDelta::LineDelta(dx, dy) => {
                        let (delta_x, delta_y) = wheel_line_delta(dx, dy, self.viewport.height);
                        self.submit(InputEvent::SmoothScroll {
                            x,
                            y,
                            delta_x,
                            delta_y,
                        });
                    }
                    MouseScrollDelta::PixelDelta(position) => {
                        if !position.x.is_finite() || !position.y.is_finite() {
                            return;
                        }
                        let scale = if self.scale.is_finite() && self.scale > 0.0 {
                            f64::from(self.scale)
                        } else {
                            1.0
                        };
                        self.submit(InputEvent::Scroll {
                            x,
                            y,
                            delta_x: (position.x / scale) as f32,
                            delta_y: -(position.y / scale) as f32,
                        });
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(button) = Self::pointer_button(button) else {
                    return;
                };
                if let (Some(edge), Some(window)) = (self.edge, &self.window) {
                    if state == ElementState::Pressed && button == PointerButton::Primary {
                        let _ = window.drag_resize_window(edge);
                    }
                    return;
                }
                let (x, y) = self.cursor;
                let event = match state {
                    ElementState::Pressed => InputEvent::PointerDown { x, y, button },
                    ElementState::Released => InputEvent::PointerUp { x, y, button },
                };
                if !self.submit(event) {
                    return;
                }
                self.pressed.retain(|&held| held != button);
                if state == ElementState::Pressed {
                    self.pressed.push(button);
                }
                if state == ElementState::Released && button == PointerButton::Primary {
                    self.submit(InputEvent::Click { x, y });
                }
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                self.submit(InputEvent::ModifiersChanged(KeyModifiers {
                    shift: self.modifiers.shift_key(),
                    control: self.modifiers.control_key(),
                    alt: self.modifiers.alt_key(),
                    meta: self.modifiers.super_key(),
                }));
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let key = match event.logical_key {
                    Key::Character(character) => character.to_string(),
                    Key::Named(NamedKey::Space) => " ".to_string(),
                    Key::Named(named) => format!("{named:?}"),
                    other => format!("{other:?}"),
                };
                // winit names codes after KeyboardEvent.code, except Meta, which it calls Super
                let code = match event.physical_key {
                    PhysicalKey::Code(KeyCode::SuperLeft) => "MetaLeft".to_string(),
                    PhysicalKey::Code(KeyCode::SuperRight) => "MetaRight".to_string(),
                    PhysicalKey::Code(code) => format!("{code:?}"),
                    PhysicalKey::Unidentified(_) => String::new(),
                };
                let modifiers = KeyModifiers {
                    shift: self.modifiers.shift_key(),
                    control: self.modifiers.control_key(),
                    alt: self.modifiers.alt_key(),
                    meta: self.modifiers.super_key(),
                };
                let pressed = event.state == ElementState::Pressed;
                let text = event.text.filter(|text| {
                    pressed && modifiers.type_text() && !text.contains(char::is_control)
                });
                self.submit(InputEvent::Key {
                    key,
                    code,
                    modifiers,
                    repeat: event.repeat,
                    pressed,
                });
                // an input method sends its text as a commit, and a plain key only with the key
                if let Some(text) = text {
                    self.submit(InputEvent::TextInput {
                        text: text.to_string(),
                    });
                }
            }
            WindowEvent::Ime(Ime::Enabled) => {}
            WindowEvent::Ime(Ime::Preedit(text, cursor)) => {
                let cursor = Browser::sanitize_ime_cursor_utf8(&text, cursor);
                if text.is_empty() {
                    if self.ime_composing {
                        self.ime_composing = false;
                        self.submit(InputEvent::CompositionCancel);
                    }
                } else {
                    self.ime_composing = true;
                    self.submit(InputEvent::CompositionUpdate {
                        text: text.to_string(),
                        cursor,
                    });
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                self.ime_composing = false;
                self.submit(InputEvent::CompositionCommit {
                    text: text.to_string(),
                });
            }
            WindowEvent::Ime(Ime::Disabled) => {
                self.ime_composing = false;
                self.submit(InputEvent::CompositionCancel);
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }

    // the compositor shows videos under the canvas, so the engine stops painting them; on
    // windows every window can move there when a video comes
    fn announce_planes(&mut self) {
        if (cfg!(target_os = "windows") || self.output.as_ref().is_some_and(Output::composed))
            && let Err(error) = self.worker.show_planes()
        {
            eprintln!("ceri: videos stay painted into the page, {error}");
        }
    }

    // one restart, then the engine's own recovery document
    fn recover(&mut self, detail: &str) -> bool {
        self.restarts = self.restarts.saturating_add(1);
        if self.restarts > 2 {
            eprintln!("ceri: the engine stopped again, closing the window");
            self.closing = true;
            return false;
        }
        let recovering = self.restarts > 1;
        match (self.spawn)(self.viewport, recovering.then(|| detail.to_string())) {
            Ok(mut worker) => {
                if !recovering && worker.navigate(self.config.start_url.clone()).is_err() {
                    eprintln!("ceri: the restarted engine refused the app URL");
                    self.closing = true;
                    return false;
                }
                eprintln!("ceri: the engine restarted after {detail}");
                self.worker = worker;
                #[cfg(target_os = "windows")]
                if let Some(uia) = &mut self.uia {
                    uia.rebind(self.worker.accessibility());
                }
                if let Some(a11y) = &self.a11y {
                    a11y.rebind(self.worker.accessibility());
                }
                self.announce_planes();
                self.navigation_pending = !recovering;
                self.render_request = None;
                self.latest_frame = None;
                self.request_redraw();
                true
            }
            Err(error) => {
                eprintln!("ceri: the engine could not restart: {error}");
                self.closing = true;
                false
            }
        }
    }

    fn deliver(&mut self, name: &str, payload: &str) {
        match self.worker.emit(name, payload) {
            Ok(_) => {}
            Err(error) if error == "engine worker queue is full" => {
                eprintln!(
                    "ceri: the {} window dropped the {name} event",
                    self.config.label
                );
            }
            Err(error) => {
                self.recover(&error);
            }
        }
    }

    fn request_redraw(&self) {
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    // a modal loop a task ran, such as an OLE drag, reads the release itself, so the page gets
    // it here without a click
    fn release_lost_buttons(&mut self) {
        let (x, y) = self.cursor;
        let released: Vec<_> = self
            .pressed
            .iter()
            .copied()
            .filter(|&button| !button_held(button))
            .collect();
        for button in released {
            self.pressed.retain(|&held| held != button);
            self.submit(InputEvent::PointerUp { x, y, button });
        }
    }

    // another program's drag sends the window no pointer moves, so its place is asked for
    #[cfg(target_os = "windows")]
    fn point_under_drag(&self) -> Option<(f32, f32)> {
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::Graphics::Gdi::ScreenToClient;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let Some(NativeHandle::Win32 { hwnd }) = self.handle else {
            return None;
        };
        let mut point = POINT::default();
        // safety: the handle is this live window's and the point outlives both calls
        unsafe {
            GetCursorPos(&mut point).ok()?;
            ScreenToClient(HWND(hwnd as *mut _), &mut point)
                .as_bool()
                .then_some(())?;
        }
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            self.scale
        } else {
            1.0
        };
        Some((point.x as f32 / scale, point.y as f32 / scale))
    }

    // elsewhere the place is not known, and only the application hears of the files
    #[cfg(not(target_os = "windows"))]
    fn point_under_drag(&self) -> Option<(f32, f32)> {
        None
    }

    // tells the page where the files held over it are now
    fn follow_held_files(&mut self) {
        if self.held.is_empty() {
            return;
        }
        let point = self.point_under_drag();
        if let Some((x, y)) = point.filter(|_| point != self.held_at) {
            self.held_at = point;
            let paths = self.held.clone();
            self.submit(InputEvent::FilesOver { x, y, paths });
        }
    }

    fn submit(&mut self, event: InputEvent) -> bool {
        if !self.backlog.is_empty() {
            wait_in_backlog(&mut self.backlog, event);
            return self.send_backlog();
        }
        self.send(event)
    }

    // sends what waited, oldest first, until the queue is full again
    fn send_backlog(&mut self) -> bool {
        while let Some(event) = self.backlog.pop_front() {
            match self.send_input(event) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(event) => {
                    self.backlog.push_front(event);
                    return true;
                }
            }
        }
        true
    }

    fn send(&mut self, event: InputEvent) -> bool {
        match self.send_input(event) {
            Ok(going) => going,
            Err(event) => {
                self.backlog.push_back(event);
                true
            }
        }
    }

    // one event to the worker, whether the window goes on, or the event back when the
    // worker's queue is full
    fn send_input(&mut self, event: InputEvent) -> Result<bool, InputEvent> {
        let resize = match &event {
            InputEvent::Resize(viewport) => Some(*viewport),
            _ => None,
        };
        let rescale = match &event {
            InputEvent::ScaleChanged(scale) => Some(*scale),
            _ => None,
        };
        match self.worker.input(event.clone()) {
            Ok(_) => {
                if let Some(viewport) = resize {
                    self.viewport = viewport;
                }
                if let Some(scale) = rescale {
                    self.scale = scale;
                }
                self.request_redraw();
                Ok(true)
            }
            Err(error) if error == "engine worker queue is full" => Err(event),
            Err(error) => Ok(self.recover(&error)),
        }
    }

    fn poll_worker(&mut self) -> bool {
        if !self.backlog.is_empty() {
            self.send_backlog();
        }
        let mut request_redraw = false;
        for event in self.worker.poll() {
            match event {
                EngineWorkerEvent::Navigated { result, .. } => {
                    self.navigation_pending = false;
                    match result {
                        Ok(_) => request_redraw = true,
                        Err(error) => return self.recover(&error.to_string()),
                    }
                }
                EngineWorkerEvent::Input { result, .. } => match result {
                    Ok(result) => {
                        if let Some(cursor) = result.cursor {
                            self.apply_cursor(cursor);
                        }
                        if let Some(region) = result.region {
                            self.answer_region(region);
                        }
                        if let Some(area) = result.ime_cursor_area {
                            self.apply_ime_cursor_area(area);
                        }
                        request_redraw = true;
                    }
                    Err(error) => return self.recover(&error.to_string()),
                },
                EngineWorkerEvent::Frame { request_id, result } => {
                    if self.render_request == Some(request_id) {
                        self.render_request = None;
                    }
                    match result {
                        Ok(frame) => {
                            if let Some(frame) = frame {
                                PendingFrame::replace(&mut self.latest_frame, frame);
                                #[cfg(target_os = "windows")]
                                if let Some(uia) = &self.uia {
                                    uia.sync_focus();
                                }
                                if let Some(a11y) = &self.a11y {
                                    a11y.sync_focus();
                                }
                                request_redraw = true;
                            }
                        }
                        Err(error) => return self.recover(&error.to_string()),
                    }
                }
                EngineWorkerEvent::Invalidated => request_redraw = true,
                EngineWorkerEvent::Failed(error) => {
                    return self.recover(&error.to_string());
                }
                EngineWorkerEvent::Accessibility { .. }
                | EngineWorkerEvent::NavigationFailure { .. }
                | EngineWorkerEvent::Evaluated { .. }
                | EngineWorkerEvent::NavigationChanged { .. }
                | EngineWorkerEvent::Departed(_)
                | EngineWorkerEvent::PageLoading(_)
                | EngineWorkerEvent::Sounds(_)
                | EngineWorkerEvent::Console { .. }
                | EngineWorkerEvent::Metrics { .. }
                | EngineWorkerEvent::DomTree { .. }
                | EngineWorkerEvent::NodeInspected { .. }
                | EngineWorkerEvent::PictureInPicture(_)
                | EngineWorkerEvent::Login(_)
                | EngineWorkerEvent::Names(_) => {}
            }
        }
        if request_redraw {
            self.request_redraw();
        }
        true
    }

    fn apply_cursor(&mut self, cursor: crate::css::Cursor) {
        if self.applied_cursor == Some(cursor) {
            return;
        }
        self.applied_cursor = Some(cursor);
        self.show_cursor();
    }

    fn apply_ime_cursor_area(&mut self, css_rect: [i32; 4]) {
        let Some(window) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let rect = [
            css_rect[0] as f32,
            css_rect[1] as f32,
            css_rect[2] as f32,
            css_rect[3] as f32,
        ];
        let Some(clamped) = clamp_ime_cursor_area(rect, self.scale, (size.width, size.height))
        else {
            return;
        };
        if self.applied_ime_area == Some(clamped) {
            return;
        }
        self.applied_ime_area = Some(clamped);
        let ([x, y], [w, h]) = clamped;
        window.set_ime_cursor_area(PhysicalPosition::new(x, y), PhysicalSize::new(w, h));
    }

    // a resize edge's arrows win over the page's cursor; leaving the window restores visibility
    fn show_cursor(&self) {
        let Some(window) = &self.window else {
            return;
        };
        let page = self.applied_cursor.unwrap_or_default();
        let (icon, visible) = resolve_cursor(page, self.edge, self.cursor_inside);
        window.set_cursor_visible(visible && !self.pointer_locked);
        window.set_cursor(icon);
    }

    fn published_state(&self) -> Option<WindowState> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .windows
            .get(&self.config.label)
            .cloned()
    }

    fn answer_region(&mut self, region: RegionPress) {
        if background_mode() {
            return;
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        match region {
            // only start a native move while the primary button is physically held on this
            // window; synthetic automation presses and quick taps skip the modal drag loop
            RegionPress::Move => {
                if should_drag_window(&self.pressed, button_held(PointerButton::Primary)) {
                    let _ = window.drag_window();
                    self.release_lost_buttons();
                }
            }
            // as on a native caption, a window that keeps its size does not maximize
            RegionPress::ToggleMaximize if self.config.resizable => {
                window.set_maximized(!window.is_maximized());
                if self.edge.take().is_some() {
                    self.show_cursor();
                }
                #[cfg(target_os = "windows")]
                if let Some(output) = &mut self.output
                    && let Err(error) = output.sync_layered()
                {
                    eprintln!("ceri: {error}");
                }
                self.publish();
            }
            RegionPress::ToggleMaximize => {}
        }
    }

    fn apply_fullscreen(&mut self, frame: &Frame) {
        if frame.fullscreen == self.page_fullscreen {
            return;
        }
        self.page_fullscreen = frame.fullscreen;
        if frame.fullscreen && self.edge.take().is_some() {
            self.show_cursor();
        }
        if let Some(window) = &self.window
            && !background_mode()
        {
            window.set_fullscreen(frame.fullscreen.then_some(Fullscreen::Borderless(None)));
            #[cfg(target_os = "windows")]
            if let Some(output) = &mut self.output
                && let Err(error) = output.sync_layered()
            {
                eprintln!("ceri: {error}");
            }
        }
    }

    // keeps the pointer in place and out of sight for a page that locked it, or gives it back
    fn hold_pointer(&mut self, locked: bool) {
        if locked == self.pointer_locked {
            return;
        }
        let Some(window) = &self.window else {
            return;
        };
        // a frame made before the blur may still ask for the pointer
        if locked && !window.has_focus() {
            return;
        }
        let held = if locked {
            window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
        } else {
            window.set_cursor_grab(CursorGrabMode::None)
        };
        if let Err(error) = held {
            eprintln!("ceri: the pointer lock did not change: {error}");
            if locked {
                self.submit(InputEvent::ExitPointerLock);
                return;
            }
        }
        self.pointer_locked = locked;
        if locked {
            self.edge = None;
        }
        self.show_cursor();
    }

    fn pointer_motion(&mut self, (x, y): (f64, f64)) {
        if !self.pointer_locked {
            return;
        }
        let scale = if self.scale.is_finite() && self.scale > 0.0 {
            f64::from(self.scale)
        } else {
            1.0
        };
        self.submit(InputEvent::PointerMotion {
            delta_x: (x / scale) as f32,
            delta_y: (y / scale) as f32,
        });
    }

    fn apply_title(&mut self, frame: &Frame) {
        let title = frame
            .title
            .clone()
            .unwrap_or_else(|| self.config.title.clone());
        if self.applied_title.as_deref() == Some(title.as_str()) {
            return;
        }
        if let Some(window) = &self.window {
            window.set_title(&title);
        }
        if let Some(a11y) = &self.a11y {
            a11y.update_title(&title);
        }
        self.applied_title = Some(title);
    }

    fn redraw(&mut self) {
        if !self.poll_worker() || self.minimized() {
            return;
        }
        let Some(size) = self.window.as_ref().map(|window| window.inner_size()) else {
            return;
        };
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return;
        };
        let scale = self.window_scale();
        if self.scale != scale && !self.submit(InputEvent::ScaleChanged(scale)) {
            return;
        }
        let viewport = layout_viewport(size.width, size.height, scale);
        if self.viewport != viewport && !self.submit(InputEvent::Resize(viewport)) {
            return;
        }
        if self.navigation_pending {
            return;
        }
        if self.render_request.is_none() {
            match self.worker.render() {
                Ok(request_id) => self.render_request = Some(request_id),
                Err(error) if error == "engine worker queue is full" => {}
                Err(error) => {
                    self.recover(&error);
                    return;
                }
            }
        }
        let Some(PendingFrame { frame, damage }) = self.latest_frame.take() else {
            return;
        };
        if frame.viewport != viewport {
            if let Some(output) = &mut self.output
                && let Err(error) = output.present_stale(&frame, width, height)
            {
                eprintln!("ceri: {error}");
            }
            return;
        }
        self.apply_title(&frame);
        self.apply_fullscreen(&frame);
        self.hold_pointer(frame.pointer_locked);
        let Some(output) = &mut self.output else {
            return;
        };
        // a video shows under the canvas through directcomposition; prepare the d3d11/dcomp
        // objects off the ui thread while presenting the first frame immediately in software
        #[cfg(target_os = "windows")]
        if !frame.planes.is_empty()
            && !output.composed()
            && !self.composing
            && !self.compose_failed
            && let Some(window) = &self.window
        {
            self.composing = true;
            let id = window.id();
            let proxy = self.proxy.clone();
            let (w, h) = (width.get(), height.get());
            if std::thread::Builder::new()
                .name("ceri-compose".to_string())
                .stack_size(256 * 1024)
                .spawn(move || {
                    let prepared = crate::presenter::Presenter::prepare_for_video(w, h);
                    let _ = proxy.send_event(Request::Composed(id, prepared));
                })
                .is_err()
            {
                self.composing = false;
                self.compose_failed = true;
            }
        }
        if let Err(error) = output.present(&frame, damage.as_ref(), width, height) {
            eprintln!("ceri: {error}");
            self.closing = true;
        }
    }

    #[cfg(target_os = "windows")]
    fn finish_composition(
        &mut self,
        prepared: Result<crate::presenter::PreparedPresenter, String>,
    ) {
        self.composing = false;
        let (Some(window), Some(output)) = (&self.window, &mut self.output) else {
            return;
        };
        if output.composed() {
            return;
        }
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                self.compose_failed = true;
                eprintln!("ceri: video stays painted in software, {error}");
                return;
            }
        };
        let Some(NativeHandle::Win32 { hwnd }) = self.handle else {
            self.compose_failed = true;
            return;
        };
        let last = output.last_frame();
        if let Output::Layered(layered) = &*output {
            layered.release_for_composition(self.click_through);
        }
        match crate::presenter::Presenter::attach_to(prepared, hwnd) {
            Ok(presenter) => {
                *output = Output::Composition(presenter);
                if let (Some(frame), Some(width), Some(height)) = (
                    last,
                    NonZeroU32::new(window.inner_size().width),
                    NonZeroU32::new(window.inner_size().height),
                ) && let Err(error) =
                    output.present(&frame, frame.damage_rects().as_ref(), width, height)
                {
                    eprintln!("ceri: {error}");
                    self.closing = true;
                }
                self.request_redraw();
            }
            Err(error) => {
                self.compose_failed = true;
                eprintln!("ceri: video stays painted in software, {error}");
                let _ = output.sync_layered();
            }
        }
    }

    // closes the window once its page agrees; asked again while the page has not answered, as
    // when a script hangs, it closes at once
    fn ask_to_close(&mut self) {
        let waiting = (self.close_answered.as_ref())
            .is_some_and(|answered| !answered.load(Ordering::Acquire));
        let answered = Arc::new(AtomicBool::new(false));
        let (proxy, label) = (self.proxy.clone(), self.config.label.clone());
        let heard = answered.clone();
        let asked = !waiting
            && self
                .worker
                .confirm_close(move |agreed| {
                    heard.store(true, Ordering::Release);
                    if agreed {
                        let _ = proxy.send_event(Request::Act(label, WindowAction::Destroy));
                    }
                })
                .is_ok();
        self.close_answered = Some(answered);
        if !asked {
            self.remember_geometry();
            self.closing = true;
        }
    }

    fn remember_geometry(&mut self) {
        if self.config.geometry_path.is_none() {
            return;
        }
        self.publish();
        let maximized = self.published_state().is_some_and(|state| state.maximized);
        if let (Some(path), Some(normal)) = (&self.config.geometry_path, self.normal) {
            WindowGeometry {
                maximized,
                ..normal
            }
            .write(path);
        }
    }

    fn window_color_scheme(&self) -> ColorScheme {
        match self.window.as_ref().and_then(|window| window.theme()) {
            Some(Theme::Dark) => ColorScheme::Dark,
            Some(Theme::Light) => ColorScheme::Light,
            None => self.preferences.color_scheme,
        }
    }

    fn apply_preferences(&mut self, scheme: ColorScheme) {
        let preferences = UserPreferences {
            color_scheme: scheme,
            forced_colors: forced_palette(),
            ..self.preferences.clone()
        };
        if preferences != self.preferences
            && self.submit(InputEvent::PreferencesChanged(Box::new(
                preferences.clone(),
            )))
        {
            self.preferences = preferences;
        }
    }

    // tells the page whether its window shows, when that changes
    fn show_page(&mut self, shown: bool) {
        if self.page_shown != shown {
            self.page_shown = shown;
            self.submit(InputEvent::Visible(shown));
        }
    }

    // tells the engine how often the display the window is on refreshes, and how big it is,
    // when either changes
    fn follow_refresh_rate(&mut self) {
        let monitor = self.window.as_ref().and_then(|window| {
            window
                .current_monitor()
                .or_else(|| window.primary_monitor())
                .or_else(|| window.available_monitors().next())
        });
        let rate = monitor
            .as_ref()
            .and_then(|monitor| monitor.refresh_rate_millihertz());
        if let Some(rate) = rate.filter(|rate| self.refresh_rate != Some(*rate)) {
            self.refresh_rate = Some(rate);
            self.submit(InputEvent::RefreshRate(rate));
        }
        if let Some(monitor) = monitor {
            let known = monitor_of(&monitor);
            // css pixels count from the display's own corner at its own scale
            let scale = (known.scale as f32).max(0.1);
            let ((left, top), (width, height)) = known.work_area;
            let display = InputEvent::Display {
                size: (known.size.0 as f32 / scale, known.size.1 as f32 / scale),
                available: [
                    (left - known.position.0) as f32 / scale,
                    (top - known.position.1) as f32 / scale,
                    width as f32 / scale,
                    height as f32 / scale,
                ],
            };
            if self.display.as_ref() != Some(&display) {
                self.display = Some(display.clone());
                self.submit(display);
            }
        }
    }

    fn minimized(&self) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.is_minimized() == Some(true))
    }

    fn window_scale(&self) -> f32 {
        self.window
            .as_ref()
            .map(|window| window.scale_factor() as f32 * self.zoom)
            .unwrap_or(self.scale)
    }

    fn pointer_button(button: MouseButton) -> Option<PointerButton> {
        match button {
            MouseButton::Left => Some(PointerButton::Primary),
            MouseButton::Right => Some(PointerButton::Secondary),
            MouseButton::Middle => Some(PointerButton::Auxiliary),
            MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => None,
        }
    }
}

// closes the platform accessibility bridge when the window drops without making AppWindow Drop
struct AccessibilityGuard(Box<dyn WindowAccessibility>);

impl std::ops::Deref for AccessibilityGuard {
    type Target = dyn WindowAccessibility;

    fn deref(&self) -> &Self::Target {
        &*self.0
    }
}

impl Drop for AccessibilityGuard {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(target_os = "windows")]
fn button_held(button: PointerButton) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
    };
    let key = match button {
        PointerButton::Primary => VK_LBUTTON,
        PointerButton::Secondary => VK_RBUTTON,
        PointerButton::Auxiliary => VK_MBUTTON,
    };
    // this thread's view of the button, which moves as its queue is read
    unsafe { GetKeyState(i32::from(key.0)) < 0 }
}

// winit tracks no button state to ask, so a release a task's own loop read stays unseen here
#[cfg(not(target_os = "windows"))]
fn button_held(_: PointerButton) -> bool {
    true
}

impl<F> ApplicationHandler<Request> for App<F>
where
    F: Fn(&WindowContext) -> Result<Browser, String> + Send + Clone + 'static,
{
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.refresh_monitors(event_loop);
        if let Some(startup) = self.startup.take() {
            for config in startup {
                self.open(event_loop, config);
            }
            if let Some(started) = self.lifecycle.started.take() {
                started(&self.control);
            }
        }
        for window in self.windows.values() {
            window.request_redraw();
        }
        self.sweep(event_loop);
        self.trim_if_idle();
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => self.request_close(window_id),
            event => {
                let moved = matches!(
                    event,
                    WindowEvent::Moved(_) | WindowEvent::ScaleFactorChanged { .. }
                );
                if let Some(window) = self.windows.get_mut(&window_id) {
                    window.window_event(event);
                }
                if moved {
                    self.refresh_monitors(event_loop);
                }
            }
        }
        self.sweep(event_loop);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, request: Request) {
        match request {
            Request::Wake => {
                for window in self.windows.values_mut() {
                    window.poll_worker();
                }
            }
            Request::Trim => {
                self.trim_if_idle();
                return;
            }
            #[cfg(target_os = "windows")]
            Request::Composed(id, prepared) => {
                if let Some(window) = self.windows.get_mut(&id) {
                    window.finish_composition(prepared);
                }
            }
            Request::Open(config) => {
                self.refresh_monitors(event_loop);
                self.open(event_loop, *config);
                let mut published = self.control.published();
                published.opening = published.opening.saturating_sub(1);
            }
            Request::Close(label) => {
                let id = self
                    .windows
                    .iter()
                    .find(|(_, window)| window.config.label == label)
                    .map(|(id, _)| *id);
                if let Some(id) = id {
                    self.request_close(id);
                }
            }
            Request::Act(label, action) => {
                if let Some(window) = self
                    .windows
                    .values_mut()
                    .find(|window| window.config.label == label)
                {
                    window.act(action);
                }
            }
            Request::Emit {
                target,
                name,
                payload,
            } => {
                for window in self.windows.values_mut() {
                    if target
                        .as_ref()
                        .is_none_or(|label| *label == window.config.label)
                    {
                        window.deliver(&name, &payload);
                    }
                }
            }
            Request::Run(task) => {
                task();
                for window in self.windows.values_mut() {
                    window.release_lost_buttons();
                }
            }
            Request::Exit => {
                for window in self.windows.values_mut() {
                    window.remember_geometry();
                }
                event_loop.exit();
                return;
            }
        }
        self.sweep(event_loop);
    }

    fn device_event(&mut self, _: &ActiveEventLoop, _: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event {
            for window in self.windows.values_mut() {
                window.pointer_motion(delta);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        for window in self.windows.values_mut() {
            window.poll_worker();
            window.follow_held_files();
            // the files of one drop arrive one by one, and are whole once the loop has no
            // more events
            if !window.dropped.is_empty() {
                let paths = std::mem::take(&mut window.dropped);
                if let Some(hook) = &mut self.lifecycle.dropped {
                    hook(&self.control, &window.config.label, &paths);
                }
                window.deliver("window:file-drop", &drop_payload(&paths));
                if let Some((x, y)) = window.held_at.take() {
                    window.submit(InputEvent::FilesDropped { x, y, paths });
                }
            }
        }
        self.sweep(event_loop);
        // workers keep their own clocks and wake the loop when they have something to show
        event_loop.set_control_flow(
            if self.windows.values().any(|window| !window.held.is_empty()) {
                winit::event_loop::ControlFlow::wait_duration(HELD_FILES_INTERVAL)
            } else {
                winit::event_loop::ControlFlow::Wait
            },
        );
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        for (_, window) in self.windows.drain() {
            self.leaving.push(window.worker.shutdown());
        }
        // the process would end before the pages have heard and saved their storage
        let until = std::time::Instant::now() + LEAVE_LIMIT;
        while self
            .leaving
            .iter()
            .any(|alive| alive.load(Ordering::Acquire))
            && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        if let Some(exiting) = self.lifecycle.exiting.take() {
            exiting();
        }
    }
}

fn monitor_of(handle: &winit::monitor::MonitorHandle) -> Monitor {
    let position = (handle.position().x, handle.position().y);
    let size = (handle.size().width, handle.size().height);
    Monitor {
        name: handle.name(),
        position,
        size,
        scale: handle.scale_factor(),
        primary: false,
        work_area: work_area(handle).unwrap_or((position, size)),
    }
}

#[cfg(target_os = "windows")]
fn work_area(handle: &winit::monitor::MonitorHandle) -> Option<((i32, i32), (u32, u32))> {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
    use winit::platform::windows::MonitorHandleExtWindows;
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure names its own size and lives across the call
    unsafe { GetMonitorInfoW(HMONITOR(handle.hmonitor() as *mut _), &mut info) }
        .as_bool()
        .then(|| {
            let area = info.rcWork;
            (
                (area.left, area.top),
                (
                    (area.right - area.left).max(0) as u32,
                    (area.bottom - area.top).max(0) as u32,
                ),
            )
        })
}

#[cfg(not(target_os = "windows"))]
fn work_area(_handle: &winit::monitor::MonitorHandle) -> Option<((i32, i32), (u32, u32))> {
    None
}

fn centred(monitor: &Monitor, size: (u32, u32)) -> PhysicalPosition<i32> {
    let start = |origin: i32, room: u32, length: u32| {
        origin + ((i64::from(room) - i64::from(length)) / 2).max(0) as i32
    };
    PhysicalPosition::new(
        start(monitor.position.0, monitor.size.0, size.0),
        start(monitor.position.1, monitor.size.1, size.1),
    )
}

// physical pixels; the band is five logical pixels deep and a corner reaches sixteen along
// each side, as in Chromium's frameless windows
fn resize_direction(size: (f64, f64), at: (f64, f64), scale: f64) -> Option<ResizeDirection> {
    let (inset, corner) = (5.0 * scale, 16.0 * scale);
    let ((width, height), (x, y)) = (size, at);
    let (left, right, top, bottom) = (
        x < inset,
        x >= width - inset,
        y < inset,
        y >= height - inset,
    );
    if !(left || right || top || bottom) {
        return None;
    }
    let (near_left, near_right) = (x < corner, x >= width - corner);
    let (near_top, near_bottom) = (y < corner, y >= height - corner);
    Some(match () {
        _ if (top && near_left) || (left && near_top) => ResizeDirection::NorthWest,
        _ if (top && near_right) || (right && near_top) => ResizeDirection::NorthEast,
        _ if (bottom && near_left) || (left && near_bottom) => ResizeDirection::SouthWest,
        _ if (bottom && near_right) || (right && near_bottom) => ResizeDirection::SouthEast,
        _ if top => ResizeDirection::North,
        _ if bottom => ResizeDirection::South,
        _ if left => ResizeDirection::West,
        _ => ResizeDirection::East,
    })
}

// where a window opens under CERI_BACKGROUND, far past any display
const BACKGROUND_ORIGIN: (i32, i32) = (-20000, 0);

// CERI_BACKGROUND=1 is for automated runs beside whatever the user is doing: windows open off
// every display, never take focus or a taskbar button, never move onto a display, and their
// pages run as shown
fn background_mode() -> bool {
    crate::host::background_mode()
}

fn disable_background_throttling() {
    crate::host::disable_background_throttling();
}

fn show_inactive(window: &Window) {
    #[cfg(target_os = "windows")]
    if let Some(NativeHandle::Win32 { hwnd }) = native_handle(window) {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWNOACTIVATE, ShowWindow};
        // safety: the handle belongs to a live window this thread owns
        let _ = unsafe { ShowWindow(HWND(hwnd as *mut std::ffi::c_void), SW_SHOWNOACTIVATE) };
        return;
    }
    window.set_visible(true);
}

// c_ulong is 32 bits on windows, so the xlib conversion only looks useless on linux
#[allow(clippy::useless_conversion)]
fn native_handle(window: &Window) -> Option<NativeHandle> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match window.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(handle) => Some(NativeHandle::Win32 {
            hwnd: handle.hwnd.get(),
        }),
        RawWindowHandle::Xlib(handle) => Some(NativeHandle::Xlib {
            window: u64::from(handle.window),
        }),
        RawWindowHandle::Xcb(handle) => Some(NativeHandle::Xcb {
            window: handle.window.get(),
        }),
        RawWindowHandle::Wayland(handle) => Some(NativeHandle::Wayland {
            surface: handle.surface.as_ptr() as usize,
        }),
        RawWindowHandle::AppKit(handle) => Some(NativeHandle::AppKit {
            view: handle.ns_view.as_ptr() as usize,
        }),
        _ => None,
    }
}

fn layout_viewport(width: u32, height: u32, scale: f32) -> Size {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    Size {
        width: (width.max(1) as f32 / scale).max(1.0),
        height: (height.max(1) as f32 / scale).max(1.0),
    }
}

// queues input behind what already waits; a run of moves waiting folds into one
fn wait_in_backlog(backlog: &mut std::collections::VecDeque<InputEvent>, event: InputEvent) {
    match backlog.back_mut() {
        Some(last) => {
            let next = crate::host::fold_move(last, event);
            backlog.extend(next);
        }
        None => backlog.push_back(event),
    }
}

// deactivates the thread's text services framework manager when no window stays open so windows
// releases its directui, directcomposition, d3d11 and warp input stack even while hidden tray or
// event loop windows remain on the thread, and reactivates it when a window reopens
#[cfg(target_os = "windows")]
fn set_tsf_active(active: bool) -> bool {
    use std::ffi::c_void;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::core::{HRESULT, s, w};

    type FarProc = unsafe extern "system" fn() -> isize;
    type GetThreadMgrFn = unsafe extern "system" fn(*mut *mut c_void) -> HRESULT;
    type ActivateFn = unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT;
    type DeactivateFn = unsafe extern "system" fn(*mut c_void) -> HRESULT;
    type ReleaseFn = unsafe extern "system" fn(*mut c_void) -> u32;

    // safety: only queries already-loaded msctf.dll; vtable slots 2, 3 and 4 match
    // iunknown release, itfthreadmgr activate and itfthreadmgr deactivate per msctf.h
    unsafe {
        let Ok(module) = GetModuleHandleW(w!("msctf.dll")) else {
            return active;
        };
        let Some(proc) = GetProcAddress(module, s!("TF_GetThreadMgr")) else {
            return active;
        };
        let get_mgr = std::mem::transmute::<FarProc, GetThreadMgrFn>(proc);
        let mut mgr: *mut c_void = std::ptr::null_mut();
        if get_mgr(&mut mgr).is_err() || mgr.is_null() {
            return active;
        }
        let vtbl = *(mgr as *const *const *const c_void);
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(2));
        let ok = if active {
            let activate: ActivateFn = std::mem::transmute(*vtbl.add(3));
            let mut client_id = 0u32;
            activate(mgr, &mut client_id).is_ok()
        } else {
            let deactivate: DeactivateFn = std::mem::transmute(*vtbl.add(4));
            deactivate(mgr).is_ok()
        };
        release(mgr);
        ok
    }
}

// releases unused com in-process servers (such as tsf, directui and d3d11 loaded on first focus)
// and decommits idle pages across all win32 heaps once no window stays open
#[cfg(target_os = "windows")]
fn trim_idle_platform() {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows::Win32::System::Memory::{
        GetProcessHeaps, HEAP_FLAGS, HeapCompact, HeapOptimizeResources, HeapSetInformation,
    };
    use windows::core::{s, w};

    type FarProc = unsafe extern "system" fn() -> isize;
    type FreeUnusedExFn = unsafe extern "system" fn(u32, u32);

    // only query already-loaded modules so tray-only runs never load com
    let free_unused = |module| unsafe {
        let handle = GetModuleHandleW(module).ok()?;
        let proc = GetProcAddress(handle, s!("CoFreeUnusedLibrariesEx"))?;
        Some(std::mem::transmute::<FarProc, FreeUnusedExFn>(proc))
    };
    if let Some(free) = free_unused(w!("combase.dll")).or_else(|| free_unused(w!("ole32.dll"))) {
        // two passes let cascaded com server unloads drop their own dependencies immediately
        unsafe {
            free(0, 0);
            free(0, 0);
        }
    }

    #[repr(C)]
    struct HeapOptimizeResourcesInfo {
        version: u32,
        flags: u32,
    }
    let info = HeapOptimizeResourcesInfo {
        version: 1,
        flags: 0,
    };
    // safety: version 1 matches heap_optimize_resources_current_version and none targets all heaps
    unsafe {
        let _ = HeapSetInformation(
            None,
            HeapOptimizeResources,
            Some((&raw const info).cast()),
            size_of::<HeapOptimizeResourcesInfo>(),
        );
        let mut heaps = [HANDLE::default(); 64];
        let count = GetProcessHeaps(&mut heaps) as usize;
        for &heap in &heaps[..count.min(heaps.len())] {
            if !heap.is_invalid() {
                let _ = HeapCompact(heap, HEAP_FLAGS(0));
            }
        }
    }
}

#[cfg(not(target_os = "windows"))]
fn trim_idle_platform() {}

#[inline]
fn clip_box([left, top, right, bottom]: [u32; 4], size: (u32, u32)) -> Option<[u32; 4]> {
    let left = left.min(size.0);
    let top = top.min(size.1);
    let right = right.min(size.0);
    let bottom = bottom.min(size.1);
    (left < right && top < bottom).then_some([left, top, right, bottom])
}

// merges overlapping or edge-touching dirty boxes without bloating disjoint regions
fn coalesce_damage_boxes(boxes: &[[u32; 4]], size: (u32, u32)) -> Vec<[u32; 4]> {
    let mut merged: Vec<[u32; 4]> = boxes
        .iter()
        .copied()
        .filter_map(|rect| clip_box(rect, size))
        .collect();
    if merged.len() <= 1 {
        return merged;
    }
    let area = |[l, t, r, b]: [u32; 4]| u64::from(r - l) * u64::from(b - t);
    let mut changed = true;
    while changed && merged.len() > 1 {
        changed = false;
        'outer: for i in 0..merged.len() {
            for j in (i + 1)..merged.len() {
                let a = merged[i];
                let b = merged[j];
                let touching = a[0] <= b[2] && b[0] <= a[2] && a[1] <= b[3] && b[1] <= a[3];
                if !touching {
                    continue;
                }
                let union = [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ];
                if area(union) <= area(a) + area(b) {
                    merged[i] = union;
                    merged.swap_remove(j);
                    changed = true;
                    break 'outer;
                }
            }
        }
    }
    // collapse dense multi-rect damage to one contiguous full-surface span
    let total_area = u64::from(size.0) * u64::from(size.1);
    if merged.len() > 1 && total_area > 0 {
        let dirty_area: u64 = merged.iter().copied().map(area).sum();
        if dirty_area.saturating_mul(4) >= total_area.saturating_mul(3) {
            return vec![[0, 0, size.0, size.1]];
        }
    }
    merged.sort_unstable_by_key(|rect| (rect[1], rect[0]));
    merged
}

// bounds fragmented damage lists for wayland damage_buffer and x11 shm by merging minimal-growth pairs
fn cap_damage_rects(mut boxes: Vec<[u32; 4]>, max_rects: usize, size: (u32, u32)) -> Vec<[u32; 4]> {
    let limit = max_rects.max(1);
    if boxes.len() <= limit {
        return boxes;
    }
    let area = |[l, t, r, b]: [u32; 4]| u64::from(r - l) * u64::from(b - t);
    while boxes.len() > limit {
        let mut best: Option<(u64, u64, usize, usize, [u32; 4])> = None;
        for i in 0..boxes.len() {
            let a = boxes[i];
            let area_a = area(a);
            for (j, &b) in boxes.iter().enumerate().skip(i + 1) {
                let union = [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ];
                let union_area = area(union);
                let waste = union_area.saturating_sub(area_a + area(b));
                let better = match best {
                    None => true,
                    Some((best_waste, best_area, _, _, _)) => {
                        waste < best_waste || (waste == best_waste && union_area < best_area)
                    }
                };
                if better {
                    best = Some((waste, union_area, i, j, union));
                }
            }
        }
        let Some((_, _, i, j, union)) = best else {
            break;
        };
        boxes[i] = union;
        boxes.swap_remove(j);
        boxes = coalesce_damage_boxes(&boxes, size);
    }
    boxes.sort_unstable_by_key(|rect| (rect[1], rect[0]));
    boxes
}

#[inline]
fn rgba_to_xrgb_scalar(src: &[u8], dst: &mut [u32]) {
    #[cfg(target_endian = "little")]
    {
        for (pixel, rgba) in dst.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
            let px = u32::from_le_bytes(*rgba);
            *pixel = ((px & 0x0000_00ff) << 16) | (px & 0x0000_ff00) | ((px >> 16) & 0x0000_00ff);
        }
    }
    #[cfg(not(target_endian = "little"))]
    {
        for (pixel, rgba) in dst.iter_mut().zip(src.as_chunks::<4>().0.iter()) {
            *pixel = u32::from(rgba[0]) << 16 | u32::from(rgba[1]) << 8 | u32::from(rgba[2]);
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[target_feature(enable = "avx2")]
unsafe fn rgba_to_xrgb_avx2(src: &[u8], dst: &mut [u32]) {
    use std::arch::x86_64::*;
    let mask = _mm256_setr_epi8(
        2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8, -1, 14, 13, 12, -1, 2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8,
        -1, 14, 13, 12, -1,
    );
    let chunks = dst.len() / 8;
    let mut sp = src.as_ptr();
    let mut dp = dst.as_mut_ptr();
    for _ in 0..chunks {
        // safety: chunks * 8 <= dst.len() and src.len() >= dst.len() * 4
        unsafe {
            let v = _mm256_loadu_si256(sp.cast::<__m256i>());
            let s = _mm256_shuffle_epi8(v, mask);
            _mm256_storeu_si256(dp.cast::<__m256i>(), s);
            sp = sp.add(32);
            dp = dp.add(8);
        }
    }
    let done = chunks * 8;
    if done < dst.len() {
        rgba_to_xrgb_scalar(&src[done * 4..], &mut dst[done..]);
    }
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[target_feature(enable = "ssse3")]
unsafe fn rgba_to_xrgb_ssse3(src: &[u8], dst: &mut [u32]) {
    use std::arch::x86_64::*;
    let mask = _mm_setr_epi8(2, 1, 0, -1, 6, 5, 4, -1, 10, 9, 8, -1, 14, 13, 12, -1);
    let chunks = dst.len() / 4;
    let mut sp = src.as_ptr();
    let mut dp = dst.as_mut_ptr();
    for _ in 0..chunks {
        // safety: chunks * 4 <= dst.len() and src.len() >= dst.len() * 4
        unsafe {
            let v = _mm_loadu_si128(sp.cast::<__m128i>());
            let s = _mm_shuffle_epi8(v, mask);
            _mm_storeu_si128(dp.cast::<__m128i>(), s);
            sp = sp.add(16);
            dp = dp.add(4);
        }
    }
    let done = chunks * 4;
    if done < dst.len() {
        rgba_to_xrgb_scalar(&src[done * 4..], &mut dst[done..]);
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
unsafe fn rgba_to_xrgb_neon(src: &[u8], dst: &mut [u32]) {
    use std::arch::aarch64::*;
    let idx: [u8; 16] = [2, 1, 0, 255, 6, 5, 4, 255, 10, 9, 8, 255, 14, 13, 12, 255];
    // safety: neon is mandatory on aarch64 and pointers stay within verified slice bounds
    unsafe {
        let mask = vld1q_u8(idx.as_ptr());
        let chunks = dst.len() / 4;
        let mut sp = src.as_ptr();
        let mut dp = dst.as_mut_ptr().cast::<u8>();
        for _ in 0..chunks {
            let v = vld1q_u8(sp);
            let s = vqtbl1q_u8(v, mask);
            vst1q_u8(dp, s);
            sp = sp.add(16);
            dp = dp.add(16);
        }
    }
    let done = (dst.len() / 4) * 4;
    if done < dst.len() {
        rgba_to_xrgb_scalar(&src[done * 4..], &mut dst[done..]);
    }
}

// converts packed rgba bytes into little-endian 0x00rrggbb softbuffer pixels
fn rgba_to_xrgb_span(src: &[u8], dst: &mut [u32]) {
    let count = dst.len().min(src.len() / 4);
    let src = &src[..count * 4];
    let dst = &mut dst[..count];
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        if count >= 8 && std::arch::is_x86_feature_detected!("avx2") {
            // safety: cpu feature checked above and slice lengths match count
            unsafe { rgba_to_xrgb_avx2(src, dst) };
            return;
        }
        if count >= 4 && std::arch::is_x86_feature_detected!("ssse3") {
            // safety: cpu feature checked above and slice lengths match count
            unsafe { rgba_to_xrgb_ssse3(src, dst) };
            return;
        }
    }
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        if count >= 4 {
            // safety: neon is guaranteed on aarch64 and slice lengths match count
            unsafe { rgba_to_xrgb_neon(src, dst) };
            return;
        }
    }
    rgba_to_xrgb_scalar(src, dst);
}

#[cfg(any(target_os = "windows", test))]
#[inline]
fn rgba_to_bgra_scalar(src: &[u8], dst: &mut [u8]) {
    for (to, from) in dst
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src.as_chunks::<4>().0)
    {
        *to = [from[2], from[1], from[0], from[3]];
    }
}

#[cfg(all(
    any(target_os = "windows", test),
    target_arch = "x86_64",
    target_endian = "little"
))]
#[target_feature(enable = "avx2")]
unsafe fn rgba_to_bgra_avx2(src: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let mask = _mm256_setr_epi8(
        2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15, 2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11,
        14, 13, 12, 15,
    );
    let chunks = dst.len() / 32;
    let mut sp = src.as_ptr();
    let mut dp = dst.as_mut_ptr();
    for _ in 0..chunks {
        // safety: chunks * 32 <= dst.len() == src.len()
        unsafe {
            let v = _mm256_loadu_si256(sp.cast::<__m256i>());
            let s = _mm256_shuffle_epi8(v, mask);
            _mm256_storeu_si256(dp.cast::<__m256i>(), s);
            sp = sp.add(32);
            dp = dp.add(32);
        }
    }
    let done = chunks * 32;
    if done < dst.len() {
        rgba_to_bgra_scalar(&src[done..], &mut dst[done..]);
    }
}

#[cfg(all(
    any(target_os = "windows", test),
    target_arch = "x86_64",
    target_endian = "little"
))]
#[target_feature(enable = "ssse3")]
unsafe fn rgba_to_bgra_ssse3(src: &[u8], dst: &mut [u8]) {
    use std::arch::x86_64::*;
    let mask = _mm_setr_epi8(2, 1, 0, 3, 6, 5, 4, 7, 10, 9, 8, 11, 14, 13, 12, 15);
    let chunks = dst.len() / 16;
    let mut sp = src.as_ptr();
    let mut dp = dst.as_mut_ptr();
    for _ in 0..chunks {
        // safety: chunks * 16 <= dst.len() == src.len()
        unsafe {
            let v = _mm_loadu_si128(sp.cast::<__m128i>());
            let s = _mm_shuffle_epi8(v, mask);
            _mm_storeu_si128(dp.cast::<__m128i>(), s);
            sp = sp.add(16);
            dp = dp.add(16);
        }
    }
    let done = chunks * 16;
    if done < dst.len() {
        rgba_to_bgra_scalar(&src[done..], &mut dst[done..]);
    }
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn rgba_to_bgra_span(src: &[u8], dst: &mut [u8]) {
    let bytes = (src.len().min(dst.len()) / 4) * 4;
    let src = &src[..bytes];
    let dst = &mut dst[..bytes];
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    {
        if bytes >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // safety: cpu feature checked above and slice lengths match bytes
            unsafe { rgba_to_bgra_avx2(src, dst) };
            return;
        }
        if bytes >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
            // safety: cpu feature checked above and slice lengths match bytes
            unsafe { rgba_to_bgra_ssse3(src, dst) };
            return;
        }
    }
    rgba_to_bgra_scalar(src, dst);
}

// expands damage touching the canvas edge so clamped padding pixels stay in sync with the surface
fn expand_canvas_edge_damage(
    boxes: &[[u32; 4]],
    canvas: (u32, u32),
    size: (u32, u32),
) -> Vec<[u32; 4]> {
    boxes
        .iter()
        .filter_map(|&[left, top, right, bottom]| {
            let right = if right >= canvas.0 { size.0 } else { right };
            let bottom = if bottom >= canvas.1 { size.1 } else { bottom };
            clip_box([left, top, right, bottom], size)
        })
        .collect()
}

// clips each repainted box to the surface, or returns the full surface when reuse is not valid
#[cfg(any(target_os = "windows", test))]
fn damage_boxes_from_damage(
    damage: Option<&(u64, Vec<[u32; 4]>)>,
    shown: Option<(u64, (u32, u32))>,
    can_reuse: bool,
    canvas: (u32, u32),
    size: (u32, u32),
) -> Vec<[u32; 4]> {
    match damage {
        Some((base, boxes)) if can_reuse && shown == Some((*base, size)) => {
            let expanded = expand_canvas_edge_damage(boxes, canvas, size);
            coalesce_damage_boxes(&expanded, size)
        }
        _ => clip_box([0, 0, size.0, size.1], size).into_iter().collect(),
    }
}

#[cfg(test)]
fn damage_boxes(
    revision: crate::paint::Revision,
    shown: Option<(u64, (u32, u32))>,
    can_reuse: bool,
    size: (u32, u32),
) -> Vec<[u32; 4]> {
    let damage = revision
        .damage()
        .map(|(base, boxes)| (base, boxes.iter().collect::<Vec<_>>()));
    damage_boxes_from_damage(damage.as_ref(), shown, can_reuse, size, size)
}

#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LinuxGpuPresentPath {
    WaylandDmabufZeroCopy,
    WaylandEglSurface,
    VulkanSwapchain,
    X11EglSurface,
    SoftwareShmDamage,
}

#[cfg_attr(not(test), allow(dead_code))]
fn select_linux_gpu_present_path(
    caps: &crate::host::GpuLinuxSurfaceCaps,
    handle: Option<NativeHandle>,
    format: crate::host::GpuTextureFormat,
    sample_count: u32,
) -> Result<LinuxGpuPresentPath, String> {
    if sample_count != 1 {
        return Err("linux gpu presentation requires a single-sampled texture".to_string());
    }
    if !format.is_presentable() {
        return Err(format!(
            "linux gpu presentation requires Rgba8Unorm, Bgra8Unorm, Rgba16Float, or Rgb10a2Unorm, got {format:?}"
        ));
    }
    let path = match handle {
        Some(NativeHandle::Wayland { .. }) => {
            if caps.supports_wayland_dmabuf_zero_copy() {
                LinuxGpuPresentPath::WaylandDmabufZeroCopy
            } else if caps.supports_vulkan_present() {
                LinuxGpuPresentPath::VulkanSwapchain
            } else if caps.supports_wayland_egl() {
                LinuxGpuPresentPath::WaylandEglSurface
            } else {
                LinuxGpuPresentPath::SoftwareShmDamage
            }
        }
        Some(NativeHandle::Xlib { .. } | NativeHandle::Xcb { .. }) => {
            if caps.supports_vulkan_present() {
                LinuxGpuPresentPath::VulkanSwapchain
            } else if caps.supports_x11_egl() {
                LinuxGpuPresentPath::X11EglSurface
            } else {
                LinuxGpuPresentPath::SoftwareShmDamage
            }
        }
        _ => LinuxGpuPresentPath::SoftwareShmDamage,
    };
    Ok(path)
}

// blits a clipped dirty rect from a host-gpu sdr or hdr texture into an xrgb framebuffer
fn blit_gpu_texture_region_to_xrgb(
    device: &crate::host::GpuDevice,
    texture: crate::host::GpuTexture,
    dst_size: (u32, u32),
    dirty_rect: [u32; 4],
    background: [u8; 3],
    dst: &mut [u32],
) -> Result<(), String> {
    let format = texture.format();
    if !format.is_presentable() {
        return Err(format!(
            "blit_gpu_texture_region_to_xrgb requires a presentable color format, got {format:?}"
        ));
    }
    let dst_w = dst_size.0 as usize;
    let dst_h = dst_size.1 as usize;
    let expected = dst_w
        .checked_mul(dst_h)
        .ok_or_else(|| "destination xrgb dimensions overflow".to_string())?;
    if dst.len() < expected {
        return Err(format!(
            "destination xrgb buffer len {} < {expected}",
            dst.len()
        ));
    }
    let Some([left, top, right, bottom]) = clip_box(dirty_rect, dst_size) else {
        return Ok(());
    };
    let pixels = device.read_texture(texture)?;
    let src_w = texture.width() as usize;
    let src_h = texture.height() as usize;
    let bpp = format.bytes_per_pixel() as usize;
    let fill =
        u32::from(background[0]) << 16 | u32::from(background[1]) << 8 | u32::from(background[2]);
    let src_stride = src_w * bpp;
    let (left, top, right, bottom) = (left as usize, top as usize, right as usize, bottom as usize);
    for y in top..bottom {
        let row_dst = &mut dst[y * dst_w + left..y * dst_w + right];
        if y < src_h && left < src_w {
            let copy_end = right.min(src_w);
            let copy_len = copy_end - left;
            let row_src = &pixels[y * src_stride + left * bpp..y * src_stride + copy_end * bpp];
            match format {
                crate::host::GpuTextureFormat::Rgba8Unorm => {
                    rgba_to_xrgb_span(row_src, &mut row_dst[..copy_len]);
                }
                crate::host::GpuTextureFormat::Bgra8Unorm => {
                    for (px, out) in row_src
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(&mut row_dst[..copy_len])
                    {
                        *out = u32::from(px[2]) << 16 | u32::from(px[1]) << 8 | u32::from(px[0]);
                    }
                }
                crate::host::GpuTextureFormat::Rgba16Float => {
                    for (px, out) in row_src
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .zip(&mut row_dst[..copy_len])
                    {
                        let c = crate::host::gpu::decode_pixel_slice(format, px);
                        let mapped = crate::host::gpu::tone_map_rgb(
                            [c[0], c[1], c[2]],
                            crate::host::gpu::GpuToneMappingMode::Reinhard,
                            12.5,
                        );
                        let r = (crate::host::gpu::linear_to_srgb(mapped[0]) * 255.0 + 0.5) as u8;
                        let g = (crate::host::gpu::linear_to_srgb(mapped[1]) * 255.0 + 0.5) as u8;
                        let b = (crate::host::gpu::linear_to_srgb(mapped[2]) * 255.0 + 0.5) as u8;
                        *out = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
                    }
                }
                crate::host::GpuTextureFormat::Rgb10a2Unorm => {
                    for (px, out) in row_src
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .zip(&mut row_dst[..copy_len])
                    {
                        let c = crate::host::gpu::decode_pixel_slice(format, px);
                        let r = (c[0].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let g = (c[1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        let b = (c[2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                        *out = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
                    }
                }
                _ => {}
            }
            if copy_len < row_dst.len() {
                row_dst[copy_len..].fill(fill);
            }
        } else {
            row_dst.fill(fill);
        }
    }
    Ok(())
}

// blits a host-gpu rgba8 or bgra8 texture into a software xrgb framebuffer with background padding
pub fn blit_gpu_texture_to_xrgb(
    device: &crate::host::GpuDevice,
    texture: crate::host::GpuTexture,
    dst_size: (u32, u32),
    background: [u8; 3],
    dst: &mut [u32],
) -> Result<(), String> {
    blit_gpu_texture_region_to_xrgb(
        device,
        texture,
        dst_size,
        [0, 0, dst_size.0, dst_size.1],
        background,
        dst,
    )
}

// blits a host-gpu rgba8 or bgra8 texture into a premultiplied bgra layered-window dib buffer
pub fn blit_gpu_texture_to_premultiplied_bgra(
    device: &crate::host::GpuDevice,
    texture: crate::host::GpuTexture,
    dst_size: (u32, u32),
    dst: &mut [u8],
) -> Result<(), String> {
    let is_bgra = match texture.format() {
        crate::host::GpuTextureFormat::Rgba8Unorm => false,
        crate::host::GpuTextureFormat::Bgra8Unorm => true,
        other => {
            return Err(format!(
                "blit_gpu_texture_to_premultiplied_bgra requires Rgba8Unorm or Bgra8Unorm, got {other:?}"
            ));
        }
    };
    let dst_w = dst_size.0 as usize;
    let dst_h = dst_size.1 as usize;
    let expected = dst_w
        .checked_mul(dst_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "destination layered dimensions overflow".to_string())?;
    if dst.len() < expected {
        return Err(format!(
            "destination layered buffer len {} < {expected}",
            dst.len()
        ));
    }
    let pixels = device.read_texture(texture)?;
    let src_w = texture.width() as usize;
    let src_h = texture.height() as usize;
    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    for y in 0..dst_h {
        let row_dst = &mut dst[y * dst_stride..(y + 1) * dst_stride];
        if y < copy_h {
            let row_src = &pixels[y * src_stride..y * src_stride + copy_w * 4];
            for (src, out) in row_src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(row_dst[..copy_w * 4].as_chunks_mut::<4>().0.iter_mut())
            {
                let (r, g, b, a) = if is_bgra {
                    (src[2], src[1], src[0], src[3])
                } else {
                    (src[0], src[1], src[2], src[3])
                };
                if a == 255 {
                    *out = [b, g, r, 255];
                } else if a == 0 {
                    *out = [0, 0, 0, 0];
                } else {
                    let premul = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
                    *out = [premul(b), premul(g), premul(r), a];
                }
            }
            if copy_w < dst_w {
                row_dst[copy_w * 4..].fill(0);
            }
        } else {
            row_dst.fill(0);
        }
    }
    Ok(())
}

// presents a webgpu canvas surface into a software xrgb framebuffer and rotates its swapchain
pub fn present_canvas_surface_to_xrgb(
    surface: &mut crate::host::gpu::GpuCanvasSurface,
    dst_size: (u32, u32),
    background: [u8; 3],
    dst: &mut [u32],
) -> Result<u64, String> {
    let texture = surface.present_texture()?;
    if surface.alpha_mode() == crate::host::gpu::GpuCanvasAlphaMode::Opaque {
        blit_gpu_texture_to_xrgb(surface.device(), texture, dst_size, background, dst)?;
        return Ok(surface.mark_presented());
    }
    let is_bgra = match texture.format() {
        crate::host::GpuTextureFormat::Rgba8Unorm => false,
        crate::host::GpuTextureFormat::Bgra8Unorm => true,
        other => {
            return Err(format!(
                "present_canvas_surface_to_xrgb requires Rgba8Unorm or Bgra8Unorm, got {other:?}"
            ));
        }
    };
    let dst_w = dst_size.0 as usize;
    let dst_h = dst_size.1 as usize;
    let expected = dst_w
        .checked_mul(dst_h)
        .ok_or_else(|| "destination xrgb dimensions overflow".to_string())?;
    if dst.len() < expected {
        return Err(format!(
            "destination xrgb buffer len {} < {expected}",
            dst.len()
        ));
    }
    let pixels = surface.device().read_texture(texture)?;
    let src_w = texture.width() as usize;
    let src_h = texture.height() as usize;
    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);
    let src_stride = src_w * 4;
    let [bg_r, bg_g, bg_b] = background;
    let fill = u32::from(bg_r) << 16 | u32::from(bg_g) << 8 | u32::from(bg_b);
    for y in 0..dst_h {
        let row_dst = &mut dst[y * dst_w..(y + 1) * dst_w];
        if y < copy_h {
            let row_src = &pixels[y * src_stride..y * src_stride + copy_w * 4];
            for (src, out) in row_src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(row_dst[..copy_w].iter_mut())
            {
                let (r, g, b, a) = if is_bgra {
                    (src[2], src[1], src[0], src[3])
                } else {
                    (src[0], src[1], src[2], src[3])
                };
                if a == 255 {
                    *out = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
                } else if a == 0 {
                    // premultiplied zero alpha composites as background plus any emissive rgb
                    let cr = r.saturating_add(bg_r);
                    let cg = g.saturating_add(bg_g);
                    let cb = b.saturating_add(bg_b);
                    *out = u32::from(cr) << 16 | u32::from(cg) << 8 | u32::from(cb);
                } else {
                    let inv = u16::from(255 - a);
                    let blend = |fg: u8, bg: u8| -> u8 {
                        fg.saturating_add(((u16::from(bg) * inv + 127) / 255) as u8)
                    };
                    *out = u32::from(blend(r, bg_r)) << 16
                        | u32::from(blend(g, bg_g)) << 8
                        | u32::from(blend(b, bg_b));
                }
            }
            if copy_w < dst_w {
                row_dst[copy_w..].fill(fill);
            }
        } else {
            row_dst.fill(fill);
        }
    }
    Ok(surface.mark_presented())
}

// presents a webgpu canvas surface into a premultiplied bgra buffer honoring its alpha mode
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn present_canvas_surface_to_premultiplied_bgra(
    surface: &mut crate::host::gpu::GpuCanvasSurface,
    dst_size: (u32, u32),
    dst: &mut [u8],
) -> Result<u64, String> {
    let texture = surface.present_texture()?;
    let is_bgra = match texture.format() {
        crate::host::GpuTextureFormat::Rgba8Unorm => false,
        crate::host::GpuTextureFormat::Bgra8Unorm => true,
        other => {
            return Err(format!(
                "present_canvas_surface_to_premultiplied_bgra requires Rgba8Unorm or Bgra8Unorm, got {other:?}"
            ));
        }
    };
    let dst_w = dst_size.0 as usize;
    let dst_h = dst_size.1 as usize;
    let expected = dst_w
        .checked_mul(dst_h)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "destination layered dimensions overflow".to_string())?;
    if dst.len() < expected {
        return Err(format!(
            "destination layered buffer len {} < {expected}",
            dst.len()
        ));
    }
    let pixels = surface.device().read_texture(texture)?;
    let opaque = surface.alpha_mode() == crate::host::gpu::GpuCanvasAlphaMode::Opaque;
    let src_w = texture.width() as usize;
    let src_h = texture.height() as usize;
    let copy_w = src_w.min(dst_w);
    let copy_h = src_h.min(dst_h);
    let src_stride = src_w * 4;
    let dst_stride = dst_w * 4;
    for y in 0..dst_h {
        let row_dst = &mut dst[y * dst_stride..(y + 1) * dst_stride];
        if y < copy_h {
            let row_src = &pixels[y * src_stride..y * src_stride + copy_w * 4];
            for (src, out) in row_src
                .as_chunks::<4>()
                .0
                .iter()
                .zip(row_dst[..copy_w * 4].as_chunks_mut::<4>().0.iter_mut())
            {
                let (r, g, b, a) = if is_bgra {
                    (src[2], src[1], src[0], src[3])
                } else {
                    (src[0], src[1], src[2], src[3])
                };
                if opaque {
                    *out = [b, g, r, 255];
                } else {
                    // clamp channels to alpha for win32 layered premultiplied compositing safety
                    *out = [b.min(a), g.min(a), r.min(a), a];
                }
            }
            if copy_w < dst_w {
                row_dst[copy_w * 4..].fill(0);
            }
        } else {
            row_dst.fill(0);
        }
    }
    Ok(surface.mark_presented())
}

// copies the left, top, right and bottom box of the canvas into a surface buffer
fn present_frame(
    frame: &Frame,
    (width, _): (u32, u32),
    [left, top, right, bottom]: [u32; 4],
    buffer: &mut [u32],
) {
    let pixels = frame.canvas.rgba_pixels();
    let stride = frame.canvas.bytes_per_row();
    let width = width as usize;
    let canvas_width = frame.canvas.width() as usize;
    let limit = canvas_width.min(width);
    let left = (left as usize).min(limit);
    let right = (right as usize).min(limit);
    let top = top as usize;
    let bottom = bottom.min(frame.canvas.height()) as usize;
    if left >= right || top >= bottom {
        return;
    }
    // single flat simd pass when copying full-width contiguous rows
    if left == 0 && right == width && width == canvas_width && stride == width * 4 {
        rgba_to_xrgb_span(
            &pixels[top * stride..bottom * stride],
            &mut buffer[top * width..bottom * width],
        );
        return;
    }
    for row in top..bottom {
        let source = &pixels[row * stride + left * 4..row * stride + right * 4];
        let target = &mut buffer[row * width + left..row * width + right];
        rgba_to_xrgb_span(source, target);
    }
}

// copies an earlier-size canvas directly into a software surface buffer, scaling across dpi
// switches when dpi_ratio differs from 1.0 and filling exposed edges with the page background
fn present_stale_software_scaled(
    frame: &Frame,
    (width, height): (u32, u32),
    dpi_ratio: f32,
    buffer: &mut [u32],
) {
    let (columns, rows) = (width as usize, height as usize);
    let canvas = &frame.canvas;
    let pixels = canvas.rgba_pixels();
    let stride = canvas.bytes_per_row();
    let (canvas_columns, canvas_rows) = (canvas.width() as usize, canvas.height() as usize);
    let [red, green, blue] = frame.background;
    let fill = u32::from(red) << 16 | u32::from(green) << 8 | u32::from(blue);
    let ratio = if dpi_ratio.is_finite() && (0.25..=4.0).contains(&dpi_ratio) {
        dpi_ratio
    } else {
        1.0
    };
    if (ratio - 1.0).abs() > 1e-3 && canvas_columns > 0 && canvas_rows > 0 {
        let scaled_columns =
            ((canvas_columns as f32 * ratio).round().max(1.0) as usize).min(columns);
        let scaled_rows = ((canvas_rows as f32 * ratio).round().max(1.0) as usize).min(rows);
        let inv = 1.0 / ratio;
        let x_offsets: Vec<usize> = (0..scaled_columns)
            .map(|col| (((col as f32 + 0.5) * inv).floor() as usize).min(canvas_columns - 1) * 4)
            .collect();
        for row in 0..scaled_rows {
            let src_y = (((row as f32 + 0.5) * inv).floor() as usize).min(canvas_rows - 1);
            let source = &pixels[src_y * stride..src_y * stride + canvas_columns * 4];
            let target = &mut buffer[row * columns..(row + 1) * columns];
            for (pixel, &src_off) in target[..scaled_columns].iter_mut().zip(&x_offsets) {
                let rgba = &source[src_off..src_off + 4];
                *pixel = u32::from(rgba[0]) << 16 | u32::from(rgba[1]) << 8 | u32::from(rgba[2]);
            }
            target[scaled_columns..].fill(fill);
        }
        if scaled_rows < rows {
            buffer[scaled_rows * columns..rows * columns].fill(fill);
        }
        return;
    }
    let shared_columns = columns.min(canvas_columns);
    let shared_rows = rows.min(canvas_rows);
    if shared_columns == columns && columns == canvas_columns && stride == columns * 4 {
        rgba_to_xrgb_span(
            &pixels[..shared_rows * stride],
            &mut buffer[..shared_rows * columns],
        );
    } else {
        for row in 0..shared_rows {
            let source = &pixels[row * stride..row * stride + shared_columns * 4];
            let target = &mut buffer[row * columns..(row + 1) * columns];
            rgba_to_xrgb_span(source, &mut target[..shared_columns]);
            target[shared_columns..].fill(fill);
        }
    }
    if shared_rows < rows {
        buffer[shared_rows * columns..rows * columns].fill(fill);
    }
}

#[cfg(test)]
fn present_stale_software(frame: &Frame, size: (u32, u32), buffer: &mut [u32]) {
    present_stale_software_scaled(frame, size, 1.0, buffer);
}

// packs premultiplied RGBA canvas pixels into a top-down premultiplied BGRA DIB section,
// clearing any pixels past the canvas edge to transparent
#[cfg(any(target_os = "windows", test))]
fn pack_layered_frame(
    frame: &Frame,
    (width, height): (u32, u32),
    [left, top, right, bottom]: [u32; 4],
    dst: &mut [u8],
) {
    let (width, height) = (width as usize, height as usize);
    let canvas = &frame.canvas;
    let pixels = canvas.rgba_pixels();
    let stride = canvas.bytes_per_row();
    let (canvas_width, canvas_height) = (canvas.width() as usize, canvas.height() as usize);
    let dst_left = (left as usize).min(width);
    let dst_right = (right as usize).min(width).max(dst_left);
    let dst_top = (top as usize).min(height);
    let dst_bottom = (bottom as usize).min(height).max(dst_top);
    let src_end = dst_right.min(canvas_width);
    let clear_start = dst_left.max(src_end);
    if dst_left == 0
        && dst_right == width
        && width <= canvas_width
        && stride == width * 4
        && dst_bottom <= canvas_height
    {
        rgba_to_bgra_span(
            &pixels[dst_top * stride..dst_bottom * stride],
            &mut dst[dst_top * width * 4..dst_bottom * width * 4],
        );
        return;
    }
    for row in dst_top..dst_bottom {
        let dst_row = &mut dst[row * width * 4..(row + 1) * width * 4];
        if row < canvas_height {
            if dst_left < src_end {
                let source = &pixels[row * stride + dst_left * 4..row * stride + src_end * 4];
                let target = &mut dst_row[dst_left * 4..src_end * 4];
                rgba_to_bgra_span(source, target);
            }
            if clear_start < dst_right {
                dst_row[clear_start * 4..dst_right * 4].fill(0);
            }
        } else {
            dst_row[dst_left * 4..dst_right * 4].fill(0);
        }
    }
}

// a native window move only starts while the primary button is physically held on this window
fn should_drag_window(pressed: &[PointerButton], held: bool) -> bool {
    pressed.contains(&PointerButton::Primary) && held
}

// composites video planes beneath the premultiplied software canvas while directcomposition warms up
fn composite_planes_software(frame: &Frame, (width, height): (u32, u32), buffer: &mut [u32]) {
    composite_planes(frame, (width, height), |x, y, [r, g, b]| {
        buffer[y * width as usize + x] = u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b);
    });
}

// composites video planes beneath the premultiplied layered dib while directcomposition warms up
#[cfg(any(target_os = "windows", test))]
fn composite_planes_layered(frame: &Frame, (width, height): (u32, u32), dst: &mut [u8]) {
    composite_planes(frame, (width, height), |x, y, [r, g, b]| {
        let offset = (y * width as usize + x) * 4;
        dst[offset..offset + 4].copy_from_slice(&[b, g, r, 255]);
    });
}

fn composite_planes(
    frame: &Frame,
    (width, height): (u32, u32),
    mut put: impl FnMut(usize, usize, [u8; 3]),
) {
    let canvas = &frame.canvas;
    let pixels = canvas.rgba_pixels();
    let stride = canvas.bytes_per_row();
    let (canvas_width, canvas_height) = (canvas.width() as usize, canvas.height() as usize);
    let (width, height) = (width as usize, height as usize);
    for (plane, image, surface) in &frame.planes {
        if plane.scale.0 <= 0.0 || plane.scale.1 <= 0.0 {
            continue;
        }
        let (img_width, img_height) = (plane.size.0 as usize, plane.size.1 as usize);
        if img_width == 0 || img_height == 0 {
            continue;
        }
        let readback = (image.pixels.len() < img_width * img_height)
            .then(|| surface.as_ref().and_then(|surface| surface.read().ok()))
            .flatten()
            .filter(|bgra| bgra.len() >= img_width * img_height * 4);
        if image.pixels.len() < img_width * img_height && readback.is_none() {
            continue;
        }
        let left = (plane.bounds[0] as usize).min(width);
        let top = (plane.bounds[1] as usize).min(height);
        let right = (plane.bounds[2] as usize).min(width);
        let bottom = (plane.bounds[3] as usize).min(height);
        if left >= right || top >= bottom {
            continue;
        }
        let max_x = (img_width - 1) as f32;
        let max_y = (img_height - 1) as f32;
        for dy in top..bottom {
            let sy = (((dy as f32 + 0.5) - plane.origin.1) / plane.scale.1)
                .floor()
                .clamp(0.0, max_y) as usize;
            let row_offset = sy * img_width;
            for dx in left..right {
                let sx = (((dx as f32 + 0.5) - plane.origin.0) / plane.scale.0)
                    .floor()
                    .clamp(0.0, max_x) as usize;
                let (vr, vg, vb) = if let Some(bgra) = &readback {
                    let at = (row_offset + sx) * 4;
                    (bgra[at + 2], bgra[at + 1], bgra[at])
                } else {
                    let color = image.pixels[row_offset + sx];
                    (color.red, color.green, color.blue)
                };
                let [cr, cg, cb, ca] = if dy < canvas_height && dx < canvas_width {
                    let at = dy * stride + dx * 4;
                    [pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]]
                } else {
                    [0, 0, 0, 0]
                };
                let inv = u16::from(255 - ca);
                let out = [
                    cr.saturating_add(((u16::from(vr) * inv + 127) / 255) as u8),
                    cg.saturating_add(((u16::from(vg) * inv + 127) / 255) as u8),
                    cb.saturating_add(((u16::from(vb) * inv + 127) / 255) as u8),
                ];
                put(dx, dy, out);
            }
        }
    }
}

fn resolve_cursor(
    page: crate::css::Cursor,
    edge: Option<ResizeDirection>,
    cursor_inside: bool,
) -> (CursorIcon, bool) {
    if !cursor_inside {
        return (CursorIcon::Default, true);
    }
    if let Some(direction) = edge {
        let icon = match direction {
            ResizeDirection::North | ResizeDirection::South => CursorIcon::NsResize,
            ResizeDirection::East | ResizeDirection::West => CursorIcon::EwResize,
            ResizeDirection::NorthWest | ResizeDirection::SouthEast => CursorIcon::NwseResize,
            ResizeDirection::NorthEast | ResizeDirection::SouthWest => CursorIcon::NeswResize,
        };
        return (icon, true);
    }
    use crate::css::Cursor;
    let icon = match page {
        Cursor::Auto | Cursor::Default | Cursor::None => CursorIcon::Default,
        Cursor::ContextMenu => CursorIcon::ContextMenu,
        Cursor::Help => CursorIcon::Help,
        Cursor::Pointer => CursorIcon::Pointer,
        Cursor::Progress => CursorIcon::Progress,
        Cursor::Wait => CursorIcon::Wait,
        Cursor::Cell => CursorIcon::Cell,
        Cursor::Crosshair => CursorIcon::Crosshair,
        Cursor::Text => CursorIcon::Text,
        Cursor::VerticalText => CursorIcon::VerticalText,
        Cursor::Alias => CursorIcon::Alias,
        Cursor::Copy => CursorIcon::Copy,
        Cursor::Move => CursorIcon::Move,
        Cursor::NoDrop => CursorIcon::NoDrop,
        Cursor::NotAllowed => CursorIcon::NotAllowed,
        Cursor::Grab => CursorIcon::Grab,
        Cursor::Grabbing => CursorIcon::Grabbing,
        Cursor::EResize => CursorIcon::EResize,
        Cursor::NResize => CursorIcon::NResize,
        Cursor::NeResize => CursorIcon::NeResize,
        Cursor::NwResize => CursorIcon::NwResize,
        Cursor::SResize => CursorIcon::SResize,
        Cursor::SeResize => CursorIcon::SeResize,
        Cursor::SwResize => CursorIcon::SwResize,
        Cursor::WResize => CursorIcon::WResize,
        Cursor::EwResize => CursorIcon::EwResize,
        Cursor::NsResize => CursorIcon::NsResize,
        Cursor::NeswResize => CursorIcon::NeswResize,
        Cursor::NwseResize => CursorIcon::NwseResize,
        Cursor::ColResize => CursorIcon::ColResize,
        Cursor::RowResize => CursorIcon::RowResize,
        Cursor::AllScroll => CursorIcon::AllScroll,
        Cursor::ZoomIn => CursorIcon::ZoomIn,
        Cursor::ZoomOut => CursorIcon::ZoomOut,
    };
    (icon, page != Cursor::None)
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let raw_path = &rest[slash..];
    let clean_path = raw_path.split(['?', '#']).next().unwrap_or(raw_path);
    let mut decoded = Vec::with_capacity(clean_path.len());
    let bytes = clean_path.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    if decoded.is_empty() || decoded.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(std::ffi::OsString::from_vec(decoded)))
    }
    #[cfg(not(unix))]
    {
        let text = String::from_utf8(decoded).ok()?;
        let normalized = if text.len() >= 3
            && text.as_bytes()[0] == b'/'
            && text.as_bytes()[1].is_ascii_alphabetic()
            && text.as_bytes()[2] == b':'
        {
            &text[1..]
        } else {
            text.as_str()
        };
        Some(PathBuf::from(normalized))
    }
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// parses rfc 2483 text/uri-list payloads from wayland or x11 drag-and-drop transfers
#[cfg_attr(not(test), allow(dead_code))]
fn parse_uri_list(raw: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in raw.split('\n') {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(path) = decode_file_uri(line) {
            record_dropped_path(&mut paths, path);
        }
    }
    paths
}

// scales and clamps a css ime candidate rect into physical window bounds so os popups stay visible
fn clamp_ime_cursor_area(
    css_rect: [f32; 4],
    scale: f32,
    surface_size: (u32, u32),
) -> Option<([i32; 2], [u32; 2])> {
    let (surf_w, surf_h) = surface_size;
    if surf_w == 0 || surf_h == 0 || !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    if css_rect.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let max_x = surf_w.saturating_sub(1) as f64;
    let max_y = surf_h.saturating_sub(1) as f64;
    let s = f64::from(scale);
    let x = (f64::from(css_rect[0]) * s).round().clamp(0.0, max_x) as i32;
    let y = (f64::from(css_rect[1]) * s).round().clamp(0.0, max_y) as i32;
    let avail_w = surf_w.saturating_sub(x as u32).max(1);
    let avail_h = surf_h.saturating_sub(y as u32).max(1);
    let w = (f64::from(css_rect[2].max(1.0)) * s)
        .round()
        .clamp(1.0, f64::from(avail_w)) as u32;
    let h = (f64::from(css_rect[3].max(1.0)) * s)
        .round()
        .clamp(1.0, f64::from(avail_h)) as u32;
    Some(([x, y], [w, h]))
}

// ignores empty paths, normalizes file uris, and deduplicates repeated entries within one drop burst
// how long the last pages get to hear that they are closed
const LEAVE_LIMIT: std::time::Duration = std::time::Duration::from_millis(500);
// how often the place of files held over a window is looked at
const HELD_FILES_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);

fn record_dropped_path(dropped: &mut Vec<PathBuf>, path: PathBuf) {
    if path.as_os_str().is_empty() {
        return;
    }
    let path = if let Some(text) = path.to_str()
        && text.len() > 7
        && text[..7].eq_ignore_ascii_case("file://")
    {
        let Some(decoded) = decode_file_uri(text) else {
            return;
        };
        decoded
    } else {
        path
    };
    if dropped.iter().any(|existing| existing == &path) {
        return;
    }
    dropped.push(path);
}

fn drop_payload(paths: &[PathBuf]) -> String {
    let quoted: Vec<_> = paths
        .iter()
        .map(|path| crate::script::json_quote(&path.to_string_lossy()))
        .collect();
    format!(r#"{{"paths":[{}]}}"#, quoted.join(","))
}

// the palette windows forces on applications while its high contrast setting is on, as
// chromium maps it: the window colours for the page and its fields, the hot light for links
#[cfg(target_os = "windows")]
fn forced_palette() -> Option<crate::css::SystemColors> {
    use windows::Win32::Graphics::Gdi::{
        COLOR_BTNFACE, COLOR_BTNTEXT, COLOR_GRAYTEXT, COLOR_HIGHLIGHT, COLOR_HIGHLIGHTTEXT,
        COLOR_HOTLIGHT, COLOR_WINDOW, COLOR_WINDOWTEXT, GetSysColor, SYS_COLOR_INDEX,
    };
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETHIGHCONTRAST, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
    };
    let mut state = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure is the one the query fills, and names its own size
    unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            state.cbSize,
            Some((&raw mut state).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    if !state.dwFlags.contains(HCF_HIGHCONTRASTON) {
        return None;
    }
    let color = |index: SYS_COLOR_INDEX| {
        // SAFETY: reads one entry of the system colour table
        let value = unsafe { GetSysColor(index) };
        crate::css::Color::opaque(value as u8, (value >> 8) as u8, (value >> 16) as u8)
    };
    let (link, text) = (color(COLOR_HOTLIGHT), color(COLOR_BTNTEXT));
    Some(crate::css::SystemColors {
        canvas: color(COLOR_WINDOW),
        canvas_text: color(COLOR_WINDOWTEXT),
        link_text: link,
        visited_text: link,
        active_text: link,
        gray_text: color(COLOR_GRAYTEXT),
        highlight: color(COLOR_HIGHLIGHT),
        highlight_text: color(COLOR_HIGHLIGHTTEXT),
        button_face: color(COLOR_BTNFACE),
        button_text: text,
        button_border: text,
        field: color(COLOR_WINDOW),
        field_text: color(COLOR_WINDOWTEXT),
    })
}

#[cfg(not(target_os = "windows"))]
fn forced_palette() -> Option<crate::css::SystemColors> {
    None
}

// windows uses u32 max to indicate scrolling one screen per notch
const WHEEL_PAGESCROLL: u32 = u32::MAX;
const DEFAULT_WHEEL_LINES: u32 = 3;
const DEFAULT_WHEEL_PIXELS: f32 = 40.0;

fn scale_wheel_lines(lines: f32, scroll_lines: u32, viewport_height: f32) -> f32 {
    if !lines.is_finite() || lines == 0.0 || scroll_lines == 0 {
        return 0.0;
    }
    if scroll_lines == WHEEL_PAGESCROLL {
        lines * (viewport_height * 0.875).max(DEFAULT_WHEEL_PIXELS)
    } else {
        lines * (DEFAULT_WHEEL_PIXELS * (scroll_lines as f32 / DEFAULT_WHEEL_LINES as f32))
    }
}

fn scale_wheel_chars(chars: f32, scroll_chars: u32) -> f32 {
    if !chars.is_finite() || chars == 0.0 || scroll_chars == 0 {
        return 0.0;
    }
    chars * (DEFAULT_WHEEL_PIXELS * (scroll_chars as f32 / DEFAULT_WHEEL_LINES as f32))
}

#[cfg(target_os = "windows")]
fn system_wheel_settings() -> (u32, u32) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SPI_GETWHEELSCROLLCHARS, SPI_GETWHEELSCROLLLINES, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        SystemParametersInfoW,
    };
    let mut lines = DEFAULT_WHEEL_LINES;
    let mut chars = DEFAULT_WHEEL_LINES;
    // safety: each spi query writes a single u32 into the provided output slot
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&raw mut lines).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let _ = SystemParametersInfoW(
            SPI_GETWHEELSCROLLCHARS,
            0,
            Some((&raw mut chars).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    (lines, chars)
}

#[cfg(not(target_os = "windows"))]
fn system_wheel_settings() -> (u32, u32) {
    (DEFAULT_WHEEL_LINES, DEFAULT_WHEEL_LINES)
}

fn wheel_line_delta(dx: f32, dy: f32, viewport_height: f32) -> (f32, f32) {
    let (scroll_lines, scroll_chars) = system_wheel_settings();
    (
        scale_wheel_chars(dx, scroll_chars),
        -scale_wheel_lines(dy, scroll_lines, viewport_height),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Monitor, PointerButton, ResizeDirection, centred, composite_planes_layered,
        composite_planes_software, damage_boxes, layout_viewport, pack_layered_frame,
        present_frame, present_stale_software, resize_direction, should_drag_window,
    };

    #[test]
    fn drag_window_requires_a_held_primary_press_on_the_window() {
        assert!(should_drag_window(&[PointerButton::Primary], true));
        assert!(!should_drag_window(&[PointerButton::Primary], false));
        assert!(!should_drag_window(&[], true));
        assert!(!should_drag_window(&[PointerButton::Secondary], true));
    }

    #[test]
    fn software_and_layered_present_composite_video_planes_under_canvas_overlays() {
        struct MockSurface(Vec<u8>);
        impl crate::video::VideoSurface for MockSurface {
            fn shared_handle(&self) -> isize {
                0
            }
            fn read(&self) -> Result<Vec<u8>, String> {
                Ok(self.0.clone())
            }
        }

        // 4x2 canvas: left 2x2 is a clear video hole, top-right has a translucent white overlay
        let canvas = crate::paint::Canvas::new(4, 2, crate::css::Color::transparent()).overlaid(&[
            ([2.0, 0.0, 4.0, 2.0], crate::css::Color::opaque(10, 20, 30)),
            (
                [1.0, 0.0, 2.0, 2.0],
                crate::css::Color::rgba(255, 255, 255, 128),
            ),
        ]);
        let mut video = crate::image::Image::new(2, 2);
        video.pixels.fill(crate::css::Color::opaque(100, 150, 200));
        let plane = crate::paint::Plane {
            node: crate::dom::Document::new().root(),
            size: (2, 2),
            bounds: [0, 0, 2, 2],
            origin: (0.0, 0.0),
            scale: (1.0, 1.0),
        };
        let frame = crate::host::Frame {
            sequence: 1,
            viewport: crate::layout::Size {
                width: 4.0,
                height: 2.0,
            },
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [0, 0, 0],
            canvas: std::sync::Arc::new(canvas.clone()),
            planes: vec![(plane.clone(), std::sync::Arc::new(video), None)],
        };
        let mut buffer = vec![0u32; 4 * 2];
        present_frame(&frame, (4, 2), [0, 0, 4, 2], &mut buffer);
        composite_planes_software(&frame, (4, 2), &mut buffer);
        assert_eq!(buffer[0], (100 << 16) | (150 << 8) | 200);
        assert_eq!(buffer[2], (10 << 16) | (20 << 8) | 30);
        // translucent white over (100, 150, 200) blends brighter than the raw video pixel
        assert!((buffer[1] >> 16) > 100 && ((buffer[1] >> 8) & 0xff) > 150);

        // unread gpu surface falls back to surface.read() bgra pixels for both software and layered
        let mut empty = crate::image::Image::new(2, 2);
        empty.pixels.clear();
        let bgra = [200u8, 150, 100, 255].repeat(4);
        let surface_frame = crate::host::Frame {
            planes: vec![(
                plane,
                std::sync::Arc::new(empty),
                Some(std::sync::Arc::new(MockSurface(bgra))),
            )],
            ..frame
        };
        let mut layered = vec![0u8; 4 * 2 * 4];
        pack_layered_frame(&surface_frame, (4, 2), [0, 0, 4, 2], &mut layered);
        composite_planes_layered(&surface_frame, (4, 2), &mut layered);
        assert_eq!(&layered[0..4], &[200, 150, 100, 255]);
        assert_eq!(&layered[8..12], &[30, 20, 10, 255]);
    }

    #[test]
    fn a_software_present_copies_only_the_box_it_is_given() {
        let frame = crate::host::Frame {
            sequence: 0,
            viewport: crate::layout::Size {
                width: 4.0,
                height: 3.0,
            },
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [255, 255, 255],
            canvas: std::sync::Arc::new(crate::paint::Canvas::new(
                4,
                3,
                crate::css::Color::opaque(1, 2, 3),
            )),
            planes: Vec::new(),
        };
        let mut buffer = vec![7; 5 * 3];
        present_frame(&frame, (5, 3), [1, 1, 3, 2], &mut buffer);
        let painted = 0x01_02_03;
        assert_eq!(
            buffer,
            [7, 7, 7, 7, 7, 7, painted, painted, 7, 7, 7, 7, 7, 7, 7]
        );
        present_frame(&frame, (5, 3), [0, 0, 5, 3], &mut buffer);
        assert!(
            buffer
                .chunks(5)
                .all(|row| row[..4] == [painted; 4] && row[4] == 7),
            "the surface past the canvas is left alone"
        );
    }

    #[test]
    fn stale_software_present_fills_exposed_edges_with_background() {
        let frame = crate::host::Frame {
            sequence: 0,
            viewport: crate::layout::Size {
                width: 2.0,
                height: 2.0,
            },
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [10, 20, 30],
            canvas: std::sync::Arc::new(crate::paint::Canvas::new(
                2,
                2,
                crate::css::Color::opaque(1, 2, 3),
            )),
            planes: Vec::new(),
        };
        let mut buffer = vec![0; 4 * 3];
        present_stale_software(&frame, (4, 3), &mut buffer);
        let painted = 0x01_02_03;
        let fill = 0x0a_14_1e;
        assert_eq!(
            buffer,
            [
                painted, painted, fill, fill, painted, painted, fill, fill, fill, fill, fill, fill,
            ]
        );
        let mut shrunk = vec![0; 1];
        present_stale_software(&frame, (1, 1), &mut shrunk);
        assert_eq!(shrunk, [painted]);
    }

    #[test]
    fn layered_present_swizzles_premultiplied_bgra_and_clears_past_canvas() {
        let frame = crate::host::Frame {
            sequence: 0,
            viewport: crate::layout::Size {
                width: 2.0,
                height: 2.0,
            },
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [255, 255, 255],
            canvas: std::sync::Arc::new(
                crate::paint::Canvas::new(2, 2, crate::css::Color::transparent()).overlaid(&[(
                    [0.0, 0.0, 2.0, 2.0],
                    crate::css::Color::rgba(100, 150, 200, 128),
                )]),
            ),
            planes: Vec::new(),
        };
        let pixel = &frame.canvas.rgba_pixels()[..4];
        let bgra = [pixel[2], pixel[1], pixel[0], pixel[3]];
        assert_eq!(bgra[3], 128);
        let mut dst = vec![99u8; 3 * 3 * 4];
        pack_layered_frame(&frame, (3, 3), [0, 0, 3, 3], &mut dst);
        let px = |x: usize, y: usize| -> [u8; 4] {
            dst[(y * 3 + x) * 4..(y * 3 + x + 1) * 4]
                .try_into()
                .unwrap()
        };
        assert_eq!(px(0, 0), bgra);
        assert_eq!(px(1, 1), bgra);
        assert_eq!(px(2, 0), [0, 0, 0, 0]);
        assert_eq!(px(0, 2), [0, 0, 0, 0]);
        assert_eq!(px(2, 2), [0, 0, 0, 0]);

        // partial update leaves untouched pixels alone and clears overhang
        let mut partial = vec![77u8; 3 * 3 * 4];
        pack_layered_frame(&frame, (3, 3), [1, 1, 3, 2], &mut partial);
        assert_eq!(&partial[0..4], &[77, 77, 77, 77]);
        assert_eq!(&partial[16..20], &bgra);
        assert_eq!(&partial[20..24], &[0, 0, 0, 0]);
    }

    #[test]
    fn multi_rect_damage_converts_only_disjoint_dirty_boxes() {
        let mut resources = crate::navigation::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<style>
                    body { margin: 0; background: #fff; }
                    #a { position: absolute; left: 0; top: 0; width: 10px; height: 10px; background: #102030; }
                    #b { position: absolute; left: 170px; top: 170px; width: 10px; height: 10px; background: #102030; }
                    .hot { background: #ff0000 !important; }
                </style><div id="a"></div><div id="b"></div>"#
                    .to_vec(),
            )
            .expect("html resource");
        let viewport = crate::layout::Size {
            width: 200.0,
            height: 200.0,
        };
        let mut browser = crate::navigation::Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let (first, _) = browser
            .paint_planes(viewport, 1.0, false)
            .expect("first paint");
        let base_id = first.revision().id;
        {
            let doc = browser.document().expect("document");
            let mut doc = doc.borrow_mut();
            let a = doc.find_element_by_id("a").expect("a");
            let b = doc.find_element_by_id("b").expect("b");
            doc.set_attribute(a, "class", "hot".to_string());
            doc.set_attribute(b, "class", "hot".to_string());
        }
        let (second, _) = browser
            .paint_planes(viewport, 1.0, false)
            .expect("second paint");
        let boxes = damage_boxes(
            second.revision(),
            Some((base_id, (200, 200))),
            true,
            (200, 200),
        );
        assert_eq!(
            boxes.len(),
            2,
            "two distant mutations stay two boxes: {boxes:?}"
        );
        // verify the disjoint boxes do not include the untouched center at (100, 100)
        assert!(
            !boxes
                .iter()
                .any(|&[l, t, r, b]| (l..r).contains(&100) && (t..b).contains(&100)),
            "{boxes:?}"
        );

        let frame = crate::host::Frame {
            sequence: 1,
            viewport,
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [255, 255, 255],
            canvas: second.clone(),
            planes: Vec::new(),
        };
        let mut buffer = vec![0x00_aa_bb_ccu32; 200 * 200];
        let mut layered = vec![77u8; 200 * 200 * 4];
        for rect in &boxes {
            present_frame(&frame, (200, 200), *rect, &mut buffer);
            pack_layered_frame(&frame, (200, 200), *rect, &mut layered);
        }
        assert_eq!(buffer[5 * 200 + 5], 0x00_ff_00_00);
        assert_eq!(buffer[175 * 200 + 175], 0x00_ff_00_00);
        assert_eq!(buffer[100 * 200 + 100], 0x00_aa_bb_cc);
        assert_eq!(
            &layered[(5 * 200 + 5) * 4..(5 * 200 + 5) * 4 + 4],
            &[0, 0, 255, 255]
        );
        assert_eq!(
            &layered[(175 * 200 + 175) * 4..(175 * 200 + 175) * 4 + 4],
            &[0, 0, 255, 255]
        );
        assert_eq!(
            &layered[(100 * 200 + 100) * 4..(100 * 200 + 100) * 4 + 4],
            &[77, 77, 77, 77]
        );

        // fallback to full surface when base revision or buffer age does not match
        assert_eq!(
            damage_boxes(
                second.revision(),
                Some((base_id, (200, 200))),
                false,
                (200, 200)
            ),
            vec![[0, 0, 200, 200]]
        );
        assert_eq!(
            damage_boxes(
                second.revision(),
                Some((base_id + 999, (200, 200))),
                true,
                (200, 200)
            ),
            vec![[0, 0, 200, 200]]
        );
        // out-of-range left past canvas width is a safe no-op
        present_frame(
            &frame,
            (220, 200),
            [205, 0, 220, 10],
            &mut vec![0; 220 * 200],
        );
    }

    #[test]
    fn frameless_windows_resize_from_a_band_inside_their_edges() {
        let size = (800.0, 600.0);
        let at = |x, y| resize_direction(size, (x, y), 1.0);
        assert_eq!(at(400.0, 300.0), None);
        assert_eq!(at(400.0, 6.0), None);
        assert_eq!(at(400.0, 2.0), Some(ResizeDirection::North));
        assert_eq!(at(400.0, 597.0), Some(ResizeDirection::South));
        assert_eq!(at(1.0, 300.0), Some(ResizeDirection::West));
        assert_eq!(at(799.0, 300.0), Some(ResizeDirection::East));
        assert_eq!(at(12.0, 1.0), Some(ResizeDirection::NorthWest));
        assert_eq!(at(1.0, 590.0), Some(ResizeDirection::SouthWest));
        assert_eq!(at(790.0, 598.0), Some(ResizeDirection::SouthEast));
        assert_eq!(at(797.0, 10.0), Some(ResizeDirection::NorthEast));
        assert_eq!(
            resize_direction((1600.0, 1200.0), (800.0, 8.0), 2.0),
            Some(ResizeDirection::North),
            "the band is logical pixels deep"
        );
    }

    #[test]
    fn centring_splits_the_spare_room_and_keeps_big_windows_at_the_corner() {
        let monitor = Monitor {
            name: None,
            position: (1920, 0),
            size: (2560, 1440),
            scale: 1.5,
            ..Default::default()
        };
        let placed = centred(&monitor, (1620, 1050));
        assert_eq!((placed.x, placed.y), (1920 + 470, 195));
        let huge = centred(&monitor, (4000, 3000));
        assert_eq!((huge.x, huge.y), (1920, 0));
    }

    #[test]
    fn waiting_input_keeps_every_press_and_only_the_newest_of_a_run_of_moves() {
        use super::{InputEvent, wait_in_backlog};
        use crate::host::PointerButton;
        let mut backlog = std::collections::VecDeque::new();
        let moved = |x: f32| InputEvent::PointerMove { x, y: 0.0 };
        let pressed = InputEvent::PointerDown {
            x: 2.0,
            y: 0.0,
            button: PointerButton::Primary,
        };
        for event in [
            moved(1.0),
            moved(2.0),
            pressed.clone(),
            moved(3.0),
            moved(4.0),
        ] {
            wait_in_backlog(&mut backlog, event);
        }
        assert_eq!(Vec::from(backlog), vec![moved(2.0), pressed, moved(4.0)]);
    }

    #[test]
    fn layout_viewport_divides_physical_pixels_by_the_display_scale() {
        let viewport = layout_viewport(2400, 1500, 2.0);
        assert_eq!((viewport.width, viewport.height), (1200.0, 750.0));
        let unscaled = layout_viewport(800, 600, 1.0);
        assert_eq!((unscaled.width, unscaled.height), (800.0, 600.0));
        let guarded = layout_viewport(0, 0, 0.0);
        assert_eq!((guarded.width, guarded.height), (1.0, 1.0));
    }
}

#[cfg(test)]
mod geometry_tests {
    use super::{Monitor, WindowGeometry};

    #[test]
    fn window_geometry_round_trips_through_a_file() {
        let path = std::env::temp_dir().join(format!("ceri-window-{}", std::process::id()));
        let geometry = WindowGeometry {
            x: 120,
            y: -40,
            width: 1280,
            height: 800,
            maximized: true,
        };
        geometry.write(&path);
        assert_eq!(WindowGeometry::read(&path), Some(geometry));

        std::fs::write(&path, "10 20 900 600").expect("an older geometry should be writable");
        assert_eq!(
            WindowGeometry::read(&path),
            Some(WindowGeometry {
                x: 10,
                y: 20,
                width: 900,
                height: 600,
                maximized: false,
            }),
            "a file from before the maximized flag still restores"
        );

        std::fs::write(&path, "0 0 4 4").expect("a tiny geometry should be writable");
        assert_eq!(
            WindowGeometry::read(&path),
            None,
            "an unusable size is ignored rather than applied"
        );
        std::fs::write(&path, "not a window").expect("garbage should be writable");
        assert_eq!(WindowGeometry::read(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_window_returns_only_where_a_monitor_still_shows_its_title_bar() {
        let monitors = [
            Monitor {
                name: None,
                position: (0, 0),
                size: (1920, 1080),
                scale: 1.0,
                ..Default::default()
            },
            Monitor {
                name: None,
                position: (-2560, -200),
                size: (2560, 1440),
                scale: 2.0,
                ..Default::default()
            },
        ];
        let at = |x, y| WindowGeometry {
            x,
            y,
            width: 1000,
            height: 700,
            maximized: false,
        };
        assert!(at(100, 100).visible_on(&monitors));
        assert!(at(-2400, -100).visible_on(&monitors));
        assert!(
            !at(1900, 100).visible_on(&monitors),
            "only its corner shows"
        );
        assert!(
            !at(4000, 100).visible_on(&monitors),
            "its monitor was unplugged"
        );
        assert!(
            !at(100, -40).visible_on(&monitors),
            "its title bar is above the screen"
        );
    }

    #[test]
    fn dropped_paths_reach_the_page_as_json() {
        let paths = [
            std::path::PathBuf::from(r#"C:\shots\a "b".png"#),
            std::path::PathBuf::from("/tmp/c.png"),
        ];
        assert_eq!(
            super::drop_payload(&paths),
            r#"{"paths":["C:\\shots\\a \"b\".png","/tmp/c.png"]}"#
        );
    }

    #[test]
    fn wheel_line_scaling_matches_windows_scroll_settings() {
        // default 3 lines preserves 40px per notch
        assert_eq!(super::scale_wheel_lines(1.0, 3, 800.0), 40.0);
        assert_eq!(super::scale_wheel_lines(-2.0, 3, 800.0), -80.0);
        // 6 lines doubles the distance per notch
        assert_eq!(super::scale_wheel_lines(1.0, 6, 800.0), 80.0);
        // 0 lines disables wheel scrolling
        assert_eq!(super::scale_wheel_lines(1.0, 0, 800.0), 0.0);
        // page-scroll mode scrolls 87.5% of the viewport height
        assert_eq!(
            super::scale_wheel_lines(1.0, super::WHEEL_PAGESCROLL, 800.0),
            700.0
        );
        // non-finite deltas are dropped safely
        assert_eq!(super::scale_wheel_lines(f32::NAN, 3, 800.0), 0.0);
        assert_eq!(super::scale_wheel_chars(1.0, 3), 40.0);
        assert_eq!(super::scale_wheel_chars(1.0, 0), 0.0);
    }

    #[test]
    fn background_throttling_opt_out_is_idempotent() {
        super::disable_background_throttling();
        super::disable_background_throttling();
    }

    #[test]
    fn present_stale_software_scaled_preserves_dpi_scale_and_fills_edges() {
        let mut resources = crate::navigation::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<style>
                    body { margin: 0; background: #0a141e; }
                    #l { position: absolute; left: 0; top: 0; width: 4px; height: 4px; background: #c80a14; }
                    #r { position: absolute; left: 4px; top: 0; width: 4px; height: 4px; background: #0ab41e; }
                </style><div id="l"></div><div id="r"></div>"#
                    .to_vec(),
            )
            .expect("html resource");
        let viewport = crate::layout::Size {
            width: 8.0,
            height: 4.0,
        };
        let mut browser = crate::navigation::Browser::new(resources);
        browser
            .navigate("https://app.ceri.invalid/")
            .expect("page should load");
        let (canvas, _) = browser
            .paint_planes(viewport, 1.0, false)
            .expect("paint canvas");
        let frame = crate::host::Frame {
            sequence: 1,
            viewport,
            scale: 1.0,
            title: None,
            fullscreen: false,
            pointer_locked: false,
            background: [15, 25, 35],
            canvas,
            planes: Vec::new(),
        };
        let mut buf_2x = vec![0u32; 20 * 10];
        super::present_stale_software_scaled(&frame, (20, 10), 2.0, &mut buf_2x);
        let red = (0xc8u32 << 16) | (0x0a << 8) | 0x14;
        let green = (0x0au32 << 16) | (0xb4 << 8) | 0x1e;
        let bg = (15u32 << 16) | (25 << 8) | 35;
        assert_eq!(buf_2x[2 * 20 + 2], red);
        assert_eq!(buf_2x[6 * 20 + 12], green);
        assert_eq!(buf_2x[2 * 20 + 18], bg);
        assert_eq!(buf_2x[9 * 20 + 4], bg);

        let mut buf_1x = vec![0u32; 12 * 6];
        super::present_stale_software(&frame, (12, 6), &mut buf_1x);
        assert_eq!(buf_1x[1], red);
        assert_eq!(buf_1x[6], green);
        assert_eq!(buf_1x[10], bg);
        assert_eq!(buf_1x[5 * 12], bg);
    }

    #[test]
    fn simd_dirty_span_packers_match_scalar_across_all_lengths() {
        for count in 0..=67usize {
            let mut src = Vec::with_capacity(count * 4);
            for i in 0..count {
                src.push(((i * 37 + 11) & 0xff) as u8);
                src.push(((i * 73 + 29) & 0xff) as u8);
                src.push(((i * 113 + 53) & 0xff) as u8);
                src.push(((i * 19 + 7) & 0xff) as u8);
            }
            let mut fast_xrgb = vec![0xdead_beefu32; count];
            let mut ref_xrgb = vec![0xdead_beefu32; count];
            super::rgba_to_xrgb_span(&src, &mut fast_xrgb);
            super::rgba_to_xrgb_scalar(&src, &mut ref_xrgb);
            assert_eq!(fast_xrgb, ref_xrgb, "xrgb mismatch at count={count}");

            let mut fast_bgra = vec![0x55u8; count * 4];
            let mut ref_bgra = vec![0x55u8; count * 4];
            super::rgba_to_bgra_span(&src, &mut fast_bgra);
            super::rgba_to_bgra_scalar(&src, &mut ref_bgra);
            assert_eq!(fast_bgra, ref_bgra, "bgra mismatch at count={count}");
        }
    }

    #[test]
    fn software_damage_history_tracks_double_and_triple_buffer_ages_and_coalesces() {
        // touching and overlapping rects coalesce while distant boxes stay disjoint
        let merged = super::coalesce_damage_boxes(
            &[[0, 0, 50, 20], [50, 0, 100, 20], [10, 5, 40, 15]],
            (400, 300),
        );
        assert_eq!(merged, vec![[0, 0, 100, 20]]);

        let disjoint =
            super::coalesce_damage_boxes(&[[0, 0, 20, 20], [350, 250, 380, 280]], (400, 300));
        assert_eq!(disjoint, vec![[0, 0, 20, 20], [350, 250, 380, 280]]);

        // dense >= 75% surface damage collapses into one contiguous full-surface pass
        let dense =
            super::coalesce_damage_boxes(&[[0, 0, 400, 140], [0, 150, 400, 290]], (400, 300));
        assert_eq!(dense, vec![[0, 0, 400, 300]]);

        // simulate double-buffered (age == 2) and triple-buffered (age == 3) incremental frames
        let mut resources = crate::navigation::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<style>
                    body { margin: 0; background: #fff; }
                    #a { position: absolute; left: 0; top: 0; width: 10px; height: 10px; background: #102030; }
                    #b { position: absolute; left: 100px; top: 0; width: 10px; height: 10px; background: #102030; }
                    #c { position: absolute; left: 180px; top: 180px; width: 10px; height: 10px; background: #102030; }
                    .hot { background: #ff0000 !important; }
                </style><div id="a"></div><div id="b"></div><div id="c"></div>"#
                    .to_vec(),
            )
            .expect("html");
        let viewport = crate::layout::Size {
            width: 200.0,
            height: 200.0,
        };
        let mut browser = crate::navigation::Browser::new(resources);
        browser.navigate("https://app.ceri.invalid/").expect("nav");
        let size = (200u32, 200u32);

        let (c0, _) = browser.paint_planes(viewport, 1.0, false).expect("f0");
        let mut state = super::SoftwareSurfaceState::default();
        let (copy0, pres0) = state.plan(c0.revision(), 0, size);
        assert_eq!(copy0, vec![[0, 0, 200, 200]]);
        assert_eq!(pres0, vec![[0, 0, 200, 200]]);
        state.record(c0.revision().id, size, pres0);

        let mutate = |browser: &crate::navigation::Browser, id: &str| {
            let doc = browser.document().expect("doc");
            let mut doc = doc.borrow_mut();
            let el = doc.find_element_by_id(id).expect("el");
            doc.set_attribute(el, "class", "hot".to_string());
        };

        // frame 1 mutates #a on a fresh double-buffer slot (age == 0): full buffer copy to
        // initialize slot b, but minimal compositor damage & history record for #a
        mutate(&browser, "a");
        let (c1, _) = browser.paint_planes(viewport, 1.0, false).expect("f1");
        let (copy1, pres1) = state.plan(c1.revision(), 0, size);
        assert_eq!(copy1, vec![[0, 0, 200, 200]]);
        assert_eq!(pres1.len(), 1);
        assert!(pres1[0][2] < 50 && pres1[0][3] < 50, "{pres1:?}");
        state.record(c1.revision().id, size, pres1.clone());

        // frame 2 mutates #b; with age == 2 (double-buffered), buffer holds frame 0,
        // so copy_boxes covers both #a (frame 1) and #b (frame 2), while present_boxes covers only #b
        mutate(&browser, "b");
        let (c2, _) = browser.paint_planes(viewport, 1.0, false).expect("f2");
        let (copy2, pres2) = state.plan(c2.revision(), 2, size);
        assert_eq!(pres2.len(), 1, "present only covers #b: {pres2:?}");
        assert!(pres2[0][0] >= 90 && pres2[0][2] <= 120, "{pres2:?}");
        assert_eq!(copy2.len(), 2, "age=2 copy covers #a and #b: {copy2:?}");
        state.record(c2.revision().id, size, pres2.clone());

        // frame 3 mutates #c; with age == 3 (triple-buffered), copy covers #a, #b, #c, present covers only #c
        mutate(&browser, "c");
        let (c3, _) = browser.paint_planes(viewport, 1.0, false).expect("f3");
        let (copy3, pres3) = state.plan(c3.revision(), 3, size);
        assert_eq!(pres3.len(), 1, "present only covers #c: {pres3:?}");
        assert!(pres3[0][0] >= 170 && pres3[0][1] >= 170, "{pres3:?}");
        assert_eq!(copy3.len(), 3, "age=3 copy covers #a, #b, #c: {copy3:?}");

        // age above max tracked buffer age falls back to full copy safely
        let (copy_old, _) = state.plan(c3.revision(), 4, size);
        assert_eq!(copy_old, vec![[0, 0, 200, 200]]);
    }

    #[test]
    fn live_engine_host_frame_damage_routes_to_software_and_presenter_paths() {
        let mut resources = crate::navigation::ResourceBundle::default();
        resources
            .insert(
                "/index.html",
                "text/html; charset=utf-8",
                br#"<!doctype html><style>
                    body { margin: 0; background: #ffffff; }
                    #a { position: absolute; left: 8px; top: 8px; width: 16px; height: 16px; background: #102030; }
                    #b { position: absolute; left: 160px; top: 140px; width: 20px; height: 20px; background: #102030; }
                    .red { background: #dc143c !important; }
                    .green { background: #1e963c !important; }
                </style>
                <div id="a" onclick="this.className='red'"></div>
                <div id="b" onclick="this.className='green'"></div>"#
                    .to_vec(),
            )
            .expect("html");
        let viewport = crate::layout::Size {
            width: 200.0,
            height: 200.0,
        };
        let mut host =
            crate::host::EngineHost::new(crate::navigation::Browser::new(resources), viewport);
        host.navigate("https://app.ceri.invalid/")
            .expect("navigate");

        let f0 = host.render().expect("render f0").expect("frame 0");
        assert!(f0.damage_rects().is_none(), "initial frame has full redraw");

        // trigger incremental paint on #a via live host click input
        host.input(crate::host::InputEvent::Click { x: 16.0, y: 16.0 })
            .expect("click #a");
        let f1 = host.render().expect("render f1").expect("frame 1");
        let d1 = f1
            .damage_rects()
            .expect("frame 1 must carry incremental damage");
        assert_eq!(d1.0, f0.canvas_revision());
        assert_eq!(d1.1.len(), 1);
        assert!(
            d1.1[0][2] <= 40 && d1.1[0][3] <= 40,
            "unexpected #a damage: {:?}",
            d1.1
        );

        // trigger a second live incremental paint on #b
        host.input(crate::host::InputEvent::Click { x: 170.0, y: 150.0 })
            .expect("click #b");
        let f2 = host.render().expect("render f2").expect("frame 2");
        let d2 = f2
            .damage_rects()
            .expect("frame 2 must carry incremental damage");
        assert_eq!(d2.0, f1.canvas_revision());
        assert_eq!(d2.1.len(), 1);
        assert!(
            d2.1[0][0] >= 140 && d2.1[0][1] >= 120,
            "unexpected #b damage: {:?}",
            d2.1
        );

        // verify pending frame coalesces f1 + f2 when redraw lags, keeping f0 as base revision
        let mut pending = None;
        super::PendingFrame::replace(&mut pending, f1.clone());
        super::PendingFrame::replace(&mut pending, f2.clone());
        let merged = pending.expect("pending frame");
        let merged_damage = merged.damage.expect("coalesced damage preserved");
        assert_eq!(merged_damage.0, f0.canvas_revision());
        assert_eq!(
            merged_damage.1.len(),
            2,
            "disjoint #a and #b damage stay separate: {:?}",
            merged_damage.1
        );

        // verify software surface state consumes live frame damage rects directly
        let size = (200u32, 200u32);
        let mut sw = super::SoftwareSurfaceState::default();
        let (copy0, pres0) = sw.plan_damage(
            f0.canvas_revision(),
            f0.damage_rects().as_ref(),
            size,
            0,
            size,
        );
        assert_eq!(copy0, vec![[0, 0, 200, 200]]);
        sw.record(f0.canvas_revision(), size, pres0);

        // verify advance_revision updates latest id in place without shifting buffer-age history
        let hist_len_before = sw.history.len();
        sw.advance_revision(f0.canvas_revision() + 99, size);
        assert_eq!(sw.history.len(), hist_len_before);
        assert!(sw.is_same_frame(f0.canvas_revision() + 99, size));
        sw.advance_revision(f0.canvas_revision(), size);

        let (copy_coalesced, pres_coalesced) = sw.plan_damage(
            merged.frame.canvas_revision(),
            Some(&merged_damage),
            size,
            1,
            size,
        );
        assert_eq!(copy_coalesced.len(), 2);
        assert_eq!(pres_coalesced.len(), 2);

        // verify canvas-edge damage expands across surface padding when surface > canvas
        let padded_surface = (202u32, 202u32);
        let expanded =
            super::expand_canvas_edge_damage(&[[180, 180, 200, 200]], size, padded_surface);
        assert_eq!(expanded, vec![[180, 180, 202, 202]]);

        // verify presenter damage path on windows consumes live frame damage rects directly
        #[cfg(target_os = "windows")]
        {
            let mut presenter = crate::presenter::HeadlessD3d11Presenter::new(size.0, size.1)
                .expect("headless d3d11 presenter");
            presenter
                .present_damage(
                    f0.canvas.rgba_pixels(),
                    size,
                    size,
                    Some(f0.canvas_revision()),
                    None,
                    None,
                )
                .expect("present f0");
            assert_eq!(presenter.last_plan_counts(), (1, 1, 0));

            presenter
                .present_damage(
                    f1.canvas.rgba_pixels(),
                    size,
                    size,
                    Some(f1.canvas_revision()),
                    Some(d1.0),
                    Some(&d1.1),
                )
                .expect("present f1 with live damage");
            assert_eq!(presenter.last_plan_counts(), (1, 1, 1));

            presenter
                .present_damage(
                    f2.canvas.rgba_pixels(),
                    size,
                    size,
                    Some(f2.canvas_revision()),
                    Some(d2.0),
                    Some(&d2.1),
                )
                .expect("present f2 with live damage");
            assert_eq!(presenter.last_plan_counts(), (1, 2, 1));

            // verify pixel readback reflects both incremental updates (#a red, #b green)
            let bgra = presenter.readback_frame_bgra().expect("readback bgra");
            let px = |x: usize, y: usize| -> [u8; 3] {
                let at = (y * 200 + x) * 4;
                [bgra[at + 2], bgra[at + 1], bgra[at]]
            };
            assert_eq!(px(16, 16), [0xdc, 0x14, 0x3c]);
            assert_eq!(px(170, 150), [0x1e, 0x96, 0x3c]);
            assert_eq!(px(100, 100), [0xff, 0xff, 0xff]);
        }
    }

    #[test]
    fn wayland_and_x11_multi_buffer_ring_damage_replay_matches_full_render_bit_for_bit() {
        use crate::css::Color;
        use crate::host::Frame;
        use crate::layout::Size;
        use crate::paint::Canvas;
        use std::sync::Arc;

        let surface = (128u32, 96u32);
        let bg = Color::opaque(240, 240, 240);

        // sequence of updates exercising disjoint, overlapping, multi-rect, and offscreen damage
        let steps: Vec<(Vec<[u32; 4]>, Color)> = vec![
            (vec![[0, 0, 128, 96]], bg),
            (vec![[8, 8, 28, 28]], Color::opaque(220, 40, 40)),
            (vec![[80, 10, 110, 34]], Color::opaque(40, 180, 60)),
            (
                vec![[12, 48, 40, 72], [90, 60, 120, 88]],
                Color::opaque(50, 90, 230),
            ),
            (vec![[20, 20, 90, 50]], Color::opaque(200, 150, 30)),
            // offscreen-only damage must skip swap without breaking ring history
            (vec![[140, 100, 160, 120]], Color::opaque(10, 10, 10)),
            (vec![[0, 0, 16, 16]], Color::opaque(180, 40, 180)),
            (vec![[104, 74, 128, 96]], Color::opaque(30, 200, 200)),
            (vec![[40, 40, 84, 70]], Color::opaque(90, 210, 90)),
        ];

        for ring_len in [2usize, 3, 4] {
            let mut state = super::SoftwareSurfaceState::default();
            let mut slots: Vec<(Vec<u32>, Option<u64>)> =
                vec![(vec![0u32; (surface.0 * surface.1) as usize], None); ring_len];
            let mut slot_idx = 0usize;
            let mut overlays: Vec<([f32; 4], Color)> = Vec::new();
            let mut rev = 1u64;
            let mut present_count = 0u64;

            for (step_i, (rects, color)) in steps.iter().enumerate() {
                if step_i > 0 {
                    for &[l, t, r, b] in rects {
                        if l < surface.0 && t < surface.1 {
                            overlays.push((
                                [
                                    l as f32,
                                    t as f32,
                                    r.min(surface.0) as f32,
                                    b.min(surface.1) as f32,
                                ],
                                *color,
                            ));
                        }
                    }
                }
                let canvas = Canvas::new(surface.0, surface.1, bg).overlaid(&overlays);
                let frame = Frame {
                    sequence: rev,
                    viewport: Size {
                        width: surface.0 as f32,
                        height: surface.1 as f32,
                    },
                    scale: 1.0,
                    canvas: Arc::new(canvas),
                    title: None,
                    background: [240, 240, 240],
                    fullscreen: false,
                    pointer_locked: false,
                    planes: Vec::new(),
                };
                let prev_rev = rev;
                rev += 1;
                let damage = (step_i > 0).then(|| (prev_rev, rects.clone()));

                if state.skip_offscreen_damage(rev, damage.as_ref(), surface, surface) {
                    assert_eq!(step_i, 5, "only offscreen step should skip swap");
                    continue;
                }

                // also test out-of-range compositor age fallback on the final frame
                let age: u8 = if step_i + 1 == steps.len() {
                    255
                } else {
                    match slots[slot_idx].1 {
                        None => 0,
                        Some(last_present) => {
                            let delta = present_count.saturating_sub(last_present);
                            u8::try_from(delta).unwrap_or(255)
                        }
                    }
                };
                let (copy_boxes, present_boxes) =
                    state.plan_damage(rev, damage.as_ref(), surface, age, surface);
                assert!(copy_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
                assert!(present_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
                for changed in &copy_boxes {
                    super::present_frame(&frame, surface, *changed, &mut slots[slot_idx].0);
                }
                state.record(rev, surface, present_boxes);
                slots[slot_idx].1 = Some(present_count);
                present_count += 1;

                // compare incremental backbuffer against a clean full-frame reference render
                let mut expected = vec![0u32; (surface.0 * surface.1) as usize];
                super::present_frame(&frame, surface, [0, 0, surface.0, surface.1], &mut expected);
                assert_eq!(
                    slots[slot_idx].0, expected,
                    "ring_len={ring_len} step={step_i} age={age} mismatch"
                );
                slot_idx = (slot_idx + 1) % ring_len;
            }
        }
    }

    #[test]
    fn damage_rect_capping_bounds_fragmented_compositor_rects_and_covers_all_dirty_pixels() {
        let size = (256u32, 256u32);
        let mut state = super::SoftwareSurfaceState::default();
        state.record(1, size, vec![[0, 0, 256, 256]]);

        // 36 disjoint 6x6 cells spaced across the surface exceed the 16-rect compositor cap
        let mut scattered = Vec::new();
        for gy in 0..6u32 {
            for gx in 0..6u32 {
                let x = gx * 40 + 4;
                let y = gy * 40 + 4;
                scattered.push([x, y, x + 6, y + 6]);
            }
        }
        let damage = (1u64, scattered.clone());
        let (copy_boxes, present_boxes) = state.plan_damage(2, Some(&damage), size, 1, size);
        assert!(present_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
        assert!(copy_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
        assert_eq!(copy_boxes, present_boxes);

        for orig in &scattered {
            assert!(
                present_boxes.iter().any(|r| {
                    r[0] <= orig[0] && r[1] <= orig[1] && r[2] >= orig[2] && r[3] >= orig[3]
                }),
                "dirty rect {orig:?} was not covered by capped boxes {present_boxes:?}"
            );
        }
        let capped_area: u64 = present_boxes
            .iter()
            .map(|r| u64::from(r[2] - r[0]) * u64::from(r[3] - r[1]))
            .sum();
        assert!(
            capped_area < u64::from(size.0) * u64::from(size.1),
            "capped area {capped_area} should remain smaller than full surface"
        );
    }

    #[test]
    fn gpu_texture_software_and_layered_blits_preserve_rgba_bgra_and_premultiplied_alpha() {
        use crate::host::{
            GpuAdapterOptions, GpuTextureDescriptor, GpuTextureDimension, GpuTextureFormat,
            GpuTextureUsage, HostGpu,
        };

        let adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("software adapter");
        let (device, queue) = adapter.request_device().expect("software device");

        let tex_rgba = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("sw-rgba".into()),
                width: 2,
                height: 2,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rgba tex");
        let rgba_pixels: [u8; 16] = [
            200, 100, 50, 255, // opaque
            200, 100, 50, 128, // half alpha
            10, 20, 30, 0, // transparent
            255, 0, 128, 255,
        ];
        queue
            .write_texture(tex_rgba, &rgba_pixels, 8)
            .expect("write rgba");

        // verify xrgb blit into larger 3x3 framebuffer pads outside pixels with background
        let mut xrgb = vec![0u32; 9];
        super::blit_gpu_texture_to_xrgb(&device, tex_rgba, (3, 3), [7, 8, 9], &mut xrgb)
            .expect("xrgb blit");
        assert_eq!(xrgb[0], 0x00c8_6432);
        assert_eq!(xrgb[2], 0x0007_0809);
        assert_eq!(xrgb[4], 0x00ff_0080);
        assert_eq!(xrgb[8], 0x0007_0809);

        // verify premultiplied bgra layered blit
        let mut layered = vec![0xffu8; 3 * 3 * 4];
        super::blit_gpu_texture_to_premultiplied_bgra(&device, tex_rgba, (3, 3), &mut layered)
            .expect("layered blit");
        assert_eq!(&layered[0..4], &[50, 100, 200, 255]);
        // half-alpha premultiplication: (50*128+127)/255=25, (100*128+127)/255=50, (200*128+127)/255=100
        assert_eq!(&layered[4..8], &[25, 50, 100, 128]);
        assert_eq!(&layered[8..12], &[0, 0, 0, 0]);
        assert_eq!(&layered[12..16], &[0, 0, 0, 0]);
        assert_eq!(&layered[16..20], &[128, 0, 255, 255]);

        // verify bgra8 input swizzles cleanly to xrgb and premultiplied bgra
        let tex_bgra = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("sw-bgra".into()),
                width: 2,
                height: 1,
                format: GpuTextureFormat::Bgra8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("bgra tex");
        queue
            .write_texture(tex_bgra, &[10, 20, 30, 255, 40, 80, 120, 128], 8)
            .expect("write bgra");
        let mut xrgb2 = vec![0u32; 2];
        super::blit_gpu_texture_to_xrgb(&device, tex_bgra, (2, 1), [0, 0, 0], &mut xrgb2)
            .expect("bgra xrgb");
        assert_eq!(xrgb2[0], 0x001e_140a);
        let mut layered2 = vec![0u8; 8];
        super::blit_gpu_texture_to_premultiplied_bgra(&device, tex_bgra, (2, 1), &mut layered2)
            .expect("bgra layered");
        assert_eq!(&layered2[0..4], &[10, 20, 30, 255]);
        assert_eq!(&layered2[4..8], &[20, 40, 60, 128]);
    }

    #[test]
    fn headless_dpi_and_resize_damage_rect_stress_preserves_pixel_parity() {
        use crate::css::Color;
        use crate::host::Frame;
        use crate::layout::Size;
        use crate::paint::Canvas;
        use std::sync::Arc;

        // cycle through common desktop dpi scales and odd/even physical resize targets
        let configs: &[((u32, u32), f32)] = &[
            ((160, 120), 1.0),
            ((200, 150), 1.25),
            ((240, 180), 1.5),
            ((243, 181), 1.5),
            ((320, 240), 2.0),
            ((120, 90), 1.0),
            ((180, 135), 1.25),
        ];

        let mut state = super::SoftwareSurfaceState::default();
        let mut rev = 1u64;
        let bg = Color::opaque(244, 246, 248);
        let mut prev_frame: Option<Frame> = None;
        let mut prev_scale = 1.0f32;

        for (phase, &(surface, scale)) in configs.iter().enumerate() {
            // exercise dpi-ratio stale frame scaling before the resized frame arrives
            if let Some(stale) = &prev_frame {
                let mut stale_buf = vec![0u32; (surface.0 * surface.1) as usize];
                super::present_stale_software_scaled(
                    stale,
                    surface,
                    scale / prev_scale,
                    &mut stale_buf,
                );
                assert_eq!(stale_buf.len(), (surface.0 * surface.1) as usize);
                // verify stale background fill shows cleanly if surface grew
                if surface.0 > stale.canvas.width() && (scale - prev_scale).abs() < 0.01 {
                    let edge_px = stale_buf
                        [(surface.1 as usize - 1) * surface.0 as usize + (surface.0 as usize - 1)];
                    assert_eq!(edge_px, 0x00f4_f6f8);
                }
            }

            // 4-slot wayland ring at each resized surface + dpi step
            let mut ring: Vec<(Vec<u32>, Option<u64>)> =
                vec![(vec![0u32; (surface.0 * surface.1) as usize], None); 4];
            let mut slot = 0usize;
            let mut overlays: Vec<([f32; 4], Color)> = Vec::new();
            state.invalidate_history();

            for tick in 0..6u32 {
                let presents = u64::from(tick);
                let mut rects = Vec::new();
                if tick > 0 {
                    let count = if tick == 4 { 20 } else { 2 };
                    for k in 0..count {
                        let x =
                            ((phase as u32 * 13 + tick * 17 + k * 23) % (surface.0 - 12)).max(1);
                        let y =
                            ((phase as u32 * 11 + tick * 19 + k * 17) % (surface.1 - 12)).max(1);
                        let r = (x + 10).min(surface.0);
                        let b = (y + 10).min(surface.1);
                        let color = Color::opaque(
                            ((tick * 41 + k * 19) & 0xff) as u8,
                            ((phase as u32 * 53 + k * 29) & 0xff) as u8,
                            ((tick * 23 + phase as u32 * 37) & 0xff) as u8,
                        );
                        rects.push([x, y, r, b]);
                        overlays.push(([x as f32, y as f32, r as f32, b as f32], color));
                    }
                }
                let canvas = Canvas::new(surface.0, surface.1, bg).overlaid(&overlays);
                let frame = Frame {
                    sequence: rev,
                    viewport: Size {
                        width: surface.0 as f32 / scale,
                        height: surface.1 as f32 / scale,
                    },
                    scale,
                    canvas: Arc::new(canvas),
                    title: None,
                    background: [244, 246, 248],
                    fullscreen: false,
                    pointer_locked: false,
                    planes: Vec::new(),
                };
                let prev_rev = rev;
                rev += 1;
                let damage = (tick > 0).then_some((prev_rev, rects));
                let age: u8 = match ring[slot].1 {
                    None => 0,
                    Some(last) => u8::try_from(presents.saturating_sub(last)).unwrap_or(255),
                };
                let (copy_boxes, present_boxes) =
                    state.plan_damage(rev, damage.as_ref(), surface, age, surface);
                assert!(copy_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
                assert!(present_boxes.len() <= super::MAX_COMPOSITOR_DAMAGE_RECTS);
                for changed in &copy_boxes {
                    super::present_frame(&frame, surface, *changed, &mut ring[slot].0);
                }
                state.record(rev, surface, present_boxes);
                ring[slot].1 = Some(presents);

                let mut expected = vec![0u32; (surface.0 * surface.1) as usize];
                super::present_frame(&frame, surface, [0, 0, surface.0, surface.1], &mut expected);
                assert_eq!(
                    ring[slot].0, expected,
                    "dpi stress mismatch phase={phase} size={surface:?} scale={scale} tick={tick} age={age}"
                );
                slot = (slot + 1) % ring.len();
                prev_frame = Some(frame);
            }
            prev_scale = scale;
        }
    }

    #[test]
    fn linux_gpu_present_path_selection_and_partial_region_blit_handle_all_edge_cases() {
        use crate::host::{
            GpuAdapterOptions, GpuLinuxSurfaceCaps, GpuTextureDescriptor, GpuTextureDimension,
            GpuTextureFormat, GpuTextureUsage, HostGpu,
        };

        let wl = Some(super::NativeHandle::Wayland { surface: 1 });
        let x11 = Some(super::NativeHandle::Xlib { window: 2 });
        let xcb = Some(super::NativeHandle::Xcb { window: 3 });

        // multisampled and non-color formats are rejected upfront
        let full_caps = GpuLinuxSurfaceCaps {
            egl: true,
            opengl: true,
            vulkan: true,
            wayland_egl: true,
            gbm_dmabuf: true,
            dmabuf_import: true,
            dmabuf_export: true,
            egl_platform_wayland: true,
            egl_platform_x11: true,
            egl_platform_gbm: true,
            vaapi: true,
            render_nodes: vec!["/dev/dri/renderD128".to_string()],
        };
        assert!(
            super::select_linux_gpu_present_path(&full_caps, wl, GpuTextureFormat::Rgba8Unorm, 4,)
                .is_err()
        );
        assert!(
            super::select_linux_gpu_present_path(&full_caps, wl, GpuTextureFormat::Depth24Plus, 1,)
                .is_err()
        );
        assert_eq!(
            super::select_linux_gpu_present_path(&full_caps, wl, GpuTextureFormat::Rgba8Unorm, 1)
                .unwrap(),
            super::LinuxGpuPresentPath::WaylandDmabufZeroCopy
        );
        assert_eq!(
            super::select_linux_gpu_present_path(&full_caps, x11, GpuTextureFormat::Bgra8Unorm, 1)
                .unwrap(),
            super::LinuxGpuPresentPath::VulkanSwapchain
        );

        let egl_only = GpuLinuxSurfaceCaps {
            egl: true,
            wayland_egl: true,
            egl_platform_x11: true,
            ..GpuLinuxSurfaceCaps::default()
        };
        assert_eq!(
            super::select_linux_gpu_present_path(&egl_only, wl, GpuTextureFormat::Rgba8Unorm, 1)
                .unwrap(),
            super::LinuxGpuPresentPath::WaylandEglSurface
        );
        assert_eq!(
            super::select_linux_gpu_present_path(&egl_only, xcb, GpuTextureFormat::Rgba8Unorm, 1)
                .unwrap(),
            super::LinuxGpuPresentPath::X11EglSurface
        );
        assert_eq!(
            super::select_linux_gpu_present_path(
                &GpuLinuxSurfaceCaps::default(),
                wl,
                GpuTextureFormat::Rgba8Unorm,
                1,
            )
            .unwrap(),
            super::LinuxGpuPresentPath::SoftwareShmDamage
        );

        // partial dirty-rect gpu blit updates only the dirty region and leaves neighbors untouched
        let adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("software adapter");
        let (device, queue) = adapter.request_device().expect("software device");
        let tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("region-rgba".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("tex");
        let mut pixels = vec![0u8; 4 * 4 * 4];
        for y in 0..4usize {
            for x in 0..4usize {
                let at = (y * 4 + x) * 4;
                pixels[at..at + 4].copy_from_slice(&[(x * 50) as u8, (y * 60) as u8, 200, 255]);
            }
        }
        queue.write_texture(tex, &pixels, 16).expect("write tex");
        let mut dst = vec![0x00aa_bbccu32; 5 * 5];
        super::blit_gpu_texture_region_to_xrgb(
            &device,
            tex,
            (5, 5),
            [1, 1, 5, 3],
            [9, 8, 7],
            &mut dst,
        )
        .expect("partial blit");
        // untouched pixel outside dirty rect
        assert_eq!(dst[0], 0x00aa_bbcc);
        // inside dirty rect & texture bounds: (x=1,y=1) => rgb(50,60,200)
        assert_eq!(dst[5 + 1], (50 << 16) | (60 << 8) | 200);
        // inside dirty rect past texture width (x=4,y=1) => background fill [9,8,7]
        assert_eq!(dst[5 + 4], (9 << 16) | (8 << 8) | 7);
        // untouched bottom row
        assert_eq!(dst[4 * 5 + 2], 0x00aa_bbcc);

        // hdr rgba16float and rgb10a2unorm textures also resolve to wayland zero-copy and tone-map to xrgb
        assert_eq!(
            super::select_linux_gpu_present_path(&full_caps, wl, GpuTextureFormat::Rgba16Float, 1)
                .unwrap(),
            super::LinuxGpuPresentPath::WaylandDmabufZeroCopy
        );
        let hdr_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("linux-hdr-blit".into()),
                width: 2,
                height: 1,
                format: GpuTextureFormat::Rgba16Float,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .unwrap();
        let mut hdr_bytes = [0u8; 16];
        crate::host::gpu::encode_pixel_slice(
            GpuTextureFormat::Rgba16Float,
            [3.0, 0.5, 0.0, 1.0],
            &mut hdr_bytes[0..8],
        );
        crate::host::gpu::encode_pixel_slice(
            GpuTextureFormat::Rgba16Float,
            [0.0, 2.0, 0.25, 1.0],
            &mut hdr_bytes[8..16],
        );
        queue.write_texture(hdr_tex, &hdr_bytes, 16).unwrap();
        let mut hdr_xrgb = vec![0u32; 2];
        super::blit_gpu_texture_to_xrgb(&device, hdr_tex, (2, 1), [0, 0, 0], &mut hdr_xrgb)
            .unwrap();
        let r0 = (hdr_xrgb[0] >> 16) & 0xff;
        let g0 = (hdr_xrgb[0] >> 8) & 0xff;
        let g1 = (hdr_xrgb[1] >> 8) & 0xff;
        assert!(r0 > g0 && g1 > 180);
    }

    #[test]
    fn cursor_resolution_and_dropped_path_dedup_handle_edge_cases() {
        use crate::css::Cursor;
        use winit::window::{CursorIcon, ResizeDirection};

        // leaving the window always restores a visible default cursor even when page set cursor:none
        assert_eq!(
            super::resolve_cursor(Cursor::None, None, false),
            (CursorIcon::Default, true)
        );
        assert_eq!(
            super::resolve_cursor(Cursor::None, None, true),
            (CursorIcon::Default, false)
        );
        // resize edge arrows override hidden or custom page cursors while inside the window
        assert_eq!(
            super::resolve_cursor(Cursor::None, Some(ResizeDirection::NorthEast), true),
            (CursorIcon::NeswResize, true)
        );
        assert_eq!(
            super::resolve_cursor(Cursor::Pointer, Some(ResizeDirection::West), true),
            (CursorIcon::EwResize, true)
        );
        assert_eq!(
            super::resolve_cursor(Cursor::Grabbing, None, true),
            (CursorIcon::Grabbing, true)
        );
        assert_eq!(
            super::resolve_cursor(Cursor::ZoomIn, None, true),
            (CursorIcon::ZoomIn, true)
        );

        // dropped path batching skips empty paths and deduplicates repeats while keeping order
        let mut dropped = Vec::new();
        super::record_dropped_path(&mut dropped, std::path::PathBuf::new());
        super::record_dropped_path(&mut dropped, std::path::PathBuf::from("/tmp/a.png"));
        super::record_dropped_path(&mut dropped, std::path::PathBuf::from("/tmp/b.png"));
        super::record_dropped_path(&mut dropped, std::path::PathBuf::from("/tmp/a.png"));
        assert_eq!(
            dropped,
            vec![
                std::path::PathBuf::from("/tmp/a.png"),
                std::path::PathBuf::from("/tmp/b.png"),
            ]
        );

        // rfc 2483 text/uri-list parsing skips comments, remote hosts, nul bytes, and duplicates
        let uri_list = "# drag comment\r\nfile:///tmp/my%20file.txt\r\nFILE://localhost/tmp/second.png?v=1#top\nhttps://example.com/ignored\nfile://remote.example/share/x\nfile:///tmp/bad%00.txt\nfile:///tmp/my%20file.txt\n";
        assert_eq!(
            super::parse_uri_list(uri_list),
            vec![
                std::path::PathBuf::from("/tmp/my file.txt"),
                std::path::PathBuf::from("/tmp/second.png"),
            ]
        );
        let mut uri_dropped = Vec::new();
        super::record_dropped_path(
            &mut uri_dropped,
            std::path::PathBuf::from("file:///tmp/clip%201.mp4"),
        );
        super::record_dropped_path(
            &mut uri_dropped,
            std::path::PathBuf::from("/tmp/clip 1.mp4"),
        );
        super::record_dropped_path(
            &mut uri_dropped,
            std::path::PathBuf::from("file:///tmp/bad%00.mp4"),
        );
        assert_eq!(
            uri_dropped,
            vec![std::path::PathBuf::from("/tmp/clip 1.mp4")]
        );

        // ime candidate exclusion rects clamp cleanly across hidpi scales and out-of-bounds inputs
        assert_eq!(
            super::clamp_ime_cursor_area([20.0, 40.0, 120.0, 24.0], 1.5, (800, 600)),
            Some(([30, 60], [180, 36]))
        );
        assert_eq!(
            super::clamp_ime_cursor_area([-50.0, 500.0, 2000.0, 300.0], 1.0, (400, 300)),
            Some(([0, 299], [400, 1]))
        );
        assert_eq!(
            super::clamp_ime_cursor_area([f32::NAN, 0.0, 10.0, 10.0], 1.0, (400, 300)),
            None
        );
        assert_eq!(
            super::clamp_ime_cursor_area([10.0, 10.0, 20.0, 20.0], 1.0, (0, 300)),
            None
        );
    }

    #[test]
    fn gpu_canvas_surface_window_bridge_honors_opaque_and_premultiplied_alpha_modes() {
        use crate::host::gpu::{GpuCanvasAlphaMode, GpuCanvasConfiguration};
        use crate::host::{GpuAdapterOptions, GpuTextureFormat, GpuTextureUsage, HostGpu};

        let adapter =
            HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("software adapter");
        let (device, queue) = adapter.request_device().expect("software device");
        let mut surface = device.create_canvas_surface(Some("alpha-bridge"));
        let usage = GpuTextureUsage::RENDER_ATTACHMENT
            | GpuTextureUsage::COPY_DST
            | GpuTextureUsage::COPY_SRC;

        // opaque mode forces alpha to 255 in premultiplied bgra even when texture alpha is 0
        surface
            .configure(GpuCanvasConfiguration {
                width: 2,
                height: 2,
                format: GpuTextureFormat::Rgba8Unorm,
                usage,
                alpha_mode: GpuCanvasAlphaMode::Opaque,
            })
            .expect("configure opaque");
        let t0 = surface.get_current_texture().expect("opaque tex");
        let rgba_zero_alpha = [80u8, 120, 160, 0].repeat(4);
        queue
            .write_texture(t0, &rgba_zero_alpha, 8)
            .expect("write opaque");
        let mut bgra = vec![0u8; 3 * 2 * 4];
        let rev1 =
            super::present_canvas_surface_to_premultiplied_bgra(&mut surface, (3, 2), &mut bgra)
                .expect("present opaque bgra");
        assert_eq!(rev1, 1);
        assert_eq!(&bgra[0..4], &[160, 120, 80, 255]);
        assert_eq!(&bgra[8..12], &[0, 0, 0, 0]);

        // opaque mode also ignores alpha on xrgb software path without blending over background
        let t0_xrgb = surface.get_current_texture().expect("opaque xrgb tex");
        queue
            .write_texture(t0_xrgb, &rgba_zero_alpha, 8)
            .expect("write opaque xrgb");
        let mut xrgb_opaque = vec![0u32; 3 * 2];
        let rev_op_xrgb = super::present_canvas_surface_to_xrgb(
            &mut surface,
            (3, 2),
            [10, 20, 30],
            &mut xrgb_opaque,
        )
        .expect("present opaque xrgb");
        assert_eq!(rev_op_xrgb, 2);
        assert_eq!(xrgb_opaque[0], (80 << 16) | (120 << 8) | 160);
        assert_eq!(xrgb_opaque[2], (10 << 16) | (20 << 8) | 30);

        // premultiplied mode keeps premultiplied alpha and clamps overflowing color channels
        surface
            .configure(GpuCanvasConfiguration {
                width: 2,
                height: 2,
                format: GpuTextureFormat::Bgra8Unorm,
                usage,
                alpha_mode: GpuCanvasAlphaMode::Premultiplied,
            })
            .expect("configure premul");
        let t1 = surface.get_current_texture().expect("premul tex");
        let bgra_in = [60u8, 200, 40, 128].repeat(4);
        queue.write_texture(t1, &bgra_in, 8).expect("write premul");
        let mut bgra2 = vec![0u8; 2 * 2 * 4];
        let rev2 =
            super::present_canvas_surface_to_premultiplied_bgra(&mut surface, (2, 2), &mut bgra2)
                .expect("present premul bgra");
        assert_eq!(rev2, 3);
        assert_eq!(&bgra2[0..4], &[60, 128, 40, 128]);

        // premultiplied xrgb software bridge composites over background and pads outside bounds
        let t2 = surface.get_current_texture().expect("xrgb tex");
        queue.write_texture(t2, &bgra_in, 8).expect("write xrgb");
        let mut xrgb = vec![0u32; 3 * 2];
        let rev3 =
            super::present_canvas_surface_to_xrgb(&mut surface, (3, 2), [10, 20, 30], &mut xrgb)
                .expect("present xrgb");
        assert_eq!(rev3, 4);
        assert_eq!(xrgb[0], (45 << 16) | (210 << 8) | 75);
        assert_eq!(xrgb[2], (10 << 16) | (20 << 8) | 30);
    }
}
