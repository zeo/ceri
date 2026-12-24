// webgpu api over crate::host::gpu (d3d11/warp on windows, software backend everywhere)

use super::object::{JsObject, ObjectClass, ObjectHandle, ObjectWeak, Property, Slot, new_object};
use super::operations::{is_primitive, plain_object};
use super::realm::{Builder, Native};
use super::*;
use crate::host::gpu::{
    GpuAdapter, GpuAdapterInfo, GpuAdapterOptions, GpuAddressMode, GpuBindGroup,
    GpuBindGroupDescriptor, GpuBindGroupEntry, GpuBindingResource, GpuBlendState, GpuBuffer,
    GpuBufferDescriptor, GpuBufferUsage, GpuColorTargetState, GpuColorWrite, GpuCommandBuffer,
    GpuCompareFunction, GpuComputePipeline, GpuComputePipelineDescriptor, GpuDepthLoadOp,
    GpuDepthStencilExState, GpuDevice, GpuExtent3d, GpuFilterMode, GpuIndexFormat, GpuLimits,
    GpuLoadOp, GpuPowerPreference, GpuPrimitiveTopology, GpuQuerySet, GpuQuerySetDescriptor,
    GpuQueryType, GpuQueue, GpuRenderPassColorAttachment, GpuRenderPassDepthStencilExAttachment,
    GpuRenderPassDescriptor, GpuRenderPipeline, GpuRenderPipelineExDescriptor, GpuRenderProgram,
    GpuSampler, GpuSamplerDescriptor, GpuShaderModule, GpuShaderSource, GpuStencilFaceState,
    GpuStencilLoadOp, GpuStencilOperation, GpuStoreOp, GpuTexelCopyBufferLayout,
    GpuTexelCopyTextureInfo, GpuTexture, GpuTextureDescriptor, GpuTextureDimension,
    GpuTextureExDescriptor, GpuTextureFormat, GpuTextureUsage, GpuTextureViewDimension, HostGpu,
    decode_pixel_slice,
};
use std::rc::Weak;

const MAP_MODE_READ: u32 = 1;
const MAP_MODE_WRITE: u32 = 2;
const BUFFER_USAGE_QUERY_RESOLVE: u32 = 0x0200;
const MAX_JS_GPU_BUFFER_BYTES: u64 = 64 * 1024 * 1024;
const MAX_LIVE_BUFFERS: usize = 512;
const MAX_LIVE_TEXTURES: usize = 256;
const MAX_LIVE_SAMPLERS: usize = 128;
const MAX_LIVE_PIPELINES: usize = 256;
const MAX_LIVE_QUERY_SETS: usize = 128;
const MAX_QUERY_SET_COUNT: u32 = 4_096;
const MAX_COMMANDS_PER_ENCODER: usize = 4_096;
const MAX_PASS_OPS: usize = 4_096;
const MAX_BIND_GROUP_LAYOUTS: usize = 16;

pub(super) struct WebGpuInterfaces {
    pub(super) gpu_instance: ObjectHandle,
    pub(super) gpu: ObjectHandle,
    pub(super) adapter: ObjectHandle,
    pub(super) adapter_info: ObjectHandle,
    pub(super) device: ObjectHandle,
    pub(super) queue: ObjectHandle,
    pub(super) buffer: ObjectHandle,
    pub(super) texture: ObjectHandle,
    pub(super) texture_view: ObjectHandle,
    pub(super) sampler: ObjectHandle,
    pub(super) shader_module: ObjectHandle,
    pub(super) bind_group_layout: ObjectHandle,
    pub(super) pipeline_layout: ObjectHandle,
    pub(super) bind_group: ObjectHandle,
    pub(super) compute_pipeline: ObjectHandle,
    pub(super) render_pipeline: ObjectHandle,
    pub(super) command_encoder: ObjectHandle,
    pub(super) compute_pass_encoder: ObjectHandle,
    pub(super) render_pass_encoder: ObjectHandle,
    pub(super) command_buffer: ObjectHandle,
    pub(super) query_set: ObjectHandle,
    pub(super) canvas_context: ObjectHandle,
}

impl WebGpuInterfaces {
    pub(super) fn collect_roots(&self, out: &mut Vec<ObjectHandle>) {
        out.extend([
            self.gpu_instance.clone(),
            self.gpu.clone(),
            self.adapter.clone(),
            self.adapter_info.clone(),
            self.device.clone(),
            self.queue.clone(),
            self.buffer.clone(),
            self.texture.clone(),
            self.texture_view.clone(),
            self.sampler.clone(),
            self.shader_module.clone(),
            self.bind_group_layout.clone(),
            self.pipeline_layout.clone(),
            self.bind_group.clone(),
            self.compute_pipeline.clone(),
            self.render_pipeline.clone(),
            self.command_encoder.clone(),
            self.compute_pass_encoder.clone(),
            self.render_pass_encoder.clone(),
            self.command_buffer.clone(),
            self.query_set.clone(),
            self.canvas_context.clone(),
        ]);
    }

    pub(super) fn matching_prototype(
        &self,
        proto: &ObjectHandle,
        other: &Self,
    ) -> Option<ObjectHandle> {
        let pairs = [
            (&self.gpu, &other.gpu),
            (&self.adapter, &other.adapter),
            (&self.adapter_info, &other.adapter_info),
            (&self.device, &other.device),
            (&self.queue, &other.queue),
            (&self.buffer, &other.buffer),
            (&self.texture, &other.texture),
            (&self.texture_view, &other.texture_view),
            (&self.sampler, &other.sampler),
            (&self.shader_module, &other.shader_module),
            (&self.bind_group_layout, &other.bind_group_layout),
            (&self.pipeline_layout, &other.pipeline_layout),
            (&self.bind_group, &other.bind_group),
            (&self.compute_pipeline, &other.compute_pipeline),
            (&self.render_pipeline, &other.render_pipeline),
            (&self.command_encoder, &other.command_encoder),
            (&self.compute_pass_encoder, &other.compute_pass_encoder),
            (&self.render_pass_encoder, &other.render_pass_encoder),
            (&self.command_buffer, &other.command_buffer),
            (&self.query_set, &other.query_set),
            (&self.canvas_context, &other.canvas_context),
        ];
        for (mine, theirs) in pairs {
            if ObjectHandle::ptr_eq(proto, mine) {
                return Some(theirs.clone());
            }
        }
        None
    }
}

#[derive(Clone)]
pub(super) enum WebGpuMember {
    GpuRequestAdapter,
    GpuGetPreferredCanvasFormat,
    AdapterInfo,
    AdapterFeatures,
    AdapterLimits,
    AdapterIsFallback,
    AdapterRequestDevice,
    DeviceFeatures,
    DeviceLimits,
    DeviceQueue,
    DeviceLost,
    DeviceAdapterInfo,
    DeviceLabelGet,
    DeviceLabelSet,
    DeviceDestroy,
    DeviceCreateBuffer,
    DeviceCreateTexture,
    DeviceCreateSampler,
    DeviceCreateShaderModule,
    DeviceCreateBindGroupLayout,
    DeviceCreatePipelineLayout,
    DeviceCreateBindGroup,
    DeviceCreateComputePipeline,
    DeviceCreateComputePipelineAsync,
    DeviceCreateRenderPipeline,
    DeviceCreateRenderPipelineAsync,
    DeviceCreateCommandEncoder,
    DeviceCreateQuerySet,
    DevicePushErrorScope,
    DevicePopErrorScope,
    QuerySetType,
    QuerySetCount,
    QuerySetDestroy,
    QueueSubmit,
    QueueOnSubmittedWorkDone,
    QueueWriteBuffer,
    QueueWriteTexture,
    BufferSize,
    BufferUsage,
    BufferMapState,
    BufferMapAsync,
    BufferGetMappedRange,
    BufferUnmap,
    BufferDestroy,
    TextureWidth,
    TextureHeight,
    TextureDepthOrArrayLayers,
    TextureMipLevelCount,
    TextureSampleCount,
    TextureDimension,
    TextureFormat,
    TextureUsage,
    TextureCreateView,
    TextureDestroy,
    ShaderGetCompilationInfo,
    PipelineGetBindGroupLayout,
    EncoderBeginComputePass,
    EncoderBeginRenderPass,
    EncoderCopyBufferToBuffer,
    EncoderCopyBufferToTexture,
    EncoderCopyTextureToBuffer,
    EncoderCopyTextureToTexture,
    EncoderWriteTimestamp,
    EncoderResolveQuerySet,
    EncoderFinish,
    ComputePassSetPipeline,
    ComputePassSetBindGroup,
    ComputePassDispatchWorkgroups,
    ComputePassDispatchWorkgroupsIndirect,
    ComputePassEnd,
    RenderPassSetPipeline,
    RenderPassSetBindGroup,
    RenderPassSetVertexBuffer,
    RenderPassSetIndexBuffer,
    RenderPassSetViewport,
    RenderPassSetScissorRect,
    RenderPassSetStencilReference,
    RenderPassBeginOcclusionQuery,
    RenderPassEndOcclusionQuery,
    RenderPassDraw,
    RenderPassDrawIndexed,
    RenderPassDrawIndirect,
    RenderPassDrawIndexedIndirect,
    RenderPassEnd,
    LabelGet,
    LabelSet,
    CanvasContextCanvas,
    CanvasContextConfigure,
    CanvasContextUnconfigure,
    CanvasContextGetConfiguration,
    CanvasContextGetCurrentTexture,
    CompleteMapAsync(Rc<PendingMapAsync>),
}

impl WebGpuMember {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        if let Self::CompleteMapAsync(pending) = self
            && tracer.visit_rc(pending)
        {
            pending.buffer.trace(tracer);
            tracer.trace_promise(&pending.promise);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BufferMapState {
    Unmapped,
    Pending,
    Mapped,
}

impl BufferMapState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unmapped => "unmapped",
            Self::Pending => "pending",
            Self::Mapped => "mapped",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ErrorFilter {
    Validation,
    OutOfMemory,
    Internal,
}

struct ErrorScope {
    filter: ErrorFilter,
    error: Option<(ErrorFilter, String)>,
}

pub(super) struct GpuAdapterState {
    adapter: GpuAdapter,
}

pub(super) struct GpuDeviceState {
    device: GpuDevice,
    queue: GpuQueue,
    info: GpuAdapterInfo,
    limits: GpuLimits,
    queue_obj: ObjectHandle,
    lost_promise: PromiseHandle,
    submit_generation: Cell<u64>,
    inner: RefCell<GpuDeviceInner>,
}

struct GpuDeviceInner {
    label: String,
    destroyed: bool,
    error_scopes: Vec<ErrorScope>,
    buffers: Vec<Weak<GpuBufferState>>,
    textures: Vec<Weak<GpuTextureState>>,
    query_sets: Vec<Weak<GpuQuerySetState>>,
    sampler_count: usize,
    pipeline_count: usize,
}

impl GpuDeviceState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.mark_object(self.queue_obj.clone());
        tracer.trace_promise(&self.lost_promise);
    }

    fn record_error(&self, kind: ErrorFilter, message: String) {
        let mut inner = self.inner.borrow_mut();
        for scope in inner.error_scopes.iter_mut().rev() {
            if scope.filter == kind {
                if scope.error.is_none() {
                    scope.error = Some((kind, message));
                }
                return;
            }
        }
    }

    fn is_destroyed(&self) -> bool {
        self.inner.borrow().destroyed
    }
}

pub(super) struct GpuQueueState {
    device: Rc<GpuDeviceState>,
    label: RefCell<String>,
}

pub(super) struct PendingMapAsync {
    buffer: Rc<GpuBufferState>,
    promise: PromiseHandle,
    generation: u64,
    mode: u32,
    offset: u64,
    size: u64,
}

pub(super) struct GpuBufferState {
    device: Rc<GpuDeviceState>,
    handle: GpuBuffer,
    js_usage: u32,
    inner: RefCell<GpuBufferInner>,
}

struct GpuBufferInner {
    label: String,
    destroyed: bool,
    map_state: BufferMapState,
    map_mode: u32,
    mapped_at_creation: bool,
    map_offset: u64,
    map_size: u64,
    map_generation: u64,
    staging: Vec<u8>,
    mapped_ranges: Vec<(u64, u64, BytesHandle)>,
    pending_promise: Option<PromiseHandle>,
}

impl GpuBufferState {
    fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        self.device.trace(tracer);
        if let Some(promise) = &self.inner.borrow().pending_promise {
            tracer.trace_promise(promise);
        }
    }

    fn detach_ranges(inner: &mut GpuBufferInner) {
        for (_, _, bytes) in inner.mapped_ranges.drain(..) {
            let mut b = bytes.borrow_mut();
            b.bytes.clear();
            b.detached = true;
        }
    }
}

pub(super) struct GpuTextureState {
    device: Rc<GpuDeviceState>,
    handle: GpuTexture,
    js_usage: u32,
    format_name: &'static str,
    label: RefCell<String>,
    destroyed: Cell<bool>,
}

pub(super) struct GpuTextureViewState {
    texture: Rc<GpuTextureState>,
    label: RefCell<String>,
}

pub(super) struct GpuSamplerState {
    device: Rc<GpuDeviceState>,
    handle: GpuSampler,
    label: RefCell<String>,
}

#[derive(Clone)]
struct CompilationMsg {
    message: String,
    kind: &'static str,
}

pub(super) struct GpuShaderModuleState {
    device: Rc<GpuDeviceState>,
    handle: Option<GpuShaderModule>,
    label: RefCell<String>,
    messages: Vec<CompilationMsg>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutEntryKind {
    Buffer,
    Sampler,
    Texture,
    StorageTexture,
}

pub(super) struct GpuBindGroupLayoutState {
    device: Rc<GpuDeviceState>,
    entries: Vec<(u32, LayoutEntryKind)>,
    label: RefCell<String>,
}

pub(super) struct GpuPipelineLayoutState {
    device: Rc<GpuDeviceState>,
    layouts: Vec<ObjectHandle>,
    label: RefCell<String>,
}

pub(super) struct GpuBindGroupState {
    device: Rc<GpuDeviceState>,
    handle: GpuBindGroup,
    resources: Vec<ObjectHandle>,
    label: RefCell<String>,
}

pub(super) struct GpuComputePipelineState {
    device: Rc<GpuDeviceState>,
    handle: GpuComputePipeline,
    label: RefCell<String>,
}

pub(super) struct GpuRenderPipelineState {
    device: Rc<GpuDeviceState>,
    handle: GpuRenderPipeline,
    label: RefCell<String>,
}

pub(super) struct GpuQuerySetState {
    device: Rc<GpuDeviceState>,
    handle: GpuQuerySet,
    label: RefCell<String>,
    destroyed: Cell<bool>,
}

#[derive(Clone)]
enum RecordedComputeOp {
    SetPipeline(GpuComputePipeline),
    SetBindGroup(u32, GpuBindGroup),
    Dispatch([u32; 3]),
    DispatchIndirect(GpuBuffer, u64),
}

#[derive(Clone)]
enum RecordedRenderOp {
    SetPipeline(GpuRenderPipeline),
    SetBindGroup(u32, GpuBindGroup),
    SetVertexBuffer(GpuBuffer, u64),
    SetIndexBuffer(GpuBuffer, GpuIndexFormat, u64),
    SetViewport([f32; 4]),
    SetScissor([u32; 4]),
    SetStencilReference(u32),
    BeginOcclusionQuery(GpuQuerySet, u32),
    EndOcclusionQuery,
    Draw(u32, u32),
    DrawIndexed(u32, u32, i32),
    DrawIndirect(GpuBuffer, u64),
    DrawIndexedIndirect(GpuBuffer, u64),
}

#[derive(Clone)]
enum RecordedCommand {
    ComputePass(Vec<RecordedComputeOp>),
    RenderPass {
        color_attachments: Vec<GpuRenderPassColorAttachment>,
        depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
        ops: Vec<RecordedRenderOp>,
    },
    CopyBufferToBuffer {
        src: GpuBuffer,
        src_offset: u64,
        dst: GpuBuffer,
        dst_offset: u64,
        size: u64,
    },
    CopyTextureToBuffer {
        src: GpuTexelCopyTextureInfo,
        dst: GpuBuffer,
        layout: GpuTexelCopyBufferLayout,
        size: GpuExtent3d,
    },
    CopyBufferToTexture {
        src: GpuBuffer,
        layout: GpuTexelCopyBufferLayout,
        dst: GpuTexelCopyTextureInfo,
        size: GpuExtent3d,
    },
    CopyTextureToTexture {
        src: GpuTexelCopyTextureInfo,
        dst: GpuTexelCopyTextureInfo,
        size: GpuExtent3d,
    },
    WriteTimestamp {
        query_set: GpuQuerySet,
        query_index: u32,
    },
    ResolveQuerySet {
        query_set: GpuQuerySet,
        first_query: u32,
        query_count: u32,
        destination: GpuBuffer,
        destination_offset: u64,
    },
}

pub(super) struct GpuCommandEncoderState {
    device: Rc<GpuDeviceState>,
    inner: RefCell<GpuCommandEncoderInner>,
}

struct GpuCommandEncoderInner {
    label: String,
    finished: bool,
    active_pass: bool,
    error: Option<String>,
    commands: Vec<RecordedCommand>,
    held_objects: Vec<ObjectHandle>,
}

pub(super) struct GpuComputePassState {
    encoder: Rc<GpuCommandEncoderState>,
    inner: RefCell<GpuComputePassInner>,
}

struct GpuComputePassInner {
    label: String,
    ended: bool,
    ops: Vec<RecordedComputeOp>,
}

pub(super) struct GpuRenderPassState {
    encoder: Rc<GpuCommandEncoderState>,
    color_attachments: Vec<GpuRenderPassColorAttachment>,
    depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
    occlusion_query_set: Option<Rc<GpuQuerySetState>>,
    inner: RefCell<GpuRenderPassInner>,
}

struct GpuRenderPassInner {
    label: String,
    ended: bool,
    active_occlusion: bool,
    ops: Vec<RecordedRenderOp>,
}

pub(super) struct GpuCommandBufferState {
    device: Rc<GpuDeviceState>,
    inner: RefCell<GpuCommandBufferInner>,
}

struct GpuCommandBufferInner {
    label: String,
    buffer: Option<GpuCommandBuffer>,
    error: Option<String>,
    held_objects: Vec<ObjectHandle>,
}

struct GpuCanvasConfig {
    device: Rc<GpuDeviceState>,
    device_obj: ObjectHandle,
    format: GpuTextureFormat,
    format_name: &'static str,
    js_usage: u32,
    alpha_mode: &'static str,
    color_space: String,
    view_formats: Vec<&'static str>,
}

struct GpuCanvasContextInner {
    config: Option<GpuCanvasConfig>,
    current_texture: Option<(ObjectHandle, Rc<GpuTextureState>)>,
    snapshot: Option<std::sync::Arc<crate::image::Image>>,
    snapshot_gen: u64,
}

pub(super) struct GpuCanvasContextState {
    canvas: Value,
    node: NodeId,
    inner: RefCell<GpuCanvasContextInner>,
}

impl GpuCanvasContextState {
    pub(super) fn trace(self: &Rc<Self>, tracer: &mut super::heap::Tracer) {
        if !tracer.visit_rc(self) {
            return;
        }
        tracer.trace_value(&self.canvas);
        let inner = self.inner.borrow();
        if let Some(cfg) = &inner.config {
            cfg.device.trace(tracer);
            tracer.mark_object(cfg.device_obj.clone());
        }
        if let Some((obj, _)) = &inner.current_texture {
            tracer.mark_object(obj.clone());
        }
    }

    fn present_image(&self) -> Option<std::sync::Arc<crate::image::Image>> {
        let mut inner = self.inner.borrow_mut();
        let (alpha_mode, format, tex) = {
            let cfg = inner.config.as_ref()?;
            let (_, tex) = inner.current_texture.as_ref()?;
            if tex.destroyed.get() || cfg.device.is_destroyed() {
                return inner.snapshot.clone();
            }
            (cfg.alpha_mode, cfg.format, tex.clone())
        };
        let submit_gen = tex.device.submit_generation.get();
        if inner.snapshot.is_some() && inner.snapshot_gen == submit_gen {
            return inner.snapshot.clone();
        }
        let width = tex.handle.width();
        let height = tex.handle.height();
        if width == 0 || height == 0 {
            return None;
        }
        let raw = tex.device.device.read_texture(tex.handle).ok()?;
        let bpp = format.bytes_per_pixel() as usize;
        let expected = width as usize * height as usize * bpp;
        if raw.len() < expected {
            return None;
        }
        let opaque = alpha_mode == "opaque";
        let pixels = match format {
            GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Bgra8Unorm => {
                let bgra = format == GpuTextureFormat::Bgra8Unorm;
                raw[..expected]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&px| {
                        let (r, g, b, a) = if bgra {
                            (px[2], px[1], px[0], px[3])
                        } else {
                            (px[0], px[1], px[2], px[3])
                        };
                        crate::css::Color {
                            red: r,
                            green: g,
                            blue: b,
                            alpha: if opaque { 255 } else { a },
                        }
                    })
                    .collect()
            }
            _ => raw[..expected]
                .chunks_exact(bpp)
                .map(|px| {
                    let c = decode_pixel_slice(format, px);
                    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8;
                    crate::css::Color {
                        red: to_u8(c[0]),
                        green: to_u8(c[1]),
                        blue: to_u8(c[2]),
                        alpha: if opaque { 255 } else { to_u8(c[3]) },
                    }
                })
                .collect(),
        };
        let image = std::sync::Arc::new(crate::image::Image {
            levels: Default::default(),
            vector: None,
            width,
            height,
            pixels,
        });
        inner.snapshot = Some(image.clone());
        inner.snapshot_gen = submit_gen;
        Some(image)
    }
}

// the context's object is weak, so a context whose canvas and object script dropped frees
pub(super) type WebGpuHandle = (ObjectWeak, Rc<GpuCanvasContextState>);

#[derive(Clone)]
pub(super) enum WebGpuObject {
    Adapter(Rc<GpuAdapterState>),
    Device(Rc<GpuDeviceState>),
    Queue(Rc<GpuQueueState>),
    Buffer(Rc<GpuBufferState>),
    Texture(Rc<GpuTextureState>),
    TextureView(Rc<GpuTextureViewState>),
    Sampler(Rc<GpuSamplerState>),
    ShaderModule(Rc<GpuShaderModuleState>),
    BindGroupLayout(Rc<GpuBindGroupLayoutState>),
    PipelineLayout(Rc<GpuPipelineLayoutState>),
    BindGroup(Rc<GpuBindGroupState>),
    ComputePipeline(Rc<GpuComputePipelineState>),
    RenderPipeline(Rc<GpuRenderPipelineState>),
    CommandEncoder(Rc<GpuCommandEncoderState>),
    ComputePassEncoder(Rc<GpuComputePassState>),
    RenderPassEncoder(Rc<GpuRenderPassState>),
    CommandBuffer(Rc<GpuCommandBufferState>),
    QuerySet(Rc<GpuQuerySetState>),
    CanvasContext(Rc<GpuCanvasContextState>),
}

impl WebGpuObject {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        match self {
            Self::Adapter(_) => {}
            Self::Device(dev) => dev.trace(tracer),
            Self::Queue(q) => q.device.trace(tracer),
            Self::Buffer(buf) => buf.trace(tracer),
            Self::Texture(tex) => tex.device.trace(tracer),
            Self::TextureView(view) => view.texture.device.trace(tracer),
            Self::Sampler(s) => s.device.trace(tracer),
            Self::ShaderModule(m) => m.device.trace(tracer),
            Self::BindGroupLayout(l) => l.device.trace(tracer),
            Self::PipelineLayout(pl) => {
                pl.device.trace(tracer);
                for obj in &pl.layouts {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::BindGroup(bg) => {
                bg.device.trace(tracer);
                for obj in &bg.resources {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::ComputePipeline(p) => p.device.trace(tracer),
            Self::RenderPipeline(p) => p.device.trace(tracer),
            Self::CommandEncoder(enc) => {
                enc.device.trace(tracer);
                for obj in &enc.inner.borrow().held_objects {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::ComputePassEncoder(pass) => {
                pass.encoder.device.trace(tracer);
                for obj in &pass.encoder.inner.borrow().held_objects {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::RenderPassEncoder(pass) => {
                pass.encoder.device.trace(tracer);
                for obj in &pass.encoder.inner.borrow().held_objects {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::CommandBuffer(cb) => {
                cb.device.trace(tracer);
                for obj in &cb.inner.borrow().held_objects {
                    tracer.mark_object(obj.clone());
                }
            }
            Self::QuerySet(qs) => qs.device.trace(tracer),
            Self::CanvasContext(ctx) => ctx.trace(tracer),
        }
    }
}

fn tagged_proto(object_prototype: &ObjectHandle, tag: &str) -> ObjectHandle {
    let obj = new_object(JsObject::with_prototype(
        Some(object_prototype.clone()),
        ObjectClass::Ordinary,
    ));
    obj.borrow_mut().define(
        "@@toStringTag".to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::String(tag.into()))
        },
    );
    obj
}

fn gpu_native(member: WebGpuMember) -> Native {
    Native::WebGpu(member)
}

fn add_method(build: &Builder, target: &ObjectHandle, name: &str, member: WebGpuMember, len: u32) {
    let function = build.function(gpu_native(member), name, len);
    target
        .borrow_mut()
        .define_key(name, Property::hidden(Value::Object(function)));
}

fn add_getter(
    build: &Builder,
    target: &ObjectHandle,
    name: &str,
    get: WebGpuMember,
    set: Option<WebGpuMember>,
) {
    build.getter(target, name, gpu_native(get), set.map(gpu_native));
}

fn define_const_namespace(
    object_prototype: &ObjectHandle,
    tag: &str,
    entries: &[(&str, u32)],
) -> ObjectHandle {
    let ns = tagged_proto(object_prototype, tag);
    {
        let mut obj = ns.borrow_mut();
        for &(name, val) in entries {
            obj.define(
                name.to_string(),
                Property {
                    slot: Slot::Data(Value::Number(f64::from(val))),
                    enumerable: true,
                    writable: false,
                    configurable: false,
                },
            );
        }
    }
    ns
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_gpu_core_protos(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
) {
    let gpu = tagged_proto(object_prototype, "GPU");
    add_method(
        build,
        &gpu,
        "requestAdapter",
        WebGpuMember::GpuRequestAdapter,
        0,
    );
    add_method(
        build,
        &gpu,
        "getPreferredCanvasFormat",
        WebGpuMember::GpuGetPreferredCanvasFormat,
        0,
    );
    let gpu_instance = new_object(JsObject::with_prototype(
        Some(gpu.clone()),
        ObjectClass::Ordinary,
    ));

    let adapter = tagged_proto(object_prototype, "GPUAdapter");
    add_getter(build, &adapter, "info", WebGpuMember::AdapterInfo, None);
    add_getter(
        build,
        &adapter,
        "features",
        WebGpuMember::AdapterFeatures,
        None,
    );
    add_getter(build, &adapter, "limits", WebGpuMember::AdapterLimits, None);
    add_getter(
        build,
        &adapter,
        "isFallbackAdapter",
        WebGpuMember::AdapterIsFallback,
        None,
    );
    add_method(
        build,
        &adapter,
        "requestDevice",
        WebGpuMember::AdapterRequestDevice,
        0,
    );

    let adapter_info = tagged_proto(object_prototype, "GPUAdapterInfo");

    let device = tagged_proto(object_prototype, "GPUDevice");
    add_getter(
        build,
        &device,
        "features",
        WebGpuMember::DeviceFeatures,
        None,
    );
    add_getter(build, &device, "limits", WebGpuMember::DeviceLimits, None);
    add_getter(build, &device, "queue", WebGpuMember::DeviceQueue, None);
    add_getter(build, &device, "lost", WebGpuMember::DeviceLost, None);
    add_getter(
        build,
        &device,
        "adapterInfo",
        WebGpuMember::DeviceAdapterInfo,
        None,
    );
    add_getter(
        build,
        &device,
        "label",
        WebGpuMember::DeviceLabelGet,
        Some(WebGpuMember::DeviceLabelSet),
    );
    for (name, member, len) in [
        ("destroy", WebGpuMember::DeviceDestroy, 0),
        ("createBuffer", WebGpuMember::DeviceCreateBuffer, 1),
        ("createTexture", WebGpuMember::DeviceCreateTexture, 1),
        ("createSampler", WebGpuMember::DeviceCreateSampler, 0),
        (
            "createShaderModule",
            WebGpuMember::DeviceCreateShaderModule,
            1,
        ),
        (
            "createBindGroupLayout",
            WebGpuMember::DeviceCreateBindGroupLayout,
            1,
        ),
        (
            "createPipelineLayout",
            WebGpuMember::DeviceCreatePipelineLayout,
            1,
        ),
        ("createBindGroup", WebGpuMember::DeviceCreateBindGroup, 1),
        (
            "createComputePipeline",
            WebGpuMember::DeviceCreateComputePipeline,
            1,
        ),
        (
            "createComputePipelineAsync",
            WebGpuMember::DeviceCreateComputePipelineAsync,
            1,
        ),
        (
            "createRenderPipeline",
            WebGpuMember::DeviceCreateRenderPipeline,
            1,
        ),
        (
            "createRenderPipelineAsync",
            WebGpuMember::DeviceCreateRenderPipelineAsync,
            1,
        ),
        (
            "createCommandEncoder",
            WebGpuMember::DeviceCreateCommandEncoder,
            0,
        ),
        ("createQuerySet", WebGpuMember::DeviceCreateQuerySet, 1),
        ("pushErrorScope", WebGpuMember::DevicePushErrorScope, 1),
        ("popErrorScope", WebGpuMember::DevicePopErrorScope, 0),
    ] {
        add_method(build, &device, name, member, len);
    }

    let queue = tagged_proto(object_prototype, "GPUQueue");
    add_getter(
        build,
        &queue,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    add_method(build, &queue, "submit", WebGpuMember::QueueSubmit, 1);
    add_method(
        build,
        &queue,
        "onSubmittedWorkDone",
        WebGpuMember::QueueOnSubmittedWorkDone,
        0,
    );
    add_method(
        build,
        &queue,
        "writeBuffer",
        WebGpuMember::QueueWriteBuffer,
        3,
    );
    add_method(
        build,
        &queue,
        "writeTexture",
        WebGpuMember::QueueWriteTexture,
        4,
    );

    for (proto, name) in [
        (&gpu, "GPU"),
        (&adapter, "GPUAdapter"),
        (&adapter_info, "GPUAdapterInfo"),
        (&device, "GPUDevice"),
        (&queue, "GPUQueue"),
    ] {
        let ctor = build.constructor(Native::IllegalConstructor, name, 0, proto);
        globals.push((name, Value::Object(ctor)));
    }

    (gpu_instance, gpu, adapter, adapter_info, device, queue)
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_gpu_resource_protos(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
    ObjectHandle,
) {
    let buffer = tagged_proto(object_prototype, "GPUBuffer");
    add_getter(
        build,
        &buffer,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    add_getter(build, &buffer, "size", WebGpuMember::BufferSize, None);
    add_getter(build, &buffer, "usage", WebGpuMember::BufferUsage, None);
    add_getter(
        build,
        &buffer,
        "mapState",
        WebGpuMember::BufferMapState,
        None,
    );
    add_method(build, &buffer, "mapAsync", WebGpuMember::BufferMapAsync, 1);
    add_method(
        build,
        &buffer,
        "getMappedRange",
        WebGpuMember::BufferGetMappedRange,
        0,
    );
    add_method(build, &buffer, "unmap", WebGpuMember::BufferUnmap, 0);
    add_method(build, &buffer, "destroy", WebGpuMember::BufferDestroy, 0);

    let texture = tagged_proto(object_prototype, "GPUTexture");
    add_getter(
        build,
        &texture,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    for (name, member) in [
        ("width", WebGpuMember::TextureWidth),
        ("height", WebGpuMember::TextureHeight),
        (
            "depthOrArrayLayers",
            WebGpuMember::TextureDepthOrArrayLayers,
        ),
        ("mipLevelCount", WebGpuMember::TextureMipLevelCount),
        ("sampleCount", WebGpuMember::TextureSampleCount),
        ("dimension", WebGpuMember::TextureDimension),
        ("format", WebGpuMember::TextureFormat),
        ("usage", WebGpuMember::TextureUsage),
    ] {
        add_getter(build, &texture, name, member, None);
    }
    add_method(
        build,
        &texture,
        "createView",
        WebGpuMember::TextureCreateView,
        0,
    );
    add_method(build, &texture, "destroy", WebGpuMember::TextureDestroy, 0);

    let texture_view = tagged_proto(object_prototype, "GPUTextureView");
    let sampler = tagged_proto(object_prototype, "GPUSampler");
    let shader_module = tagged_proto(object_prototype, "GPUShaderModule");
    add_method(
        build,
        &shader_module,
        "getCompilationInfo",
        WebGpuMember::ShaderGetCompilationInfo,
        0,
    );
    let bind_group_layout = tagged_proto(object_prototype, "GPUBindGroupLayout");
    let pipeline_layout = tagged_proto(object_prototype, "GPUPipelineLayout");
    let bind_group = tagged_proto(object_prototype, "GPUBindGroup");
    let compute_pipeline = tagged_proto(object_prototype, "GPUComputePipeline");
    add_method(
        build,
        &compute_pipeline,
        "getBindGroupLayout",
        WebGpuMember::PipelineGetBindGroupLayout,
        1,
    );
    let render_pipeline = tagged_proto(object_prototype, "GPURenderPipeline");
    add_method(
        build,
        &render_pipeline,
        "getBindGroupLayout",
        WebGpuMember::PipelineGetBindGroupLayout,
        1,
    );

    for proto in [
        &texture_view,
        &sampler,
        &shader_module,
        &bind_group_layout,
        &pipeline_layout,
        &bind_group,
        &compute_pipeline,
        &render_pipeline,
    ] {
        add_getter(
            build,
            proto,
            "label",
            WebGpuMember::LabelGet,
            Some(WebGpuMember::LabelSet),
        );
    }

    for (proto, name) in [
        (&buffer, "GPUBuffer"),
        (&texture, "GPUTexture"),
        (&texture_view, "GPUTextureView"),
        (&sampler, "GPUSampler"),
        (&shader_module, "GPUShaderModule"),
        (&bind_group_layout, "GPUBindGroupLayout"),
        (&pipeline_layout, "GPUPipelineLayout"),
        (&bind_group, "GPUBindGroup"),
        (&compute_pipeline, "GPUComputePipeline"),
        (&render_pipeline, "GPURenderPipeline"),
    ] {
        let ctor = build.constructor(Native::IllegalConstructor, name, 0, proto);
        globals.push((name, Value::Object(ctor)));
    }

    (
        buffer,
        texture,
        texture_view,
        sampler,
        shader_module,
        bind_group_layout,
        pipeline_layout,
        bind_group,
        compute_pipeline,
        render_pipeline,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_gpu_encoder_protos_and_constants(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> (ObjectHandle, ObjectHandle, ObjectHandle, ObjectHandle) {
    let command_encoder = tagged_proto(object_prototype, "GPUCommandEncoder");
    add_getter(
        build,
        &command_encoder,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    for (name, member, len) in [
        ("beginComputePass", WebGpuMember::EncoderBeginComputePass, 0),
        ("beginRenderPass", WebGpuMember::EncoderBeginRenderPass, 1),
        (
            "copyBufferToBuffer",
            WebGpuMember::EncoderCopyBufferToBuffer,
            5,
        ),
        (
            "copyBufferToTexture",
            WebGpuMember::EncoderCopyBufferToTexture,
            3,
        ),
        (
            "copyTextureToBuffer",
            WebGpuMember::EncoderCopyTextureToBuffer,
            3,
        ),
        (
            "copyTextureToTexture",
            WebGpuMember::EncoderCopyTextureToTexture,
            3,
        ),
        ("writeTimestamp", WebGpuMember::EncoderWriteTimestamp, 2),
        ("resolveQuerySet", WebGpuMember::EncoderResolveQuerySet, 5),
        ("finish", WebGpuMember::EncoderFinish, 0),
    ] {
        add_method(build, &command_encoder, name, member, len);
    }

    let compute_pass_encoder = tagged_proto(object_prototype, "GPUComputePassEncoder");
    add_getter(
        build,
        &compute_pass_encoder,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    for (name, member, len) in [
        ("setPipeline", WebGpuMember::ComputePassSetPipeline, 1),
        ("setBindGroup", WebGpuMember::ComputePassSetBindGroup, 2),
        (
            "dispatchWorkgroups",
            WebGpuMember::ComputePassDispatchWorkgroups,
            1,
        ),
        (
            "dispatchWorkgroupsIndirect",
            WebGpuMember::ComputePassDispatchWorkgroupsIndirect,
            2,
        ),
        ("end", WebGpuMember::ComputePassEnd, 0),
    ] {
        add_method(build, &compute_pass_encoder, name, member, len);
    }

    let render_pass_encoder = tagged_proto(object_prototype, "GPURenderPassEncoder");
    add_getter(
        build,
        &render_pass_encoder,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    for (name, member, len) in [
        ("setPipeline", WebGpuMember::RenderPassSetPipeline, 1),
        ("setBindGroup", WebGpuMember::RenderPassSetBindGroup, 2),
        (
            "setVertexBuffer",
            WebGpuMember::RenderPassSetVertexBuffer,
            2,
        ),
        ("setIndexBuffer", WebGpuMember::RenderPassSetIndexBuffer, 2),
        ("setViewport", WebGpuMember::RenderPassSetViewport, 6),
        ("setScissorRect", WebGpuMember::RenderPassSetScissorRect, 4),
        (
            "setStencilReference",
            WebGpuMember::RenderPassSetStencilReference,
            1,
        ),
        (
            "beginOcclusionQuery",
            WebGpuMember::RenderPassBeginOcclusionQuery,
            1,
        ),
        (
            "endOcclusionQuery",
            WebGpuMember::RenderPassEndOcclusionQuery,
            0,
        ),
        ("draw", WebGpuMember::RenderPassDraw, 1),
        ("drawIndexed", WebGpuMember::RenderPassDrawIndexed, 1),
        ("drawIndirect", WebGpuMember::RenderPassDrawIndirect, 2),
        (
            "drawIndexedIndirect",
            WebGpuMember::RenderPassDrawIndexedIndirect,
            2,
        ),
        ("end", WebGpuMember::RenderPassEnd, 0),
    ] {
        add_method(build, &render_pass_encoder, name, member, len);
    }

    let command_buffer = tagged_proto(object_prototype, "GPUCommandBuffer");
    add_getter(
        build,
        &command_buffer,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );

    for (proto, name) in [
        (&command_encoder, "GPUCommandEncoder"),
        (&compute_pass_encoder, "GPUComputePassEncoder"),
        (&render_pass_encoder, "GPURenderPassEncoder"),
        (&command_buffer, "GPUCommandBuffer"),
    ] {
        let ctor = build.constructor(Native::IllegalConstructor, name, 0, proto);
        globals.push((name, Value::Object(ctor)));
    }

    let buf_usage = define_const_namespace(
        object_prototype,
        "GPUBufferUsage",
        &[
            ("MAP_READ", 0x0001),
            ("MAP_WRITE", 0x0002),
            ("COPY_SRC", 0x0004),
            ("COPY_DST", 0x0008),
            ("INDEX", 0x0010),
            ("VERTEX", 0x0020),
            ("UNIFORM", 0x0040),
            ("STORAGE", 0x0080),
            ("INDIRECT", 0x0100),
            ("QUERY_RESOLVE", 0x0200),
        ],
    );
    let tex_usage = define_const_namespace(
        object_prototype,
        "GPUTextureUsage",
        &[
            ("COPY_SRC", 0x01),
            ("COPY_DST", 0x02),
            ("TEXTURE_BINDING", 0x04),
            ("STORAGE_BINDING", 0x08),
            ("RENDER_ATTACHMENT", 0x10),
        ],
    );
    let map_mode = define_const_namespace(
        object_prototype,
        "GPUMapMode",
        &[("READ", MAP_MODE_READ), ("WRITE", MAP_MODE_WRITE)],
    );
    let shader_stage = define_const_namespace(
        object_prototype,
        "GPUShaderStage",
        &[("VERTEX", 0x1), ("FRAGMENT", 0x2), ("COMPUTE", 0x4)],
    );
    let color_write = define_const_namespace(
        object_prototype,
        "GPUColorWrite",
        &[
            ("RED", 0x1),
            ("GREEN", 0x2),
            ("BLUE", 0x4),
            ("ALPHA", 0x8),
            ("ALL", 0xF),
        ],
    );
    globals.push(("GPUBufferUsage", Value::Object(buf_usage)));
    globals.push(("GPUTextureUsage", Value::Object(tex_usage)));
    globals.push(("GPUMapMode", Value::Object(map_mode)));
    globals.push(("GPUShaderStage", Value::Object(shader_stage)));
    globals.push(("GPUColorWrite", Value::Object(color_write)));

    (
        command_encoder,
        compute_pass_encoder,
        render_pass_encoder,
        command_buffer,
    )
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_gpu_canvas_context_proto(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> ObjectHandle {
    let canvas_context = tagged_proto(object_prototype, "GPUCanvasContext");
    add_getter(
        build,
        &canvas_context,
        "canvas",
        WebGpuMember::CanvasContextCanvas,
        None,
    );
    for (name, member, len) in [
        ("configure", WebGpuMember::CanvasContextConfigure, 1),
        ("unconfigure", WebGpuMember::CanvasContextUnconfigure, 0),
        (
            "getConfiguration",
            WebGpuMember::CanvasContextGetConfiguration,
            0,
        ),
        (
            "getCurrentTexture",
            WebGpuMember::CanvasContextGetCurrentTexture,
            0,
        ),
    ] {
        add_method(build, &canvas_context, name, member, len);
    }
    let ctor = build.constructor(
        Native::IllegalConstructor,
        "GPUCanvasContext",
        0,
        &canvas_context,
    );
    globals.push(("GPUCanvasContext", Value::Object(ctor)));
    canvas_context
}

#[cfg_attr(debug_assertions, inline(never))]
fn init_gpu_query_set_proto(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> ObjectHandle {
    let query_set = tagged_proto(object_prototype, "GPUQuerySet");
    add_getter(
        build,
        &query_set,
        "label",
        WebGpuMember::LabelGet,
        Some(WebGpuMember::LabelSet),
    );
    add_getter(build, &query_set, "type", WebGpuMember::QuerySetType, None);
    add_getter(
        build,
        &query_set,
        "count",
        WebGpuMember::QuerySetCount,
        None,
    );
    add_method(
        build,
        &query_set,
        "destroy",
        WebGpuMember::QuerySetDestroy,
        0,
    );
    let ctor = build.constructor(Native::IllegalConstructor, "GPUQuerySet", 0, &query_set);
    globals.push(("GPUQuerySet", Value::Object(ctor)));
    query_set
}

#[cfg_attr(debug_assertions, inline(never))]
pub(super) fn create(
    build: &Builder,
    object_prototype: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> WebGpuInterfaces {
    let (gpu_instance, gpu, adapter, adapter_info, device, queue) =
        init_gpu_core_protos(build, object_prototype, globals);
    let (
        buffer,
        texture,
        texture_view,
        sampler,
        shader_module,
        bind_group_layout,
        pipeline_layout,
        bind_group,
        compute_pipeline,
        render_pipeline,
    ) = init_gpu_resource_protos(build, object_prototype, globals);
    let (command_encoder, compute_pass_encoder, render_pass_encoder, command_buffer) =
        init_gpu_encoder_protos_and_constants(build, object_prototype, globals);
    let query_set = init_gpu_query_set_proto(build, object_prototype, globals);
    let canvas_context = init_gpu_canvas_context_proto(build, object_prototype, globals);
    WebGpuInterfaces {
        gpu_instance,
        gpu,
        adapter,
        adapter_info,
        device,
        queue,
        buffer,
        texture,
        texture_view,
        sampler,
        shader_module,
        bind_group_layout,
        pipeline_layout,
        bind_group,
        compute_pipeline,
        render_pipeline,
        command_encoder,
        compute_pass_encoder,
        render_pass_encoder,
        command_buffer,
        query_set,
        canvas_context,
    }
}

fn parse_texture_format(name: &str) -> Option<(GpuTextureFormat, &'static str)> {
    Some(match name {
        "rgba8unorm" => (GpuTextureFormat::Rgba8Unorm, "rgba8unorm"),
        "bgra8unorm" => (GpuTextureFormat::Bgra8Unorm, "bgra8unorm"),
        "rgba16float" => (GpuTextureFormat::Rgba16Float, "rgba16float"),
        "rgb10a2unorm" => (GpuTextureFormat::Rgb10a2Unorm, "rgb10a2unorm"),
        "r32uint" => (GpuTextureFormat::R32Uint, "r32uint"),
        "r32float" => (GpuTextureFormat::R32Float, "r32float"),
        "depth24plus" => (GpuTextureFormat::Depth24Plus, "depth24plus"),
        "depth24plus-stencil8" => (
            GpuTextureFormat::Depth24PlusStencil8,
            "depth24plus-stencil8",
        ),
        "depth32float" => (GpuTextureFormat::Depth32Float, "depth32float"),
        _ => return None,
    })
}

fn parse_stencil_operation(name: &str) -> Option<GpuStencilOperation> {
    Some(match name {
        "keep" => GpuStencilOperation::Keep,
        "zero" => GpuStencilOperation::Zero,
        "replace" => GpuStencilOperation::Replace,
        "invert" => GpuStencilOperation::Invert,
        "increment-clamp" => GpuStencilOperation::IncrementClamp,
        "decrement-clamp" => GpuStencilOperation::DecrementClamp,
        "increment-wrap" => GpuStencilOperation::IncrementWrap,
        "decrement-wrap" => GpuStencilOperation::DecrementWrap,
        _ => return None,
    })
}

fn parse_compare_function(name: &str) -> Option<GpuCompareFunction> {
    Some(match name {
        "never" => GpuCompareFunction::Never,
        "less" => GpuCompareFunction::Less,
        "equal" => GpuCompareFunction::Equal,
        "less-equal" => GpuCompareFunction::LessEqual,
        "greater" => GpuCompareFunction::Greater,
        "not-equal" => GpuCompareFunction::NotEqual,
        "greater-equal" => GpuCompareFunction::GreaterEqual,
        "always" => GpuCompareFunction::Always,
        _ => return None,
    })
}

fn parse_filter_mode(name: &str) -> Option<GpuFilterMode> {
    Some(match name {
        "nearest" => GpuFilterMode::Nearest,
        "linear" => GpuFilterMode::Linear,
        _ => return None,
    })
}

fn parse_address_mode(name: &str) -> Option<GpuAddressMode> {
    Some(match name {
        "clamp-to-edge" => GpuAddressMode::ClampToEdge,
        "repeat" => GpuAddressMode::Repeat,
        "mirror-repeat" => GpuAddressMode::MirrorRepeat,
        _ => return None,
    })
}

fn webgpu_obj(value: &Value) -> Option<WebGpuObject> {
    let Value::Object(obj) = value else {
        return None;
    };
    match &obj.borrow().class {
        ObjectClass::WebGpu(gpu) => Some((**gpu).clone()),
        _ => None,
    }
}

// parses and validates wgsl syntax so invalid render shaders report compilation errors instead
// of silently matching built-in hostgpu render programs via substring checks
mod wgsl_validate {
    use super::GpuRenderProgram;
    use std::collections::HashMap;

    const MAX_SOURCE_BYTES: usize = 256 * 1024;
    const MAX_TOKENS: usize = 65_536;
    const MAX_DEPTH: usize = 64;

    pub(super) enum ParsedShader {
        Compute,
        RenderWgsl,
        RenderProgram(GpuRenderProgram),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum Tok {
        Ident(String),
        Num(Option<u32>),
        At,
        LParen,
        RParen,
        LBrace,
        RBrace,
        LBracket,
        RBracket,
        LAngle,
        RAngle,
        Comma,
        Semi,
        Colon,
        Dot,
        Arrow,
        Eq,
        CompoundEq,
        Cmp,
        Logic,
        PlusPlus,
        MinusMinus,
        Op,
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn lex(source: &str) -> Result<Vec<Tok>, String> {
        if source.len() > MAX_SOURCE_BYTES {
            return Err(format!(
                "wgsl source size {} exceeds {} byte limit",
                source.len(),
                MAX_SOURCE_BYTES
            ));
        }
        let bytes = source.as_bytes();
        let mut i = 0;
        let mut out = Vec::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if depth != 0 {
                    return Err("unterminated block comment in wgsl".to_string());
                }
                continue;
            }
            if out.len() >= MAX_TOKENS {
                return Err("wgsl token count exceeds limit".to_string());
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Tok::Ident(source[start..i].to_string()));
                continue;
            }
            if b.is_ascii_digit()
                || (b == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
            {
                let start = i;
                if b == b'0' && i + 1 < bytes.len() && matches!(bytes[i + 1], b'x' | b'X') {
                    i += 2;
                    let hex_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                    if i == hex_start {
                        return Err("invalid hex literal in wgsl".to_string());
                    }
                } else {
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] == b'.' {
                        i += 1;
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                    }
                    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
                        i += 1;
                        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
                            i += 1;
                        }
                        let exp_start = i;
                        while i < bytes.len() && bytes[i].is_ascii_digit() {
                            i += 1;
                        }
                        if i == exp_start {
                            return Err("invalid float exponent in wgsl".to_string());
                        }
                    }
                }
                let num_end = i;
                if i < bytes.len() && matches!(bytes[i], b'u' | b'i' | b'f' | b'h') {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                    return Err(format!(
                        "invalid numeric literal suffix near '{}'",
                        &source[start..=i]
                    ));
                }
                let int_val = source[start..num_end].parse::<u32>().ok();
                out.push(Tok::Num(int_val));
                continue;
            }
            let two = if i + 1 < bytes.len() {
                Some((b, bytes[i + 1]))
            } else {
                None
            };
            if let Some((a, c)) = two {
                let tok = match (a, c) {
                    (b'-', b'>') => Some(Tok::Arrow),
                    (b'=', b'=') | (b'!', b'=') | (b'<', b'=') | (b'>', b'=') => Some(Tok::Cmp),
                    (b'&', b'&') | (b'|', b'|') => Some(Tok::Logic),
                    (b'+', b'+') => Some(Tok::PlusPlus),
                    (b'-', b'-') => Some(Tok::MinusMinus),
                    (b'+', b'=')
                    | (b'-', b'=')
                    | (b'*', b'=')
                    | (b'/', b'=')
                    | (b'%', b'=')
                    | (b'&', b'=')
                    | (b'|', b'=')
                    | (b'^', b'=') => Some(Tok::CompoundEq),
                    (b'<', b'<') | (b'>', b'>') => Some(Tok::Op),
                    _ => None,
                };
                if let Some(t) = tok {
                    out.push(t);
                    i += 2;
                    continue;
                }
            }
            let tok = match b {
                b'@' => Tok::At,
                b'(' => Tok::LParen,
                b')' => Tok::RParen,
                b'{' => Tok::LBrace,
                b'}' => Tok::RBrace,
                b'[' => Tok::LBracket,
                b']' => Tok::RBracket,
                b'<' => Tok::LAngle,
                b'>' => Tok::RAngle,
                b',' => Tok::Comma,
                b';' => Tok::Semi,
                b':' => Tok::Colon,
                b'.' => Tok::Dot,
                b'=' => Tok::Eq,
                b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'~' | b'&' | b'|' | b'^' => Tok::Op,
                _ => {
                    return Err(format!("unexpected character '{}' in wgsl", b as char));
                }
            };
            out.push(tok);
            i += 1;
        }
        Ok(out)
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VecKind {
        Vec3,
        Other,
    }

    struct Parser {
        tokens: Vec<Tok>,
        pos: usize,
        depth: usize,
        structs: HashMap<String, Vec<(u32, VecKind)>>,
        in_fragment: bool,
        frag_texture_sample: bool,
    }

    impl Parser {
        fn peek(&self) -> Option<&Tok> {
            self.tokens.get(self.pos)
        }

        fn next(&mut self) -> Option<Tok> {
            let t = self.tokens.get(self.pos).cloned();
            if t.is_some() {
                self.pos += 1;
            }
            t
        }

        fn enter(&mut self) -> Result<(), String> {
            self.depth += 1;
            if self.depth > MAX_DEPTH {
                return Err("wgsl nesting depth exceeds limit".to_string());
            }
            Ok(())
        }

        fn leave(&mut self) {
            self.depth -= 1;
        }

        fn expect(&mut self, expected: &Tok) -> Result<(), String> {
            match self.next() {
                Some(ref t) if t == expected => Ok(()),
                Some(t) => Err(format!(
                    "unexpected wgsl token {t:?}, expected {expected:?}"
                )),
                None => Err(format!("unexpected end of wgsl, expected {expected:?}")),
            }
        }

        fn expect_ident(&mut self) -> Result<String, String> {
            match self.next() {
                Some(Tok::Ident(s)) => Ok(s),
                Some(t) => Err(format!("expected wgsl identifier, got {t:?}")),
                None => Err("unexpected end of wgsl, expected identifier".to_string()),
            }
        }

        fn parse_attrs(&mut self) -> Result<Vec<(String, Option<u32>)>, String> {
            let mut attrs = Vec::new();
            while matches!(self.peek(), Some(Tok::At)) {
                self.next();
                let name = self.expect_ident()?;
                let mut first_num = None;
                if matches!(self.peek(), Some(Tok::LParen)) {
                    self.next();
                    let mut first = true;
                    while !matches!(self.peek(), Some(Tok::RParen) | None) {
                        if first && let Some(Tok::Num(v)) = self.peek() {
                            first_num = *v;
                        }
                        first = false;
                        self.parse_attr_arg()?;
                        if matches!(self.peek(), Some(Tok::Comma)) {
                            self.next();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Tok::RParen)?;
                }
                attrs.push((name, first_num));
            }
            Ok(attrs)
        }

        fn parse_attr_arg(&mut self) -> Result<(), String> {
            self.parse_expr()
        }

        fn parse_type(&mut self) -> Result<(String, VecKind), String> {
            self.enter()?;
            let res = (|| {
                let name = self.expect_ident()?;
                if matches!(self.peek(), Some(Tok::LAngle)) {
                    self.next();
                    while !matches!(self.peek(), Some(Tok::RAngle) | None) {
                        if matches!(self.peek(), Some(Tok::Ident(_))) {
                            self.parse_type()?;
                        } else {
                            self.parse_expr()?;
                        }
                        if matches!(self.peek(), Some(Tok::Comma)) {
                            self.next();
                        } else {
                            break;
                        }
                    }
                    self.expect(&Tok::RAngle)?;
                }
                let kind = if name == "vec3" || name == "vec3f" {
                    VecKind::Vec3
                } else {
                    VecKind::Other
                };
                Ok((name, kind))
            })();
            self.leave();
            res
        }

        fn parse_block(&mut self) -> Result<(), String> {
            self.enter()?;
            let res = (|| {
                self.expect(&Tok::LBrace)?;
                while !matches!(self.peek(), Some(Tok::RBrace) | None) {
                    self.parse_stmt()?;
                }
                self.expect(&Tok::RBrace)?;
                Ok(())
            })();
            self.leave();
            res
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_stmt(&mut self) -> Result<(), String> {
            self.enter()?;
            let res = match self.peek() {
                Some(Tok::Semi) => {
                    self.next();
                    Ok(())
                }
                Some(Tok::LBrace) => self.parse_block(),
                Some(Tok::Ident(kw)) => match kw.as_str() {
                    "return" => {
                        self.next();
                        if !matches!(self.peek(), Some(Tok::Semi)) {
                            self.parse_expr()?;
                        }
                        self.expect(&Tok::Semi)
                    }
                    "let" | "const" => {
                        self.next();
                        self.expect_ident()?;
                        if matches!(self.peek(), Some(Tok::Colon)) {
                            self.next();
                            self.parse_type()?;
                        }
                        self.expect(&Tok::Eq)?;
                        self.parse_expr()?;
                        self.expect(&Tok::Semi)
                    }
                    "var" => {
                        self.next();
                        if matches!(self.peek(), Some(Tok::LAngle)) {
                            self.skip_template()?;
                        }
                        self.expect_ident()?;
                        if matches!(self.peek(), Some(Tok::Colon)) {
                            self.next();
                            self.parse_type()?;
                        }
                        if matches!(self.peek(), Some(Tok::Eq)) {
                            self.next();
                            self.parse_expr()?;
                        }
                        self.expect(&Tok::Semi)
                    }
                    "if" => {
                        self.next();
                        self.parse_expr()?;
                        self.parse_block()?;
                        if matches!(self.peek(), Some(Tok::Ident(s)) if s == "else") {
                            self.next();
                            if matches!(self.peek(), Some(Tok::Ident(s)) if s == "if") {
                                self.parse_stmt()?;
                            } else {
                                self.parse_block()?;
                            }
                        }
                        Ok(())
                    }
                    "while" => {
                        self.next();
                        self.parse_expr()?;
                        self.parse_block()
                    }
                    "loop" => {
                        self.next();
                        self.parse_block()
                    }
                    "for" => {
                        self.next();
                        self.expect(&Tok::LParen)?;
                        if !matches!(self.peek(), Some(Tok::Semi)) {
                            self.parse_for_clause()?;
                        }
                        self.expect(&Tok::Semi)?;
                        if !matches!(self.peek(), Some(Tok::Semi)) {
                            self.parse_expr()?;
                        }
                        self.expect(&Tok::Semi)?;
                        if !matches!(self.peek(), Some(Tok::RParen)) {
                            self.parse_for_clause()?;
                        }
                        self.expect(&Tok::RParen)?;
                        self.parse_block()
                    }
                    "switch" => {
                        self.next();
                        self.parse_expr()?;
                        self.expect(&Tok::LBrace)?;
                        while !matches!(self.peek(), Some(Tok::RBrace) | None) {
                            let tag = self.expect_ident()?;
                            if tag == "case" {
                                loop {
                                    self.parse_expr()?;
                                    if matches!(self.peek(), Some(Tok::Comma)) {
                                        self.next();
                                    } else {
                                        break;
                                    }
                                }
                            } else if tag != "default" {
                                return Err(format!("unexpected switch clause '{tag}' in wgsl"));
                            }
                            if matches!(self.peek(), Some(Tok::Colon)) {
                                self.next();
                            }
                            self.parse_block()?;
                        }
                        self.expect(&Tok::RBrace)
                    }
                    "break" | "continue" | "discard" => {
                        self.next();
                        self.expect(&Tok::Semi)
                    }
                    _ => self.parse_assign_or_call_stmt(true),
                },
                _ => self.parse_assign_or_call_stmt(true),
            };
            self.leave();
            res
        }

        fn parse_for_clause(&mut self) -> Result<(), String> {
            if matches!(self.peek(), Some(Tok::Ident(s)) if matches!(s.as_str(), "var" | "let")) {
                self.next();
                self.expect_ident()?;
                if matches!(self.peek(), Some(Tok::Colon)) {
                    self.next();
                    self.parse_type()?;
                }
                if matches!(self.peek(), Some(Tok::Eq)) {
                    self.next();
                    self.parse_expr()?;
                }
                Ok(())
            } else {
                self.parse_assign_or_call_stmt(false)
            }
        }

        fn parse_assign_or_call_stmt(&mut self, need_semi: bool) -> Result<(), String> {
            self.parse_expr()?;
            match self.peek() {
                Some(Tok::Eq | Tok::CompoundEq) => {
                    self.next();
                    self.parse_expr()?;
                }
                Some(Tok::PlusPlus | Tok::MinusMinus) => {
                    self.next();
                }
                _ => {}
            }
            if need_semi {
                self.expect(&Tok::Semi)?;
            }
            Ok(())
        }

        fn skip_template(&mut self) -> Result<(), String> {
            self.expect(&Tok::LAngle)?;
            let mut depth = 1usize;
            while depth > 0 {
                match self.next() {
                    Some(Tok::LAngle) => depth += 1,
                    Some(Tok::RAngle) => depth -= 1,
                    Some(_) => {}
                    None => return Err("unterminated template argument list in wgsl".to_string()),
                }
            }
            Ok(())
        }

        fn looks_like_template_call(&self) -> bool {
            if !matches!(self.peek(), Some(Tok::LAngle)) {
                return false;
            }
            let mut i = self.pos + 1;
            let mut depth = 1usize;
            while i < self.tokens.len() && depth > 0 {
                match &self.tokens[i] {
                    Tok::LAngle => depth += 1,
                    Tok::RAngle => depth -= 1,
                    Tok::Semi | Tok::LBrace | Tok::RBrace | Tok::RParen | Tok::Eq => return false,
                    _ => {}
                }
                i += 1;
            }
            depth == 0 && matches!(self.tokens.get(i), Some(Tok::LParen))
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_expr(&mut self) -> Result<(), String> {
            self.enter()?;
            let res = (|| {
                self.parse_unary()?;
                while matches!(
                    self.peek(),
                    Some(Tok::Op | Tok::Cmp | Tok::Logic | Tok::LAngle | Tok::RAngle)
                ) {
                    self.next();
                    self.parse_unary()?;
                }
                Ok(())
            })();
            self.leave();
            res
        }

        fn parse_unary(&mut self) -> Result<(), String> {
            while matches!(self.peek(), Some(Tok::Op)) {
                self.next();
            }
            self.parse_postfix()
        }

        fn parse_postfix(&mut self) -> Result<(), String> {
            let mut callee = None;
            match self.next() {
                Some(Tok::Num(_)) => {}
                Some(Tok::Ident(name)) => {
                    if self.looks_like_template_call() {
                        self.skip_template()?;
                    }
                    callee = Some(name);
                }
                Some(Tok::LParen) => {
                    self.parse_expr()?;
                    self.expect(&Tok::RParen)?;
                }
                Some(t) => return Err(format!("unexpected token {t:?} in wgsl expression")),
                None => return Err("unexpected end of wgsl expression".to_string()),
            }
            loop {
                match self.peek() {
                    Some(Tok::LParen) => {
                        if self.in_fragment
                            && matches!(
                                callee.as_deref(),
                                Some(
                                    "textureSample"
                                        | "textureSampleLevel"
                                        | "textureSampleBias"
                                        | "textureSampleGrad"
                                )
                            )
                        {
                            self.frag_texture_sample = true;
                        }
                        callee = None;
                        self.next();
                        while !matches!(self.peek(), Some(Tok::RParen) | None) {
                            self.parse_expr()?;
                            if matches!(self.peek(), Some(Tok::Comma)) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                        self.expect(&Tok::RParen)?;
                    }
                    Some(Tok::LBracket) => {
                        callee = None;
                        self.next();
                        self.parse_expr()?;
                        self.expect(&Tok::RBracket)?;
                    }
                    Some(Tok::Dot) => {
                        callee = None;
                        self.next();
                        self.expect_ident()?;
                    }
                    _ => break,
                }
            }
            Ok(())
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn parse_and_classify(source: &str) -> Result<ParsedShader, String> {
        let tokens = lex(source)?;
        let mut p = Parser {
            tokens,
            pos: 0,
            depth: 0,
            structs: HashMap::new(),
            in_fragment: false,
            frag_texture_sample: false,
        };
        let mut has_compute = false;
        let mut has_vertex = false;
        let mut has_fragment = false;
        let mut vertex_locations: Vec<(u32, VecKind)> = Vec::new();

        while p.peek().is_some() {
            if matches!(p.peek(), Some(Tok::Semi)) {
                p.next();
                continue;
            }
            let attrs = p.parse_attrs()?;
            let kw = p.expect_ident()?;
            match kw.as_str() {
                "enable" => {
                    loop {
                        p.expect_ident()?;
                        if matches!(p.peek(), Some(Tok::Comma)) {
                            p.next();
                        } else {
                            break;
                        }
                    }
                    p.expect(&Tok::Semi)?;
                }
                "diagnostic" => {
                    p.expect(&Tok::LParen)?;
                    while !matches!(p.peek(), Some(Tok::RParen) | None) {
                        p.next();
                    }
                    p.expect(&Tok::RParen)?;
                    p.expect(&Tok::Semi)?;
                }
                "struct" => {
                    let name = p.expect_ident()?;
                    p.expect(&Tok::LBrace)?;
                    let mut fields = Vec::new();
                    while !matches!(p.peek(), Some(Tok::RBrace) | None) {
                        let f_attrs = p.parse_attrs()?;
                        p.expect_ident()?;
                        p.expect(&Tok::Colon)?;
                        let (_, vkind) = p.parse_type()?;
                        for (aname, num_val) in &f_attrs {
                            if aname == "location"
                                && let Some(loc) = *num_val
                            {
                                fields.push((loc, vkind));
                            }
                        }
                        if matches!(p.peek(), Some(Tok::Comma)) {
                            p.next();
                        }
                    }
                    p.expect(&Tok::RBrace)?;
                    p.structs.insert(name, fields);
                }
                "alias" => {
                    p.expect_ident()?;
                    p.expect(&Tok::Eq)?;
                    p.parse_type()?;
                    p.expect(&Tok::Semi)?;
                }
                "const" => {
                    p.expect_ident()?;
                    if matches!(p.peek(), Some(Tok::Colon)) {
                        p.next();
                        p.parse_type()?;
                    }
                    p.expect(&Tok::Eq)?;
                    p.parse_expr()?;
                    p.expect(&Tok::Semi)?;
                }
                "override" => {
                    p.expect_ident()?;
                    if matches!(p.peek(), Some(Tok::Colon)) {
                        p.next();
                        p.parse_type()?;
                    }
                    if matches!(p.peek(), Some(Tok::Eq)) {
                        p.next();
                        p.parse_expr()?;
                    }
                    p.expect(&Tok::Semi)?;
                }
                "var" => {
                    if matches!(p.peek(), Some(Tok::LAngle)) {
                        p.skip_template()?;
                    }
                    p.expect_ident()?;
                    if matches!(p.peek(), Some(Tok::Colon)) {
                        p.next();
                        p.parse_type()?;
                    }
                    if matches!(p.peek(), Some(Tok::Eq)) {
                        p.next();
                        p.parse_expr()?;
                    }
                    p.expect(&Tok::Semi)?;
                }
                "fn" => {
                    let is_compute = attrs.iter().any(|(a, _)| a == "compute");
                    let is_vertex = attrs.iter().any(|(a, _)| a == "vertex");
                    let is_fragment = attrs.iter().any(|(a, _)| a == "fragment");
                    has_compute |= is_compute;
                    has_vertex |= is_vertex;
                    has_fragment |= is_fragment;
                    p.expect_ident()?;
                    p.expect(&Tok::LParen)?;
                    while !matches!(p.peek(), Some(Tok::RParen) | None) {
                        let pattrs = p.parse_attrs()?;
                        p.expect_ident()?;
                        p.expect(&Tok::Colon)?;
                        let (ty_name, vkind) = p.parse_type()?;
                        if is_vertex {
                            let mut matched_loc = false;
                            for (aname, num_val) in &pattrs {
                                if aname == "location"
                                    && let Some(loc) = *num_val
                                {
                                    vertex_locations.push((loc, vkind));
                                    matched_loc = true;
                                }
                            }
                            if !matched_loc && let Some(fields) = p.structs.get(&ty_name) {
                                vertex_locations.extend_from_slice(fields);
                            }
                        }
                        if matches!(p.peek(), Some(Tok::Comma)) {
                            p.next();
                        } else {
                            break;
                        }
                    }
                    p.expect(&Tok::RParen)?;
                    if matches!(p.peek(), Some(Tok::Arrow)) {
                        p.next();
                        p.parse_attrs()?;
                        p.parse_type()?;
                    }
                    let prev_frag = p.in_fragment;
                    p.in_fragment = is_fragment;
                    p.parse_block()?;
                    p.in_fragment = prev_frag;
                }
                other => {
                    return Err(format!("unsupported top-level wgsl declaration '{other}'"));
                }
            }
        }

        if has_compute {
            return Ok(ParsedShader::Compute);
        }
        if has_vertex && has_fragment {
            if p.frag_texture_sample {
                if source.contains("texture_3d") {
                    let (depth_coord, mip_level) = parse_3d_sample_hint(source);
                    return Ok(ParsedShader::RenderProgram(
                        GpuRenderProgram::SampleTexture3d {
                            depth_coord,
                            mip_level,
                        },
                    ));
                }
                return Ok(ParsedShader::RenderProgram(GpuRenderProgram::TexturedQuad));
            }
            let loc0 = vertex_locations.iter().find(|(l, _)| *l == 0);
            let loc1 = vertex_locations.iter().find(|(l, _)| *l == 1);
            if let (Some((_, kind0)), Some(_)) = (loc0, loc1) {
                return Ok(ParsedShader::RenderProgram(if *kind0 == VecKind::Vec3 {
                    GpuRenderProgram::VertexColoredTriangles3d
                } else {
                    GpuRenderProgram::VertexColoredTriangles
                }));
            }
            return Ok(ParsedShader::RenderWgsl);
        }
        Err("wgsl module defines neither @compute nor @vertex+@fragment entry points".to_string())
    }

    fn parse_3d_sample_hint(source: &str) -> (f32, f32) {
        let mut depth = 0.5f32;
        let mut mip = 0.0f32;
        if let Some(pos) = source.find("textureSampleLevel")
            && let Some(open) = source[pos..].find('(')
        {
            let rest = &source[pos + open + 1..];
            let mut paren = 0usize;
            let mut args = Vec::new();
            let mut start = 0usize;
            for (i, ch) in rest.char_indices() {
                match ch {
                    '(' => paren += 1,
                    ')' if paren == 0 => {
                        args.push(rest[start..i].trim());
                        break;
                    }
                    ')' => paren -= 1,
                    ',' if paren == 0 => {
                        args.push(rest[start..i].trim());
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            if let Some(coord) = args.get(2)
                && let Some(last) = coord.rsplit(',').next()
                && let Ok(z) = last
                    .trim()
                    .trim_end_matches(')')
                    .trim_end_matches('f')
                    .parse::<f32>()
            {
                depth = z;
            }
            if let Some(level) = args.get(3)
                && let Ok(m) = level.trim().trim_end_matches('f').parse::<f32>()
            {
                mip = m;
            }
        }
        (depth, mip)
    }
}

impl ScriptRuntime {
    fn ensure_same_device(
        &mut self,
        expected: &Rc<GpuDeviceState>,
        actual: &Rc<GpuDeviceState>,
        what: &str,
    ) -> Result<(), ScriptError> {
        if Rc::ptr_eq(expected, actual) {
            return Ok(());
        }
        let msg = format!("{what} belongs to another GPUDevice");
        expected.record_error(ErrorFilter::Validation, msg.clone());
        Err(self.throw_value(dom_exception("OperationError", &msg)))
    }

    fn new_webgpu_object(&self, prototype: &ObjectHandle, class: WebGpuObject) -> ObjectHandle {
        let handle = new_object(JsObject::with_prototype(
            Some(prototype.clone()),
            ObjectClass::WebGpu(Rc::new(class)),
        ));
        self.tag_object_realm(&handle);
        handle
    }

    fn webgpu_adapter_info_value(&self, info: &GpuAdapterInfo) -> Value {
        let obj = new_object(JsObject::with_prototype(
            Some(self.intrinsics.webgpu.adapter_info.clone()),
            ObjectClass::Ordinary,
        ));
        let arch = match info.backend {
            crate::host::gpu::GpuBackendKind::D3d11Hardware => "d3d11-hw",
            crate::host::gpu::GpuBackendKind::D3d11Warp => "d3d11-warp",
            crate::host::gpu::GpuBackendKind::Software => "software",
        };
        {
            let mut o = obj.borrow_mut();
            o.insert(
                "vendor".to_string(),
                Value::String(info.vendor.clone().into()),
            );
            o.insert("architecture".to_string(), Value::String(arch.into()));
            o.insert(
                "device".to_string(),
                Value::String(info.name.clone().into()),
            );
            o.insert(
                "description".to_string(),
                Value::String(info.name.clone().into()),
            );
        }
        Value::Object(obj)
    }

    fn webgpu_limits_value(&self, limits: &GpuLimits) -> Value {
        plain_object([
            (
                "maxTextureDimension1D".to_string(),
                Value::Number(f64::from(limits.max_texture_dimension_2d)),
            ),
            (
                "maxTextureDimension2D".to_string(),
                Value::Number(f64::from(limits.max_texture_dimension_2d)),
            ),
            ("maxTextureDimension3D".to_string(), Value::Number(256.0)),
            ("maxTextureArrayLayers".to_string(), Value::Number(256.0)),
            (
                "maxBindGroups".to_string(),
                Value::Number(f64::from(limits.max_bind_groups)),
            ),
            (
                "maxBindingsPerBindGroup".to_string(),
                Value::Number(f64::from(limits.max_bindings_per_bind_group)),
            ),
            (
                "maxBufferSize".to_string(),
                Value::Number(limits.max_buffer_size.min(MAX_JS_GPU_BUFFER_BYTES) as f64),
            ),
            (
                "maxStorageBufferBindingSize".to_string(),
                Value::Number(limits.max_storage_buffer_binding_size as f64),
            ),
            (
                "maxUniformBufferBindingSize".to_string(),
                Value::Number(limits.max_uniform_buffer_binding_size as f64),
            ),
            (
                "maxComputeWorkgroupSizeX".to_string(),
                Value::Number(f64::from(limits.max_compute_workgroup_size_x)),
            ),
            (
                "maxComputeWorkgroupSizeY".to_string(),
                Value::Number(f64::from(limits.max_compute_workgroup_size_y)),
            ),
            (
                "maxComputeWorkgroupSizeZ".to_string(),
                Value::Number(f64::from(limits.max_compute_workgroup_size_z)),
            ),
            (
                "maxComputeInvocationsPerWorkgroup".to_string(),
                Value::Number(f64::from(limits.max_compute_invocations_per_workgroup)),
            ),
            (
                "maxComputeWorkgroupsPerDimension".to_string(),
                Value::Number(f64::from(limits.max_compute_workgroups_per_dimension)),
            ),
            (
                "maxColorAttachments".to_string(),
                Value::Number(f64::from(limits.max_color_attachments)),
            ),
            (
                "minUniformBufferOffsetAlignment".to_string(),
                Value::Number(256.0),
            ),
            (
                "minStorageBufferOffsetAlignment".to_string(),
                Value::Number(256.0),
            ),
        ])
    }

    fn webgpu_features_value(&mut self) -> Value {
        let mut set = super::collections::Collection::new(false);
        let ts = Value::String("timestamp-query".into());
        set.set(ts.clone(), ts);
        let obj = new_object(JsObject::with_prototype(
            Some(self.intrinsics.set_prototype.clone()),
            ObjectClass::Set(Rc::new(RefCell::new(set))),
        ));
        Value::Object(obj)
    }

    fn opt_label(&mut self, desc: &Value) -> Result<String, ScriptError> {
        if is_primitive(desc) {
            return Ok(String::new());
        }
        match self.get_property(desc, "label")? {
            Value::Undefined => Ok(String::new()),
            v => self.coerce_string(v),
        }
    }

    fn extract_buffer_source_bytes(
        &mut self,
        source: &Value,
        data_offset: Option<u64>,
        size: Option<u64>,
    ) -> Result<Vec<u8>, ScriptError> {
        match source {
            Value::Bytes(bytes) => {
                let b = bytes.borrow();
                if b.detached {
                    return Err(self.type_error("ArrayBuffer is detached"));
                }
                let start = data_offset.unwrap_or(0) as usize;
                if start > b.bytes.len() {
                    return Err(self.range_error("dataOffset exceeds ArrayBuffer byteLength"));
                }
                let count = match size {
                    Some(sz) => sz as usize,
                    None => b.bytes.len() - start,
                };
                if start
                    .checked_add(count)
                    .is_none_or(|end| end > b.bytes.len())
                {
                    return Err(self.range_error("data range exceeds ArrayBuffer byteLength"));
                }
                Ok(b.bytes[start..start + count].to_vec())
            }
            Value::TypedArray(ta) => {
                let borrowed = ta.borrow();
                let buf = borrowed.buffer.borrow();
                if buf.detached {
                    return Err(self.type_error("TypedArray buffer is detached"));
                }
                let elem_size = borrowed.kind.size();
                let elem_count = super::typed::element_count(&borrowed);
                let elem_off = data_offset.unwrap_or(0) as usize;
                if elem_off > elem_count {
                    return Err(self.range_error("dataOffset exceeds TypedArray length"));
                }
                let count = match size {
                    Some(sz) => sz as usize,
                    None => elem_count - elem_off,
                };
                if elem_off
                    .checked_add(count)
                    .is_none_or(|end| end > elem_count)
                {
                    return Err(self.range_error("data range exceeds TypedArray length"));
                }
                let byte_start = borrowed.start + elem_off * elem_size;
                let byte_end = byte_start + count * elem_size;
                match buf.slice(byte_start..byte_end) {
                    Some(bytes) => Ok(bytes.into_owned()),
                    None => Err(self.range_error("TypedArray view exceeds buffer bounds")),
                }
            }
            Value::Object(obj) => {
                let view_info = match &obj.borrow().class {
                    ObjectClass::DataView(view) => {
                        let b = view.buffer.borrow();
                        if b.detached {
                            return Err(self.type_error("DataView buffer is detached"));
                        }
                        let end = if view.tracking {
                            b.bytes.len()
                        } else {
                            view.end
                        };
                        let len = end.saturating_sub(view.start);
                        Some((view.buffer.clone(), view.start, len))
                    }
                    _ => None,
                };
                let Some((bytes, base, view_len)) = view_info else {
                    return Err(self.type_error("Expected an ArrayBuffer or ArrayBufferView"));
                };
                let b = bytes.borrow();
                let start = data_offset.unwrap_or(0) as usize;
                if start > view_len {
                    return Err(self.range_error("dataOffset exceeds DataView byteLength"));
                }
                let count = match size {
                    Some(sz) => sz as usize,
                    None => view_len - start,
                };
                if start.checked_add(count).is_none_or(|end| end > view_len) {
                    return Err(self.range_error("data range exceeds DataView byteLength"));
                }
                Ok(b.bytes[base + start..base + start + count].to_vec())
            }
            _ => Err(self.type_error("Expected an ArrayBuffer or ArrayBufferView")),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn call_webgpu(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        match member {
            M::GpuRequestAdapter
            | M::GpuGetPreferredCanvasFormat
            | M::AdapterInfo
            | M::AdapterFeatures
            | M::AdapterLimits
            | M::AdapterIsFallback
            | M::AdapterRequestDevice => self.call_webgpu_adapter(member, this, &arguments),
            M::DeviceFeatures
            | M::DeviceLimits
            | M::DeviceQueue
            | M::DeviceLost
            | M::DeviceAdapterInfo
            | M::DeviceLabelGet
            | M::DeviceLabelSet
            | M::DeviceDestroy
            | M::DeviceCreateBuffer
            | M::DeviceCreateTexture
            | M::DeviceCreateSampler
            | M::DeviceCreateShaderModule
            | M::DeviceCreateBindGroupLayout
            | M::DeviceCreatePipelineLayout
            | M::DeviceCreateBindGroup
            | M::DeviceCreateComputePipeline
            | M::DeviceCreateComputePipelineAsync
            | M::DeviceCreateRenderPipeline
            | M::DeviceCreateRenderPipelineAsync
            | M::DeviceCreateCommandEncoder
            | M::DeviceCreateQuerySet
            | M::DevicePushErrorScope
            | M::DevicePopErrorScope => self.call_webgpu_device(member, this, &arguments),
            M::QueueSubmit
            | M::QueueOnSubmittedWorkDone
            | M::QueueWriteBuffer
            | M::QueueWriteTexture => self.call_webgpu_queue(member, this, &arguments),
            M::BufferSize
            | M::BufferUsage
            | M::BufferMapState
            | M::BufferMapAsync
            | M::BufferGetMappedRange
            | M::BufferUnmap
            | M::BufferDestroy
            | M::CompleteMapAsync(_) => self.call_webgpu_buffer(member, this, &arguments),
            M::TextureWidth
            | M::TextureHeight
            | M::TextureDepthOrArrayLayers
            | M::TextureMipLevelCount
            | M::TextureSampleCount
            | M::TextureDimension
            | M::TextureFormat
            | M::TextureUsage
            | M::TextureCreateView
            | M::TextureDestroy
            | M::ShaderGetCompilationInfo
            | M::PipelineGetBindGroupLayout
            | M::QuerySetType
            | M::QuerySetCount
            | M::QuerySetDestroy
            | M::LabelGet
            | M::LabelSet => self.call_webgpu_misc(member, this, &arguments),
            M::EncoderBeginComputePass
            | M::EncoderBeginRenderPass
            | M::EncoderCopyBufferToBuffer
            | M::EncoderCopyBufferToTexture
            | M::EncoderCopyTextureToBuffer
            | M::EncoderCopyTextureToTexture
            | M::EncoderWriteTimestamp
            | M::EncoderResolveQuerySet
            | M::EncoderFinish => self.call_webgpu_encoder(member, this, &arguments),
            M::ComputePassSetPipeline
            | M::ComputePassSetBindGroup
            | M::ComputePassDispatchWorkgroups
            | M::ComputePassDispatchWorkgroupsIndirect
            | M::ComputePassEnd => self.call_webgpu_compute_pass(member, this, &arguments),
            M::RenderPassSetPipeline
            | M::RenderPassSetBindGroup
            | M::RenderPassSetVertexBuffer
            | M::RenderPassSetIndexBuffer
            | M::RenderPassSetViewport
            | M::RenderPassSetScissorRect
            | M::RenderPassSetStencilReference
            | M::RenderPassBeginOcclusionQuery
            | M::RenderPassEndOcclusionQuery
            | M::RenderPassDraw
            | M::RenderPassDrawIndexed
            | M::RenderPassDrawIndirect
            | M::RenderPassDrawIndexedIndirect
            | M::RenderPassEnd => self.call_webgpu_render_pass(member, this, &arguments),
            M::CanvasContextCanvas
            | M::CanvasContextConfigure
            | M::CanvasContextUnconfigure
            | M::CanvasContextGetConfiguration
            | M::CanvasContextGetCurrentTexture => {
                self.call_webgpu_canvas_context(member, this, &arguments)
            }
        }
    }

    pub(super) fn webgpu_get_context(
        &mut self,
        canvas: Value,
        node: NodeId,
    ) -> Result<Value, ScriptError> {
        if let Some(obj) = self
            .webgpu_contexts
            .get(&node)
            .and_then(|(obj, _)| obj.upgrade())
        {
            return Ok(Value::Object(obj));
        }
        if self.canvas_contexts.contains_key(&node)
            || self.has_webgl_context(node)
            || self.bitmap_renderers.contains_key(&node)
        {
            return Ok(Value::Null);
        }
        let state = Rc::new(GpuCanvasContextState {
            canvas,
            node,
            inner: RefCell::new(GpuCanvasContextInner {
                config: None,
                current_texture: None,
                snapshot: None,
                snapshot_gen: 0,
            }),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.canvas_context,
            WebGpuObject::CanvasContext(state.clone()),
        );
        self.webgpu_contexts.insert(node, (obj.downgrade(), state));
        Ok(Value::Object(obj))
    }

    pub(super) fn has_webgpu_context(&self, node: NodeId) -> bool {
        self.webgpu_contexts.contains_key(&node)
    }

    pub(super) fn resize_webgpu(&mut self, node: NodeId) {
        let Some((_, ctx)) = self.webgpu_contexts.get(&node) else {
            return;
        };
        let mut inner = ctx.inner.borrow_mut();
        if let Some((_, tex)) = inner.current_texture.take()
            && !tex.destroyed.replace(true)
        {
            tex.device.device.destroy_texture(tex.handle);
        }
        inner.snapshot = None;
    }

    pub(super) fn webgpu_layers(&self) -> Vec<crate::layout::ImageLayer> {
        let document = self.document.borrow();
        self.webgpu_contexts
            .iter()
            .filter(|(node, _)| document.is_connected(**node))
            .filter_map(|(node, (_, ctx))| {
                let image = ctx.present_image()?;
                Some(crate::layout::ImageLayer {
                    node: *node,
                    image,
                    background: None,
                    captions: None,
                })
            })
            .collect()
    }

    pub(super) fn present_webgpu(
        &self,
        node: NodeId,
    ) -> Option<std::sync::Arc<crate::image::Image>> {
        self.webgpu_contexts.get(&node)?.1.present_image()
    }

    pub(super) fn webgpu_image(&self, node: NodeId) -> Option<crate::image::Image> {
        self.present_webgpu(node).map(|image| (*image).clone())
    }

    pub(super) fn forget_webgpu(&mut self, gone: &dyn Fn(NodeId) -> bool) {
        self.webgpu_contexts.retain(|node, _| !gone(*node));
    }

    // a context whose object was collected lets its canvas go
    pub(super) fn drop_collected_webgpu(&mut self) {
        self.webgpu_contexts
            .retain(|_, (object, _)| object.upgrade().is_some());
    }

    // a context lives as long as its object, which script reaches through the canvas while
    // the canvas is in the document or held by more than its handle and the context
    // an OffscreenCanvas's context stays, as nothing tells when script lets go of the canvas
    pub(super) fn trace_webgpu_contexts(
        &self,
        tracer: &mut super::heap::Tracer,
        trees: &mut HashMap<NodeId, bool>,
    ) {
        for (node, (object, _)) in &self.webgpu_contexts {
            if let Some(object) = object.upgrade()
                && (!self.webgpu_holds_element(*node) || self.canvas_held(*node, trees))
            {
                tracer.mark_object(object);
            }
        }
    }

    pub(super) fn webgpu_holds_element(&self, node: NodeId) -> bool {
        self.webgpu_contexts
            .get(&node)
            .is_some_and(|(_, state)| matches!(state.canvas, Value::Element(_)))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_canvas_context(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::CanvasContext(ctx)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            M::CanvasContextCanvas => Ok(ctx.canvas.clone()),
            M::CanvasContextConfigure => {
                let desc = arguments.first().cloned().unwrap_or(Value::Undefined);
                if is_primitive(&desc) {
                    return Err(self.type_error("GPUCanvasContext.configure requires an object"));
                }
                let dev_val = self.get_property(&desc, "device")?;
                let (device, device_obj) = match (&dev_val, webgpu_obj(&dev_val)) {
                    (Value::Object(obj), Some(WebGpuObject::Device(dev))) => (dev, obj.clone()),
                    _ => {
                        return Err(
                            self.type_error("GPUCanvasConfiguration.device must be a GPUDevice")
                        );
                    }
                };
                let fmt_val = self.get_property(&desc, "format")?;
                let fmt_str = self.coerce_string(fmt_val)?;
                let (format, format_name) = match fmt_str.as_str() {
                    "rgba8unorm" => (GpuTextureFormat::Rgba8Unorm, "rgba8unorm"),
                    "bgra8unorm" => (GpuTextureFormat::Bgra8Unorm, "bgra8unorm"),
                    "rgba16float" => (GpuTextureFormat::Rgba16Float, "rgba16float"),
                    "rgb10a2unorm" => (GpuTextureFormat::Rgb10a2Unorm, "rgb10a2unorm"),
                    other => {
                        return Err(self.type_error(format!(
                            "Unsupported GPUCanvasConfiguration format '{other}'"
                        )));
                    }
                };
                let js_usage = match self.get_property(&desc, "usage")? {
                    Value::Undefined => GpuTextureUsage::RENDER_ATTACHMENT.bits(),
                    v => self.coerce_uint32(v)?,
                };
                if js_usage == 0 {
                    return Err(self.type_error("GPUCanvasConfiguration.usage must be non-zero"));
                }
                let alpha_mode = match self.get_property(&desc, "alphaMode")? {
                    Value::Undefined => "opaque",
                    v => {
                        let s = self.coerce_string(v)?;
                        match s.as_str() {
                            "opaque" => "opaque",
                            "premultiplied" => "premultiplied",
                            other => {
                                return Err(self
                                    .type_error(format!("Invalid GPUCanvasAlphaMode '{other}'")));
                            }
                        }
                    }
                };
                let color_space = match self.get_property(&desc, "colorSpace")? {
                    Value::Undefined => "srgb".to_string(),
                    v => {
                        let s = self.coerce_string(v)?;
                        if !matches!(s.as_str(), "srgb" | "display-p3") {
                            return Err(
                                self.type_error(format!("Invalid PredefinedColorSpace '{s}'"))
                            );
                        }
                        s
                    }
                };
                let view_formats = match self.get_property(&desc, "viewFormats")? {
                    Value::Undefined => Vec::new(),
                    v => {
                        let items = self.iterate_to_vec(v)?;
                        let mut out = Vec::with_capacity(items.len());
                        for item in items {
                            let s = self.coerce_string(item)?;
                            let Some((_, name)) = parse_texture_format(&s) else {
                                return Err(
                                    self.type_error(format!("Unsupported viewFormat '{s}'"))
                                );
                            };
                            out.push(name);
                        }
                        out
                    }
                };
                let mut inner = ctx.inner.borrow_mut();
                if let Some((_, old)) = inner.current_texture.take()
                    && !old.destroyed.replace(true)
                {
                    old.device.device.destroy_texture(old.handle);
                }
                inner.snapshot = None;
                inner.config = Some(GpuCanvasConfig {
                    device,
                    device_obj,
                    format,
                    format_name,
                    js_usage,
                    alpha_mode,
                    color_space,
                    view_formats,
                });
                Ok(Value::Undefined)
            }
            M::CanvasContextUnconfigure => {
                let mut inner = ctx.inner.borrow_mut();
                if let Some((_, old)) = inner.current_texture.take()
                    && !old.destroyed.replace(true)
                {
                    old.device.device.destroy_texture(old.handle);
                }
                inner.config = None;
                inner.snapshot = None;
                Ok(Value::Undefined)
            }
            M::CanvasContextGetConfiguration => {
                let inner = ctx.inner.borrow();
                let Some(cfg) = &inner.config else {
                    return Ok(Value::Null);
                };
                let vf: Vec<Value> = cfg
                    .view_formats
                    .iter()
                    .map(|&s| Value::String(s.into()))
                    .collect();
                Ok(plain_object([
                    ("device".to_string(), Value::Object(cfg.device_obj.clone())),
                    ("format".to_string(), Value::String(cfg.format_name.into())),
                    ("usage".to_string(), Value::Number(f64::from(cfg.js_usage))),
                    (
                        "alphaMode".to_string(),
                        Value::String(cfg.alpha_mode.into()),
                    ),
                    (
                        "colorSpace".to_string(),
                        Value::String(cfg.color_space.clone().into()),
                    ),
                    ("viewFormats".to_string(), Self::new_array(vf)),
                ]))
            }
            M::CanvasContextGetCurrentTexture => {
                let (width, height) = super::canvas::canvas_size(&self.document.borrow(), ctx.node);
                let (device, format, format_name, js_usage) = {
                    let inner = ctx.inner.borrow();
                    let Some(cfg) = &inner.config else {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "GPUCanvasContext is not configured",
                        )));
                    };
                    if cfg.device.is_destroyed() {
                        return Err(self.throw_value(dom_exception(
                            "InvalidStateError",
                            "GPUCanvasContext device is destroyed",
                        )));
                    }
                    if width == 0 || height == 0 {
                        return Err(self.throw_value(dom_exception(
                            "OperationError",
                            "GPUCanvasContext canvas has zero width or height",
                        )));
                    }
                    if let Some((obj, tex)) = &inner.current_texture
                        && !tex.destroyed.get()
                        && tex.handle.width() == width
                        && tex.handle.height() == height
                        && tex.handle.format() == cfg.format
                        && Rc::ptr_eq(&tex.device, &cfg.device)
                    {
                        return Ok(Value::Object(obj.clone()));
                    }
                    (
                        cfg.device.clone(),
                        cfg.format,
                        cfg.format_name,
                        cfg.js_usage,
                    )
                };
                // add copy-src internally so canvas presentation can read back rendered pixels
                let host_usage =
                    GpuTextureUsage::from_bits(js_usage | GpuTextureUsage::COPY_SRC.bits());
                let host_desc = GpuTextureDescriptor {
                    label: Some("GPUCanvasContext".to_string()),
                    width,
                    height,
                    format,
                    usage: host_usage,
                    dimension: GpuTextureDimension::D2,
                    sample_count: 1,
                };
                let handle = match device.device.create_texture(&host_desc) {
                    Ok(h) => h,
                    Err(msg) => {
                        device.record_error(ErrorFilter::Validation, msg.clone());
                        return Err(self.throw_value(dom_exception("OperationError", &msg)));
                    }
                };
                let state = Rc::new(GpuTextureState {
                    device: device.clone(),
                    handle,
                    js_usage,
                    format_name,
                    label: RefCell::new(String::new()),
                    destroyed: Cell::new(false),
                });
                device
                    .inner
                    .borrow_mut()
                    .textures
                    .push(Rc::downgrade(&state));
                let obj = self.new_webgpu_object(
                    &self.intrinsics.webgpu.texture,
                    WebGpuObject::Texture(state.clone()),
                );
                let mut inner = ctx.inner.borrow_mut();
                if let Some((_, old)) = inner.current_texture.replace((obj.clone(), state))
                    && !old.destroyed.replace(true)
                {
                    old.device.device.destroy_texture(old.handle);
                }
                inner.snapshot = None;
                Ok(Value::Object(obj))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_adapter(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        match member {
            M::GpuGetPreferredCanvasFormat => Ok(Value::String("bgra8unorm".into())),
            M::GpuRequestAdapter => {
                let mut opts = GpuAdapterOptions::default();
                if let Some(arg) = arguments.first()
                    && !is_primitive(arg)
                {
                    if let Value::String(pref) = self.get_property(arg, "powerPreference")? {
                        opts.power_preference = match pref.as_str() {
                            "low-power" => GpuPowerPreference::LowPower,
                            "high-performance" => GpuPowerPreference::HighPerformance,
                            "software" => GpuPowerPreference::Software,
                            _ => GpuPowerPreference::Default,
                        };
                    }
                    let fallback = self.get_property(arg, "forceFallbackAdapter")?;
                    if !matches!(fallback, Value::Undefined) {
                        opts.force_fallback_adapter = fallback.truthy();
                    }
                }
                match HostGpu::request_adapter(&opts) {
                    Ok(adapter) => {
                        let obj = self.new_webgpu_object(
                            &self.intrinsics.webgpu.adapter,
                            WebGpuObject::Adapter(Rc::new(GpuAdapterState { adapter })),
                        );
                        Ok(Value::Promise(self.fulfilled_promise(Value::Object(obj))))
                    }
                    Err(_) => Ok(Value::Promise(self.fulfilled_promise(Value::Null))),
                }
            }
            M::AdapterInfo => {
                let Some(WebGpuObject::Adapter(state)) = webgpu_obj(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                Ok(self.webgpu_adapter_info_value(state.adapter.info()))
            }
            M::AdapterFeatures => {
                let Some(WebGpuObject::Adapter(_)) = webgpu_obj(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                Ok(self.webgpu_features_value())
            }
            M::AdapterLimits => {
                let Some(WebGpuObject::Adapter(state)) = webgpu_obj(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                Ok(self.webgpu_limits_value(state.adapter.limits()))
            }
            M::AdapterIsFallback => {
                let Some(WebGpuObject::Adapter(state)) = webgpu_obj(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                Ok(Value::Bool(state.adapter.info().is_fallback_adapter))
            }
            M::AdapterRequestDevice => {
                let Some(WebGpuObject::Adapter(state)) = webgpu_obj(&this) else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let label = arguments
                    .first()
                    .map(|arg| self.opt_label(arg))
                    .transpose()?
                    .unwrap_or_default();
                let (device, queue) = match state.adapter.request_device() {
                    Ok(pair) => pair,
                    Err(msg) => {
                        return Ok(Value::Promise(
                            self.rejected_promise_value(dom_exception("OperationError", &msg)),
                        ));
                    }
                };
                let info = device.adapter_info();
                let limits = device.limits();
                let lost_promise = Self::pending_promise();
                let placeholder_queue = self.new_webgpu_object(
                    &self.intrinsics.webgpu.queue,
                    WebGpuObject::Adapter(state.clone()),
                );
                let dev_state = Rc::new(GpuDeviceState {
                    device,
                    queue,
                    info,
                    limits,
                    queue_obj: placeholder_queue.clone(),
                    lost_promise,
                    submit_generation: Cell::new(0),
                    inner: RefCell::new(GpuDeviceInner {
                        label,
                        destroyed: false,
                        error_scopes: Vec::new(),
                        buffers: Vec::new(),
                        textures: Vec::new(),
                        query_sets: Vec::new(),
                        sampler_count: 0,
                        pipeline_count: 0,
                    }),
                });
                placeholder_queue.borrow_mut().class =
                    ObjectClass::WebGpu(Rc::new(WebGpuObject::Queue(Rc::new(GpuQueueState {
                        device: dev_state.clone(),
                        label: RefCell::new(String::new()),
                    }))));
                let dev_obj = self.new_webgpu_object(
                    &self.intrinsics.webgpu.device,
                    WebGpuObject::Device(dev_state),
                );
                Ok(Value::Promise(
                    self.fulfilled_promise(Value::Object(dev_obj)),
                ))
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_device(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::Device(dev)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            M::DeviceFeatures => Ok(self.webgpu_features_value()),
            M::DeviceLimits => Ok(self.webgpu_limits_value(&dev.limits)),
            M::DeviceQueue => Ok(Value::Object(dev.queue_obj.clone())),
            M::DeviceLost => Ok(Value::Promise(dev.lost_promise.clone())),
            M::DeviceAdapterInfo => Ok(self.webgpu_adapter_info_value(&dev.info)),
            M::DeviceLabelGet => Ok(Value::String(dev.inner.borrow().label.clone().into())),
            M::DeviceLabelSet => {
                let s = self.coerce_string(first)?;
                dev.inner.borrow_mut().label = s;
                Ok(Value::Undefined)
            }
            M::DeviceDestroy => {
                let (buffers, textures, query_sets, was_destroyed) = {
                    let mut inner = dev.inner.borrow_mut();
                    let was = inner.destroyed;
                    inner.destroyed = true;
                    (
                        std::mem::take(&mut inner.buffers),
                        std::mem::take(&mut inner.textures),
                        std::mem::take(&mut inner.query_sets),
                        was,
                    )
                };
                for weak in buffers {
                    if let Some(buf) = weak.upgrade() {
                        let pending = {
                            let mut b = buf.inner.borrow_mut();
                            GpuBufferState::detach_ranges(&mut b);
                            b.staging.clear();
                            b.map_state = BufferMapState::Unmapped;
                            b.destroyed = true;
                            b.pending_promise.take()
                        };
                        if let Some(p) = pending {
                            self.settle_promise(
                                &p,
                                PromiseOutcome::Rejected(dom_exception(
                                    "AbortError",
                                    "GPUDevice was destroyed",
                                )),
                            );
                        }
                        dev.device.destroy_buffer(buf.handle);
                    }
                }
                for weak in textures {
                    if let Some(tex) = weak.upgrade()
                        && !tex.destroyed.replace(true)
                    {
                        dev.device.destroy_texture(tex.handle);
                    }
                }
                for weak in query_sets {
                    if let Some(qs) = weak.upgrade()
                        && !qs.destroyed.replace(true)
                    {
                        dev.device.destroy_query_set(qs.handle);
                    }
                }
                if !was_destroyed {
                    let lost_info = plain_object([
                        ("reason".to_string(), Value::String("destroyed".into())),
                        (
                            "message".to_string(),
                            Value::String("GPUDevice was destroyed".into()),
                        ),
                    ]);
                    self.settle_promise(&dev.lost_promise, PromiseOutcome::Fulfilled(lost_info));
                }
                Ok(Value::Undefined)
            }
            M::DevicePushErrorScope => {
                let filter_str = self.coerce_string(first)?;
                let filter = match filter_str.as_str() {
                    "validation" => ErrorFilter::Validation,
                    "out-of-memory" => ErrorFilter::OutOfMemory,
                    "internal" => ErrorFilter::Internal,
                    other => {
                        return Err(self.type_error(format!("Invalid GPUErrorFilter '{other}'")));
                    }
                };
                dev.inner.borrow_mut().error_scopes.push(ErrorScope {
                    filter,
                    error: None,
                });
                Ok(Value::Undefined)
            }
            M::DevicePopErrorScope => {
                let scope = dev.inner.borrow_mut().error_scopes.pop();
                let Some(scope) = scope else {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "OperationError",
                        "Error scope stack is empty",
                    ))));
                };
                let value = match scope.error {
                    None => Value::Null,
                    Some((kind, message)) => {
                        let tag = match kind {
                            ErrorFilter::Validation => "GPUValidationError",
                            ErrorFilter::OutOfMemory => "GPUOutOfMemoryError",
                            ErrorFilter::Internal => "GPUInternalError",
                        };
                        plain_object([
                            ("message".to_string(), Value::String(message.into())),
                            ("name".to_string(), Value::String(tag.into())),
                        ])
                    }
                };
                Ok(Value::Promise(self.fulfilled_promise(value)))
            }
            M::DeviceCreateBuffer => self.gpu_create_buffer(dev, &first),
            M::DeviceCreateTexture => self.gpu_create_texture(dev, &first),
            M::DeviceCreateSampler => self.gpu_create_sampler(dev, &first),
            M::DeviceCreateShaderModule => self.gpu_create_shader_module(dev, &first),
            M::DeviceCreateBindGroupLayout => self.gpu_create_bind_group_layout(dev, &first),
            M::DeviceCreatePipelineLayout => self.gpu_create_pipeline_layout(dev, &first),
            M::DeviceCreateBindGroup => self.gpu_create_bind_group(dev, &first),
            M::DeviceCreateComputePipeline => self.gpu_create_compute_pipeline(dev, &first, false),
            M::DeviceCreateComputePipelineAsync => {
                self.gpu_create_compute_pipeline(dev, &first, true)
            }
            M::DeviceCreateRenderPipeline => self.gpu_create_render_pipeline(dev, &first, false),
            M::DeviceCreateRenderPipelineAsync => {
                self.gpu_create_render_pipeline(dev, &first, true)
            }
            M::DeviceCreateCommandEncoder => {
                let label = self.opt_label(&first)?;
                let enc = Rc::new(GpuCommandEncoderState {
                    device: dev,
                    inner: RefCell::new(GpuCommandEncoderInner {
                        label,
                        finished: false,
                        active_pass: false,
                        error: None,
                        commands: Vec::new(),
                        held_objects: Vec::new(),
                    }),
                });
                let obj = self.new_webgpu_object(
                    &self.intrinsics.webgpu.command_encoder,
                    WebGpuObject::CommandEncoder(enc),
                );
                Ok(Value::Object(obj))
            }
            M::DeviceCreateQuerySet => self.gpu_create_query_set(dev, &first),
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_query_set(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createQuerySet requires a descriptor object"));
        }
        if dev.is_destroyed() {
            return Err(self.throw_value(dom_exception("OperationError", "GPUDevice is destroyed")));
        }
        let label = self.opt_label(desc)?;
        let type_val = self.get_property(desc, "type")?;
        let type_str = self.coerce_string(type_val)?;
        let query_type = match type_str.as_str() {
            "occlusion" => GpuQueryType::Occlusion,
            "timestamp" => GpuQueryType::Timestamp,
            other => {
                return Err(self.type_error(format!("Invalid GPUQueryType '{other}'")));
            }
        };
        let count_val = self.get_property(desc, "count")?;
        let count = self.coerce_uint32(count_val)?;
        if count == 0 || count > MAX_QUERY_SET_COUNT {
            dev.record_error(
                ErrorFilter::Validation,
                format!("GPUQuerySet count {count} out of range"),
            );
            return Err(self.range_error("GPUQuerySet count out of range"));
        }
        {
            let mut inner = dev.inner.borrow_mut();
            inner.query_sets.retain(|w| w.strong_count() > 0);
            if inner.query_sets.len() >= MAX_LIVE_QUERY_SETS {
                dev.record_error(
                    ErrorFilter::OutOfMemory,
                    "live GPUQuerySet limit exceeded".to_string(),
                );
                return Err(self.range_error("live GPUQuerySet limit exceeded"));
            }
        }
        let host_desc = GpuQuerySetDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            query_type,
            count,
        };
        let handle = match dev.device.create_query_set(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        let state = Rc::new(GpuQuerySetState {
            device: dev.clone(),
            handle,
            label: RefCell::new(label),
            destroyed: Cell::new(false),
        });
        dev.inner
            .borrow_mut()
            .query_sets
            .push(Rc::downgrade(&state));
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.query_set,
            WebGpuObject::QuerySet(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_buffer(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createBuffer requires a descriptor object"));
        }
        if dev.is_destroyed() {
            return Err(self.throw_value(dom_exception("OperationError", "GPUDevice is destroyed")));
        }
        let label = self.opt_label(desc)?;
        let size_val = self.get_property(desc, "size")?;
        let size_f = self.coerce_number(size_val)?;
        if !size_f.is_finite() || size_f < 0.0 || size_f > MAX_JS_GPU_BUFFER_BYTES as f64 {
            dev.record_error(
                ErrorFilter::OutOfMemory,
                format!("buffer size {size_f} out of range"),
            );
            return Err(self.range_error("GPUBuffer size out of range"));
        }
        let size = size_f as u64;
        let usage_val = self.get_property(desc, "usage")?;
        let js_usage = self.coerce_uint32(usage_val)?;
        let mapped_at_creation = self.get_property(desc, "mappedAtCreation")?.truthy();
        if mapped_at_creation && !size.is_multiple_of(4) {
            return Err(self.range_error(
                "GPUBuffer size must be a multiple of 4 when mappedAtCreation is true",
            ));
        }
        if (js_usage & GpuBufferUsage::MAP_READ.bits()) != 0
            && (js_usage & !(GpuBufferUsage::MAP_READ.bits() | GpuBufferUsage::COPY_DST.bits()))
                != 0
        {
            dev.record_error(
                ErrorFilter::Validation,
                "MAP_READ buffer usage may only be combined with COPY_DST".to_string(),
            );
            return Err(self.type_error("Invalid GPUBufferUsage combination with MAP_READ"));
        }
        if (js_usage & GpuBufferUsage::MAP_WRITE.bits()) != 0
            && (js_usage & !(GpuBufferUsage::MAP_WRITE.bits() | GpuBufferUsage::COPY_SRC.bits()))
                != 0
        {
            dev.record_error(
                ErrorFilter::Validation,
                "MAP_WRITE buffer usage may only be combined with COPY_SRC".to_string(),
            );
            return Err(self.type_error("Invalid GPUBufferUsage combination with MAP_WRITE"));
        }
        {
            let mut inner = dev.inner.borrow_mut();
            inner.buffers.retain(|w| w.strong_count() > 0);
            if inner.buffers.len() >= MAX_LIVE_BUFFERS {
                dev.record_error(
                    ErrorFilter::OutOfMemory,
                    "live GPUBuffer limit exceeded".to_string(),
                );
                return Err(self.range_error("live GPUBuffer limit exceeded"));
            }
        }
        // host write_buffer and resolve_query_set require copy-dst on the underlying buffer
        let needs_copy_dst = mapped_at_creation
            || (js_usage & GpuBufferUsage::MAP_WRITE.bits()) != 0
            || (js_usage & BUFFER_USAGE_QUERY_RESOLVE) != 0;
        let host_bits = if needs_copy_dst {
            js_usage | GpuBufferUsage::COPY_DST.bits()
        } else {
            js_usage
        };
        let host_desc = GpuBufferDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            size,
            usage: GpuBufferUsage::from_bits(host_bits),
            mapped_at_creation,
        };
        let handle = match dev.device.create_buffer(&host_desc) {
            Ok(handle) => handle,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        let staging = if mapped_at_creation {
            vec![0u8; size as usize]
        } else {
            Vec::new()
        };
        let state = Rc::new(GpuBufferState {
            device: dev.clone(),
            handle,
            js_usage,
            inner: RefCell::new(GpuBufferInner {
                label,
                destroyed: false,
                map_state: if mapped_at_creation {
                    BufferMapState::Mapped
                } else {
                    BufferMapState::Unmapped
                },
                map_mode: if mapped_at_creation {
                    MAP_MODE_WRITE
                } else {
                    0
                },
                mapped_at_creation,
                map_offset: 0,
                map_size: if mapped_at_creation { size } else { 0 },
                map_generation: 0,
                staging,
                mapped_ranges: Vec::new(),
                pending_promise: None,
            }),
        });
        dev.inner.borrow_mut().buffers.push(Rc::downgrade(&state));
        let obj =
            self.new_webgpu_object(&self.intrinsics.webgpu.buffer, WebGpuObject::Buffer(state));
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_texture(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createTexture requires a descriptor object"));
        }
        if dev.is_destroyed() {
            return Err(self.throw_value(dom_exception("OperationError", "GPUDevice is destroyed")));
        }
        let label = self.opt_label(desc)?;
        let size_val = self.get_property(desc, "size")?;
        let extent = self.parse_extent_3d(&size_val)?;
        let fmt_val = self.get_property(desc, "format")?;
        let fmt_str = self.coerce_string(fmt_val)?;
        let Some((format, format_name)) = parse_texture_format(&fmt_str) else {
            dev.record_error(
                ErrorFilter::Validation,
                format!("unsupported texture format '{fmt_str}'"),
            );
            return Err(self.type_error(format!("Unsupported GPUTextureFormat '{fmt_str}'")));
        };
        let usage_val = self.get_property(desc, "usage")?;
        let js_usage = self.coerce_uint32(usage_val)?;
        let sample_count = match self.get_property(desc, "sampleCount")? {
            Value::Undefined => 1,
            v => self.coerce_uint32(v)?,
        };
        let mip_level_count = match self.get_property(desc, "mipLevelCount")? {
            Value::Undefined => 1,
            v => self.coerce_uint32(v)?,
        };
        let view_dimension = match self.get_property(desc, "dimension")? {
            Value::Undefined => {
                if extent.depth_or_array_layers > 1 {
                    GpuTextureViewDimension::D2Array
                } else {
                    GpuTextureViewDimension::D2
                }
            }
            v => {
                let s = self.coerce_string(v)?;
                match s.as_str() {
                    "2d" => {
                        if extent.depth_or_array_layers > 1 {
                            GpuTextureViewDimension::D2Array
                        } else {
                            GpuTextureViewDimension::D2
                        }
                    }
                    "3d" => GpuTextureViewDimension::D3,
                    other => {
                        return Err(
                            self.type_error(format!("Unsupported GPUTextureDimension '{other}'"))
                        );
                    }
                }
            }
        };
        {
            let mut inner = dev.inner.borrow_mut();
            inner.textures.retain(|w| w.strong_count() > 0);
            if inner.textures.len() >= MAX_LIVE_TEXTURES {
                dev.record_error(
                    ErrorFilter::OutOfMemory,
                    "live GPUTexture limit exceeded".to_string(),
                );
                return Err(self.range_error("live GPUTexture limit exceeded"));
            }
        }
        let host_desc = GpuTextureExDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: extent.depth_or_array_layers,
            mip_level_count,
            format,
            usage: GpuTextureUsage::from_bits(js_usage),
            view_dimension,
            sample_count,
        };
        let handle = match dev.device.create_texture_ex(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        let state = Rc::new(GpuTextureState {
            device: dev.clone(),
            handle,
            js_usage,
            format_name,
            label: RefCell::new(label),
            destroyed: Cell::new(false),
        });
        dev.inner.borrow_mut().textures.push(Rc::downgrade(&state));
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.texture,
            WebGpuObject::Texture(state),
        );
        Ok(Value::Object(obj))
    }

    fn parse_extent_3d(&mut self, value: &Value) -> Result<GpuExtent3d, ScriptError> {
        if is_primitive(value) {
            return Err(self.type_error("Expected a GPUExtent3D"));
        }
        if matches!(value, Value::Array(_)) {
            let w_val = self.get_index(value, Value::Number(0.0))?;
            let w = self.coerce_uint32(w_val)?;
            let h = match self.get_index(value, Value::Number(1.0))? {
                Value::Undefined => 1,
                v => self.coerce_uint32(v)?,
            };
            let d = match self.get_index(value, Value::Number(2.0))? {
                Value::Undefined => 1,
                v => self.coerce_uint32(v)?,
            };
            return Ok(GpuExtent3d {
                width: w,
                height: h,
                depth_or_array_layers: d,
            });
        }
        let w_val = self.get_property(value, "width")?;
        let w = self.coerce_uint32(w_val)?;
        let h = match self.get_property(value, "height")? {
            Value::Undefined => 1,
            v => self.coerce_uint32(v)?,
        };
        let d = match self.get_property(value, "depthOrArrayLayers")? {
            Value::Undefined => 1,
            v => self.coerce_uint32(v)?,
        };
        Ok(GpuExtent3d {
            width: w,
            height: h,
            depth_or_array_layers: d,
        })
    }

    fn parse_origin_3d(&mut self, value: &Value) -> Result<[u32; 3], ScriptError> {
        if matches!(value, Value::Undefined | Value::Null) {
            return Ok([0, 0, 0]);
        }
        if is_primitive(value) {
            return Err(self.type_error("Expected a GPUOrigin3D"));
        }
        if matches!(value, Value::Array(_)) {
            let x = match self.get_index(value, Value::Number(0.0))? {
                Value::Undefined => 0,
                v => self.coerce_uint32(v)?,
            };
            let y = match self.get_index(value, Value::Number(1.0))? {
                Value::Undefined => 0,
                v => self.coerce_uint32(v)?,
            };
            let z = match self.get_index(value, Value::Number(2.0))? {
                Value::Undefined => 0,
                v => self.coerce_uint32(v)?,
            };
            return Ok([x, y, z]);
        }
        let x = match self.get_property(value, "x")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let y = match self.get_property(value, "y")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let z = match self.get_property(value, "z")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        Ok([x, y, z])
    }

    fn parse_stencil_face(&mut self, value: &Value) -> Result<GpuStencilFaceState, ScriptError> {
        let mut face = GpuStencilFaceState::default();
        if is_primitive(value) {
            return Ok(face);
        }
        if let v @ Value::String(_) = self.get_property(value, "compare")? {
            let s = self.coerce_string(v)?;
            face.compare = parse_compare_function(&s)
                .ok_or_else(|| self.type_error(format!("Invalid stencil compare '{s}'")))?;
        }
        if let v @ Value::String(_) = self.get_property(value, "failOp")? {
            let s = self.coerce_string(v)?;
            face.fail_op = parse_stencil_operation(&s)
                .ok_or_else(|| self.type_error(format!("Invalid stencil failOp '{s}'")))?;
        }
        if let v @ Value::String(_) = self.get_property(value, "depthFailOp")? {
            let s = self.coerce_string(v)?;
            face.depth_fail_op = parse_stencil_operation(&s)
                .ok_or_else(|| self.type_error(format!("Invalid stencil depthFailOp '{s}'")))?;
        }
        if let v @ Value::String(_) = self.get_property(value, "passOp")? {
            let s = self.coerce_string(v)?;
            face.pass_op = parse_stencil_operation(&s)
                .ok_or_else(|| self.type_error(format!("Invalid stencil passOp '{s}'")))?;
        }
        Ok(face)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_sampler(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if dev.is_destroyed() {
            return Err(self.throw_value(dom_exception("OperationError", "GPUDevice is destroyed")));
        }
        let label = self.opt_label(desc)?;
        let mut host_desc = GpuSamplerDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            ..GpuSamplerDescriptor::default()
        };
        if !is_primitive(desc) {
            if let Value::String(s) = self.get_property(desc, "magFilter")? {
                host_desc.mag_filter = parse_filter_mode(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid magFilter '{s}'")))?;
            }
            if let Value::String(s) = self.get_property(desc, "minFilter")? {
                host_desc.min_filter = parse_filter_mode(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid minFilter '{s}'")))?;
            }
            if let Value::String(s) = self.get_property(desc, "addressModeU")? {
                host_desc.address_mode_u = parse_address_mode(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid addressModeU '{s}'")))?;
            }
            if let Value::String(s) = self.get_property(desc, "addressModeV")? {
                host_desc.address_mode_v = parse_address_mode(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid addressModeV '{s}'")))?;
            }
            if let Value::String(s) = self.get_property(desc, "addressModeW")? {
                host_desc.address_mode_w = parse_address_mode(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid addressModeW '{s}'")))?;
            }
        }
        if dev.inner.borrow().sampler_count >= MAX_LIVE_SAMPLERS {
            dev.record_error(
                ErrorFilter::OutOfMemory,
                "GPUSampler limit exceeded".to_string(),
            );
            return Err(self.range_error("GPUSampler limit exceeded"));
        }
        let handle = match dev.device.create_sampler(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        dev.inner.borrow_mut().sampler_count += 1;
        let state = Rc::new(GpuSamplerState {
            device: dev,
            handle,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.sampler,
            WebGpuObject::Sampler(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_shader_module(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createShaderModule requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let code_val = self.get_property(desc, "code")?;
        if matches!(code_val, Value::Undefined) {
            return Err(self.type_error("GPUShaderModuleDescriptor requires a code string"));
        }
        let code = self.coerce_string(code_val)?;
        let (handle, messages) = match wgsl_validate::parse_and_classify(&code) {
            Ok(kind) => {
                let source = match kind {
                    wgsl_validate::ParsedShader::RenderProgram(prog) => {
                        GpuShaderSource::Render(prog)
                    }
                    wgsl_validate::ParsedShader::Compute
                    | wgsl_validate::ParsedShader::RenderWgsl => GpuShaderSource::Wgsl(code),
                };
                match dev.device.create_shader_module(source) {
                    Ok(h) => (Some(h), Vec::new()),
                    Err(msg) => {
                        dev.record_error(ErrorFilter::Validation, msg.clone());
                        (
                            None,
                            vec![CompilationMsg {
                                message: msg,
                                kind: "error",
                            }],
                        )
                    }
                }
            }
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                (
                    None,
                    vec![CompilationMsg {
                        message: msg,
                        kind: "error",
                    }],
                )
            }
        };
        let state = Rc::new(GpuShaderModuleState {
            device: dev,
            handle,
            label: RefCell::new(label),
            messages,
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.shader_module,
            WebGpuObject::ShaderModule(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_bind_group_layout(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createBindGroupLayout requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let entries_val = self.get_property(desc, "entries")?;
        let raw_entries = self.iterate_to_vec(entries_val)?;
        let mut entries = Vec::with_capacity(raw_entries.len());
        for entry in raw_entries {
            if is_primitive(&entry) {
                return Err(self.type_error("bind group layout entry must be an object"));
            }
            let binding_val = self.get_property(&entry, "binding")?;
            let binding = self.coerce_uint32(binding_val)?;
            let kind = if !matches!(
                self.get_property(&entry, "storageTexture")?,
                Value::Undefined
            ) {
                LayoutEntryKind::StorageTexture
            } else if !matches!(self.get_property(&entry, "texture")?, Value::Undefined) {
                LayoutEntryKind::Texture
            } else if !matches!(self.get_property(&entry, "sampler")?, Value::Undefined) {
                LayoutEntryKind::Sampler
            } else {
                LayoutEntryKind::Buffer
            };
            entries.push((binding, kind));
        }
        let state = Rc::new(GpuBindGroupLayoutState {
            device: dev,
            entries,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.bind_group_layout,
            WebGpuObject::BindGroupLayout(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_pipeline_layout(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createPipelineLayout requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let list_val = self.get_property(desc, "bindGroupLayouts")?;
        let items = self.iterate_to_vec(list_val)?;
        if items.len() > MAX_BIND_GROUP_LAYOUTS {
            return Err(self.range_error("bindGroupLayouts count exceeds limit"));
        }
        let mut layouts = Vec::with_capacity(items.len());
        for item in items {
            let Value::Object(obj) = item else {
                return Err(self.type_error("bindGroupLayouts entries must be GPUBindGroupLayout"));
            };
            let bgl_dev = match &obj.borrow().class {
                ObjectClass::WebGpu(gpu) => match &**gpu {
                    WebGpuObject::BindGroupLayout(bgl) => bgl.device.clone(),
                    _ => {
                        return Err(
                            self.type_error("bindGroupLayouts entries must be GPUBindGroupLayout")
                        );
                    }
                },
                _ => {
                    return Err(
                        self.type_error("bindGroupLayouts entries must be GPUBindGroupLayout")
                    );
                }
            };
            self.ensure_same_device(&dev, &bgl_dev, "GPUBindGroupLayout")?;
            layouts.push(obj);
        }
        let state = Rc::new(GpuPipelineLayoutState {
            device: dev,
            layouts,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.pipeline_layout,
            WebGpuObject::PipelineLayout(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_bind_group(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createBindGroup requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let layout_val = self.get_property(desc, "layout")?;
        let layout_state = match webgpu_obj(&layout_val) {
            Some(WebGpuObject::BindGroupLayout(l)) => l,
            _ => return Err(self.type_error("createBindGroup requires a GPUBindGroupLayout")),
        };
        self.ensure_same_device(&dev, &layout_state.device, "GPUBindGroupLayout")?;
        let entries_val = self.get_property(desc, "entries")?;
        let raw_entries = self.iterate_to_vec(entries_val)?;
        let mut host_entries = Vec::with_capacity(raw_entries.len());
        let mut resources = Vec::new();
        for entry in raw_entries {
            if is_primitive(&entry) {
                return Err(self.type_error("bind group entry must be an object"));
            }
            let binding_val = self.get_property(&entry, "binding")?;
            let binding = self.coerce_uint32(binding_val)?;
            let res_val = self.get_property(&entry, "resource")?;
            let layout_hint = layout_state
                .entries
                .iter()
                .find(|(b, _)| *b == binding)
                .map(|(_, k)| *k);
            let resource = match webgpu_obj(&res_val) {
                Some(WebGpuObject::TextureView(view)) => {
                    self.ensure_same_device(&dev, &view.texture.device, "GPUTextureView")?;
                    if let Value::Object(obj) = &res_val {
                        resources.push(obj.clone());
                    }
                    let tex = view.texture.handle;
                    let is_storage = layout_hint == Some(LayoutEntryKind::StorageTexture)
                        || (layout_hint.is_none()
                            && tex.usage().contains(GpuTextureUsage::STORAGE_BINDING)
                            && !tex.usage().contains(GpuTextureUsage::TEXTURE_BINDING));
                    if is_storage {
                        GpuBindingResource::StorageTexture(tex)
                    } else {
                        GpuBindingResource::Texture(tex)
                    }
                }
                Some(WebGpuObject::Sampler(sampler)) => {
                    self.ensure_same_device(&dev, &sampler.device, "GPUSampler")?;
                    if let Value::Object(obj) = &res_val {
                        resources.push(obj.clone());
                    }
                    GpuBindingResource::Sampler(sampler.handle)
                }
                _ if !is_primitive(&res_val) => {
                    let buf_val = self.get_property(&res_val, "buffer")?;
                    let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&buf_val) else {
                        return Err(self.type_error("GPUBufferBinding requires a GPUBuffer"));
                    };
                    self.ensure_same_device(&dev, &buf.device, "GPUBuffer")?;
                    if let Value::Object(obj) = &buf_val {
                        resources.push(obj.clone());
                    }
                    let offset = match self.get_property(&res_val, "offset")? {
                        Value::Undefined => 0,
                        v => self.coerce_number(v)?.max(0.0) as u64,
                    };
                    let size = match self.get_property(&res_val, "size")? {
                        Value::Undefined => None,
                        v => Some(self.coerce_number(v)?.max(0.0) as u64),
                    };
                    GpuBindingResource::Buffer {
                        buffer: buf.handle,
                        offset,
                        size,
                    }
                }
                _ => {
                    return Err(self.type_error("Unsupported GPUBindingResource"));
                }
            };
            host_entries.push(GpuBindGroupEntry { binding, resource });
        }
        let host_desc = GpuBindGroupDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            entries: host_entries,
        };
        let handle = match dev.device.create_bind_group(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        let state = Rc::new(GpuBindGroupState {
            device: dev,
            handle,
            resources,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.bind_group,
            WebGpuObject::BindGroup(state),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_compute_pipeline(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
        is_async: bool,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createComputePipeline requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let layout_val = self.get_property(desc, "layout")?;
        if let Some(WebGpuObject::PipelineLayout(pl)) = webgpu_obj(&layout_val)
            && !Rc::ptr_eq(&dev, &pl.device)
        {
            let msg = "GPUPipelineLayout belongs to another GPUDevice".to_string();
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        }
        let compute = self.get_property(desc, "compute")?;
        if is_primitive(&compute) {
            return Err(self.type_error("GPUComputePipelineDescriptor requires compute stage"));
        }
        let module_val = self.get_property(&compute, "module")?;
        let Some(WebGpuObject::ShaderModule(shader)) = webgpu_obj(&module_val) else {
            return Err(self.type_error("compute.module must be a GPUShaderModule"));
        };
        if !Rc::ptr_eq(&dev, &shader.device) {
            let msg = "GPUShaderModule belongs to another GPUDevice".to_string();
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        }
        let entry_point = match self.get_property(&compute, "entryPoint")? {
            Value::Undefined => "main".to_string(),
            v => self.coerce_string(v)?,
        };
        let Some(module) = shader.handle else {
            let msg = shader.messages.first().map_or_else(
                || "invalid shader module".to_string(),
                |m| m.message.clone(),
            );
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        };
        if dev.inner.borrow().pipeline_count >= MAX_LIVE_PIPELINES {
            return Err(self.range_error("GPUPipeline limit exceeded"));
        }
        let host_desc = GpuComputePipelineDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            module,
            entry_point,
        };
        let handle = match dev.device.create_compute_pipeline(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                if is_async {
                    return Ok(Value::Promise(
                        self.rejected_promise_value(dom_exception("OperationError", &msg)),
                    ));
                }
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        dev.inner.borrow_mut().pipeline_count += 1;
        let state = Rc::new(GpuComputePipelineState {
            device: dev,
            handle,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.compute_pipeline,
            WebGpuObject::ComputePipeline(state),
        );
        if is_async {
            Ok(Value::Promise(self.fulfilled_promise(Value::Object(obj))))
        } else {
            Ok(Value::Object(obj))
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn gpu_create_render_pipeline(
        &mut self,
        dev: Rc<GpuDeviceState>,
        desc: &Value,
        is_async: bool,
    ) -> Result<Value, ScriptError> {
        if is_primitive(desc) {
            return Err(self.type_error("createRenderPipeline requires a descriptor object"));
        }
        let label = self.opt_label(desc)?;
        let layout_val = self.get_property(desc, "layout")?;
        if let Some(WebGpuObject::PipelineLayout(pl)) = webgpu_obj(&layout_val)
            && !Rc::ptr_eq(&dev, &pl.device)
        {
            let msg = "GPUPipelineLayout belongs to another GPUDevice".to_string();
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        }
        let vertex = self.get_property(desc, "vertex")?;
        if is_primitive(&vertex) {
            return Err(self.type_error("GPURenderPipelineDescriptor requires vertex stage"));
        }
        let module_val = self.get_property(&vertex, "module")?;
        let Some(WebGpuObject::ShaderModule(shader)) = webgpu_obj(&module_val) else {
            return Err(self.type_error("vertex.module must be a GPUShaderModule"));
        };
        if !Rc::ptr_eq(&dev, &shader.device) {
            let msg = "GPUShaderModule belongs to another GPUDevice".to_string();
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        }
        let vertex_entry = match self.get_property(&vertex, "entryPoint")? {
            Value::Undefined => "vs_main".to_string(),
            v => self.coerce_string(v)?,
        };
        let fragment = self.get_property(desc, "fragment")?;
        let (fragment_entry, color_targets) = if is_primitive(&fragment) {
            (
                "fs_main".to_string(),
                vec![GpuColorTargetState::new(
                    GpuTextureFormat::Rgba8Unorm,
                    GpuBlendState::Replace,
                    GpuColorWrite::ALL,
                )],
            )
        } else {
            let frag_mod_val = self.get_property(&fragment, "module")?;
            if !matches!(frag_mod_val, Value::Undefined) {
                let Some(WebGpuObject::ShaderModule(frag_shader)) = webgpu_obj(&frag_mod_val)
                else {
                    return Err(self.type_error("fragment.module must be a GPUShaderModule"));
                };
                if !Rc::ptr_eq(&dev, &frag_shader.device) {
                    let msg = "GPUShaderModule belongs to another GPUDevice".to_string();
                    dev.record_error(ErrorFilter::Validation, msg.clone());
                    if is_async {
                        return Ok(Value::Promise(
                            self.rejected_promise_value(dom_exception("OperationError", &msg)),
                        ));
                    }
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                if frag_shader.handle.is_none() {
                    let msg = frag_shader.messages.first().map_or_else(
                        || "invalid fragment shader module".to_string(),
                        |m| m.message.clone(),
                    );
                    dev.record_error(ErrorFilter::Validation, msg.clone());
                    if is_async {
                        return Ok(Value::Promise(
                            self.rejected_promise_value(dom_exception("OperationError", &msg)),
                        ));
                    }
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
            }
            let fs_entry = match self.get_property(&fragment, "entryPoint")? {
                Value::Undefined => "fs_main".to_string(),
                v => self.coerce_string(v)?,
            };
            let targets_val = self.get_property(&fragment, "targets")?;
            let targets = self.iterate_to_vec(targets_val)?;
            if targets.is_empty() {
                return Err(self.type_error("fragment.targets must have at least one target"));
            }
            let mut parsed_targets = Vec::with_capacity(targets.len());
            for target in &targets {
                if is_primitive(target) {
                    return Err(self.type_error("fragment.targets entry must be an object"));
                }
                let fmt_val = self.get_property(target, "format")?;
                let fmt_str = self.coerce_string(fmt_val)?;
                let Some((fmt, _)) = parse_texture_format(&fmt_str) else {
                    return Err(self.type_error(format!("Unsupported target format '{fmt_str}'")));
                };
                let blend = match self.get_property(target, "blend")? {
                    Value::Undefined | Value::Null => GpuBlendState::Replace,
                    _ => GpuBlendState::AlphaBlending,
                };
                let write_mask = match self.get_property(target, "writeMask")? {
                    Value::Undefined => GpuColorWrite::ALL,
                    v => GpuColorWrite::from_bits((self.coerce_uint32(v)? & 0x0f) as u8),
                };
                parsed_targets.push(GpuColorTargetState::new(fmt, blend, write_mask));
            }
            (fs_entry, parsed_targets)
        };
        let depth_val = self.get_property(desc, "depthStencil")?;
        let depth_stencil = self.parse_depth_stencil_state(&depth_val)?;
        let sample_count = match self.get_property(desc, "multisample")? {
            ms if !is_primitive(&ms) => match self.get_property(&ms, "count")? {
                Value::Undefined => 1,
                v => self.coerce_uint32(v)?,
            },
            _ => 1,
        };
        let Some(module) = shader.handle else {
            let msg = shader.messages.first().map_or_else(
                || "invalid shader module".to_string(),
                |m| m.message.clone(),
            );
            dev.record_error(ErrorFilter::Validation, msg.clone());
            if is_async {
                return Ok(Value::Promise(
                    self.rejected_promise_value(dom_exception("OperationError", &msg)),
                ));
            }
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        };
        if dev.inner.borrow().pipeline_count >= MAX_LIVE_PIPELINES {
            return Err(self.range_error("GPUPipeline limit exceeded"));
        }
        let host_desc = GpuRenderPipelineExDescriptor {
            label: (!label.is_empty()).then(|| label.clone()),
            module,
            vertex_entry,
            fragment_entry,
            targets: color_targets,
            topology: GpuPrimitiveTopology::TriangleList,
            depth_stencil,
            sample_count,
        };
        let handle = match dev.device.create_render_pipeline_ex(&host_desc) {
            Ok(h) => h,
            Err(msg) => {
                dev.record_error(ErrorFilter::Validation, msg.clone());
                if is_async {
                    return Ok(Value::Promise(
                        self.rejected_promise_value(dom_exception("OperationError", &msg)),
                    ));
                }
                return Err(self.throw_value(dom_exception("OperationError", &msg)));
            }
        };
        dev.inner.borrow_mut().pipeline_count += 1;
        let state = Rc::new(GpuRenderPipelineState {
            device: dev,
            handle,
            label: RefCell::new(label),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.render_pipeline,
            WebGpuObject::RenderPipeline(state),
        );
        if is_async {
            Ok(Value::Promise(self.fulfilled_promise(Value::Object(obj))))
        } else {
            Ok(Value::Object(obj))
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_depth_stencil_state(
        &mut self,
        depth_val: &Value,
    ) -> Result<Option<GpuDepthStencilExState>, ScriptError> {
        if is_primitive(depth_val) {
            return Ok(None);
        }
        let fmt_val = self.get_property(depth_val, "format")?;
        let fmt_str = self.coerce_string(fmt_val)?;
        let Some((fmt, _)) = parse_texture_format(&fmt_str) else {
            return Err(self.type_error(format!("Unsupported depth format '{fmt_str}'")));
        };
        let depth_write_enabled = self.get_property(depth_val, "depthWriteEnabled")?.truthy();
        let depth_compare = match self.get_property(depth_val, "depthCompare")? {
            Value::Undefined => GpuCompareFunction::Always,
            v => {
                let s = self.coerce_string(v)?;
                parse_compare_function(&s)
                    .ok_or_else(|| self.type_error(format!("Invalid depthCompare '{s}'")))?
            }
        };
        let front_val = self.get_property(depth_val, "stencilFront")?;
        let stencil_front = self.parse_stencil_face(&front_val)?;
        let back_val = self.get_property(depth_val, "stencilBack")?;
        let stencil_back = self.parse_stencil_face(&back_val)?;
        let stencil_read_mask = match self.get_property(depth_val, "stencilReadMask")? {
            Value::Undefined => 0xff,
            v => self.coerce_uint32(v)? & 0xff,
        };
        let stencil_write_mask = match self.get_property(depth_val, "stencilWriteMask")? {
            Value::Undefined => 0xff,
            v => self.coerce_uint32(v)? & 0xff,
        };
        let depth_bias = match self.get_property(depth_val, "depthBias")? {
            Value::Undefined => 0,
            v => self.coerce_int32(v)?,
        };
        let depth_bias_slope_scale = match self.get_property(depth_val, "depthBiasSlopeScale")? {
            Value::Undefined => 0.0,
            v => self.coerce_number(v)? as f32,
        };
        let depth_bias_clamp = match self.get_property(depth_val, "depthBiasClamp")? {
            Value::Undefined => 0.0,
            v => self.coerce_number(v)? as f32,
        };
        Ok(Some(GpuDepthStencilExState {
            format: fmt,
            depth_write_enabled,
            depth_compare,
            stencil_front,
            stencil_back,
            stencil_read_mask,
            stencil_write_mask,
            depth_bias,
            depth_bias_slope_scale,
            depth_bias_clamp,
        }))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_queue(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::Queue(q)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            M::QueueOnSubmittedWorkDone => {
                Ok(Value::Promise(self.fulfilled_promise(Value::Undefined)))
            }
            M::QueueWriteBuffer => {
                let buf_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&buf_val) else {
                    return Err(self.type_error("writeBuffer requires a GPUBuffer"));
                };
                self.ensure_same_device(&q.device, &buf.device, "GPUBuffer")?;
                if buf.inner.borrow().destroyed
                    || buf.inner.borrow().map_state != BufferMapState::Unmapped
                {
                    let msg = "writeBuffer target is destroyed or mapped".to_string();
                    q.device.record_error(ErrorFilter::Validation, msg.clone());
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                let buffer_offset =
                    self.coerce_number(arguments.get(1).cloned().unwrap_or(Value::Number(0.0)))?;
                if !buffer_offset.is_finite() || buffer_offset < 0.0 {
                    return Err(self.range_error("Invalid bufferOffset"));
                }
                let data_val = arguments.get(2).cloned().unwrap_or(Value::Undefined);
                let data_offset = match arguments.get(3) {
                    None | Some(Value::Undefined) => None,
                    Some(v) => Some(self.coerce_number(v.clone())?.max(0.0) as u64),
                };
                let size = match arguments.get(4) {
                    None | Some(Value::Undefined) => None,
                    Some(v) => Some(self.coerce_number(v.clone())?.max(0.0) as u64),
                };
                let bytes = self.extract_buffer_source_bytes(&data_val, data_offset, size)?;
                if let Err(msg) =
                    q.device
                        .queue
                        .write_buffer(buf.handle, buffer_offset as u64, &bytes)
                {
                    q.device.record_error(ErrorFilter::Validation, msg.clone());
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                Ok(Value::Undefined)
            }
            M::QueueWriteTexture => {
                let dst_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                if is_primitive(&dst_val) {
                    return Err(self.type_error("writeTexture requires a destination object"));
                }
                let tex_val = self.get_property(&dst_val, "texture")?;
                let Some(WebGpuObject::Texture(tex)) = webgpu_obj(&tex_val) else {
                    return Err(self.type_error("writeTexture destination requires a GPUTexture"));
                };
                self.ensure_same_device(&q.device, &tex.device, "GPUTexture")?;
                if tex.destroyed.get() {
                    return Err(self
                        .throw_value(dom_exception("OperationError", "GPUTexture is destroyed")));
                }
                let mip_level = match self.get_property(&dst_val, "mipLevel")? {
                    Value::Undefined => 0,
                    v => self.coerce_uint32(v)?,
                };
                let origin_val = self.get_property(&dst_val, "origin")?;
                let origin = self.parse_origin_3d(&origin_val)?;
                let data_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let layout_val = arguments.get(2).cloned().unwrap_or(Value::Undefined);
                let (data_offset, bytes_per_row, rows_per_image) = if is_primitive(&layout_val) {
                    (None, 0u32, None)
                } else {
                    let off = match self.get_property(&layout_val, "offset")? {
                        Value::Undefined => None,
                        v => Some(self.coerce_number(v)?.max(0.0) as u64),
                    };
                    let bpr = match self.get_property(&layout_val, "bytesPerRow")? {
                        Value::Undefined => 0,
                        v => self.coerce_uint32(v)?,
                    };
                    let rpi = match self.get_property(&layout_val, "rowsPerImage")? {
                        Value::Undefined => None,
                        v => Some(self.coerce_uint32(v)?),
                    };
                    (off, bpr, rpi)
                };
                let size_arg = arguments.get(3).cloned().unwrap_or(Value::Undefined);
                let write_size = if matches!(size_arg, Value::Undefined | Value::Null) {
                    let (mw, mh, md) = tex.handle.mip_size_3d(mip_level);
                    GpuExtent3d {
                        width: mw,
                        height: mh,
                        depth_or_array_layers: if origin[2] > 0 { 1 } else { md.max(1) },
                    }
                } else {
                    self.parse_extent_3d(&size_arg)?
                };
                let bytes = self.extract_buffer_source_bytes(&data_val, data_offset, None)?;
                let write_res = if mip_level == 0
                    && origin[2] == 0
                    && write_size.depth_or_array_layers <= 1
                    && tex.handle.view_dimension() == GpuTextureViewDimension::D2
                {
                    q.device
                        .queue
                        .write_texture(tex.handle, &bytes, bytes_per_row)
                } else if write_size.depth_or_array_layers <= 1 {
                    q.device.queue.write_texture_subresource(
                        tex.handle,
                        mip_level,
                        origin[2],
                        &bytes,
                        bytes_per_row,
                    )
                } else {
                    let (mw, mh, _) = tex.handle.mip_size_3d(mip_level);
                    let row_stride = if bytes_per_row == 0 {
                        mw as usize * tex.handle.format().bytes_per_pixel() as usize
                    } else {
                        bytes_per_row as usize
                    };
                    let slice_rows = rows_per_image.unwrap_or(mh.max(write_size.height)) as usize;
                    let slice_stride = row_stride.saturating_mul(slice_rows);
                    let mut res = Ok(());
                    for dz in 0..write_size.depth_or_array_layers {
                        let start = (dz as usize).saturating_mul(slice_stride);
                        if start > bytes.len() {
                            res = Err("writeTexture data too short for 3d slices".to_string());
                            break;
                        }
                        let end = start.saturating_add(slice_stride).min(bytes.len());
                        if let Err(msg) = q.device.queue.write_texture_subresource(
                            tex.handle,
                            mip_level,
                            origin[2].saturating_add(dz),
                            &bytes[start..end],
                            bytes_per_row,
                        ) {
                            res = Err(msg);
                            break;
                        }
                    }
                    res
                };
                if let Err(msg) = write_res {
                    q.device.record_error(ErrorFilter::Validation, msg.clone());
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                q.device
                    .submit_generation
                    .set(q.device.submit_generation.get().wrapping_add(1));
                Ok(Value::Undefined)
            }
            M::QueueSubmit => {
                let list_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let items = self.iterate_to_vec(list_val)?;
                let mut host_cbs = Vec::with_capacity(items.len());
                for item in items {
                    let Some(WebGpuObject::CommandBuffer(cb)) = webgpu_obj(&item) else {
                        return Err(self.type_error("queue.submit expects GPUCommandBuffer items"));
                    };
                    if !Rc::ptr_eq(&cb.device, &q.device) {
                        let msg = "GPUCommandBuffer belongs to another GPUDevice".to_string();
                        q.device.record_error(ErrorFilter::Validation, msg.clone());
                        return Err(self.throw_value(dom_exception("OperationError", &msg)));
                    }
                    let mut inner = cb.inner.borrow_mut();
                    if let Some(err) = inner.error.clone() {
                        q.device.record_error(ErrorFilter::Validation, err.clone());
                        return Err(self.throw_value(dom_exception("OperationError", &err)));
                    }
                    let Some(host_cb) = inner.buffer.take() else {
                        let msg = "GPUCommandBuffer was already submitted".to_string();
                        q.device.record_error(ErrorFilter::Validation, msg.clone());
                        return Err(self.throw_value(dom_exception("OperationError", &msg)));
                    };
                    inner.held_objects.clear();
                    host_cbs.push(host_cb);
                }
                if let Err(msg) = q.device.queue.submit(&host_cbs) {
                    q.device.record_error(ErrorFilter::Validation, msg.clone());
                    return Err(self.throw_value(dom_exception("OperationError", &msg)));
                }
                q.device
                    .submit_generation
                    .set(q.device.submit_generation.get().wrapping_add(1));
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_buffer(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        if let M::CompleteMapAsync(pending) = member {
            let mut inner = pending.buffer.inner.borrow_mut();
            if inner.destroyed
                || inner.map_state != BufferMapState::Pending
                || inner.map_generation != pending.generation
            {
                return Ok(Value::Undefined);
            }
            inner.pending_promise = None;
            let staging = if pending.mode == MAP_MODE_READ {
                match pending.buffer.device.device.read_buffer(
                    pending.buffer.handle,
                    pending.offset,
                    pending.size,
                ) {
                    Ok(bytes) => bytes,
                    Err(msg) => {
                        inner.map_state = BufferMapState::Unmapped;
                        drop(inner);
                        pending
                            .buffer
                            .device
                            .record_error(ErrorFilter::Validation, msg.clone());
                        self.settle_promise(
                            &pending.promise,
                            PromiseOutcome::Rejected(dom_exception("OperationError", &msg)),
                        );
                        return Ok(Value::Undefined);
                    }
                }
            } else {
                vec![0u8; pending.size as usize]
            };
            inner.staging = staging;
            inner.map_state = BufferMapState::Mapped;
            inner.map_mode = pending.mode;
            inner.map_offset = pending.offset;
            inner.map_size = pending.size;
            drop(inner);
            self.settle_promise(
                &pending.promise,
                PromiseOutcome::Fulfilled(Value::Undefined),
            );
            return Ok(Value::Undefined);
        }
        let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        match member {
            M::BufferSize => Ok(Value::Number(buf.handle.size() as f64)),
            M::BufferUsage => Ok(Value::Number(f64::from(buf.js_usage))),
            M::BufferMapState => Ok(Value::String(buf.inner.borrow().map_state.as_str().into())),
            M::BufferMapAsync => {
                let mode =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let offset = match arguments.get(1) {
                    None | Some(Value::Undefined) => 0u64,
                    Some(v) => {
                        let n = self.coerce_number(v.clone())?;
                        if !n.is_finite() || n < 0.0 {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "OperationError",
                                "Invalid mapAsync offset",
                            ))));
                        }
                        n as u64
                    }
                };
                let buf_size = buf.handle.size();
                let size = match arguments.get(2) {
                    None | Some(Value::Undefined) => buf_size.saturating_sub(offset),
                    Some(v) => {
                        let n = self.coerce_number(v.clone())?;
                        if !n.is_finite() || n < 0.0 {
                            return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                                "OperationError",
                                "Invalid mapAsync size",
                            ))));
                        }
                        n as u64
                    }
                };
                let invalid = if buf.inner.borrow().destroyed {
                    Some("GPUBuffer is destroyed")
                } else if buf.inner.borrow().map_state != BufferMapState::Unmapped {
                    Some("GPUBuffer is already mapped or pending")
                } else if mode != MAP_MODE_READ && mode != MAP_MODE_WRITE {
                    Some("mapAsync mode must be GPUMapMode.READ or GPUMapMode.WRITE")
                } else if mode == MAP_MODE_READ
                    && (buf.js_usage & GpuBufferUsage::MAP_READ.bits()) == 0
                {
                    Some("GPUBuffer lacks MAP_READ usage")
                } else if mode == MAP_MODE_WRITE
                    && (buf.js_usage & GpuBufferUsage::MAP_WRITE.bits()) == 0
                {
                    Some("GPUBuffer lacks MAP_WRITE usage")
                } else if !offset.is_multiple_of(8) || !size.is_multiple_of(4) {
                    Some("mapAsync offset must be 8-byte aligned and size 4-byte aligned")
                } else if offset.checked_add(size).is_none_or(|end| end > buf_size) {
                    Some("mapAsync range exceeds buffer size")
                } else {
                    None
                };
                if let Some(msg) = invalid {
                    buf.device
                        .record_error(ErrorFilter::Validation, msg.to_string());
                    return Ok(Value::Promise(
                        self.rejected_promise_value(dom_exception("OperationError", msg)),
                    ));
                }
                let promise = Self::pending_promise();
                let generation = {
                    let mut inner = buf.inner.borrow_mut();
                    inner.map_generation = inner.map_generation.wrapping_add(1);
                    inner.map_state = BufferMapState::Pending;
                    inner.pending_promise = Some(promise.clone());
                    inner.map_generation
                };
                let pending = Rc::new(PendingMapAsync {
                    buffer: buf,
                    promise: promise.clone(),
                    generation,
                    mode,
                    offset,
                    size,
                });
                let callback =
                    self.native_function(gpu_native(M::CompleteMapAsync(pending)), "", 0);
                self.microtasks.push_back(Microtask {
                    callback,
                    this: Value::Undefined,
                    arguments: Vec::new(),
                    kind: MicrotaskKind::Plain,
                    posting: None,
                });
                Ok(Value::Promise(promise))
            }
            M::BufferGetMappedRange => {
                let offset = match arguments.first() {
                    None | Some(Value::Undefined) => 0u64,
                    Some(v) => {
                        let n = self.coerce_number(v.clone())?;
                        if !n.is_finite() || n < 0.0 {
                            return Err(self.range_error("Invalid getMappedRange offset"));
                        }
                        n as u64
                    }
                };
                let buf_size = buf.handle.size();
                let size = match arguments.get(1) {
                    None | Some(Value::Undefined) => buf_size.saturating_sub(offset),
                    Some(v) => {
                        let n = self.coerce_number(v.clone())?;
                        if !n.is_finite() || n < 0.0 {
                            return Err(self.range_error("Invalid getMappedRange size"));
                        }
                        n as u64
                    }
                };
                let mut inner = buf.inner.borrow_mut();
                if inner.destroyed || inner.map_state != BufferMapState::Mapped {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "GPUBuffer is not in mapped state",
                    )));
                }
                if !offset.is_multiple_of(8) || !size.is_multiple_of(4) {
                    return Err(self.range_error(
                        "getMappedRange offset must be multiple of 8 and size multiple of 4",
                    ));
                }
                let map_end = inner.map_offset + inner.map_size;
                let end = offset
                    .checked_add(size)
                    .ok_or_else(|| self.range_error("getMappedRange range overflow"))?;
                if offset < inner.map_offset || end > map_end {
                    return Err(self.range_error("getMappedRange outside mapped region"));
                }
                for &(r_off, r_len, _) in &inner.mapped_ranges {
                    let r_end = r_off + r_len;
                    if offset < r_end && r_off < end {
                        return Err(self.range_error("getMappedRange overlaps an existing range"));
                    }
                }
                let rel_start = (offset - inner.map_offset) as usize;
                let rel_end = rel_start + size as usize;
                let slice = inner.staging[rel_start..rel_end].to_vec();
                let handle = Rc::new(RefCell::new(ByteBuffer::from(slice)));
                inner.mapped_ranges.push((offset, size, handle.clone()));
                Ok(Value::Bytes(handle))
            }
            M::BufferUnmap => {
                let mut inner = buf.inner.borrow_mut();
                if inner.destroyed {
                    return Ok(Value::Undefined);
                }
                match inner.map_state {
                    BufferMapState::Unmapped => {}
                    BufferMapState::Pending => {
                        inner.map_generation = inner.map_generation.wrapping_add(1);
                        inner.map_state = BufferMapState::Unmapped;
                        let pending = inner.pending_promise.take();
                        drop(inner);
                        if let Some(p) = pending {
                            self.settle_promise(
                                &p,
                                PromiseOutcome::Rejected(dom_exception(
                                    "AbortError",
                                    "GPUBuffer unmapped while pending",
                                )),
                            );
                        }
                    }
                    BufferMapState::Mapped => {
                        let should_upload =
                            inner.mapped_at_creation || inner.map_mode == MAP_MODE_WRITE;
                        if should_upload {
                            let inner_ref = &mut *inner;
                            let map_offset = inner_ref.map_offset;
                            for (r_off, r_len, bytes) in &inner_ref.mapped_ranges {
                                let b = bytes.borrow();
                                if !b.detached && b.bytes.len() == *r_len as usize {
                                    let rel = (*r_off - map_offset) as usize;
                                    inner_ref.staging[rel..rel + b.bytes.len()]
                                        .copy_from_slice(&b.bytes);
                                }
                            }
                            let upload_bytes = std::mem::take(&mut inner.staging);
                            let upload_off = inner.map_offset;
                            GpuBufferState::detach_ranges(&mut inner);
                            inner.mapped_at_creation = false;
                            inner.map_mode = 0;
                            inner.map_offset = 0;
                            inner.map_size = 0;
                            inner.map_state = BufferMapState::Unmapped;
                            drop(inner);
                            if let Err(msg) =
                                buf.device
                                    .queue
                                    .write_buffer(buf.handle, upload_off, &upload_bytes)
                            {
                                buf.device.record_error(ErrorFilter::Validation, msg);
                            }
                        } else {
                            GpuBufferState::detach_ranges(&mut inner);
                            inner.staging.clear();
                            inner.map_mode = 0;
                            inner.map_offset = 0;
                            inner.map_size = 0;
                            inner.map_state = BufferMapState::Unmapped;
                        }
                    }
                }
                Ok(Value::Undefined)
            }
            M::BufferDestroy => {
                let pending = {
                    let mut inner = buf.inner.borrow_mut();
                    GpuBufferState::detach_ranges(&mut inner);
                    inner.staging.clear();
                    inner.map_generation = inner.map_generation.wrapping_add(1);
                    inner.map_state = BufferMapState::Unmapped;
                    inner.destroyed = true;
                    inner.pending_promise.take()
                };
                if let Some(p) = pending {
                    self.settle_promise(
                        &p,
                        PromiseOutcome::Rejected(dom_exception(
                            "AbortError",
                            "GPUBuffer destroyed",
                        )),
                    );
                }
                buf.device.device.destroy_buffer(buf.handle);
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_misc(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let obj = webgpu_obj(&this).ok_or_else(|| self.type_error("Illegal invocation"))?;
        match member {
            M::LabelGet => {
                let text = match &obj {
                    WebGpuObject::Queue(s) => s.label.borrow().clone(),
                    WebGpuObject::Buffer(s) => s.inner.borrow().label.clone(),
                    WebGpuObject::Texture(s) => s.label.borrow().clone(),
                    WebGpuObject::TextureView(s) => s.label.borrow().clone(),
                    WebGpuObject::Sampler(s) => s.label.borrow().clone(),
                    WebGpuObject::ShaderModule(s) => s.label.borrow().clone(),
                    WebGpuObject::BindGroupLayout(s) => s.label.borrow().clone(),
                    WebGpuObject::PipelineLayout(s) => s.label.borrow().clone(),
                    WebGpuObject::BindGroup(s) => s.label.borrow().clone(),
                    WebGpuObject::ComputePipeline(s) => s.label.borrow().clone(),
                    WebGpuObject::RenderPipeline(s) => s.label.borrow().clone(),
                    WebGpuObject::CommandEncoder(s) => s.inner.borrow().label.clone(),
                    WebGpuObject::ComputePassEncoder(s) => s.inner.borrow().label.clone(),
                    WebGpuObject::RenderPassEncoder(s) => s.inner.borrow().label.clone(),
                    WebGpuObject::CommandBuffer(s) => s.inner.borrow().label.clone(),
                    WebGpuObject::QuerySet(s) => s.label.borrow().clone(),
                    _ => String::new(),
                };
                Ok(Value::String(text.into()))
            }
            M::LabelSet => {
                let s =
                    self.coerce_string(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                match &obj {
                    WebGpuObject::Queue(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::Buffer(st) => st.inner.borrow_mut().label = s,
                    WebGpuObject::Texture(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::TextureView(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::Sampler(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::ShaderModule(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::BindGroupLayout(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::PipelineLayout(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::BindGroup(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::ComputePipeline(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::RenderPipeline(st) => *st.label.borrow_mut() = s,
                    WebGpuObject::CommandEncoder(st) => st.inner.borrow_mut().label = s,
                    WebGpuObject::ComputePassEncoder(st) => st.inner.borrow_mut().label = s,
                    WebGpuObject::RenderPassEncoder(st) => st.inner.borrow_mut().label = s,
                    WebGpuObject::CommandBuffer(st) => st.inner.borrow_mut().label = s,
                    WebGpuObject::QuerySet(st) => *st.label.borrow_mut() = s,
                    _ => {}
                }
                Ok(Value::Undefined)
            }
            M::TextureWidth
            | M::TextureHeight
            | M::TextureDepthOrArrayLayers
            | M::TextureMipLevelCount
            | M::TextureSampleCount
            | M::TextureDimension
            | M::TextureFormat
            | M::TextureUsage
            | M::TextureCreateView
            | M::TextureDestroy => {
                let WebGpuObject::Texture(tex) = obj else {
                    return Err(self.type_error("Illegal invocation"));
                };
                match member {
                    M::TextureWidth => Ok(Value::Number(f64::from(tex.handle.width()))),
                    M::TextureHeight => Ok(Value::Number(f64::from(tex.handle.height()))),
                    M::TextureDepthOrArrayLayers => {
                        Ok(Value::Number(f64::from(tex.handle.array_layers())))
                    }
                    M::TextureMipLevelCount => {
                        Ok(Value::Number(f64::from(tex.handle.mip_level_count())))
                    }
                    M::TextureSampleCount => {
                        Ok(Value::Number(f64::from(tex.handle.sample_count())))
                    }
                    M::TextureDimension => {
                        let dim = if tex.handle.view_dimension() == GpuTextureViewDimension::D3 {
                            "3d"
                        } else {
                            "2d"
                        };
                        Ok(Value::String(dim.into()))
                    }
                    M::TextureFormat => Ok(Value::String(tex.format_name.into())),
                    M::TextureUsage => Ok(Value::Number(f64::from(tex.js_usage))),
                    M::TextureCreateView => {
                        let label = arguments
                            .first()
                            .map(|a| self.opt_label(a))
                            .transpose()?
                            .unwrap_or_default();
                        let state = Rc::new(GpuTextureViewState {
                            texture: tex,
                            label: RefCell::new(label),
                        });
                        let view = self.new_webgpu_object(
                            &self.intrinsics.webgpu.texture_view,
                            WebGpuObject::TextureView(state),
                        );
                        Ok(Value::Object(view))
                    }
                    M::TextureDestroy => {
                        if !tex.destroyed.replace(true) {
                            tex.device.device.destroy_texture(tex.handle);
                        }
                        Ok(Value::Undefined)
                    }
                    _ => unreachable!(),
                }
            }
            M::ShaderGetCompilationInfo => {
                let WebGpuObject::ShaderModule(shader) = obj else {
                    return Err(self.type_error("Illegal invocation"));
                };
                let msgs: Vec<Value> = shader
                    .messages
                    .iter()
                    .map(|m| {
                        plain_object([
                            (
                                "message".to_string(),
                                Value::String(m.message.clone().into()),
                            ),
                            ("type".to_string(), Value::String(m.kind.into())),
                            ("lineNum".to_string(), Value::Number(0.0)),
                            ("linePos".to_string(), Value::Number(0.0)),
                            ("offset".to_string(), Value::Number(0.0)),
                            ("length".to_string(), Value::Number(0.0)),
                        ])
                    })
                    .collect();
                let info = plain_object([("messages".to_string(), Self::new_array(msgs))]);
                Ok(Value::Promise(self.fulfilled_promise(info)))
            }
            M::PipelineGetBindGroupLayout => {
                let dev = match obj {
                    WebGpuObject::ComputePipeline(p) => p.device.clone(),
                    WebGpuObject::RenderPipeline(p) => p.device.clone(),
                    _ => return Err(self.type_error("Illegal invocation")),
                };
                let _index =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Number(0.0)))?;
                let state = Rc::new(GpuBindGroupLayoutState {
                    device: dev,
                    entries: Vec::new(),
                    label: RefCell::new(String::new()),
                });
                let layout = self.new_webgpu_object(
                    &self.intrinsics.webgpu.bind_group_layout,
                    WebGpuObject::BindGroupLayout(state),
                );
                Ok(Value::Object(layout))
            }
            M::QuerySetType | M::QuerySetCount | M::QuerySetDestroy => {
                let WebGpuObject::QuerySet(qs) = obj else {
                    return Err(self.type_error("Illegal invocation"));
                };
                match member {
                    M::QuerySetType => {
                        let name = match qs.handle.query_type() {
                            GpuQueryType::Occlusion => "occlusion",
                            GpuQueryType::Timestamp => "timestamp",
                        };
                        Ok(Value::String(name.into()))
                    }
                    M::QuerySetCount => Ok(Value::Number(f64::from(qs.handle.count()))),
                    M::QuerySetDestroy => {
                        if !qs.destroyed.replace(true) {
                            qs.device.device.destroy_query_set(qs.handle);
                        }
                        Ok(Value::Undefined)
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_encoder(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::CommandEncoder(enc)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        match member {
            M::EncoderBeginComputePass => {
                let label = self.opt_label(&first)?;
                {
                    let mut inner = enc.inner.borrow_mut();
                    if inner.finished || inner.active_pass {
                        return Err(self.throw_value(dom_exception(
                            "OperationError",
                            "GPUCommandEncoder is finished or has an active pass",
                        )));
                    }
                    inner.active_pass = true;
                }
                let pass = Rc::new(GpuComputePassState {
                    encoder: enc,
                    inner: RefCell::new(GpuComputePassInner {
                        label,
                        ended: false,
                        ops: Vec::new(),
                    }),
                });
                let obj = self.new_webgpu_object(
                    &self.intrinsics.webgpu.compute_pass_encoder,
                    WebGpuObject::ComputePassEncoder(pass),
                );
                Ok(Value::Object(obj))
            }
            M::EncoderBeginRenderPass => self.webgpu_encoder_begin_render_pass(enc, first),
            M::EncoderCopyBufferToBuffer
            | M::EncoderCopyTextureToBuffer
            | M::EncoderCopyBufferToTexture
            | M::EncoderCopyTextureToTexture => {
                self.webgpu_encoder_copy(member, enc, first, arguments)
            }
            M::EncoderWriteTimestamp | M::EncoderResolveQuerySet => {
                self.webgpu_encoder_query(member, enc, first, arguments)
            }
            M::EncoderFinish => self.webgpu_encoder_finish(enc, first),
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_encoder_query(
        &mut self,
        member: &WebGpuMember,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::QuerySet(qs)) = webgpu_obj(&first) else {
            return Err(self.type_error("querySet must be a GPUQuerySet"));
        };
        self.ensure_same_device(&enc.device, &qs.device, "GPUQuerySet")?;
        if qs.destroyed.get() {
            return Err(
                self.throw_value(dom_exception("OperationError", "GPUQuerySet is destroyed"))
            );
        }
        match member {
            M::EncoderWriteTimestamp => {
                if qs.handle.query_type() != GpuQueryType::Timestamp {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "writeTimestamp requires a timestamp GPUQuerySet",
                    )));
                }
                let query_index =
                    self.coerce_uint32(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                if query_index >= qs.handle.count() {
                    return Err(self.range_error("writeTimestamp queryIndex out of bounds"));
                }
                let mut inner = enc.inner.borrow_mut();
                if inner.finished || inner.active_pass {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "GPUCommandEncoder is not open",
                    )));
                }
                if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
                    return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
                }
                if let Value::Object(obj) = &first {
                    inner.held_objects.push(obj.clone());
                }
                inner.commands.push(RecordedCommand::WriteTimestamp {
                    query_set: qs.handle,
                    query_index,
                });
                Ok(Value::Undefined)
            }
            M::EncoderResolveQuerySet => {
                let first_query =
                    self.coerce_uint32(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                let query_count =
                    self.coerce_uint32(arguments.get(2).cloned().unwrap_or(Value::Undefined))?;
                let dst_val = arguments.get(3).cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::Buffer(dst)) = webgpu_obj(&dst_val) else {
                    return Err(self.type_error("resolveQuerySet destination must be a GPUBuffer"));
                };
                self.ensure_same_device(&enc.device, &dst.device, "GPUBuffer")?;
                if dst.inner.borrow().destroyed {
                    return Err(
                        self.throw_value(dom_exception("OperationError", "GPUBuffer is destroyed"))
                    );
                }
                if (dst.js_usage & BUFFER_USAGE_QUERY_RESOLVE) == 0 {
                    enc.device.record_error(
                        ErrorFilter::Validation,
                        "resolveQuerySet destination buffer missing QUERY_RESOLVE usage"
                            .to_string(),
                    );
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "resolveQuerySet destination buffer missing QUERY_RESOLVE usage",
                    )));
                }
                let dst_offset_f =
                    self.coerce_number(arguments.get(4).cloned().unwrap_or(Value::Number(0.0)))?;
                if !dst_offset_f.is_finite() || dst_offset_f < 0.0 {
                    return Err(self.range_error("resolveQuerySet destinationOffset out of range"));
                }
                let destination_offset = dst_offset_f as u64;
                if !destination_offset.is_multiple_of(256) {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "resolveQuerySet destinationOffset must be a multiple of 256",
                    )));
                }
                if first_query
                    .checked_add(query_count)
                    .is_none_or(|end| end > qs.handle.count())
                {
                    return Err(self.range_error("resolveQuerySet query range out of bounds"));
                }
                let bytes_needed = u64::from(query_count).saturating_mul(8);
                if destination_offset
                    .checked_add(bytes_needed)
                    .is_none_or(|end| end > dst.handle.size())
                {
                    return Err(self.range_error("resolveQuerySet destination range out of bounds"));
                }
                let mut inner = enc.inner.borrow_mut();
                if inner.finished || inner.active_pass {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "GPUCommandEncoder is not open",
                    )));
                }
                if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
                    return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
                }
                if let Value::Object(obj) = &first {
                    inner.held_objects.push(obj.clone());
                }
                if let Value::Object(obj) = &dst_val {
                    inner.held_objects.push(obj.clone());
                }
                inner.commands.push(RecordedCommand::ResolveQuerySet {
                    query_set: qs.handle,
                    first_query,
                    query_count,
                    destination: dst.handle,
                    destination_offset,
                });
                Ok(Value::Undefined)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_encoder_begin_render_pass(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
    ) -> Result<Value, ScriptError> {
        if is_primitive(&first) {
            return Err(self.type_error("beginRenderPass requires a descriptor object"));
        }
        let label = self.opt_label(&first)?;
        let color_list = self.get_property(&first, "colorAttachments")?;
        let attachments = self.iterate_to_vec(color_list)?;
        if attachments.is_empty() {
            return Err(self.type_error("beginRenderPass requires a colorAttachment"));
        }
        let mut color_attachments = Vec::with_capacity(attachments.len());
        let mut held = Vec::new();
        for color_att in &attachments {
            if is_primitive(color_att) {
                return Err(self.type_error("colorAttachment must be an object"));
            }
            let view_val = self.get_property(color_att, "view")?;
            let Some(WebGpuObject::TextureView(view)) = webgpu_obj(&view_val) else {
                return Err(self.type_error("colorAttachment.view must be a GPUTextureView"));
            };
            self.ensure_same_device(&enc.device, &view.texture.device, "GPUTextureView")?;
            let resolve_val = self.get_property(color_att, "resolveTarget")?;
            let resolve_target = if matches!(resolve_val, Value::Undefined | Value::Null) {
                None
            } else {
                let Some(WebGpuObject::TextureView(rv)) = webgpu_obj(&resolve_val) else {
                    return Err(
                        self.type_error("colorAttachment.resolveTarget must be a GPUTextureView")
                    );
                };
                self.ensure_same_device(&enc.device, &rv.texture.device, "GPUTextureView")?;
                Some(rv.texture.handle)
            };
            let load_val = self.get_property(color_att, "loadOp")?;
            let load_str = self.coerce_string(load_val)?;
            let load_op = match load_str.as_str() {
                "load" => GpuLoadOp::Load,
                "clear" => {
                    let cv = self.get_property(color_att, "clearValue")?;
                    let rgba = self.parse_gpu_color(&cv)?;
                    GpuLoadOp::Clear(rgba)
                }
                other => return Err(self.type_error(format!("Invalid loadOp '{other}'"))),
            };
            let store_val = self.get_property(color_att, "storeOp")?;
            let store_str = self.coerce_string(store_val)?;
            let store_op = match store_str.as_str() {
                "store" => GpuStoreOp::Store,
                "discard" => GpuStoreOp::Discard,
                other => return Err(self.type_error(format!("Invalid storeOp '{other}'"))),
            };
            if let Value::Object(obj) = view_val {
                held.push(obj);
            }
            if let Value::Object(obj) = resolve_val {
                held.push(obj);
            }
            color_attachments.push(GpuRenderPassColorAttachment {
                texture: view.texture.handle,
                resolve_target,
                load_op,
                store_op,
            });
        }
        let ds_val = self.get_property(&first, "depthStencilAttachment")?;
        let depth_stencil = if is_primitive(&ds_val) {
            None
        } else {
            let ds_view_val = self.get_property(&ds_val, "view")?;
            let Some(WebGpuObject::TextureView(ds_view)) = webgpu_obj(&ds_view_val) else {
                return Err(self.type_error("depthStencilAttachment.view must be a GPUTextureView"));
            };
            self.ensure_same_device(&enc.device, &ds_view.texture.device, "GPUTextureView")?;
            let depth_load_op = match self.get_property(&ds_val, "depthLoadOp")? {
                Value::Undefined => GpuDepthLoadOp::Load,
                v => {
                    let d_load_str = self.coerce_string(v)?;
                    match d_load_str.as_str() {
                        "load" => GpuDepthLoadOp::Load,
                        "clear" => {
                            let dc_val = self.get_property(&ds_val, "depthClearValue")?;
                            let val = self.coerce_number(dc_val)? as f32;
                            GpuDepthLoadOp::Clear(val)
                        }
                        other => {
                            return Err(self.type_error(format!("Invalid depthLoadOp '{other}'")));
                        }
                    }
                }
            };
            let depth_store_op = match self.get_property(&ds_val, "depthStoreOp")? {
                Value::Undefined => GpuStoreOp::Store,
                v => {
                    let d_store_str = self.coerce_string(v)?;
                    match d_store_str.as_str() {
                        "store" => GpuStoreOp::Store,
                        "discard" => GpuStoreOp::Discard,
                        other => {
                            return Err(self.type_error(format!("Invalid depthStoreOp '{other}'")));
                        }
                    }
                }
            };
            let stencil_load_op = match self.get_property(&ds_val, "stencilLoadOp")? {
                Value::Undefined => None,
                v => {
                    let s_load_str = self.coerce_string(v)?;
                    Some(match s_load_str.as_str() {
                        "load" => GpuStencilLoadOp::Load,
                        "clear" => {
                            let sc_val = self.get_property(&ds_val, "stencilClearValue")?;
                            let val = match sc_val {
                                Value::Undefined => 0,
                                v => self.coerce_uint32(v)?,
                            };
                            GpuStencilLoadOp::Clear(val)
                        }
                        other => {
                            return Err(self.type_error(format!("Invalid stencilLoadOp '{other}'")));
                        }
                    })
                }
            };
            let stencil_store_op = match self.get_property(&ds_val, "stencilStoreOp")? {
                Value::Undefined => None,
                v => {
                    let s_store_str = self.coerce_string(v)?;
                    Some(match s_store_str.as_str() {
                        "store" => GpuStoreOp::Store,
                        "discard" => GpuStoreOp::Discard,
                        other => {
                            return Err(
                                self.type_error(format!("Invalid stencilStoreOp '{other}'"))
                            );
                        }
                    })
                }
            };
            if let Value::Object(obj) = ds_view_val {
                held.push(obj);
            }
            Some(GpuRenderPassDepthStencilExAttachment {
                texture: ds_view.texture.handle,
                depth_load_op,
                depth_store_op,
                stencil_load_op,
                stencil_store_op,
            })
        };
        let occ_val = self.get_property(&first, "occlusionQuerySet")?;
        let occlusion_query_set = if matches!(occ_val, Value::Undefined | Value::Null) {
            None
        } else {
            let Some(WebGpuObject::QuerySet(qs)) = webgpu_obj(&occ_val) else {
                return Err(self.type_error("occlusionQuerySet must be a GPUQuerySet"));
            };
            self.ensure_same_device(&enc.device, &qs.device, "GPUQuerySet")?;
            if qs.destroyed.get() {
                return Err(
                    self.throw_value(dom_exception("OperationError", "GPUQuerySet is destroyed"))
                );
            }
            if qs.handle.query_type() != GpuQueryType::Occlusion {
                return Err(self.throw_value(dom_exception(
                    "OperationError",
                    "occlusionQuerySet must have type 'occlusion'",
                )));
            }
            Some(qs)
        };
        {
            let mut inner = enc.inner.borrow_mut();
            if inner.finished || inner.active_pass {
                return Err(self.throw_value(dom_exception(
                    "OperationError",
                    "GPUCommandEncoder is finished or has an active pass",
                )));
            }
            inner.active_pass = true;
            inner.held_objects.extend(held);
            if let Value::Object(obj) = &occ_val {
                inner.held_objects.push(obj.clone());
            }
        }
        let pass = Rc::new(GpuRenderPassState {
            encoder: enc,
            color_attachments,
            depth_stencil,
            occlusion_query_set,
            inner: RefCell::new(GpuRenderPassInner {
                label,
                ended: false,
                active_occlusion: false,
                ops: Vec::new(),
            }),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.render_pass_encoder,
            WebGpuObject::RenderPassEncoder(pass),
        );
        Ok(Value::Object(obj))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_encoder_copy(
        &mut self,
        member: &WebGpuMember,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        match member {
            M::EncoderCopyBufferToBuffer => {
                self.webgpu_copy_buffer_to_buffer(enc, first, arguments)
            }
            M::EncoderCopyTextureToBuffer => {
                self.webgpu_copy_texture_to_buffer(enc, first, arguments)
            }
            M::EncoderCopyBufferToTexture => {
                self.webgpu_copy_buffer_to_texture(enc, first, arguments)
            }
            M::EncoderCopyTextureToTexture => {
                self.webgpu_copy_texture_to_texture(enc, first, arguments)
            }
            _ => unreachable!(),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_copy_buffer_to_buffer(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        let Some(WebGpuObject::Buffer(src)) = webgpu_obj(&first) else {
            return Err(self.type_error("copyBufferToBuffer source must be a GPUBuffer"));
        };
        self.ensure_same_device(&enc.device, &src.device, "GPUBuffer")?;
        let src_offset =
            self.coerce_number(arguments.get(1).cloned().unwrap_or(Value::Number(0.0)))? as u64;
        let dst_val = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        let Some(WebGpuObject::Buffer(dst)) = webgpu_obj(&dst_val) else {
            return Err(self.type_error("copyBufferToBuffer dest must be a GPUBuffer"));
        };
        self.ensure_same_device(&enc.device, &dst.device, "GPUBuffer")?;
        let dst_offset =
            self.coerce_number(arguments.get(3).cloned().unwrap_or(Value::Number(0.0)))? as u64;
        let size =
            self.coerce_number(arguments.get(4).cloned().unwrap_or(Value::Number(0.0)))? as u64;
        let mut inner = enc.inner.borrow_mut();
        if inner.finished || inner.active_pass {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPUCommandEncoder is not open",
            )));
        }
        if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
            return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
        }
        inner.commands.push(RecordedCommand::CopyBufferToBuffer {
            src: src.handle,
            src_offset,
            dst: dst.handle,
            dst_offset,
            size,
        });
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_copy_texture_to_buffer(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if is_primitive(&first) {
            return Err(self.type_error("copyTextureToBuffer requires source object"));
        }
        let src_tex_val = self.get_property(&first, "texture")?;
        let Some(WebGpuObject::Texture(src)) = webgpu_obj(&src_tex_val) else {
            return Err(self.type_error("copyTextureToBuffer source requires a GPUTexture"));
        };
        self.ensure_same_device(&enc.device, &src.device, "GPUTexture")?;
        let mip_level = match self.get_property(&first, "mipLevel")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let origin_val = self.get_property(&first, "origin")?;
        let origin = self.parse_origin_3d(&origin_val)?;
        let dst_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        if is_primitive(&dst_val) {
            return Err(self.type_error("copyTextureToBuffer requires destination object"));
        }
        let dst_buf_val = self.get_property(&dst_val, "buffer")?;
        let Some(WebGpuObject::Buffer(dst)) = webgpu_obj(&dst_buf_val) else {
            return Err(self.type_error("copyTextureToBuffer destination requires a GPUBuffer"));
        };
        self.ensure_same_device(&enc.device, &dst.device, "GPUBuffer")?;
        let offset = match self.get_property(&dst_val, "offset")? {
            Value::Undefined => 0u64,
            v => self.coerce_number(v)?.max(0.0) as u64,
        };
        let bytes_per_row = match self.get_property(&dst_val, "bytesPerRow")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let rows_per_image = match self.get_property(&dst_val, "rowsPerImage")? {
            Value::Undefined => None,
            v => Some(self.coerce_uint32(v)?),
        };
        let size_arg = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        let size = if matches!(size_arg, Value::Undefined | Value::Null) {
            let (mw, mh, md) = src.handle.mip_size_3d(mip_level);
            GpuExtent3d {
                width: mw,
                height: mh,
                depth_or_array_layers: md.max(1),
            }
        } else {
            self.parse_extent_3d(&size_arg)?
        };
        let mut inner = enc.inner.borrow_mut();
        if inner.finished || inner.active_pass {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPUCommandEncoder is not open",
            )));
        }
        if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
            return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
        }
        inner.commands.push(RecordedCommand::CopyTextureToBuffer {
            src: GpuTexelCopyTextureInfo {
                texture: src.handle,
                mip_level,
                origin,
            },
            dst: dst.handle,
            layout: GpuTexelCopyBufferLayout {
                offset,
                bytes_per_row,
                rows_per_image,
            },
            size,
        });
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_copy_buffer_to_texture(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if is_primitive(&first) {
            return Err(self.type_error("copyBufferToTexture requires source object"));
        }
        let src_buf_val = self.get_property(&first, "buffer")?;
        let Some(WebGpuObject::Buffer(src)) = webgpu_obj(&src_buf_val) else {
            return Err(self.type_error("copyBufferToTexture source requires a GPUBuffer"));
        };
        self.ensure_same_device(&enc.device, &src.device, "GPUBuffer")?;
        let offset = match self.get_property(&first, "offset")? {
            Value::Undefined => 0u64,
            v => self.coerce_number(v)?.max(0.0) as u64,
        };
        let bytes_per_row = match self.get_property(&first, "bytesPerRow")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let rows_per_image = match self.get_property(&first, "rowsPerImage")? {
            Value::Undefined => None,
            v => Some(self.coerce_uint32(v)?),
        };
        let dst_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        if is_primitive(&dst_val) {
            return Err(self.type_error("copyBufferToTexture requires destination object"));
        }
        let dst_tex_val = self.get_property(&dst_val, "texture")?;
        let Some(WebGpuObject::Texture(dst)) = webgpu_obj(&dst_tex_val) else {
            return Err(self.type_error("copyBufferToTexture destination requires a GPUTexture"));
        };
        self.ensure_same_device(&enc.device, &dst.device, "GPUTexture")?;
        let mip_level = match self.get_property(&dst_val, "mipLevel")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let origin_val = self.get_property(&dst_val, "origin")?;
        let origin = self.parse_origin_3d(&origin_val)?;
        let size_arg = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        let size = if matches!(size_arg, Value::Undefined | Value::Null) {
            let (mw, mh, md) = dst.handle.mip_size_3d(mip_level);
            GpuExtent3d {
                width: mw,
                height: mh,
                depth_or_array_layers: md.max(1),
            }
        } else {
            self.parse_extent_3d(&size_arg)?
        };
        let mut inner = enc.inner.borrow_mut();
        if inner.finished || inner.active_pass {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPUCommandEncoder is not open",
            )));
        }
        if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
            return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
        }
        inner.commands.push(RecordedCommand::CopyBufferToTexture {
            src: src.handle,
            layout: GpuTexelCopyBufferLayout {
                offset,
                bytes_per_row,
                rows_per_image,
            },
            dst: GpuTexelCopyTextureInfo {
                texture: dst.handle,
                mip_level,
                origin,
            },
            size,
        });
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_copy_texture_to_texture(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        if is_primitive(&first) {
            return Err(self.type_error("copyTextureToTexture requires source object"));
        }
        let src_tex_val = self.get_property(&first, "texture")?;
        let Some(WebGpuObject::Texture(src)) = webgpu_obj(&src_tex_val) else {
            return Err(self.type_error("copyTextureToTexture source requires a GPUTexture"));
        };
        self.ensure_same_device(&enc.device, &src.device, "GPUTexture")?;
        let src_mip = match self.get_property(&first, "mipLevel")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let src_origin_val = self.get_property(&first, "origin")?;
        let src_origin = self.parse_origin_3d(&src_origin_val)?;
        let dst_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        if is_primitive(&dst_val) {
            return Err(self.type_error("copyTextureToTexture requires destination object"));
        }
        let dst_tex_val = self.get_property(&dst_val, "texture")?;
        let Some(WebGpuObject::Texture(dst)) = webgpu_obj(&dst_tex_val) else {
            return Err(self.type_error("copyTextureToTexture destination requires a GPUTexture"));
        };
        self.ensure_same_device(&enc.device, &dst.device, "GPUTexture")?;
        let dst_mip = match self.get_property(&dst_val, "mipLevel")? {
            Value::Undefined => 0,
            v => self.coerce_uint32(v)?,
        };
        let dst_origin_val = self.get_property(&dst_val, "origin")?;
        let dst_origin = self.parse_origin_3d(&dst_origin_val)?;
        let size_arg = arguments.get(2).cloned().unwrap_or(Value::Undefined);
        let size = self.parse_extent_3d(&size_arg)?;
        let mut inner = enc.inner.borrow_mut();
        if inner.finished || inner.active_pass {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPUCommandEncoder is not open",
            )));
        }
        if inner.commands.len() >= MAX_COMMANDS_PER_ENCODER {
            return Err(self.range_error("GPUCommandEncoder command limit exceeded"));
        }
        if let Value::Object(obj) = src_tex_val {
            inner.held_objects.push(obj);
        }
        if let Value::Object(obj) = dst_tex_val {
            inner.held_objects.push(obj);
        }
        inner.commands.push(RecordedCommand::CopyTextureToTexture {
            src: GpuTexelCopyTextureInfo {
                texture: src.handle,
                mip_level: src_mip,
                origin: src_origin,
            },
            dst: GpuTexelCopyTextureInfo {
                texture: dst.handle,
                mip_level: dst_mip,
                origin: dst_origin,
            },
            size,
        });
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn webgpu_encoder_finish(
        &mut self,
        enc: Rc<GpuCommandEncoderState>,
        first: Value,
    ) -> Result<Value, ScriptError> {
        let label = self.opt_label(&first)?;
        let (commands, error, held_objects) = {
            let mut inner = enc.inner.borrow_mut();
            if inner.finished {
                return Err(self.throw_value(dom_exception(
                    "OperationError",
                    "GPUCommandEncoder already finished",
                )));
            }
            if inner.active_pass {
                inner.error = Some("GPUCommandEncoder finished with an open pass".into());
            }
            inner.finished = true;
            (
                std::mem::take(&mut inner.commands),
                inner.error.take(),
                std::mem::take(&mut inner.held_objects),
            )
        };
        let host_cb = if error.is_none() {
            let mut host_enc = enc.device.device.create_command_encoder();
            for cmd in commands {
                match cmd {
                    RecordedCommand::ComputePass(ops) => {
                        let mut pass = host_enc.begin_compute_pass();
                        for op in ops {
                            match op {
                                RecordedComputeOp::SetPipeline(p) => pass.set_pipeline(p),
                                RecordedComputeOp::SetBindGroup(idx, bg) => {
                                    pass.set_bind_group(idx, bg)
                                }
                                RecordedComputeOp::Dispatch([x, y, z]) => {
                                    pass.dispatch_workgroups(x, y, z)
                                }
                                RecordedComputeOp::DispatchIndirect(b, off) => {
                                    pass.dispatch_workgroups_indirect(b, off)
                                }
                            }
                        }
                    }
                    RecordedCommand::RenderPass {
                        color_attachments,
                        depth_stencil,
                        ops,
                    } => {
                        let mut pass = host_enc.begin_render_pass_ex(GpuRenderPassDescriptor {
                            color_attachments,
                            depth_stencil_attachment: depth_stencil,
                        });
                        for op in ops {
                            match op {
                                RecordedRenderOp::SetPipeline(p) => pass.set_pipeline(p),
                                RecordedRenderOp::SetBindGroup(idx, bg) => {
                                    pass.set_bind_group(idx, bg)
                                }
                                RecordedRenderOp::SetVertexBuffer(b, off) => {
                                    pass.set_vertex_buffer(b, off)
                                }
                                RecordedRenderOp::SetIndexBuffer(b, fmt, off) => {
                                    pass.set_index_buffer(b, fmt, off)
                                }
                                RecordedRenderOp::SetViewport([x, y, w, h]) => {
                                    pass.set_viewport(x, y, w, h)
                                }
                                RecordedRenderOp::SetScissor([x, y, w, h]) => {
                                    pass.set_scissor_rect(x, y, w, h)
                                }
                                RecordedRenderOp::SetStencilReference(r) => {
                                    pass.set_stencil_reference(r)
                                }
                                RecordedRenderOp::BeginOcclusionQuery(qs, idx) => {
                                    pass.begin_occlusion_query(qs, idx)
                                }
                                RecordedRenderOp::EndOcclusionQuery => pass.end_occlusion_query(),
                                RecordedRenderOp::Draw(vc, fv) => pass.draw(vc, fv),
                                RecordedRenderOp::DrawIndexed(ic, fi, bv) => {
                                    pass.draw_indexed(ic, fi, bv)
                                }
                                RecordedRenderOp::DrawIndirect(b, off) => {
                                    pass.draw_indirect(b, off)
                                }
                                RecordedRenderOp::DrawIndexedIndirect(b, off) => {
                                    pass.draw_indexed_indirect(b, off)
                                }
                            }
                        }
                    }
                    RecordedCommand::CopyBufferToBuffer {
                        src,
                        src_offset,
                        dst,
                        dst_offset,
                        size,
                    } => host_enc.copy_buffer_to_buffer(src, src_offset, dst, dst_offset, size),
                    RecordedCommand::CopyTextureToBuffer {
                        src,
                        dst,
                        layout,
                        size,
                    } => host_enc.copy_texture_to_buffer_ex(src, dst, layout, size),
                    RecordedCommand::CopyBufferToTexture {
                        src,
                        layout,
                        dst,
                        size,
                    } => host_enc.copy_buffer_to_texture_ex(src, layout, dst, size),
                    RecordedCommand::CopyTextureToTexture { src, dst, size } => {
                        host_enc.copy_texture_to_texture(src, dst, size)
                    }
                    RecordedCommand::WriteTimestamp {
                        query_set,
                        query_index,
                    } => host_enc.write_timestamp(query_set, query_index),
                    RecordedCommand::ResolveQuerySet {
                        query_set,
                        first_query,
                        query_count,
                        destination,
                        destination_offset,
                    } => host_enc.resolve_query_set(
                        query_set,
                        first_query,
                        query_count,
                        destination,
                        destination_offset,
                    ),
                }
            }
            Some(host_enc.finish())
        } else {
            None
        };
        let cb = Rc::new(GpuCommandBufferState {
            device: enc.device.clone(),
            inner: RefCell::new(GpuCommandBufferInner {
                label,
                buffer: host_cb,
                error,
                held_objects,
            }),
        });
        let obj = self.new_webgpu_object(
            &self.intrinsics.webgpu.command_buffer,
            WebGpuObject::CommandBuffer(cb),
        );
        Ok(Value::Object(obj))
    }

    fn parse_gpu_color(&mut self, value: &Value) -> Result<[f32; 4], ScriptError> {
        if is_primitive(value) {
            return Ok([0.0, 0.0, 0.0, 0.0]);
        }
        if matches!(value, Value::Array(_)) {
            let r_val = self.get_index(value, Value::Number(0.0))?;
            let g_val = self.get_index(value, Value::Number(1.0))?;
            let b_val = self.get_index(value, Value::Number(2.0))?;
            let a_val = self.get_index(value, Value::Number(3.0))?;
            let r = self.coerce_number(r_val)? as f32;
            let g = self.coerce_number(g_val)? as f32;
            let b = self.coerce_number(b_val)? as f32;
            let a = self.coerce_number(a_val)? as f32;
            return Ok([r, g, b, a]);
        }
        let r_val = self.get_property(value, "r")?;
        let g_val = self.get_property(value, "g")?;
        let b_val = self.get_property(value, "b")?;
        let a_val = self.get_property(value, "a")?;
        let r = self.coerce_number(r_val)? as f32;
        let g = self.coerce_number(g_val)? as f32;
        let b = self.coerce_number(b_val)? as f32;
        let a = self.coerce_number(a_val)? as f32;
        Ok([r, g, b, a])
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn parse_indirect_call(
        &mut self,
        encoder: &Rc<GpuCommandEncoderState>,
        arguments: &[Value],
        method_name: &str,
    ) -> Result<(GpuBuffer, u64), ScriptError> {
        let buf_val = arguments.first().cloned().unwrap_or(Value::Undefined);
        let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&buf_val) else {
            return Err(self.type_error(format!("{method_name} requires a GPUBuffer")));
        };
        self.ensure_same_device(&encoder.device, &buf.device, "GPUBuffer")?;
        if buf.inner.borrow().destroyed {
            return Err(self.throw_value(dom_exception("OperationError", "GPUBuffer is destroyed")));
        }
        if (buf.js_usage & GpuBufferUsage::INDIRECT.bits()) == 0 {
            let msg = format!("{method_name} buffer missing INDIRECT usage");
            encoder
                .device
                .record_error(ErrorFilter::Validation, msg.clone());
            return Err(self.throw_value(dom_exception("OperationError", &msg)));
        }
        let off_f = self.coerce_number(arguments.get(1).cloned().unwrap_or(Value::Number(0.0)))?;
        if !off_f.is_finite() || off_f < 0.0 {
            return Err(self.range_error("indirectOffset out of range"));
        }
        let offset = off_f as u64;
        if !offset.is_multiple_of(4) {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "indirectOffset must be a multiple of 4",
            )));
        }
        if let Value::Object(obj) = &buf_val {
            encoder.inner.borrow_mut().held_objects.push(obj.clone());
        }
        Ok((buf.handle, offset))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_compute_pass(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::ComputePassEncoder(pass)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let mut inner = pass.inner.borrow_mut();
        if inner.ended {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPUComputePassEncoder already ended",
            )));
        }
        match member {
            M::ComputePassSetPipeline => {
                let arg = arguments.first().cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::ComputePipeline(p)) = webgpu_obj(&arg) else {
                    return Err(self.type_error("setPipeline requires a GPUComputePipeline"));
                };
                self.ensure_same_device(&pass.encoder.device, &p.device, "GPUComputePipeline")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedComputeOp::SetPipeline(p.handle));
                }
            }
            M::ComputePassSetBindGroup => {
                let idx =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let bg_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::BindGroup(bg)) = webgpu_obj(&bg_val) else {
                    return Err(self.type_error("setBindGroup requires a GPUBindGroup"));
                };
                self.ensure_same_device(&pass.encoder.device, &bg.device, "GPUBindGroup")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedComputeOp::SetBindGroup(idx, bg.handle));
                }
            }
            M::ComputePassDispatchWorkgroups => {
                let x =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let y = match arguments.get(1) {
                    None | Some(Value::Undefined) => 1,
                    Some(v) => self.coerce_uint32(v.clone())?,
                };
                let z = match arguments.get(2) {
                    None | Some(Value::Undefined) => 1,
                    Some(v) => self.coerce_uint32(v.clone())?,
                };
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedComputeOp::Dispatch([x, y, z]));
                }
            }
            M::ComputePassDispatchWorkgroupsIndirect => {
                let (handle, offset) = self.parse_indirect_call(
                    &pass.encoder,
                    arguments,
                    "dispatchWorkgroupsIndirect",
                )?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedComputeOp::DispatchIndirect(handle, offset));
                }
            }
            M::ComputePassEnd => {
                inner.ended = true;
                let ops = std::mem::take(&mut inner.ops);
                drop(inner);
                let mut enc = pass.encoder.inner.borrow_mut();
                enc.active_pass = false;
                if enc.commands.len() < MAX_COMMANDS_PER_ENCODER {
                    enc.commands.push(RecordedCommand::ComputePass(ops));
                }
            }
            _ => unreachable!(),
        }
        Ok(Value::Undefined)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn call_webgpu_render_pass(
        &mut self,
        member: &WebGpuMember,
        this: Value,
        arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        use WebGpuMember as M;
        let Some(WebGpuObject::RenderPassEncoder(pass)) = webgpu_obj(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let mut inner = pass.inner.borrow_mut();
        if inner.ended {
            return Err(self.throw_value(dom_exception(
                "OperationError",
                "GPURenderPassEncoder already ended",
            )));
        }
        match member {
            M::RenderPassSetPipeline => {
                let arg = arguments.first().cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::RenderPipeline(p)) = webgpu_obj(&arg) else {
                    return Err(self.type_error("setPipeline requires a GPURenderPipeline"));
                };
                self.ensure_same_device(&pass.encoder.device, &p.device, "GPURenderPipeline")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::SetPipeline(p.handle));
                }
            }
            M::RenderPassSetBindGroup => {
                let idx =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let bg_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::BindGroup(bg)) = webgpu_obj(&bg_val) else {
                    return Err(self.type_error("setBindGroup requires a GPUBindGroup"));
                };
                self.ensure_same_device(&pass.encoder.device, &bg.device, "GPUBindGroup")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::SetBindGroup(idx, bg.handle));
                }
            }
            M::RenderPassSetVertexBuffer => {
                let _slot =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Number(0.0)))?;
                let buf_val = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&buf_val) else {
                    return Err(self.type_error("setVertexBuffer requires a GPUBuffer"));
                };
                self.ensure_same_device(&pass.encoder.device, &buf.device, "GPUBuffer")?;
                let offset = match arguments.get(2) {
                    None | Some(Value::Undefined) => 0u64,
                    Some(v) => self.coerce_number(v.clone())?.max(0.0) as u64,
                };
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::SetVertexBuffer(buf.handle, offset));
                }
            }
            M::RenderPassSetIndexBuffer => {
                let buf_val = arguments.first().cloned().unwrap_or(Value::Undefined);
                let Some(WebGpuObject::Buffer(buf)) = webgpu_obj(&buf_val) else {
                    return Err(self.type_error("setIndexBuffer requires a GPUBuffer"));
                };
                self.ensure_same_device(&pass.encoder.device, &buf.device, "GPUBuffer")?;
                let fmt_str =
                    self.coerce_string(arguments.get(1).cloned().unwrap_or(Value::Undefined))?;
                let fmt = match fmt_str.as_str() {
                    "uint16" => GpuIndexFormat::Uint16,
                    "uint32" => GpuIndexFormat::Uint32,
                    other => {
                        return Err(self.type_error(format!("Invalid GPUIndexFormat '{other}'")));
                    }
                };
                let offset = match arguments.get(2) {
                    None | Some(Value::Undefined) => 0u64,
                    Some(v) => self.coerce_number(v.clone())?.max(0.0) as u64,
                };
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::SetIndexBuffer(buf.handle, fmt, offset));
                }
            }
            M::RenderPassSetViewport => {
                let x = self
                    .coerce_number(arguments.first().cloned().unwrap_or(Value::Number(0.0)))?
                    as f32;
                let y = self
                    .coerce_number(arguments.get(1).cloned().unwrap_or(Value::Number(0.0)))?
                    as f32;
                let w = self
                    .coerce_number(arguments.get(2).cloned().unwrap_or(Value::Number(0.0)))?
                    as f32;
                let h = self
                    .coerce_number(arguments.get(3).cloned().unwrap_or(Value::Number(0.0)))?
                    as f32;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::SetViewport([x, y, w, h]));
                }
            }
            M::RenderPassSetScissorRect => {
                let x =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Number(0.0)))?;
                let y =
                    self.coerce_uint32(arguments.get(1).cloned().unwrap_or(Value::Number(0.0)))?;
                let w =
                    self.coerce_uint32(arguments.get(2).cloned().unwrap_or(Value::Number(0.0)))?;
                let h =
                    self.coerce_uint32(arguments.get(3).cloned().unwrap_or(Value::Number(0.0)))?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::SetScissor([x, y, w, h]));
                }
            }
            M::RenderPassSetStencilReference => {
                let reference =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Number(0.0)))?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::SetStencilReference(reference));
                }
            }
            M::RenderPassDraw => {
                let vertex_count =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let first_vertex = match arguments.get(2) {
                    None | Some(Value::Undefined) => 0,
                    Some(v) => self.coerce_uint32(v.clone())?,
                };
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::Draw(vertex_count, first_vertex));
                }
            }
            M::RenderPassDrawIndexed => {
                let index_count =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                let first_index = match arguments.get(2) {
                    None | Some(Value::Undefined) => 0,
                    Some(v) => self.coerce_uint32(v.clone())?,
                };
                let base_vertex = match arguments.get(3) {
                    None | Some(Value::Undefined) => 0,
                    Some(v) => super::operations::to_int32_number(self.coerce_number(v.clone())?),
                };
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::DrawIndexed(
                        index_count,
                        first_index,
                        base_vertex,
                    ));
                }
            }
            M::RenderPassBeginOcclusionQuery => {
                let Some(qs) = &pass.occlusion_query_set else {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "beginOcclusionQuery requires occlusionQuerySet on render pass",
                    )));
                };
                if inner.active_occlusion {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "occlusion query already active on render pass",
                    )));
                }
                let query_index =
                    self.coerce_uint32(arguments.first().cloned().unwrap_or(Value::Undefined))?;
                if query_index >= qs.handle.count() {
                    return Err(self.range_error("beginOcclusionQuery queryIndex out of bounds"));
                }
                inner.active_occlusion = true;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::BeginOcclusionQuery(
                        qs.handle,
                        query_index,
                    ));
                }
            }
            M::RenderPassEndOcclusionQuery => {
                if !inner.active_occlusion {
                    return Err(self.throw_value(dom_exception(
                        "OperationError",
                        "no active occlusion query on render pass",
                    )));
                }
                inner.active_occlusion = false;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner.ops.push(RecordedRenderOp::EndOcclusionQuery);
                }
            }
            M::RenderPassDrawIndirect => {
                let (handle, offset) =
                    self.parse_indirect_call(&pass.encoder, arguments, "drawIndirect")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::DrawIndirect(handle, offset));
                }
            }
            M::RenderPassDrawIndexedIndirect => {
                let (handle, offset) =
                    self.parse_indirect_call(&pass.encoder, arguments, "drawIndexedIndirect")?;
                if inner.ops.len() < MAX_PASS_OPS {
                    inner
                        .ops
                        .push(RecordedRenderOp::DrawIndexedIndirect(handle, offset));
                }
            }
            M::RenderPassEnd => {
                let unclosed_query = inner.active_occlusion;
                inner.active_occlusion = false;
                inner.ended = true;
                let ops = std::mem::take(&mut inner.ops);
                drop(inner);
                let mut enc = pass.encoder.inner.borrow_mut();
                enc.active_pass = false;
                if unclosed_query && enc.error.is_none() {
                    enc.error = Some("render pass ended with active occlusion query".to_string());
                }
                if enc.commands.len() < MAX_COMMANDS_PER_ENCODER {
                    enc.commands.push(RecordedCommand::RenderPass {
                        color_attachments: pass.color_attachments.clone(),
                        depth_stencil: pass.depth_stencil,
                        ops,
                    });
                }
            }
            _ => unreachable!(),
        }
        Ok(Value::Undefined)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_webgpu_context_frees_with_a_detached_canvas_and_lives_while_either_is_held() {
        let document = crate::dom::Document::parse("<html><body></body></html>").unwrap();
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r#"
                for (let i = 0; i < 3; i++) document.createElement("canvas").getContext("webgpu");
                globalThis.context = document.createElement("canvas").getContext("webgpu");
                context.mark = 1;
                globalThis.canvas = document.createElement("canvas");
                canvas.getContext("webgpu").mark = 2;
                const shown = document.createElement("canvas");
                document.body.append(shown);
                shown.getContext("webgpu").mark = 3;
                "#,
            )
            .unwrap();
        for _ in 0..2 {
            runtime.collect_garbage();
            runtime.collect_detached_nodes();
        }
        assert_eq!(runtime.webgpu_contexts.len(), 3);
        runtime
            .execute(
                r#"
                document.body.title = [context.canvas.getContext("webgpu").mark,
                    canvas.getContext("webgpu").mark,
                    document.querySelector("canvas").getContext("webgpu").mark].join(" ");
                "#,
            )
            .unwrap();
        let body = document.borrow().body().unwrap();
        assert_eq!(document.borrow().attribute(body, "title").unwrap(), "1 2 3");
    }

    #[test]
    fn webgpu_gc_traces_device_queue_lost_and_pending_map_async() {
        let document =
            crate::dom::Document::parse("<p id='out'></p>").expect("document should parse");
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime
            .execute(
                r#"
                globalThis.log = [];
                (async () => {
                  const adapter = await navigator.gpu.requestAdapter({ powerPreference: "software" });
                  const device = await adapter.requestDevice();
                  const lost = device.lost;
                  const buf = device.createBuffer({
                    size: 16,
                    usage: GPUBufferUsage.MAP_WRITE | GPUBufferUsage.COPY_SRC,
                  });
                  await buf.mapAsync(GPUMapMode.WRITE);
                  new Uint32Array(buf.getMappedRange()).set([1, 2, 3, 4]);
                  buf.unmap();
                  const read = device.createBuffer({
                    size: 16,
                    usage: GPUBufferUsage.COPY_DST | GPUBufferUsage.MAP_READ,
                  });
                  const enc = device.createCommandEncoder();
                  enc.copyBufferToBuffer(buf, 0, read, 0, 16);
                  device.queue.submit([enc.finish()]);
                  globalThis.pending = read.mapAsync(GPUMapMode.READ).then(() => {
                    const arr = Array.from(new Uint32Array(read.getMappedRange()));
                    read.unmap();
                    log.push(arr.join(","));
                  });
                  globalThis.dev = device;
                  globalThis.lostP = lost;
                })();
                "#,
            )
            .expect("setup runs");
        runtime.collect_garbage();
        runtime
            .execute(
                r#"
                (async () => {
                  await globalThis.pending;
                  globalThis.dev.destroy();
                  const info = await globalThis.lostP;
                  log.push(info.reason);
                  console.log(log.join("|"));
                })();
                "#,
            )
            .expect("finish runs");
        runtime.collect_garbage();
        assert_eq!(runtime.logs().join("\n"), "1,2,3,4|destroyed");
    }
}
