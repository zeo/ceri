// webgpu-ready host gpu abstraction backed by d3d11 (hardware or warp) on windows and a
// deterministic software backend everywhere else (and selectable explicitly for parity checks)

use std::collections::HashMap;
use std::ops::{BitOr, BitOrAssign};
use std::sync::{Arc, Mutex, PoisonError};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuBackendKind {
    D3d11Hardware,
    D3d11Warp,
    Software,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuPowerPreference {
    #[default]
    Default,
    LowPower,
    HighPerformance,
    Software,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuAdapterOptions {
    pub power_preference: GpuPowerPreference,
    pub force_fallback_adapter: bool,
}

impl GpuAdapterOptions {
    pub const fn warp() -> Self {
        Self {
            power_preference: GpuPowerPreference::Default,
            force_fallback_adapter: true,
        }
    }

    pub const fn software() -> Self {
        Self {
            power_preference: GpuPowerPreference::Software,
            force_fallback_adapter: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuAdapterInfo {
    pub name: String,
    pub vendor: String,
    pub backend: GpuBackendKind,
    pub is_fallback_adapter: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuLimits {
    pub max_buffer_size: u64,
    pub max_storage_buffer_binding_size: u64,
    pub max_uniform_buffer_binding_size: u64,
    pub max_texture_dimension_2d: u32,
    pub max_bind_groups: u32,
    pub max_bindings_per_bind_group: u32,
    pub max_compute_workgroup_size_x: u32,
    pub max_compute_workgroup_size_y: u32,
    pub max_compute_workgroup_size_z: u32,
    pub max_compute_invocations_per_workgroup: u32,
    pub max_compute_workgroups_per_dimension: u32,
    pub max_color_attachments: u32,
}

impl Default for GpuLimits {
    fn default() -> Self {
        Self {
            max_buffer_size: 256 * 1024 * 1024,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_uniform_buffer_binding_size: 64 * 1024,
            max_texture_dimension_2d: 8_192,
            max_bind_groups: 4,
            max_bindings_per_bind_group: 16,
            max_compute_workgroup_size_x: 256,
            max_compute_workgroup_size_y: 256,
            max_compute_workgroup_size_z: 64,
            max_compute_invocations_per_workgroup: 256,
            max_compute_workgroups_per_dimension: 65_535,
            max_color_attachments: 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuBufferUsage(u32);

impl GpuBufferUsage {
    pub const MAP_READ: Self = Self(1 << 0);
    pub const MAP_WRITE: Self = Self(1 << 1);
    pub const COPY_SRC: Self = Self(1 << 2);
    pub const COPY_DST: Self = Self(1 << 3);
    pub const INDEX: Self = Self(1 << 4);
    pub const VERTEX: Self = Self(1 << 5);
    pub const UNIFORM: Self = Self(1 << 6);
    pub const STORAGE: Self = Self(1 << 7);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for GpuBufferUsage {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for GpuBufferUsage {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuBufferDescriptor {
    pub label: Option<String>,
    pub size: u64,
    pub usage: GpuBufferUsage,
    pub mapped_at_creation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuBuffer {
    id: u64,
    size: u64,
    usage: GpuBufferUsage,
}

impl GpuBuffer {
    pub const fn id(self) -> u64 {
        self.id
    }

    pub const fn size(self) -> u64 {
        self.size
    }

    pub const fn usage(self) -> GpuBufferUsage {
        self.usage
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuTextureFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    R32Uint,
    R32Float,
    Depth24Plus,
    Depth32Float,
}

impl GpuTextureFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        4
    }

    pub const fn is_depth(self) -> bool {
        matches!(self, Self::Depth24Plus | Self::Depth32Float)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuIndexFormat {
    Uint16,
    Uint32,
}

impl GpuIndexFormat {
    pub const fn byte_size(self) -> usize {
        match self {
            Self::Uint16 => 2,
            Self::Uint32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCompareFunction {
    Never,
    #[default]
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuDepthStencilState {
    pub format: GpuTextureFormat,
    pub depth_write_enabled: bool,
    pub depth_compare: GpuCompareFunction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpuDepthLoadOp {
    Clear(f32),
    Load,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuRenderPassDepthStencilAttachment {
    pub texture: GpuTexture,
    pub depth_load_op: GpuDepthLoadOp,
    pub depth_store_op: GpuStoreOp,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuFilterMode {
    #[default]
    Nearest,
    Linear,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuAddressMode {
    #[default]
    ClampToEdge,
    Repeat,
    MirrorRepeat,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuSamplerDescriptor {
    pub label: Option<String>,
    pub mag_filter: GpuFilterMode,
    pub min_filter: GpuFilterMode,
    pub address_mode_u: GpuAddressMode,
    pub address_mode_v: GpuAddressMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuSampler(u64);

impl GpuSampler {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuTextureUsage(u32);

impl GpuTextureUsage {
    pub const COPY_SRC: Self = Self(1 << 0);
    pub const COPY_DST: Self = Self(1 << 1);
    pub const TEXTURE_BINDING: Self = Self(1 << 2);
    pub const STORAGE_BINDING: Self = Self(1 << 3);
    pub const RENDER_ATTACHMENT: Self = Self(1 << 4);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl BitOr for GpuTextureUsage {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for GpuTextureUsage {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureDimension {
    #[default]
    D2,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTextureDescriptor {
    pub label: Option<String>,
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub dimension: GpuTextureDimension,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuTexture {
    id: u64,
    width: u32,
    height: u32,
    format: GpuTextureFormat,
    usage: GpuTextureUsage,
}

impl GpuTexture {
    pub const fn id(self) -> u64 {
        self.id
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn format(self) -> GpuTextureFormat {
        self.format
    }

    pub const fn usage(self) -> GpuTextureUsage {
        self.usage
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuRenderProgram {
    FullscreenSolid([f32; 4]),
    FullscreenGradient {
        top_left: [f32; 4],
        bottom_right: [f32; 4],
    },
    // expects 24-byte vertices: [ndc_x, ndc_y, r, g, b, a]
    VertexColoredTriangles,
    // expects 28-byte vertices: [ndc_x, ndc_y, ndc_z, r, g, b, a] with ndc_z in 0..=1
    VertexColoredTriangles3d,
    // samples texture at group 0 binding 0 with optional sampler at binding 1
    TexturedQuad,
    // samples texture at group 0 binding 0 with optional sampler at binding 1 using scaled uvs
    TexturedQuadUv {
        uv_scale: [f32; 2],
        uv_offset: [f32; 2],
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum GpuShaderSource {
    Wgsl(String),
    Hlsl {
        source: String,
        entry_point: String,
        target: String,
    },
    Render(GpuRenderProgram),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuShaderModule(u64);

impl GpuShaderModule {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuBindingResource {
    Buffer {
        buffer: GpuBuffer,
        offset: u64,
        size: Option<u64>,
    },
    Texture(GpuTexture),
    Sampler(GpuSampler),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuBindGroupEntry {
    pub binding: u32,
    pub resource: GpuBindingResource,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuBindGroupDescriptor {
    pub label: Option<String>,
    pub entries: Vec<GpuBindGroupEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuBindGroup(u64);

impl GpuBindGroup {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuComputePipelineDescriptor {
    pub label: Option<String>,
    pub module: GpuShaderModule,
    pub entry_point: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuComputePipeline(u64);

impl GpuComputePipeline {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuPrimitiveTopology {
    #[default]
    TriangleList,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuBlendState {
    #[default]
    Replace,
    AlphaBlending,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpuLoadOp {
    Clear([f32; 4]),
    Load,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GpuStoreOp {
    #[default]
    Store,
    Discard,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuRenderPassColorAttachment {
    pub texture: GpuTexture,
    pub load_op: GpuLoadOp,
    pub store_op: GpuStoreOp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuRenderPipelineDescriptor {
    pub label: Option<String>,
    pub module: GpuShaderModule,
    pub vertex_entry: String,
    pub fragment_entry: String,
    pub target_format: GpuTextureFormat,
    pub topology: GpuPrimitiveTopology,
    pub blend: GpuBlendState,
    pub depth_stencil: Option<GpuDepthStencilState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuRenderPipeline(u64);

impl GpuRenderPipeline {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Debug)]
enum GpuCommand {
    ComputeDispatch {
        pipeline: GpuComputePipeline,
        bind_groups: Vec<(u32, GpuBindGroup)>,
        workgroups: [u32; 3],
    },
    RenderPass {
        attachment: GpuRenderPassColorAttachment,
        depth_stencil: Option<GpuRenderPassDepthStencilAttachment>,
        ops: Vec<RenderDrawOp>,
    },
    CopyBufferToBuffer {
        src: GpuBuffer,
        src_offset: u64,
        dst: GpuBuffer,
        dst_offset: u64,
        size: u64,
    },
    CopyTextureToBuffer {
        src: GpuTexture,
        dst: GpuBuffer,
        bytes_per_row: u32,
    },
    CopyBufferToTexture {
        src: GpuBuffer,
        bytes_per_row: u32,
        dst: GpuTexture,
    },
}

#[derive(Clone, Copy, Debug)]
enum RenderDrawKind {
    NonIndexed {
        vertex_count: u32,
        first_vertex: u32,
    },
    Indexed {
        index_count: u32,
        first_index: u32,
        base_vertex: i32,
    },
}

#[derive(Clone, Debug)]
struct RenderDrawOp {
    pipeline: GpuRenderPipeline,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
    index_buffer: Option<(GpuBuffer, GpuIndexFormat, u64)>,
    viewport: Option<[f32; 4]>,
    scissor: Option<[u32; 4]>,
    draw: RenderDrawKind,
}

#[derive(Clone, Debug, Default)]
pub struct GpuCommandBuffer {
    commands: Vec<GpuCommand>,
}

pub struct GpuCommandEncoder {
    commands: Vec<GpuCommand>,
}

impl GpuCommandEncoder {
    pub fn begin_compute_pass(&mut self) -> GpuComputePass<'_> {
        GpuComputePass {
            encoder: self,
            pipeline: None,
            bind_groups: Vec::new(),
        }
    }

    pub fn begin_render_pass(
        &mut self,
        attachment: GpuRenderPassColorAttachment,
    ) -> GpuRenderPass<'_> {
        self.begin_render_pass_with_depth(attachment, None)
    }

    pub fn begin_render_pass_with_depth(
        &mut self,
        attachment: GpuRenderPassColorAttachment,
        depth_stencil: Option<GpuRenderPassDepthStencilAttachment>,
    ) -> GpuRenderPass<'_> {
        GpuRenderPass {
            encoder: self,
            attachment,
            depth_stencil,
            pipeline: None,
            bind_groups: Vec::new(),
            vertex_buffer: None,
            index_buffer: None,
            viewport: None,
            scissor: None,
            ops: Vec::new(),
        }
    }

    pub fn copy_buffer_to_buffer(
        &mut self,
        src: GpuBuffer,
        src_offset: u64,
        dst: GpuBuffer,
        dst_offset: u64,
        size: u64,
    ) {
        self.commands.push(GpuCommand::CopyBufferToBuffer {
            src,
            src_offset,
            dst,
            dst_offset,
            size,
        });
    }

    pub fn copy_texture_to_buffer(&mut self, src: GpuTexture, dst: GpuBuffer, bytes_per_row: u32) {
        self.commands.push(GpuCommand::CopyTextureToBuffer {
            src,
            dst,
            bytes_per_row,
        });
    }

    pub fn copy_buffer_to_texture(&mut self, src: GpuBuffer, bytes_per_row: u32, dst: GpuTexture) {
        self.commands.push(GpuCommand::CopyBufferToTexture {
            src,
            bytes_per_row,
            dst,
        });
    }

    pub fn finish(self) -> GpuCommandBuffer {
        GpuCommandBuffer {
            commands: self.commands,
        }
    }
}

pub struct GpuComputePass<'a> {
    encoder: &'a mut GpuCommandEncoder,
    pipeline: Option<GpuComputePipeline>,
    bind_groups: Vec<(u32, GpuBindGroup)>,
}

impl GpuComputePass<'_> {
    pub fn set_pipeline(&mut self, pipeline: GpuComputePipeline) {
        self.pipeline = Some(pipeline);
    }

    pub fn set_bind_group(&mut self, group_index: u32, group: GpuBindGroup) {
        if let Some((_, existing)) = self
            .bind_groups
            .iter_mut()
            .find(|(idx, _)| *idx == group_index)
        {
            *existing = group;
        } else {
            self.bind_groups.push((group_index, group));
        }
    }

    pub fn dispatch_workgroups(&mut self, x: u32, y: u32, z: u32) {
        if let Some(pipeline) = self.pipeline {
            self.encoder.commands.push(GpuCommand::ComputeDispatch {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                workgroups: [x, y, z],
            });
        }
    }
}

pub struct GpuRenderPass<'a> {
    encoder: &'a mut GpuCommandEncoder,
    attachment: GpuRenderPassColorAttachment,
    depth_stencil: Option<GpuRenderPassDepthStencilAttachment>,
    pipeline: Option<GpuRenderPipeline>,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
    index_buffer: Option<(GpuBuffer, GpuIndexFormat, u64)>,
    viewport: Option<[f32; 4]>,
    scissor: Option<[u32; 4]>,
    ops: Vec<RenderDrawOp>,
}

impl GpuRenderPass<'_> {
    pub fn set_pipeline(&mut self, pipeline: GpuRenderPipeline) {
        self.pipeline = Some(pipeline);
    }

    pub fn set_bind_group(&mut self, group_index: u32, group: GpuBindGroup) {
        if let Some((_, existing)) = self
            .bind_groups
            .iter_mut()
            .find(|(idx, _)| *idx == group_index)
        {
            *existing = group;
        } else {
            self.bind_groups.push((group_index, group));
        }
    }

    pub fn set_vertex_buffer(&mut self, buffer: GpuBuffer, offset: u64) {
        self.vertex_buffer = Some((buffer, offset));
    }

    pub fn set_index_buffer(&mut self, buffer: GpuBuffer, format: GpuIndexFormat, offset: u64) {
        self.index_buffer = Some((buffer, format, offset));
    }

    pub fn set_viewport(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.viewport = Some([x, y, width, height]);
    }

    pub fn set_scissor_rect(&mut self, x: u32, y: u32, width: u32, height: u32) {
        self.scissor = Some([x, y, width, height]);
    }

    pub fn draw(&mut self, vertex_count: u32, first_vertex: u32) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: None,
                viewport: self.viewport,
                scissor: self.scissor,
                draw: RenderDrawKind::NonIndexed {
                    vertex_count,
                    first_vertex,
                },
            });
        }
    }

    pub fn draw_indexed(&mut self, index_count: u32, first_index: u32, base_vertex: i32) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: self.index_buffer,
                viewport: self.viewport,
                scissor: self.scissor,
                draw: RenderDrawKind::Indexed {
                    index_count,
                    first_index,
                    base_vertex,
                },
            });
        }
    }
}

impl Drop for GpuRenderPass<'_> {
    fn drop(&mut self) {
        let ops = std::mem::take(&mut self.ops);
        self.encoder.commands.push(GpuCommand::RenderPass {
            attachment: self.attachment,
            depth_stencil: self.depth_stencil,
            ops,
        });
    }
}

// wgsl compute/render subset ir lowered to hlsl 5.0 on d3d11 and interpreted on software
mod wgsl {
    pub(super) const MAX_UAV_SLOTS: u32 = 8;
    pub(super) const MAX_CB_SLOTS: u32 = 14;
    pub(super) const MAX_SRV_SLOTS: u32 = 16;
    const MAX_STRUCT_FIELDS: usize = 64;
    const MAX_WGSL_LOOP_STEPS: usize = 1_000_000;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum ScalarType {
        U32,
        F32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum LocalType {
        U32,
        F32,
        Bool,
        Vec2,
        Vec3,
        Vec4,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct StructDef {
        pub(super) name: String,
        pub(super) fields: Vec<(String, ScalarType)>,
    }

    impl StructDef {
        pub(super) fn field_offset_and_type(&self, field: &str) -> Option<(usize, ScalarType)> {
            self.fields
                .iter()
                .enumerate()
                .find(|(_, (name, _))| name == field)
                .map(|(idx, (_, ty))| (idx, *ty))
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) enum BindingKind {
        StorageRead(ScalarType),
        StorageReadWrite(ScalarType),
        UniformVec4(ScalarType),
        UniformStruct(StructDef),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct BindingDecl {
        pub(super) group: u32,
        pub(super) binding: u32,
        pub(super) name: String,
        pub(super) kind: BindingKind,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum UnaryOp {
        Neg,
        Not,
        BitNot,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BinaryOp {
        Add,
        Sub,
        Mul,
        Div,
        Rem,
        BitAnd,
        BitOr,
        BitXor,
        Shl,
        Shr,
        Lt,
        Le,
        Gt,
        Ge,
        Eq,
        Ne,
        And,
        Or,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BuiltinFn {
        Abs,
        Min,
        Max,
        Clamp,
        Sqrt,
        Sin,
        Cos,
        Floor,
        Ceil,
        Round,
        Fract,
        Mix,
        Step,
        Smoothstep,
        Pow,
        Dot,
        Length,
        Vec2,
        Vec3,
        Vec4,
    }

    impl BuiltinFn {
        fn parse(name: &str) -> Option<Self> {
            Some(match name {
                "abs" => Self::Abs,
                "min" => Self::Min,
                "max" => Self::Max,
                "clamp" => Self::Clamp,
                "sqrt" => Self::Sqrt,
                "sin" => Self::Sin,
                "cos" => Self::Cos,
                "floor" => Self::Floor,
                "ceil" => Self::Ceil,
                "round" => Self::Round,
                "fract" => Self::Fract,
                "mix" => Self::Mix,
                "step" => Self::Step,
                "smoothstep" => Self::Smoothstep,
                "pow" => Self::Pow,
                "dot" => Self::Dot,
                "length" => Self::Length,
                "vec2" => Self::Vec2,
                "vec3" => Self::Vec3,
                "vec4" => Self::Vec4,
                _ => return None,
            })
        }

        fn arg_range(self) -> (usize, usize) {
            match self {
                Self::Abs
                | Self::Sqrt
                | Self::Sin
                | Self::Cos
                | Self::Floor
                | Self::Ceil
                | Self::Round
                | Self::Fract
                | Self::Length => (1, 1),
                Self::Min | Self::Max | Self::Step | Self::Pow | Self::Dot => (2, 2),
                Self::Clamp | Self::Mix | Self::Smoothstep => (3, 3),
                Self::Vec2 => (1, 2),
                Self::Vec3 => (1, 3),
                Self::Vec4 => (1, 4),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum Expr {
        U32(u32),
        F32(f32),
        Bool(bool),
        Ident(String),
        Field {
            base: Box<Expr>,
            field: String,
        },
        Index {
            array: String,
            index: Box<Expr>,
        },
        ArrayLength(String),
        Cast {
            ty: ScalarType,
            expr: Box<Expr>,
        },
        Call {
            func: BuiltinFn,
            args: Vec<Expr>,
        },
        Unary {
            op: UnaryOp,
            expr: Box<Expr>,
        },
        Binary {
            op: BinaryOp,
            lhs: Box<Expr>,
            rhs: Box<Expr>,
        },
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct StoreIndexStmt {
        pub(super) array: String,
        pub(super) index: Expr,
        pub(super) value: Expr,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct IfStmt {
        pub(super) cond: Expr,
        pub(super) then_body: Vec<Stmt>,
        pub(super) else_body: Vec<Stmt>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct WhileStmt {
        pub(super) cond: Expr,
        pub(super) body: Vec<Stmt>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct ForStmt {
        pub(super) init: Option<Box<Stmt>>,
        pub(super) cond: Option<Expr>,
        pub(super) update: Option<Box<Stmt>>,
        pub(super) body: Vec<Stmt>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum Stmt {
        Let {
            name: String,
            ty: Option<LocalType>,
            value: Expr,
        },
        AssignVar {
            name: String,
            value: Expr,
        },
        StoreIndex(Box<StoreIndexStmt>),
        If(Box<IfStmt>),
        While(Box<WhileStmt>),
        For(Box<ForStmt>),
        Break,
        Continue,
        Return,
    }

    #[derive(Clone, Debug)]
    pub(super) struct ComputeKernel {
        pub(super) entry_point: String,
        pub(super) workgroup_size: [u32; 3],
        pub(super) gid_param: String,
        pub(super) bindings: Vec<BindingDecl>,
        pub(super) body: Vec<Stmt>,
    }

    #[derive(Clone, Debug)]
    pub(super) enum ParsedModule {
        Compute(ComputeKernel),
        RenderSolid {
            vertex_entry: String,
            fragment_entry: String,
            color: [f32; 4],
            uniform_binding: Option<(u32, u32)>,
        },
    }

    #[derive(Clone, Debug, PartialEq)]
    enum Token {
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
        Colon,
        Semi,
        Dot,
        Amp,
        Arrow,
        Eq,
        EqEq,
        Ne,
        Le,
        Ge,
        AndAnd,
        OrOr,
        Shl,
        Shr,
        Plus,
        Minus,
        Star,
        Slash,
        Percent,
        Pipe,
        Caret,
        Bang,
        Tilde,
        PlusEq,
        MinusEq,
        StarEq,
        SlashEq,
        PlusPlus,
        MinusMinus,
        Ident(String),
        Uint(u32),
        Float(f32),
    }

    fn lex(source: &str) -> Result<Vec<Token>, String> {
        let bytes = source.as_bytes();
        let mut i = 0usize;
        let mut out = Vec::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(Token::Ident(source[start..i].to_string()));
                continue;
            }
            if b.is_ascii_digit() {
                let start = i;
                if b == b'0' && matches!(bytes.get(i + 1), Some(b'x' | b'X')) {
                    i += 2;
                    let hex_start = i;
                    while i < bytes.len() && bytes[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                    let val = u32::from_str_radix(&source[hex_start..i], 16)
                        .map_err(|_| "invalid hex literal in wgsl".to_string())?;
                    if matches!(bytes.get(i), Some(b'u' | b'i')) {
                        i += 1;
                    }
                    out.push(Token::Uint(val));
                    continue;
                }
                let mut is_float = false;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let num_end = i;
                let suffix = bytes.get(i).copied();
                if matches!(suffix, Some(b'f')) {
                    is_float = true;
                    i += 1;
                } else if matches!(suffix, Some(b'u' | b'i')) {
                    i += 1;
                }
                if is_float {
                    let val: f32 = source[start..num_end]
                        .parse()
                        .map_err(|_| "invalid float literal in wgsl".to_string())?;
                    out.push(Token::Float(val));
                } else {
                    let val: u32 = source[start..num_end]
                        .parse()
                        .map_err(|_| "invalid integer literal in wgsl".to_string())?;
                    out.push(Token::Uint(val));
                }
                continue;
            }
            let two = bytes.get(i + 1).copied();
            let tok = match (b, two) {
                (b'-', Some(b'>')) => {
                    i += 2;
                    Token::Arrow
                }
                (b'=', Some(b'=')) => {
                    i += 2;
                    Token::EqEq
                }
                (b'!', Some(b'=')) => {
                    i += 2;
                    Token::Ne
                }
                (b'<', Some(b'=')) => {
                    i += 2;
                    Token::Le
                }
                (b'>', Some(b'=')) => {
                    i += 2;
                    Token::Ge
                }
                (b'&', Some(b'&')) => {
                    i += 2;
                    Token::AndAnd
                }
                (b'|', Some(b'|')) => {
                    i += 2;
                    Token::OrOr
                }
                (b'<', Some(b'<')) => {
                    i += 2;
                    Token::Shl
                }
                (b'>', Some(b'>')) => {
                    i += 2;
                    Token::Shr
                }
                (b'+', Some(b'+')) => {
                    i += 2;
                    Token::PlusPlus
                }
                (b'-', Some(b'-')) => {
                    i += 2;
                    Token::MinusMinus
                }
                (b'+', Some(b'=')) => {
                    i += 2;
                    Token::PlusEq
                }
                (b'-', Some(b'=')) => {
                    i += 2;
                    Token::MinusEq
                }
                (b'*', Some(b'=')) => {
                    i += 2;
                    Token::StarEq
                }
                (b'/', Some(b'=')) => {
                    i += 2;
                    Token::SlashEq
                }
                (b'@', _) => {
                    i += 1;
                    Token::At
                }
                (b'(', _) => {
                    i += 1;
                    Token::LParen
                }
                (b')', _) => {
                    i += 1;
                    Token::RParen
                }
                (b'{', _) => {
                    i += 1;
                    Token::LBrace
                }
                (b'}', _) => {
                    i += 1;
                    Token::RBrace
                }
                (b'[', _) => {
                    i += 1;
                    Token::LBracket
                }
                (b']', _) => {
                    i += 1;
                    Token::RBracket
                }
                (b'<', _) => {
                    i += 1;
                    Token::LAngle
                }
                (b'>', _) => {
                    i += 1;
                    Token::RAngle
                }
                (b',', _) => {
                    i += 1;
                    Token::Comma
                }
                (b':', _) => {
                    i += 1;
                    Token::Colon
                }
                (b';', _) => {
                    i += 1;
                    Token::Semi
                }
                (b'.', _) => {
                    i += 1;
                    Token::Dot
                }
                (b'&', _) => {
                    i += 1;
                    Token::Amp
                }
                (b'=', _) => {
                    i += 1;
                    Token::Eq
                }
                (b'+', _) => {
                    i += 1;
                    Token::Plus
                }
                (b'-', _) => {
                    i += 1;
                    Token::Minus
                }
                (b'*', _) => {
                    i += 1;
                    Token::Star
                }
                (b'/', _) => {
                    i += 1;
                    Token::Slash
                }
                (b'%', _) => {
                    i += 1;
                    Token::Percent
                }
                (b'|', _) => {
                    i += 1;
                    Token::Pipe
                }
                (b'^', _) => {
                    i += 1;
                    Token::Caret
                }
                (b'!', _) => {
                    i += 1;
                    Token::Bang
                }
                (b'~', _) => {
                    i += 1;
                    Token::Tilde
                }
                _ => return Err(format!("unexpected character '{}' in wgsl", b as char)),
            };
            out.push(tok);
        }
        Ok(out)
    }

    const MAX_WGSL_SOURCE_BYTES: usize = 256 * 1024;
    const MAX_WGSL_DEPTH: usize = 64;

    struct ParsedFragmentFn {
        entry: String,
        color: [f32; 4],
        uniform_color_binding: Option<(u32, u32)>,
    }

    struct Parser {
        tokens: Vec<Token>,
        pos: usize,
        depth: usize,
    }

    impl Parser {
        fn enter_depth(&mut self) -> Result<(), String> {
            self.depth += 1;
            if self.depth > MAX_WGSL_DEPTH {
                return Err("wgsl nesting depth exceeds limit".to_string());
            }
            Ok(())
        }

        fn leave_depth(&mut self) {
            self.depth = self.depth.saturating_sub(1);
        }
        fn peek(&self) -> Option<&Token> {
            self.tokens.get(self.pos)
        }

        fn next(&mut self) -> Option<Token> {
            let tok = self.tokens.get(self.pos).cloned();
            if tok.is_some() {
                self.pos += 1;
            }
            tok
        }

        fn expect(&mut self, expected: &Token) -> Result<(), String> {
            match self.next() {
                Some(tok) if &tok == expected => Ok(()),
                other => Err(format!("wgsl expected {expected:?}, got {other:?}")),
            }
        }

        fn expect_ident(&mut self) -> Result<String, String> {
            match self.next() {
                Some(Token::Ident(s)) => Ok(s),
                other => Err(format!("wgsl expected identifier, got {other:?}")),
            }
        }

        fn expect_u32(&mut self) -> Result<u32, String> {
            match self.next() {
                Some(Token::Uint(v)) => Ok(v),
                other => Err(format!("wgsl expected integer, got {other:?}")),
            }
        }

        fn expect_f32(&mut self) -> Result<f32, String> {
            let mut negate = false;
            let mut signs = 0usize;
            while matches!(self.peek(), Some(Token::Minus)) {
                signs += 1;
                if self.depth + signs > MAX_WGSL_DEPTH {
                    return Err("wgsl nesting depth exceeds limit".to_string());
                }
                self.next();
                negate = !negate;
            }
            let val = match self.next() {
                Some(Token::Float(v)) => v,
                Some(Token::Uint(v)) => v as f32,
                other => return Err(format!("wgsl expected number, got {other:?}")),
            };
            Ok(if negate { -val } else { val })
        }

        fn parse_scalar(&mut self) -> Result<ScalarType, String> {
            match self.expect_ident()?.as_str() {
                "u32" => Ok(ScalarType::U32),
                "f32" => Ok(ScalarType::F32),
                other => Err(format!("unsupported wgsl scalar type '{other}'")),
            }
        }

        fn parse_local_type(&mut self) -> Result<LocalType, String> {
            match self.expect_ident()?.as_str() {
                "u32" => Ok(LocalType::U32),
                "f32" => Ok(LocalType::F32),
                "bool" => Ok(LocalType::Bool),
                ty @ ("vec2" | "vec3" | "vec4") => {
                    if matches!(self.peek(), Some(Token::LAngle)) {
                        self.next();
                        let elem = self.parse_scalar()?;
                        self.expect(&Token::RAngle)?;
                        if elem != ScalarType::F32 {
                            return Err(
                                "wgsl vector local annotations support f32 only".to_string()
                            );
                        }
                    }
                    Ok(match ty {
                        "vec2" => LocalType::Vec2,
                        "vec3" => LocalType::Vec3,
                        _ => LocalType::Vec4,
                    })
                }
                other => Err(format!("unsupported wgsl local type '{other}'")),
            }
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_struct_decl(&mut self) -> Result<StructDef, String> {
            let name = self.expect_ident()?;
            self.expect(&Token::LBrace)?;
            let mut fields = Vec::new();
            while !matches!(self.peek(), Some(Token::RBrace) | None) {
                if fields.len() >= MAX_STRUCT_FIELDS {
                    return Err(format!(
                        "wgsl struct '{name}' exceeds {MAX_STRUCT_FIELDS} field limit"
                    ));
                }
                let field_name = self.expect_ident()?;
                self.expect(&Token::Colon)?;
                let scalar = self.parse_scalar()?;
                if fields
                    .iter()
                    .any(|(n, _): &(String, ScalarType)| n == &field_name)
                {
                    return Err(format!(
                        "duplicate field '{field_name}' in wgsl struct '{name}'"
                    ));
                }
                fields.push((field_name, scalar));
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                } else {
                    break;
                }
            }
            self.expect(&Token::RBrace)?;
            if matches!(self.peek(), Some(Token::Semi)) {
                self.next();
            }
            if fields.is_empty() {
                return Err(format!(
                    "wgsl struct '{name}' must define at least one field"
                ));
            }
            Ok(StructDef { name, fields })
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_var_decl(
            &mut self,
            group: Option<u32>,
            binding: Option<u32>,
            structs: &[StructDef],
        ) -> Result<BindingDecl, String> {
            let g = group.ok_or("wgsl binding missing @group")?;
            let b = binding.ok_or("wgsl binding missing @binding")?;
            if g >= 4 {
                return Err(format!("wgsl @group({g}) exceeds limit 4"));
            }
            if b >= MAX_SRV_SLOTS {
                return Err(format!("wgsl @binding({b}) exceeds limit {MAX_SRV_SLOTS}"));
            }
            self.expect(&Token::LAngle)?;
            let space = self.expect_ident()?;
            let mut read_write = false;
            if matches!(self.peek(), Some(Token::Comma)) {
                self.next();
                let access = self.expect_ident()?;
                read_write = access == "read_write";
            }
            self.expect(&Token::RAngle)?;
            let name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let container = self.expect_ident()?;
            let kind = if matches!(self.peek(), Some(Token::LAngle)) {
                self.next();
                let elem = self.parse_scalar()?;
                self.expect(&Token::RAngle)?;
                match (space.as_str(), container.as_str(), read_write) {
                    ("storage", "array", false) => BindingKind::StorageRead(elem),
                    ("storage", "array", true) => BindingKind::StorageReadWrite(elem),
                    ("uniform", "vec4", _) => BindingKind::UniformVec4(elem),
                    _ => {
                        return Err(format!(
                            "unsupported wgsl binding var<{space}> : {container}"
                        ));
                    }
                }
            } else if space == "uniform" {
                let def = structs
                    .iter()
                    .find(|s| s.name == container)
                    .cloned()
                    .ok_or_else(|| format!("unknown wgsl uniform struct '{container}'"))?;
                BindingKind::UniformStruct(def)
            } else {
                return Err(format!(
                    "unsupported wgsl binding var<{space}> : {container}"
                ));
            };
            self.expect(&Token::Semi)?;
            match &kind {
                BindingKind::StorageReadWrite(_) if b >= MAX_UAV_SLOTS => {
                    return Err(format!(
                        "wgsl read_write storage binding {b} exceeds limit {MAX_UAV_SLOTS}"
                    ));
                }
                BindingKind::UniformVec4(_) | BindingKind::UniformStruct(_)
                    if b >= MAX_CB_SLOTS =>
                {
                    return Err(format!(
                        "wgsl uniform binding {b} exceeds limit {MAX_CB_SLOTS}"
                    ));
                }
                _ => {}
            }
            Ok(BindingDecl {
                group: g,
                binding: b,
                name,
                kind,
            })
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_compute_fn(
            &mut self,
            workgroup_size: [u32; 3],
            bindings: &[BindingDecl],
        ) -> Result<ComputeKernel, String> {
            let entry_point = self.expect_ident()?;
            self.expect(&Token::LParen)?;
            let mut gid_param = "global_id".to_string();
            while !matches!(self.peek(), Some(Token::RParen) | None) {
                while matches!(self.peek(), Some(Token::At)) {
                    self.next();
                    let _ = self.expect_ident()?;
                    if matches!(self.peek(), Some(Token::LParen)) {
                        self.skip_balanced(Token::LParen, Token::RParen)?;
                    }
                }
                gid_param = self.expect_ident()?;
                self.expect(&Token::Colon)?;
                let _ty = self.expect_ident()?;
                if matches!(self.peek(), Some(Token::LAngle)) {
                    self.skip_balanced(Token::LAngle, Token::RAngle)?;
                }
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                }
            }
            self.expect(&Token::RParen)?;
            let body = self.parse_block()?;
            Ok(ComputeKernel {
                entry_point,
                workgroup_size,
                gid_param,
                bindings: bindings.to_vec(),
                body,
            })
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_fragment_fn(
            &mut self,
            bindings: &[BindingDecl],
        ) -> Result<ParsedFragmentFn, String> {
            let entry = self.expect_ident()?;
            if matches!(self.peek(), Some(Token::LParen)) {
                self.skip_balanced(Token::LParen, Token::RParen)?;
            }
            while !matches!(self.peek(), Some(Token::LBrace) | None) {
                self.next();
            }
            self.expect(&Token::LBrace)?;
            let mut color = [1.0f32, 1.0, 1.0, 1.0];
            let mut uniform_color_binding = None;
            while !matches!(self.peek(), Some(Token::RBrace) | None) {
                if matches!(self.peek(), Some(Token::Ident(s)) if s == "return") {
                    self.next();
                    if matches!(self.peek(), Some(Token::Ident(s)) if s == "vec4") {
                        self.next();
                        if matches!(self.peek(), Some(Token::LAngle)) {
                            self.skip_balanced(Token::LAngle, Token::RAngle)?;
                        }
                        self.expect(&Token::LParen)?;
                        let r = self.expect_f32()?;
                        self.expect(&Token::Comma)?;
                        let g = self.expect_f32()?;
                        self.expect(&Token::Comma)?;
                        let b = self.expect_f32()?;
                        self.expect(&Token::Comma)?;
                        let a = self.expect_f32()?;
                        self.expect(&Token::RParen)?;
                        color = [r, g, b, a];
                    } else if let Some(Token::Ident(name)) = self.peek().cloned() {
                        self.next();
                        if let Some(decl) = bindings.iter().find(|d| d.name == name) {
                            uniform_color_binding = Some((decl.group, decl.binding));
                        }
                    }
                    if matches!(self.peek(), Some(Token::Semi)) {
                        self.next();
                    }
                } else {
                    self.next();
                }
            }
            self.expect(&Token::RBrace)?;
            Ok(ParsedFragmentFn {
                entry,
                color,
                uniform_color_binding,
            })
        }

        fn parse_module(mut self) -> Result<ParsedModule, String> {
            let mut structs = Vec::new();
            let mut bindings = Vec::new();
            let mut compute: Option<ComputeKernel> = None;
            let mut vertex_entry: Option<String> = None;
            let mut fragment_entry: Option<String> = None;
            let mut solid_color: Option<[f32; 4]> = None;
            let mut uniform_color_binding: Option<(u32, u32)> = None;

            while self.peek().is_some() {
                let mut group = None;
                let mut binding = None;
                let mut is_compute = false;
                let mut is_vertex = false;
                let mut is_fragment = false;
                let mut workgroup_size = [1u32, 1, 1];

                while matches!(self.peek(), Some(Token::At)) {
                    self.next();
                    let attr = self.expect_ident()?;
                    match attr.as_str() {
                        "group" => {
                            self.expect(&Token::LParen)?;
                            group = Some(self.expect_u32()?);
                            self.expect(&Token::RParen)?;
                        }
                        "binding" => {
                            self.expect(&Token::LParen)?;
                            binding = Some(self.expect_u32()?);
                            self.expect(&Token::RParen)?;
                        }
                        "compute" => is_compute = true,
                        "vertex" => is_vertex = true,
                        "fragment" => is_fragment = true,
                        "workgroup_size" => {
                            self.expect(&Token::LParen)?;
                            workgroup_size[0] = self.expect_u32()?;
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.next();
                                workgroup_size[1] = self.expect_u32()?;
                            }
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.next();
                                workgroup_size[2] = self.expect_u32()?;
                            }
                            self.expect(&Token::RParen)?;
                        }
                        _ => {
                            if matches!(self.peek(), Some(Token::LParen)) {
                                self.skip_balanced(Token::LParen, Token::RParen)?;
                            }
                        }
                    }
                }

                let kw = self.expect_ident()?;
                match kw.as_str() {
                    "struct" => {
                        structs.push(self.parse_struct_decl()?);
                    }
                    "var" => {
                        bindings.push(self.parse_var_decl(group, binding, &structs)?);
                    }
                    "fn" if is_compute => {
                        compute = Some(self.parse_compute_fn(workgroup_size, &bindings)?);
                    }
                    "fn" if is_vertex => {
                        let entry = self.expect_ident()?;
                        if matches!(self.peek(), Some(Token::LParen)) {
                            self.skip_balanced(Token::LParen, Token::RParen)?;
                        }
                        while !matches!(self.peek(), Some(Token::LBrace) | None) {
                            self.next();
                        }
                        self.skip_balanced(Token::LBrace, Token::RBrace)?;
                        vertex_entry = Some(entry);
                    }
                    "fn" if is_fragment => {
                        let parsed = self.parse_fragment_fn(&bindings)?;
                        fragment_entry = Some(parsed.entry);
                        solid_color = Some(parsed.color);
                        if parsed.uniform_color_binding.is_some() {
                            uniform_color_binding = parsed.uniform_color_binding;
                        }
                    }
                    other => {
                        return Err(format!("unsupported top-level wgsl declaration '{other}'"));
                    }
                }
            }

            if let Some(kernel) = compute {
                return Ok(ParsedModule::Compute(kernel));
            }
            if let (Some(vs), Some(fs)) = (vertex_entry, fragment_entry) {
                return Ok(ParsedModule::RenderSolid {
                    vertex_entry: vs,
                    fragment_entry: fs,
                    color: solid_color.unwrap_or([1.0, 1.0, 1.0, 1.0]),
                    uniform_binding: uniform_color_binding,
                });
            }
            Err(
                "wgsl module defines neither @compute nor @vertex+@fragment entry points"
                    .to_string(),
            )
        }

        fn skip_balanced(&mut self, open: Token, close: Token) -> Result<(), String> {
            self.expect(&open)?;
            let mut depth = 1usize;
            while depth > 0 {
                match self.next() {
                    Some(tok) if tok == open => depth += 1,
                    Some(tok) if tok == close => depth -= 1,
                    Some(_) => {}
                    None => return Err("unterminated balanced delimiters in wgsl".to_string()),
                }
            }
            Ok(())
        }

        fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
            self.enter_depth()?;
            let res = (|| {
                self.expect(&Token::LBrace)?;
                let mut stmts = Vec::new();
                while !matches!(self.peek(), Some(Token::RBrace) | None) {
                    stmts.push(self.parse_stmt()?);
                }
                self.expect(&Token::RBrace)?;
                Ok(stmts)
            })();
            self.leave_depth();
            res
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_let_stmt(&mut self, expect_semi: bool) -> Result<Stmt, String> {
            self.next();
            let name = self.expect_ident()?;
            let ty = if matches!(self.peek(), Some(Token::Colon)) {
                self.next();
                Some(self.parse_local_type()?)
            } else {
                None
            };
            self.expect(&Token::Eq)?;
            let value = self.parse_expr()?;
            if expect_semi {
                self.expect(&Token::Semi)?;
            }
            Ok(Stmt::Let { name, ty, value })
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_if_stmt(&mut self) -> Result<Stmt, String> {
            // parse else-if chains iteratively while still enforcing nesting depth limit
            self.next();
            let first_cond = self.parse_expr()?;
            let first_body = self.parse_block()?;
            let mut branches = vec![(first_cond, first_body)];
            let mut else_body = Vec::new();
            let mut chain_depth = 0usize;
            let loop_res = (|| -> Result<(), String> {
                while matches!(self.peek(), Some(Token::Ident(s)) if s == "else") {
                    self.next();
                    if matches!(self.peek(), Some(Token::Ident(s)) if s == "if") {
                        self.enter_depth()?;
                        chain_depth += 1;
                        self.next();
                        let cond = self.parse_expr()?;
                        let body = self.parse_block()?;
                        branches.push((cond, body));
                    } else {
                        else_body = self.parse_block()?;
                        break;
                    }
                }
                Ok(())
            })();
            for _ in 0..chain_depth {
                self.leave_depth();
            }
            loop_res?;
            let mut current_else = else_body;
            let mut stmt = None;
            while let Some((cond, then_body)) = branches.pop() {
                let node = Stmt::If(Box::new(IfStmt {
                    cond,
                    then_body,
                    else_body: std::mem::take(&mut current_else),
                }));
                if branches.is_empty() {
                    stmt = Some(node);
                } else {
                    current_else = vec![node];
                }
            }
            Ok(stmt.expect("if statement must have at least one branch"))
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_while_stmt(&mut self) -> Result<Stmt, String> {
            self.next();
            let cond = self.parse_expr()?;
            let body = self.parse_block()?;
            Ok(Stmt::While(Box::new(WhileStmt { cond, body })))
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_for_stmt(&mut self) -> Result<Stmt, String> {
            self.next();
            self.expect(&Token::LParen)?;
            let init = if matches!(self.peek(), Some(Token::Semi)) {
                None
            } else {
                Some(Box::new(self.parse_simple_stmt(false)?))
            };
            self.expect(&Token::Semi)?;
            let cond = if matches!(self.peek(), Some(Token::Semi)) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.expect(&Token::Semi)?;
            let update = if matches!(self.peek(), Some(Token::RParen)) {
                None
            } else {
                Some(Box::new(self.parse_simple_stmt(false)?))
            };
            self.expect(&Token::RParen)?;
            let body = self.parse_block()?;
            Ok(Stmt::For(Box::new(ForStmt {
                init,
                cond,
                update,
                body,
            })))
        }

        fn parse_simple_stmt(&mut self, expect_semi: bool) -> Result<Stmt, String> {
            match self.peek().cloned() {
                Some(Token::Ident(ref kw)) if kw == "let" || kw == "var" => {
                    self.parse_let_stmt(expect_semi)
                }
                Some(Token::Ident(name)) => {
                    self.next();
                    self.parse_assign_stmt(name, expect_semi)
                }
                other => Err(format!(
                    "unexpected token in wgsl simple statement: {other:?}"
                )),
            }
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_assign_stmt(&mut self, name: String, expect_semi: bool) -> Result<Stmt, String> {
            if matches!(self.peek(), Some(Token::LBracket)) {
                self.next();
                let index = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                let op = self.next();
                let rhs = self.parse_expr()?;
                if expect_semi {
                    self.expect(&Token::Semi)?;
                }
                let lhs_expr = || Expr::Index {
                    array: name.clone(),
                    index: Box::new(index.clone()),
                };
                let value = match op {
                    Some(Token::Eq) => rhs,
                    Some(Token::PlusEq) => Expr::Binary {
                        op: BinaryOp::Add,
                        lhs: Box::new(lhs_expr()),
                        rhs: Box::new(rhs),
                    },
                    Some(Token::MinusEq) => Expr::Binary {
                        op: BinaryOp::Sub,
                        lhs: Box::new(lhs_expr()),
                        rhs: Box::new(rhs),
                    },
                    Some(Token::StarEq) => Expr::Binary {
                        op: BinaryOp::Mul,
                        lhs: Box::new(lhs_expr()),
                        rhs: Box::new(rhs),
                    },
                    Some(Token::SlashEq) => Expr::Binary {
                        op: BinaryOp::Div,
                        lhs: Box::new(lhs_expr()),
                        rhs: Box::new(rhs),
                    },
                    other => {
                        return Err(format!("unsupported assignment operator {other:?}"));
                    }
                };
                return Ok(Stmt::StoreIndex(Box::new(StoreIndexStmt {
                    array: name,
                    index,
                    value,
                })));
            }
            let op = self.next();
            let value = match op {
                Some(Token::PlusPlus) => Expr::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(Expr::Ident(name.clone())),
                    rhs: Box::new(Expr::U32(1)),
                },
                Some(Token::MinusMinus) => Expr::Binary {
                    op: BinaryOp::Sub,
                    lhs: Box::new(Expr::Ident(name.clone())),
                    rhs: Box::new(Expr::U32(1)),
                },
                other => {
                    let rhs = self.parse_expr()?;
                    match other {
                        Some(Token::Eq) => rhs,
                        Some(Token::PlusEq) => Expr::Binary {
                            op: BinaryOp::Add,
                            lhs: Box::new(Expr::Ident(name.clone())),
                            rhs: Box::new(rhs),
                        },
                        Some(Token::MinusEq) => Expr::Binary {
                            op: BinaryOp::Sub,
                            lhs: Box::new(Expr::Ident(name.clone())),
                            rhs: Box::new(rhs),
                        },
                        Some(Token::StarEq) => Expr::Binary {
                            op: BinaryOp::Mul,
                            lhs: Box::new(Expr::Ident(name.clone())),
                            rhs: Box::new(rhs),
                        },
                        Some(Token::SlashEq) => Expr::Binary {
                            op: BinaryOp::Div,
                            lhs: Box::new(Expr::Ident(name.clone())),
                            rhs: Box::new(rhs),
                        },
                        other => {
                            return Err(format!("unsupported assignment operator {other:?}"));
                        }
                    }
                }
            };
            if expect_semi {
                self.expect(&Token::Semi)?;
            }
            Ok(Stmt::AssignVar { name, value })
        }

        fn parse_stmt(&mut self) -> Result<Stmt, String> {
            self.enter_depth()?;
            let res = match self.peek().cloned() {
                Some(Token::Ident(ref kw)) if kw == "let" || kw == "var" => {
                    self.parse_let_stmt(true)
                }
                Some(Token::Ident(ref kw)) if kw == "return" => {
                    self.next();
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Return)
                }
                Some(Token::Ident(ref kw)) if kw == "break" => {
                    self.next();
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Break)
                }
                Some(Token::Ident(ref kw)) if kw == "continue" => {
                    self.next();
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Continue)
                }
                Some(Token::Ident(ref kw)) if kw == "if" => self.parse_if_stmt(),
                Some(Token::Ident(ref kw)) if kw == "while" => self.parse_while_stmt(),
                Some(Token::Ident(ref kw)) if kw == "for" => self.parse_for_stmt(),
                Some(Token::Ident(name)) => {
                    self.next();
                    self.parse_assign_stmt(name, true)
                }
                other => Err(format!("unexpected token in wgsl statement: {other:?}")),
            };
            self.leave_depth();
            res
        }

        fn parse_expr(&mut self) -> Result<Expr, String> {
            self.enter_depth()?;
            let res = self.parse_or();
            self.leave_depth();
            res
        }

        fn parse_or(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_and()?;
            while matches!(self.peek(), Some(Token::OrOr)) {
                self.next();
                let rhs = self.parse_and()?;
                lhs = Expr::Binary {
                    op: BinaryOp::Or,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_and(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_cmp()?;
            while matches!(self.peek(), Some(Token::AndAnd)) {
                self.next();
                let rhs = self.parse_cmp()?;
                lhs = Expr::Binary {
                    op: BinaryOp::And,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_cmp(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_bitor()?;
            loop {
                let op = match self.peek() {
                    Some(Token::LAngle) => BinaryOp::Lt,
                    Some(Token::Le) => BinaryOp::Le,
                    Some(Token::RAngle) => BinaryOp::Gt,
                    Some(Token::Ge) => BinaryOp::Ge,
                    Some(Token::EqEq) => BinaryOp::Eq,
                    Some(Token::Ne) => BinaryOp::Ne,
                    _ => break,
                };
                self.next();
                let rhs = self.parse_bitor()?;
                lhs = Expr::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_bitor(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_bitxor()?;
            while matches!(self.peek(), Some(Token::Pipe)) {
                self.next();
                let rhs = self.parse_bitxor()?;
                lhs = Expr::Binary {
                    op: BinaryOp::BitOr,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_bitxor(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_bitand()?;
            while matches!(self.peek(), Some(Token::Caret)) {
                self.next();
                let rhs = self.parse_bitand()?;
                lhs = Expr::Binary {
                    op: BinaryOp::BitXor,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_bitand(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_shift()?;
            while matches!(self.peek(), Some(Token::Amp)) {
                self.next();
                let rhs = self.parse_shift()?;
                lhs = Expr::Binary {
                    op: BinaryOp::BitAnd,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_shift(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_add()?;
            loop {
                let op = match self.peek() {
                    Some(Token::Shl) => BinaryOp::Shl,
                    Some(Token::Shr) => BinaryOp::Shr,
                    _ => break,
                };
                self.next();
                let rhs = self.parse_add()?;
                lhs = Expr::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_add(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_mul()?;
            loop {
                let op = match self.peek() {
                    Some(Token::Plus) => BinaryOp::Add,
                    Some(Token::Minus) => BinaryOp::Sub,
                    _ => break,
                };
                self.next();
                let rhs = self.parse_mul()?;
                lhs = Expr::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_mul(&mut self) -> Result<Expr, String> {
            let mut lhs = self.parse_unary()?;
            loop {
                let op = match self.peek() {
                    Some(Token::Star) => BinaryOp::Mul,
                    Some(Token::Slash) => BinaryOp::Div,
                    Some(Token::Percent) => BinaryOp::Rem,
                    _ => break,
                };
                self.next();
                let rhs = self.parse_unary()?;
                lhs = Expr::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
            }
            Ok(lhs)
        }

        fn parse_unary(&mut self) -> Result<Expr, String> {
            // collect chained unary operators iteratively while enforcing nesting depth limit
            let mut ops = Vec::new();
            loop {
                let op = match self.peek() {
                    Some(Token::Minus) => UnaryOp::Neg,
                    Some(Token::Bang) => UnaryOp::Not,
                    Some(Token::Tilde) => UnaryOp::BitNot,
                    _ => break,
                };
                if self.depth + ops.len() + 1 > MAX_WGSL_DEPTH {
                    return Err("wgsl nesting depth exceeds limit".to_string());
                }
                self.next();
                ops.push(op);
            }
            let mut expr = self.parse_primary()?;
            while let Some(op) = ops.pop() {
                expr = Expr::Unary {
                    op,
                    expr: Box::new(expr),
                };
            }
            Ok(expr)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_call_args(&mut self) -> Result<Vec<Expr>, String> {
            self.expect(&Token::LParen)?;
            let mut args = Vec::new();
            while !matches!(self.peek(), Some(Token::RParen) | None) {
                args.push(self.parse_expr()?);
                if matches!(self.peek(), Some(Token::Comma)) {
                    self.next();
                } else {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            Ok(args)
        }

        fn parse_primary(&mut self) -> Result<Expr, String> {
            let mut expr = match self.next() {
                Some(Token::Uint(v)) => Expr::U32(v),
                Some(Token::Float(v)) => Expr::F32(v),
                Some(Token::LParen) => {
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    e
                }
                Some(Token::Ident(name)) => {
                    if name == "true" {
                        Expr::Bool(true)
                    } else if name == "false" {
                        Expr::Bool(false)
                    } else if name == "arrayLength" && matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                        if matches!(self.peek(), Some(Token::Amp)) {
                            self.next();
                        }
                        let target = self.expect_ident()?;
                        self.expect(&Token::RParen)?;
                        Expr::ArrayLength(target)
                    } else if (name == "u32" || name == "f32")
                        && matches!(self.peek(), Some(Token::LParen))
                    {
                        self.next();
                        let inner = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        let ty = if name == "f32" {
                            ScalarType::F32
                        } else {
                            ScalarType::U32
                        };
                        Expr::Cast {
                            ty,
                            expr: Box::new(inner),
                        }
                    } else if let Some(func) = BuiltinFn::parse(&name)
                        && (matches!(self.peek(), Some(Token::LParen))
                            || (matches!(
                                func,
                                BuiltinFn::Vec2 | BuiltinFn::Vec3 | BuiltinFn::Vec4
                            ) && matches!(self.peek(), Some(Token::LAngle))))
                    {
                        if matches!(self.peek(), Some(Token::LAngle)) {
                            self.skip_balanced(Token::LAngle, Token::RAngle)?;
                        }
                        let args = self.parse_call_args()?;
                        let (min_a, max_a) = func.arg_range();
                        if args.len() < min_a || args.len() > max_a {
                            return Err(format!(
                                "wgsl builtin '{name}' expects {min_a}..={max_a} args, got {}",
                                args.len()
                            ));
                        }
                        Expr::Call { func, args }
                    } else if matches!(self.peek(), Some(Token::LBracket)) {
                        self.next();
                        let index = self.parse_expr()?;
                        self.expect(&Token::RBracket)?;
                        Expr::Index {
                            array: name,
                            index: Box::new(index),
                        }
                    } else {
                        Expr::Ident(name)
                    }
                }
                other => return Err(format!("unexpected token in wgsl expression: {other:?}")),
            };
            let mut field_hops = 0usize;
            while matches!(self.peek(), Some(Token::Dot)) {
                field_hops += 1;
                if self.depth + field_hops > MAX_WGSL_DEPTH {
                    return Err("wgsl nesting depth exceeds limit".to_string());
                }
                self.next();
                let field = self.expect_ident()?;
                expr = Expr::Field {
                    base: Box::new(expr),
                    field,
                };
            }
            Ok(expr)
        }
    }

    pub(super) fn parse(source: &str) -> Result<ParsedModule, String> {
        if source.len() > MAX_WGSL_SOURCE_BYTES {
            return Err(format!(
                "wgsl source size {} exceeds {} byte limit",
                source.len(),
                MAX_WGSL_SOURCE_BYTES
            ));
        }
        let tokens = lex(source)?;
        Parser {
            tokens,
            pos: 0,
            depth: 0,
        }
        .parse_module()
    }

    #[cfg(target_os = "windows")]
    fn hlsl_ident(name: &str) -> String {
        // prefix wgsl identifiers so names like `out`, `in`, or `sample` never collide with hlsl keywords
        format!("_w_{name}")
    }

    #[cfg(target_os = "windows")]
    pub(super) fn lower_compute_to_hlsl(kernel: &ComputeKernel) -> Result<String, String> {
        use std::fmt::Write;
        let mut out = String::new();
        let mut emitted_structs: Vec<&str> = Vec::new();
        for decl in &kernel.bindings {
            if let BindingKind::UniformStruct(def) = &decl.kind
                && !emitted_structs.contains(&def.name.as_str())
            {
                emitted_structs.push(def.name.as_str());
                let _ = writeln!(out, "struct {} {{", hlsl_ident(&def.name));
                for (field, ty) in &def.fields {
                    let hlsl_ty = if *ty == ScalarType::F32 {
                        "float"
                    } else {
                        "uint"
                    };
                    let _ = writeln!(out, "    {hlsl_ty} {};", hlsl_ident(field));
                }
                out.push_str("};\n");
            }
        }
        for decl in &kernel.bindings {
            let ident = hlsl_ident(&decl.name);
            match &decl.kind {
                BindingKind::StorageRead(_) => {
                    if decl.binding >= MAX_SRV_SLOTS {
                        return Err(format!(
                            "storage read binding {} exceeds d3d11 srv slot limit {MAX_SRV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "ByteAddressBuffer {ident} : register(t{});",
                        decl.binding
                    );
                }
                BindingKind::StorageReadWrite(_) => {
                    if decl.binding >= MAX_UAV_SLOTS {
                        return Err(format!(
                            "storage read_write binding {} exceeds d3d11 uav slot limit {MAX_UAV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "RWByteAddressBuffer {ident} : register(u{});",
                        decl.binding
                    );
                }
                BindingKind::UniformVec4(ScalarType::U32) => {
                    if decl.binding >= MAX_CB_SLOTS {
                        return Err(format!(
                            "uniform binding {} exceeds d3d11 cb slot limit {MAX_CB_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "cbuffer _cb_{} : register(b{}) {{ uint4 {ident}; }};",
                        decl.binding, decl.binding
                    );
                }
                BindingKind::UniformVec4(ScalarType::F32) => {
                    if decl.binding >= MAX_CB_SLOTS {
                        return Err(format!(
                            "uniform binding {} exceeds d3d11 cb slot limit {MAX_CB_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "cbuffer _cb_{} : register(b{}) {{ float4 {ident}; }};",
                        decl.binding, decl.binding
                    );
                }
                BindingKind::UniformStruct(def) => {
                    if decl.binding >= MAX_CB_SLOTS {
                        return Err(format!(
                            "uniform binding {} exceeds d3d11 cb slot limit {MAX_CB_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "cbuffer _cb_{} : register(b{}) {{ {} {ident}; }};",
                        decl.binding,
                        decl.binding,
                        hlsl_ident(&def.name)
                    );
                }
            }
        }
        let _ = writeln!(
            out,
            "[numthreads({}, {}, {})]",
            kernel.workgroup_size[0], kernel.workgroup_size[1], kernel.workgroup_size[2]
        );
        let _ = writeln!(
            out,
            "void {}(uint3 {} : SV_DispatchThreadID) {{",
            kernel.entry_point,
            hlsl_ident(&kernel.gid_param)
        );
        for decl in &kernel.bindings {
            if matches!(
                decl.kind,
                BindingKind::StorageRead(_) | BindingKind::StorageReadWrite(_)
            ) {
                let ident = hlsl_ident(&decl.name);
                let _ = writeln!(
                    out,
                    "    uint _len_{}; {ident}.GetDimensions(_len_{}); _len_{} /= 4u;",
                    decl.name, decl.name, decl.name
                );
            }
        }
        let mut locals = std::collections::HashMap::new();
        for stmt in &kernel.body {
            emit_stmt(stmt, &kernel.bindings, &mut locals, &mut out, 1)?;
        }
        out.push_str("}\n");
        Ok(out)
    }

    #[cfg(target_os = "windows")]
    fn binding_scalar(bindings: &[BindingDecl], name: &str) -> Option<ScalarType> {
        bindings
            .iter()
            .find(|d| d.name == name)
            .and_then(|d| match &d.kind {
                BindingKind::StorageRead(t)
                | BindingKind::StorageReadWrite(t)
                | BindingKind::UniformVec4(t) => Some(*t),
                BindingKind::UniformStruct(_) => None,
            })
    }

    #[cfg(target_os = "windows")]
    fn binding_struct_field(
        bindings: &[BindingDecl],
        name: &str,
        field: &str,
    ) -> Option<ScalarType> {
        bindings
            .iter()
            .find(|d| d.name == name)
            .and_then(|d| match &d.kind {
                BindingKind::UniformStruct(def) => def.field_offset_and_type(field).map(|(_, t)| t),
                BindingKind::UniformVec4(t) => Some(*t),
                _ => None,
            })
    }

    #[cfg(target_os = "windows")]
    fn infer_expr_type(
        expr: &Expr,
        bindings: &[BindingDecl],
        locals: &std::collections::HashMap<String, LocalType>,
    ) -> LocalType {
        match expr {
            Expr::F32(_) => LocalType::F32,
            Expr::U32(_) | Expr::ArrayLength(_) => LocalType::U32,
            Expr::Bool(_) => LocalType::Bool,
            Expr::Ident(n) => locals.get(n).copied().unwrap_or(LocalType::U32),
            Expr::Field { base, field } => {
                if let Expr::Ident(name) = base.as_ref() {
                    if let Some(ty) = binding_struct_field(bindings, name, field) {
                        return if ty == ScalarType::F32 {
                            LocalType::F32
                        } else {
                            LocalType::U32
                        };
                    }
                    if let Some(local_ty) = locals.get(name) {
                        return match local_ty {
                            LocalType::Vec2 | LocalType::Vec3 | LocalType::Vec4 => LocalType::F32,
                            other => *other,
                        };
                    }
                    LocalType::U32
                } else {
                    LocalType::F32
                }
            }
            Expr::Index { array, .. } => match binding_scalar(bindings, array) {
                Some(ScalarType::F32) => LocalType::F32,
                _ => LocalType::U32,
            },
            Expr::Cast { ty, .. } => match ty {
                ScalarType::F32 => LocalType::F32,
                ScalarType::U32 => LocalType::U32,
            },
            Expr::Call { func, args } => match func {
                BuiltinFn::Vec2 => LocalType::Vec2,
                BuiltinFn::Vec3 => LocalType::Vec3,
                BuiltinFn::Vec4 => LocalType::Vec4,
                BuiltinFn::Dot | BuiltinFn::Length => LocalType::F32,
                BuiltinFn::Abs | BuiltinFn::Min | BuiltinFn::Max | BuiltinFn::Clamp => args
                    .first()
                    .map(|a| infer_expr_type(a, bindings, locals))
                    .unwrap_or(LocalType::F32),
                BuiltinFn::Sqrt
                | BuiltinFn::Sin
                | BuiltinFn::Cos
                | BuiltinFn::Floor
                | BuiltinFn::Ceil
                | BuiltinFn::Round
                | BuiltinFn::Fract
                | BuiltinFn::Mix
                | BuiltinFn::Step
                | BuiltinFn::Smoothstep
                | BuiltinFn::Pow => {
                    match args.first().map(|a| infer_expr_type(a, bindings, locals)) {
                        Some(v @ (LocalType::Vec2 | LocalType::Vec3 | LocalType::Vec4)) => v,
                        _ => LocalType::F32,
                    }
                }
            },
            Expr::Unary { op, expr } => match op {
                UnaryOp::Not => LocalType::Bool,
                _ => infer_expr_type(expr, bindings, locals),
            },
            Expr::Binary { op, lhs, rhs } => match op {
                BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
                | BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::And
                | BinaryOp::Or => LocalType::Bool,
                _ => {
                    let lt = infer_expr_type(lhs, bindings, locals);
                    let rt = infer_expr_type(rhs, bindings, locals);
                    match (lt, rt) {
                        (LocalType::Vec4, _) | (_, LocalType::Vec4) => LocalType::Vec4,
                        (LocalType::Vec3, _) | (_, LocalType::Vec3) => LocalType::Vec3,
                        (LocalType::Vec2, _) | (_, LocalType::Vec2) => LocalType::Vec2,
                        (LocalType::F32, _) | (_, LocalType::F32) => LocalType::F32,
                        _ => LocalType::U32,
                    }
                }
            },
        }
    }

    #[cfg(target_os = "windows")]
    fn hlsl_type_name(ty: LocalType) -> &'static str {
        match ty {
            LocalType::U32 => "uint",
            LocalType::F32 => "float",
            LocalType::Bool => "bool",
            LocalType::Vec2 => "float2",
            LocalType::Vec3 => "float3",
            LocalType::Vec4 => "float4",
        }
    }

    #[cfg(target_os = "windows")]
    fn emit_expr(expr: &Expr, bindings: &[BindingDecl]) -> Result<String, String> {
        Ok(match expr {
            Expr::U32(v) => format!("{v}u"),
            Expr::F32(v) => {
                if v.fract() == 0.0 {
                    format!("{v:.1}f")
                } else {
                    format!("{v}f")
                }
            }
            Expr::Bool(b) => if *b { "true" } else { "false" }.to_string(),
            Expr::Ident(n) => hlsl_ident(n),
            Expr::Field { base, field } => match base.as_ref() {
                Expr::Ident(name) => {
                    let is_struct = bindings.iter().any(|d| {
                        d.name == *name && matches!(d.kind, BindingKind::UniformStruct(_))
                    });
                    let f = if is_struct {
                        hlsl_ident(field)
                    } else {
                        field.clone()
                    };
                    format!("{}.{f}", hlsl_ident(name))
                }
                other => format!("({}).{field}", emit_expr(other, bindings)?),
            },
            Expr::ArrayLength(name) => format!("_len_{name}"),
            Expr::Index { array, index } => {
                let idx = emit_expr(index, bindings)?;
                let ident = hlsl_ident(array);
                match binding_scalar(bindings, array) {
                    Some(ScalarType::F32) => format!("asfloat({ident}.Load(({idx}) * 4u))"),
                    _ => format!("{ident}.Load(({idx}) * 4u)"),
                }
            }
            Expr::Cast { ty, expr } => {
                let inner = emit_expr(expr, bindings)?;
                match ty {
                    ScalarType::U32 => format!("((uint)({inner}))"),
                    ScalarType::F32 => format!("((float)({inner}))"),
                }
            }
            Expr::Call { func, args } => {
                let mut parts = Vec::with_capacity(args.len());
                for a in args {
                    parts.push(emit_expr(a, bindings)?);
                }
                if matches!(func, BuiltinFn::Vec2 | BuiltinFn::Vec3 | BuiltinFn::Vec4)
                    && parts.len() == 1
                {
                    let ty = match func {
                        BuiltinFn::Vec2 => "float2",
                        BuiltinFn::Vec3 => "float3",
                        _ => "float4",
                    };
                    format!("(({ty})({}))", parts[0])
                } else {
                    let name = match func {
                        BuiltinFn::Abs => "abs",
                        BuiltinFn::Min => "min",
                        BuiltinFn::Max => "max",
                        BuiltinFn::Clamp => "clamp",
                        BuiltinFn::Sqrt => "sqrt",
                        BuiltinFn::Sin => "sin",
                        BuiltinFn::Cos => "cos",
                        BuiltinFn::Floor => "floor",
                        BuiltinFn::Ceil => "ceil",
                        BuiltinFn::Round => "round",
                        BuiltinFn::Fract => "frac",
                        BuiltinFn::Mix => "lerp",
                        BuiltinFn::Step => "step",
                        BuiltinFn::Smoothstep => "smoothstep",
                        BuiltinFn::Pow => "pow",
                        BuiltinFn::Dot => "dot",
                        BuiltinFn::Length => "length",
                        BuiltinFn::Vec2 => "float2",
                        BuiltinFn::Vec3 => "float3",
                        BuiltinFn::Vec4 => "float4",
                    };
                    format!("{name}({})", parts.join(", "))
                }
            }
            Expr::Unary { op, expr } => {
                let inner = emit_expr(expr, bindings)?;
                let sym = match op {
                    UnaryOp::Neg => "-",
                    UnaryOp::Not => "!",
                    UnaryOp::BitNot => "~",
                };
                format!("({sym}({inner}))")
            }
            Expr::Binary { op, lhs, rhs } => {
                let l = emit_expr(lhs, bindings)?;
                let r = emit_expr(rhs, bindings)?;
                let sym = match op {
                    BinaryOp::Add => "+",
                    BinaryOp::Sub => "-",
                    BinaryOp::Mul => "*",
                    BinaryOp::Div => "/",
                    BinaryOp::Rem => "%",
                    BinaryOp::BitAnd => "&",
                    BinaryOp::BitOr => "|",
                    BinaryOp::BitXor => "^",
                    BinaryOp::Shl => "<<",
                    BinaryOp::Shr => ">>",
                    BinaryOp::Lt => "<",
                    BinaryOp::Le => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Ge => ">=",
                    BinaryOp::Eq => "==",
                    BinaryOp::Ne => "!=",
                    BinaryOp::And => "&&",
                    BinaryOp::Or => "||",
                };
                format!("(({l}) {sym} ({r}))")
            }
        })
    }

    #[cfg(target_os = "windows")]
    fn emit_for_update(stmt: &Stmt, bindings: &[BindingDecl]) -> Result<String, String> {
        match stmt {
            Stmt::AssignVar { name, value } => {
                let rhs = emit_expr(value, bindings)?;
                Ok(format!("{} = {rhs}", hlsl_ident(name)))
            }
            _ => Err("wgsl for-loop update must be a variable assignment".to_string()),
        }
    }

    #[cfg(target_os = "windows")]
    fn emit_stmt(
        stmt: &Stmt,
        bindings: &[BindingDecl],
        locals: &mut std::collections::HashMap<String, LocalType>,
        out: &mut String,
        indent: usize,
    ) -> Result<(), String> {
        use std::fmt::Write;
        let pad = "    ".repeat(indent);
        match stmt {
            Stmt::Let { name, ty, value } => {
                let inferred = ty.unwrap_or_else(|| infer_expr_type(value, bindings, locals));
                let rhs = emit_expr(value, bindings)?;
                locals.insert(name.clone(), inferred);
                let hlsl_ty = hlsl_type_name(inferred);
                let _ = writeln!(out, "{pad}{hlsl_ty} {} = {rhs};", hlsl_ident(name));
            }
            Stmt::AssignVar { name, value } => {
                let rhs = emit_expr(value, bindings)?;
                let _ = writeln!(out, "{pad}{} = {rhs};", hlsl_ident(name));
            }
            Stmt::StoreIndex(store) => {
                let idx = emit_expr(&store.index, bindings)?;
                let rhs = emit_expr(&store.value, bindings)?;
                let ident = hlsl_ident(&store.array);
                match binding_scalar(bindings, &store.array) {
                    Some(ScalarType::F32) => {
                        let _ = writeln!(
                            out,
                            "{pad}{ident}.Store(({idx}) * 4u, asuint((float)({rhs})));"
                        );
                    }
                    _ => {
                        let _ = writeln!(out, "{pad}{ident}.Store(({idx}) * 4u, (uint)({rhs}));");
                    }
                }
            }
            Stmt::If(if_stmt) => {
                let c = emit_expr(&if_stmt.cond, bindings)?;
                let _ = writeln!(out, "{pad}if ({c}) {{");
                let mut then_locals = locals.clone();
                for s in &if_stmt.then_body {
                    emit_stmt(s, bindings, &mut then_locals, out, indent + 1)?;
                }
                if if_stmt.else_body.is_empty() {
                    let _ = writeln!(out, "{pad}}}");
                } else {
                    let _ = writeln!(out, "{pad}}} else {{");
                    let mut else_locals = locals.clone();
                    for s in &if_stmt.else_body {
                        emit_stmt(s, bindings, &mut else_locals, out, indent + 1)?;
                    }
                    let _ = writeln!(out, "{pad}}}");
                }
            }
            Stmt::While(while_stmt) => {
                let c = emit_expr(&while_stmt.cond, bindings)?;
                let _ = writeln!(out, "{pad}while ({c}) {{");
                let mut body_locals = locals.clone();
                for s in &while_stmt.body {
                    emit_stmt(s, bindings, &mut body_locals, out, indent + 1)?;
                }
                let _ = writeln!(out, "{pad}}}");
            }
            Stmt::For(for_stmt) => {
                let _ = writeln!(out, "{pad}{{");
                let mut loop_locals = locals.clone();
                if let Some(init) = &for_stmt.init {
                    emit_stmt(init, bindings, &mut loop_locals, out, indent + 1)?;
                }
                let cond = match &for_stmt.cond {
                    Some(c) => emit_expr(c, bindings)?,
                    None => "true".to_string(),
                };
                let update = match &for_stmt.update {
                    Some(u) => emit_for_update(u, bindings)?,
                    None => String::new(),
                };
                let inner_pad = "    ".repeat(indent + 1);
                let _ = writeln!(out, "{inner_pad}for (; {cond}; {update}) {{");
                let mut body_locals = loop_locals.clone();
                for s in &for_stmt.body {
                    emit_stmt(s, bindings, &mut body_locals, out, indent + 2)?;
                }
                let _ = writeln!(out, "{inner_pad}}}");
                let _ = writeln!(out, "{pad}}}");
            }
            Stmt::Break => {
                let _ = writeln!(out, "{pad}break;");
            }
            Stmt::Continue => {
                let _ = writeln!(out, "{pad}continue;");
            }
            Stmt::Return => {
                let _ = writeln!(out, "{pad}return;");
            }
        }
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum Value {
        U32(u32),
        F32(f32),
        Bool(bool),
        Vec2([f32; 2]),
        Vec3([f32; 3]),
        Vec4([f32; 4]),
    }

    impl Value {
        fn as_u32(self) -> u32 {
            match self {
                Self::U32(v) => v,
                Self::F32(v) => v as u32,
                Self::Bool(b) => u32::from(b),
                Self::Vec2(v) => v[0] as u32,
                Self::Vec3(v) => v[0] as u32,
                Self::Vec4(v) => v[0] as u32,
            }
        }

        fn as_f32(self) -> f32 {
            match self {
                Self::U32(v) => v as f32,
                Self::F32(v) => v,
                Self::Bool(b) => f32::from(u8::from(b)),
                Self::Vec2(v) => v[0],
                Self::Vec3(v) => v[0],
                Self::Vec4(v) => v[0],
            }
        }

        fn as_bool(self) -> bool {
            match self {
                Self::Bool(b) => b,
                Self::U32(v) => v != 0,
                Self::F32(v) => v != 0.0,
                Self::Vec2(v) => v[0] != 0.0,
                Self::Vec3(v) => v[0] != 0.0,
                Self::Vec4(v) => v[0] != 0.0,
            }
        }

        fn map_f32(self, mut f: impl FnMut(f32) -> f32) -> Self {
            match self {
                Self::Vec2(v) => Self::Vec2([f(v[0]), f(v[1])]),
                Self::Vec3(v) => Self::Vec3([f(v[0]), f(v[1]), f(v[2])]),
                Self::Vec4(v) => Self::Vec4([f(v[0]), f(v[1]), f(v[2]), f(v[3])]),
                other => Self::F32(f(other.as_f32())),
            }
        }

        fn zip2_f32(a: Self, b: Self, mut f: impl FnMut(f32, f32) -> f32) -> Result<Self, String> {
            match (a, b) {
                (Self::Vec2(x), Self::Vec2(y)) => Ok(Self::Vec2([f(x[0], y[0]), f(x[1], y[1])])),
                (Self::Vec2(x), s) => {
                    let y = s.as_f32();
                    Ok(Self::Vec2([f(x[0], y), f(x[1], y)]))
                }
                (s, Self::Vec2(y)) => {
                    let x = s.as_f32();
                    Ok(Self::Vec2([f(x, y[0]), f(x, y[1])]))
                }
                (Self::Vec3(x), Self::Vec3(y)) => {
                    Ok(Self::Vec3([f(x[0], y[0]), f(x[1], y[1]), f(x[2], y[2])]))
                }
                (Self::Vec3(x), s) => {
                    let y = s.as_f32();
                    Ok(Self::Vec3([f(x[0], y), f(x[1], y), f(x[2], y)]))
                }
                (s, Self::Vec3(y)) => {
                    let x = s.as_f32();
                    Ok(Self::Vec3([f(x, y[0]), f(x, y[1]), f(x, y[2])]))
                }
                (Self::Vec4(x), Self::Vec4(y)) => Ok(Self::Vec4([
                    f(x[0], y[0]),
                    f(x[1], y[1]),
                    f(x[2], y[2]),
                    f(x[3], y[3]),
                ])),
                (Self::Vec4(x), s) => {
                    let y = s.as_f32();
                    Ok(Self::Vec4([f(x[0], y), f(x[1], y), f(x[2], y), f(x[3], y)]))
                }
                (s, Self::Vec4(y)) => {
                    let x = s.as_f32();
                    Ok(Self::Vec4([f(x, y[0]), f(x, y[1]), f(x, y[2]), f(x, y[3])]))
                }
                (x, y) => Ok(Self::F32(f(x.as_f32(), y.as_f32()))),
            }
        }

        fn zip3_f32(
            a: Self,
            b: Self,
            c: Self,
            mut f: impl FnMut(f32, f32, f32) -> f32,
        ) -> Result<Self, String> {
            let lanes = |v: Self, n: usize| -> Result<[f32; 4], String> {
                match v {
                    Self::Vec2(x) if n == 2 => Ok([x[0], x[1], 0.0, 0.0]),
                    Self::Vec3(x) if n == 3 => Ok([x[0], x[1], x[2], 0.0]),
                    Self::Vec4(x) if n == 4 => Ok(x),
                    Self::U32(_) | Self::F32(_) | Self::Bool(_) => {
                        let s = v.as_f32();
                        Ok([s; 4])
                    }
                    _ => Err("mismatched vector dimensions in wgsl builtin".to_string()),
                }
            };
            let dim = [a, b, c]
                .iter()
                .map(|v| match v {
                    Self::Vec4(_) => 4,
                    Self::Vec3(_) => 3,
                    Self::Vec2(_) => 2,
                    _ => 1,
                })
                .max()
                .unwrap_or(1);
            if dim == 1 {
                return Ok(Self::F32(f(a.as_f32(), b.as_f32(), c.as_f32())));
            }
            let (xa, xb, xc) = (lanes(a, dim)?, lanes(b, dim)?, lanes(c, dim)?);
            Ok(match dim {
                2 => Self::Vec2([f(xa[0], xb[0], xc[0]), f(xa[1], xb[1], xc[1])]),
                3 => Self::Vec3([
                    f(xa[0], xb[0], xc[0]),
                    f(xa[1], xb[1], xc[1]),
                    f(xa[2], xb[2], xc[2]),
                ]),
                _ => Self::Vec4([
                    f(xa[0], xb[0], xc[0]),
                    f(xa[1], xb[1], xc[1]),
                    f(xa[2], xb[2], xc[2]),
                    f(xa[3], xb[3], xc[3]),
                ]),
            })
        }

        fn is_vec(self) -> bool {
            matches!(self, Self::Vec2(_) | Self::Vec3(_) | Self::Vec4(_))
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Flow {
        Next,
        Break,
        Continue,
        Return,
    }

    pub(super) struct BoundBufferSlice<'a> {
        pub(super) bytes: &'a mut [u8],
        pub(super) kind: BindingKind,
    }

    pub(super) fn eval_compute_invocation(
        kernel: &ComputeKernel,
        gid: [u32; 3],
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
    ) -> Result<(), String> {
        let mut locals = std::collections::HashMap::new();
        let mut steps = 0usize;
        for stmt in &kernel.body {
            if eval_stmt(
                stmt,
                &kernel.gid_param,
                gid,
                buffers,
                &mut locals,
                &mut steps,
            )? == Flow::Return
            {
                break;
            }
        }
        Ok(())
    }

    fn read_word(bytes: &[u8], idx: usize) -> u32 {
        let Some(byte_off) = idx.checked_mul(4) else {
            return 0;
        };
        match bytes.get(byte_off..byte_off.saturating_add(4)) {
            Some(slice) if slice.len() == 4 => u32::from_le_bytes(slice.try_into().unwrap()),
            _ => 0,
        }
    }

    fn write_word(bytes: &mut [u8], idx: usize, word: u32) {
        let Some(byte_off) = idx.checked_mul(4) else {
            return;
        };
        if let Some(slice) = bytes.get_mut(byte_off..byte_off.saturating_add(4))
            && slice.len() == 4
        {
            slice.copy_from_slice(&word.to_le_bytes());
        }
    }

    fn vec_lane(v: Value, field: &str) -> Result<Value, String> {
        let idx = match field {
            "x" | "r" => 0usize,
            "y" | "g" => 1,
            "z" | "b" => 2,
            "w" | "a" => 3,
            _ => return Err(format!("unsupported wgsl vector field '.{field}'")),
        };
        let slice: &[f32] = match &v {
            Value::Vec2(a) => a,
            Value::Vec3(a) => a,
            Value::Vec4(a) => a,
            _ => return Err(format!("cannot access '.{field}' on scalar value")),
        };
        slice
            .get(idx)
            .copied()
            .map(Value::F32)
            .ok_or_else(|| format!("vector field '.{field}' out of bounds"))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn eval_builtin(func: BuiltinFn, vals: &[Value]) -> Result<Value, String> {
        let flatten_vec = |target: usize| -> Result<[f32; 4], String> {
            if vals.len() == 1 && !vals[0].is_vec() {
                return Ok([vals[0].as_f32(); 4]);
            }
            let mut out = [0.0f32; 4];
            let mut n = 0usize;
            for &v in vals {
                let lanes: &[f32] = match &v {
                    Value::Vec2(a) => a,
                    Value::Vec3(a) => a,
                    Value::Vec4(a) => a,
                    _ => {
                        if n >= target {
                            return Err(
                                "too many components in wgsl vector constructor".to_string()
                            );
                        }
                        out[n] = v.as_f32();
                        n += 1;
                        continue;
                    }
                };
                for &lane in lanes {
                    if n >= target {
                        return Err("too many components in wgsl vector constructor".to_string());
                    }
                    out[n] = lane;
                    n += 1;
                }
            }
            if n != target {
                return Err(format!(
                    "wgsl vec{target} constructor expected {target} components, got {n}"
                ));
            }
            Ok(out)
        };
        match func {
            BuiltinFn::Vec2 => {
                let c = flatten_vec(2)?;
                Ok(Value::Vec2([c[0], c[1]]))
            }
            BuiltinFn::Vec3 => {
                let c = flatten_vec(3)?;
                Ok(Value::Vec3([c[0], c[1], c[2]]))
            }
            BuiltinFn::Vec4 => Ok(Value::Vec4(flatten_vec(4)?)),
            BuiltinFn::Abs => match vals[0] {
                Value::U32(v) => Ok(Value::U32(v)),
                other => Ok(other.map_f32(f32::abs)),
            },
            BuiltinFn::Min => match (vals[0], vals[1]) {
                (Value::U32(a), Value::U32(b)) => Ok(Value::U32(a.min(b))),
                (a, b) => Value::zip2_f32(a, b, f32::min),
            },
            BuiltinFn::Max => match (vals[0], vals[1]) {
                (Value::U32(a), Value::U32(b)) => Ok(Value::U32(a.max(b))),
                (a, b) => Value::zip2_f32(a, b, f32::max),
            },
            BuiltinFn::Clamp => match (vals[0], vals[1], vals[2]) {
                (Value::U32(x), Value::U32(lo), Value::U32(hi)) => {
                    Ok(Value::U32(x.max(lo).min(hi)))
                }
                (x, lo, hi) => Value::zip3_f32(x, lo, hi, |v, l, h| v.max(l).min(h)),
            },
            BuiltinFn::Sqrt => Ok(vals[0].map_f32(f32::sqrt)),
            BuiltinFn::Sin => Ok(vals[0].map_f32(f32::sin)),
            BuiltinFn::Cos => Ok(vals[0].map_f32(f32::cos)),
            BuiltinFn::Floor => Ok(vals[0].map_f32(f32::floor)),
            BuiltinFn::Ceil => Ok(vals[0].map_f32(f32::ceil)),
            // hlsl and wgsl round use round-to-nearest-even
            BuiltinFn::Round => Ok(vals[0].map_f32(f32::round_ties_even)),
            // hlsl frac and wgsl fract compute x - floor(x), even for negative inputs
            BuiltinFn::Fract => Ok(vals[0].map_f32(|x| x - x.floor())),
            BuiltinFn::Mix => Value::zip3_f32(vals[0], vals[1], vals[2], |a, b, t| a + (b - a) * t),
            BuiltinFn::Step => Value::zip2_f32(
                vals[0],
                vals[1],
                |edge, x| {
                    if x >= edge { 1.0 } else { 0.0 }
                },
            ),
            BuiltinFn::Smoothstep => Value::zip3_f32(vals[0], vals[1], vals[2], |lo, hi, x| {
                let t = ((x - lo) / (hi - lo)).clamp(0.0, 1.0);
                t * t * (3.0 - 2.0 * t)
            }),
            BuiltinFn::Pow => Value::zip2_f32(vals[0], vals[1], f32::powf),
            BuiltinFn::Dot => {
                let sum = match (vals[0], vals[1]) {
                    (Value::Vec2(a), Value::Vec2(b)) => a[0] * b[0] + a[1] * b[1],
                    (Value::Vec3(a), Value::Vec3(b)) => a[0] * b[0] + a[1] * b[1] + a[2] * b[2],
                    (Value::Vec4(a), Value::Vec4(b)) => {
                        a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3]
                    }
                    (a, b) if !a.is_vec() && !b.is_vec() => a.as_f32() * b.as_f32(),
                    _ => return Err("wgsl dot() requires matching vector dimensions".to_string()),
                };
                Ok(Value::F32(sum))
            }
            BuiltinFn::Length => {
                let sq = match vals[0] {
                    Value::Vec2(a) => a[0] * a[0] + a[1] * a[1],
                    Value::Vec3(a) => a[0] * a[0] + a[1] * a[1] + a[2] * a[2],
                    Value::Vec4(a) => a[0] * a[0] + a[1] * a[1] + a[2] * a[2] + a[3] * a[3],
                    other => {
                        let v = other.as_f32();
                        return Ok(Value::F32(v.abs()));
                    }
                };
                Ok(Value::F32(sq.sqrt()))
            }
        }
    }

    fn eval_expr(
        expr: &Expr,
        gid_name: &str,
        gid: [u32; 3],
        buffers: &std::collections::HashMap<String, BoundBufferSlice<'_>>,
        locals: &std::collections::HashMap<String, Value>,
    ) -> Result<Value, String> {
        Ok(match expr {
            Expr::U32(v) => Value::U32(*v),
            Expr::F32(v) => Value::F32(*v),
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Ident(n) => locals
                .get(n)
                .copied()
                .ok_or_else(|| format!("undefined wgsl variable '{n}'"))?,
            Expr::Field { base, field } => {
                if let Expr::Ident(base_name) = base.as_ref() {
                    if base_name == gid_name {
                        let v = match field.as_str() {
                            "x" => gid[0],
                            "y" => gid[1],
                            "z" => gid[2],
                            _ => return Err(format!("unsupported global_id field '.{field}'")),
                        };
                        return Ok(Value::U32(v));
                    }
                    if let Some(buf) = buffers.get(base_name) {
                        return match &buf.kind {
                            BindingKind::UniformVec4(scalar) => {
                                let lane = match field.as_str() {
                                    "x" | "r" => 0usize,
                                    "y" | "g" => 1,
                                    "z" | "b" => 2,
                                    "w" | "a" => 3,
                                    _ => {
                                        return Err(format!(
                                            "unsupported uniform vec4 field '.{field}'"
                                        ));
                                    }
                                };
                                let raw = read_word(buf.bytes, lane);
                                Ok(match scalar {
                                    ScalarType::F32 => Value::F32(f32::from_bits(raw)),
                                    ScalarType::U32 => Value::U32(raw),
                                })
                            }
                            BindingKind::UniformStruct(def) => {
                                let (word_idx, scalar) =
                                    def.field_offset_and_type(field).ok_or_else(|| {
                                        format!(
                                            "unknown field '.{field}' on wgsl struct '{}'",
                                            def.name
                                        )
                                    })?;
                                let raw = read_word(buf.bytes, word_idx);
                                Ok(match scalar {
                                    ScalarType::F32 => Value::F32(f32::from_bits(raw)),
                                    ScalarType::U32 => Value::U32(raw),
                                })
                            }
                            _ => Err(format!("cannot access field '.{field}' on '{base_name}'")),
                        };
                    }
                }
                let v = eval_expr(base, gid_name, gid, buffers, locals)?;
                vec_lane(v, field)?
            }
            Expr::ArrayLength(name) => {
                let len = buffers
                    .get(name)
                    .map(|b| (b.bytes.len() / 4) as u32)
                    .ok_or_else(|| format!("unknown wgsl buffer '{name}'"))?;
                Value::U32(len)
            }
            Expr::Index { array, index } => {
                let idx = eval_expr(index, gid_name, gid, buffers, locals)?.as_u32() as usize;
                let buf = buffers
                    .get(array)
                    .ok_or_else(|| format!("unknown wgsl buffer '{array}'"))?;
                let raw = read_word(buf.bytes, idx);
                match buf.kind {
                    BindingKind::StorageRead(ScalarType::F32)
                    | BindingKind::StorageReadWrite(ScalarType::F32) => {
                        Value::F32(f32::from_bits(raw))
                    }
                    _ => Value::U32(raw),
                }
            }
            Expr::Cast { ty, expr } => {
                let v = eval_expr(expr, gid_name, gid, buffers, locals)?;
                match ty {
                    ScalarType::U32 => Value::U32(v.as_u32()),
                    ScalarType::F32 => Value::F32(v.as_f32()),
                }
            }
            Expr::Call { func, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(eval_expr(a, gid_name, gid, buffers, locals)?);
                }
                eval_builtin(*func, &vals)?
            }
            Expr::Unary { op, expr } => {
                let v = eval_expr(expr, gid_name, gid, buffers, locals)?;
                match op {
                    UnaryOp::Neg => match v {
                        Value::F32(f) => Value::F32(-f),
                        Value::Vec2(_) | Value::Vec3(_) | Value::Vec4(_) => v.map_f32(|x| -x),
                        _ => Value::U32(0u32.wrapping_sub(v.as_u32())),
                    },
                    UnaryOp::Not => Value::Bool(!v.as_bool()),
                    UnaryOp::BitNot => Value::U32(!v.as_u32()),
                }
            }
            Expr::Binary { op, lhs, rhs } => {
                let l = eval_expr(lhs, gid_name, gid, buffers, locals)?;
                let r = eval_expr(rhs, gid_name, gid, buffers, locals)?;
                if l.is_vec() || r.is_vec() {
                    return match op {
                        BinaryOp::Add => Value::zip2_f32(l, r, |a, b| a + b),
                        BinaryOp::Sub => Value::zip2_f32(l, r, |a, b| a - b),
                        BinaryOp::Mul => Value::zip2_f32(l, r, |a, b| a * b),
                        BinaryOp::Div => Value::zip2_f32(l, r, |a, b| a / b),
                        _ => Err("unsupported binary operator on wgsl vector".to_string()),
                    };
                }
                let is_float = matches!(l, Value::F32(_)) || matches!(r, Value::F32(_));
                match op {
                    BinaryOp::Add if is_float => Value::F32(l.as_f32() + r.as_f32()),
                    BinaryOp::Sub if is_float => Value::F32(l.as_f32() - r.as_f32()),
                    BinaryOp::Mul if is_float => Value::F32(l.as_f32() * r.as_f32()),
                    BinaryOp::Div if is_float => Value::F32(l.as_f32() / r.as_f32()),
                    BinaryOp::Rem if is_float => Value::F32(l.as_f32() % r.as_f32()),
                    BinaryOp::Lt if is_float => Value::Bool(l.as_f32() < r.as_f32()),
                    BinaryOp::Le if is_float => Value::Bool(l.as_f32() <= r.as_f32()),
                    BinaryOp::Gt if is_float => Value::Bool(l.as_f32() > r.as_f32()),
                    BinaryOp::Ge if is_float => Value::Bool(l.as_f32() >= r.as_f32()),
                    BinaryOp::Eq if is_float => Value::Bool(l.as_f32() == r.as_f32()),
                    BinaryOp::Ne if is_float => Value::Bool(l.as_f32() != r.as_f32()),
                    BinaryOp::Add => Value::U32(l.as_u32().wrapping_add(r.as_u32())),
                    BinaryOp::Sub => Value::U32(l.as_u32().wrapping_sub(r.as_u32())),
                    BinaryOp::Mul => Value::U32(l.as_u32().wrapping_mul(r.as_u32())),
                    BinaryOp::Div => Value::U32(l.as_u32().checked_div(r.as_u32()).unwrap_or(0)),
                    BinaryOp::Rem => Value::U32(l.as_u32().checked_rem(r.as_u32()).unwrap_or(0)),
                    BinaryOp::BitAnd => Value::U32(l.as_u32() & r.as_u32()),
                    BinaryOp::BitOr => Value::U32(l.as_u32() | r.as_u32()),
                    BinaryOp::BitXor => Value::U32(l.as_u32() ^ r.as_u32()),
                    BinaryOp::Shl => Value::U32(l.as_u32().wrapping_shl(r.as_u32() & 31)),
                    BinaryOp::Shr => Value::U32(l.as_u32().wrapping_shr(r.as_u32() & 31)),
                    BinaryOp::Lt => Value::Bool(l.as_u32() < r.as_u32()),
                    BinaryOp::Le => Value::Bool(l.as_u32() <= r.as_u32()),
                    BinaryOp::Gt => Value::Bool(l.as_u32() > r.as_u32()),
                    BinaryOp::Ge => Value::Bool(l.as_u32() >= r.as_u32()),
                    BinaryOp::Eq => Value::Bool(l.as_u32() == r.as_u32()),
                    BinaryOp::Ne => Value::Bool(l.as_u32() != r.as_u32()),
                    BinaryOp::And => Value::Bool(l.as_bool() && r.as_bool()),
                    BinaryOp::Or => Value::Bool(l.as_bool() || r.as_bool()),
                }
            }
        })
    }

    fn eval_stmt(
        stmt: &Stmt,
        gid_name: &str,
        gid: [u32; 3],
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
        locals: &mut std::collections::HashMap<String, Value>,
        steps: &mut usize,
    ) -> Result<Flow, String> {
        match stmt {
            Stmt::Let { name, ty, value } => {
                let mut v = eval_expr(value, gid_name, gid, buffers, locals)?;
                if let Some(LocalType::F32) = ty {
                    v = Value::F32(v.as_f32());
                } else if let Some(LocalType::U32) = ty {
                    v = Value::U32(v.as_u32());
                } else if let Some(LocalType::Bool) = ty {
                    v = Value::Bool(v.as_bool());
                }
                locals.insert(name.clone(), v);
                Ok(Flow::Next)
            }
            Stmt::AssignVar { name, value } => {
                let v = eval_expr(value, gid_name, gid, buffers, locals)?;
                locals.insert(name.clone(), v);
                Ok(Flow::Next)
            }
            Stmt::StoreIndex(store) => {
                let idx =
                    eval_expr(&store.index, gid_name, gid, buffers, locals)?.as_u32() as usize;
                let v = eval_expr(&store.value, gid_name, gid, buffers, locals)?;
                let buf = buffers
                    .get_mut(&store.array)
                    .ok_or_else(|| format!("unknown wgsl storage buffer '{}'", store.array))?;
                let raw = match buf.kind {
                    BindingKind::StorageReadWrite(ScalarType::F32) => v.as_f32().to_bits(),
                    BindingKind::StorageReadWrite(ScalarType::U32) => v.as_u32(),
                    _ => return Err(format!("wgsl buffer '{}' is not read_write", store.array)),
                };
                write_word(buf.bytes, idx, raw);
                Ok(Flow::Next)
            }
            Stmt::If(if_stmt) => {
                let branch = if eval_expr(&if_stmt.cond, gid_name, gid, buffers, locals)?.as_bool()
                {
                    &if_stmt.then_body
                } else {
                    &if_stmt.else_body
                };
                for s in branch {
                    let flow = eval_stmt(s, gid_name, gid, buffers, locals, steps)?;
                    if flow != Flow::Next {
                        return Ok(flow);
                    }
                }
                Ok(Flow::Next)
            }
            Stmt::While(while_stmt) => {
                while eval_expr(&while_stmt.cond, gid_name, gid, buffers, locals)?.as_bool() {
                    *steps += 1;
                    if *steps > MAX_WGSL_LOOP_STEPS {
                        return Err("wgsl loop iteration limit exceeded".to_string());
                    }
                    let mut flow = Flow::Next;
                    for s in &while_stmt.body {
                        flow = eval_stmt(s, gid_name, gid, buffers, locals, steps)?;
                        if flow != Flow::Next {
                            break;
                        }
                    }
                    match flow {
                        Flow::Next | Flow::Continue => {}
                        Flow::Break => break,
                        Flow::Return => return Ok(Flow::Return),
                    }
                }
                Ok(Flow::Next)
            }
            Stmt::For(for_stmt) => {
                if let Some(init) = &for_stmt.init {
                    let flow = eval_stmt(init, gid_name, gid, buffers, locals, steps)?;
                    if flow != Flow::Next {
                        return Ok(flow);
                    }
                }
                loop {
                    if let Some(cond) = &for_stmt.cond
                        && !eval_expr(cond, gid_name, gid, buffers, locals)?.as_bool()
                    {
                        break;
                    }
                    *steps += 1;
                    if *steps > MAX_WGSL_LOOP_STEPS {
                        return Err("wgsl loop iteration limit exceeded".to_string());
                    }
                    let mut flow = Flow::Next;
                    for s in &for_stmt.body {
                        flow = eval_stmt(s, gid_name, gid, buffers, locals, steps)?;
                        if flow != Flow::Next {
                            break;
                        }
                    }
                    match flow {
                        Flow::Next | Flow::Continue => {
                            if let Some(update) = &for_stmt.update {
                                let _ = eval_stmt(update, gid_name, gid, buffers, locals, steps)?;
                            }
                        }
                        Flow::Break => break,
                        Flow::Return => return Ok(Flow::Return),
                    }
                }
                Ok(Flow::Next)
            }
            Stmt::Break => Ok(Flow::Break),
            Stmt::Continue => Ok(Flow::Continue),
            Stmt::Return => Ok(Flow::Return),
        }
    }
}

#[derive(Clone)]
enum ShaderArtifact {
    Wgsl(wgsl::ParsedModule),
    RenderProgram(GpuRenderProgram),
    #[cfg(target_os = "windows")]
    RawHlsl {
        source: String,
        entry_point: String,
        target: String,
    },
    #[cfg(not(target_os = "windows"))]
    RawHlslUnsupported,
}

trait GpuBackend: Send {
    fn create_buffer(&mut self, id: u64, desc: &GpuBufferDescriptor) -> Result<(), String>;
    fn destroy_buffer(&mut self, id: u64);
    fn write_buffer(&mut self, id: u64, offset: u64, data: &[u8]) -> Result<(), String>;
    fn read_buffer(&mut self, id: u64, offset: u64, size: u64) -> Result<Vec<u8>, String>;

    fn create_texture(&mut self, id: u64, desc: &GpuTextureDescriptor) -> Result<(), String>;
    fn destroy_texture(&mut self, id: u64);
    fn write_texture(&mut self, id: u64, data: &[u8], bytes_per_row: u32) -> Result<(), String>;
    fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String>;

    fn create_sampler(&mut self, id: u64, desc: &GpuSamplerDescriptor) -> Result<(), String>;
    fn destroy_sampler(&mut self, id: u64);

    fn create_compute_pipeline(
        &mut self,
        id: u64,
        artifact: &ShaderArtifact,
        entry_point: &str,
    ) -> Result<(), String>;

    fn create_render_pipeline(
        &mut self,
        id: u64,
        artifact: &ShaderArtifact,
        desc: &GpuRenderPipelineDescriptor,
    ) -> Result<(), String>;

    fn submit(
        &mut self,
        commands: &[GpuCommand],
        bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
    ) -> Result<(), String>;
}

// deterministic software backend used on linux/wsl and as a reference backend on windows
mod software {
    use super::*;

    struct SwBuffer {
        data: Vec<u8>,
        usage: GpuBufferUsage,
    }

    struct SwTexture {
        width: u32,
        height: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
        data: Vec<u8>,
    }

    struct SwComputePipeline {
        kernel: wgsl::ComputeKernel,
    }

    enum SwRenderKind {
        Solid {
            color: [f32; 4],
            uniform_binding: Option<(u32, u32)>,
        },
        Gradient {
            top_left: [f32; 4],
            bottom_right: [f32; 4],
        },
        VertexColoredTriangles,
        VertexColoredTriangles3d,
        TexturedQuad {
            uv_scale: [f32; 2],
            uv_offset: [f32; 2],
        },
    }

    struct SwRenderPipeline {
        kind: SwRenderKind,
        blend: GpuBlendState,
        depth_stencil: Option<GpuDepthStencilState>,
    }

    #[derive(Default)]
    pub(super) struct SoftwareBackend {
        buffers: HashMap<u64, SwBuffer>,
        textures: HashMap<u64, SwTexture>,
        samplers: HashMap<u64, GpuSamplerDescriptor>,
        compute_pipelines: HashMap<u64, SwComputePipeline>,
        render_pipelines: HashMap<u64, SwRenderPipeline>,
    }

    fn encode_rgba_pixel(format: GpuTextureFormat, c: [f32; 4]) -> [u8; 4] {
        let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8;
        let (r, g, b, a) = (to_u8(c[0]), to_u8(c[1]), to_u8(c[2]), to_u8(c[3]));
        match format {
            GpuTextureFormat::Rgba8Unorm => [r, g, b, a],
            GpuTextureFormat::Bgra8Unorm => [b, g, r, a],
            GpuTextureFormat::R32Uint => (r as u32).to_le_bytes(),
            GpuTextureFormat::R32Float
            | GpuTextureFormat::Depth24Plus
            | GpuTextureFormat::Depth32Float => c[0].to_le_bytes(),
        }
    }

    fn decode_rgba_pixel(format: GpuTextureFormat, px: [u8; 4]) -> [f32; 4] {
        match format {
            GpuTextureFormat::Rgba8Unorm => [
                f32::from(px[0]) / 255.0,
                f32::from(px[1]) / 255.0,
                f32::from(px[2]) / 255.0,
                f32::from(px[3]) / 255.0,
            ],
            GpuTextureFormat::Bgra8Unorm => [
                f32::from(px[2]) / 255.0,
                f32::from(px[1]) / 255.0,
                f32::from(px[0]) / 255.0,
                f32::from(px[3]) / 255.0,
            ],
            GpuTextureFormat::R32Uint => [u32::from_le_bytes(px) as f32, 0.0, 0.0, 1.0],
            GpuTextureFormat::R32Float
            | GpuTextureFormat::Depth24Plus
            | GpuTextureFormat::Depth32Float => [f32::from_le_bytes(px), 0.0, 0.0, 1.0],
        }
    }

    fn blend_pixel(dst: [f32; 4], src: [f32; 4], blend: GpuBlendState) -> [f32; 4] {
        match blend {
            GpuBlendState::Replace => src,
            GpuBlendState::AlphaBlending => {
                let sa = src[3].clamp(0.0, 1.0);
                let inv = 1.0 - sa;
                [
                    src[0] * sa + dst[0] * inv,
                    src[1] * sa + dst[1] * inv,
                    src[2] * sa + dst[2] * inv,
                    sa + dst[3] * inv,
                ]
            }
        }
    }

    fn quantize_depth(format: GpuTextureFormat, z: f32) -> f32 {
        let clamped = z.clamp(0.0, 1.0);
        match format {
            GpuTextureFormat::Depth24Plus => (clamped * 16_777_215.0).round() / 16_777_215.0,
            _ => clamped,
        }
    }

    fn compare_depth(func: GpuCompareFunction, incoming: f32, existing: f32) -> bool {
        match func {
            GpuCompareFunction::Never => false,
            GpuCompareFunction::Less => incoming < existing,
            GpuCompareFunction::Equal => incoming == existing,
            GpuCompareFunction::LessEqual => incoming <= existing,
            GpuCompareFunction::Greater => incoming > existing,
            GpuCompareFunction::NotEqual => incoming != existing,
            GpuCompareFunction::GreaterEqual => incoming >= existing,
            GpuCompareFunction::Always => true,
        }
    }

    fn test_and_write_depth(
        depth_tex: Option<&mut SwTexture>,
        state: Option<GpuDepthStencilState>,
        x: u32,
        y: u32,
        z: f32,
    ) -> bool {
        let (Some(dtex), Some(ds)) = (depth_tex, state) else {
            return true;
        };
        let idx = ((y as usize) * (dtex.width as usize) + (x as usize)) * 4;
        if idx + 4 > dtex.data.len() {
            return false;
        }
        let existing = f32::from_le_bytes(dtex.data[idx..idx + 4].try_into().unwrap());
        let incoming = quantize_depth(dtex.format, z);
        if !compare_depth(ds.depth_compare, incoming, existing) {
            return false;
        }
        if ds.depth_write_enabled {
            dtex.data[idx..idx + 4].copy_from_slice(&incoming.to_le_bytes());
        }
        true
    }

    fn write_texel(tex: &mut SwTexture, x: u32, y: u32, src: [f32; 4], blend: GpuBlendState) {
        let idx = ((y * tex.width + x) * 4) as usize;
        if idx + 4 > tex.data.len() {
            return;
        }
        let final_color = match blend {
            GpuBlendState::Replace => src,
            GpuBlendState::AlphaBlending => {
                let dst_px: [u8; 4] = tex.data[idx..idx + 4].try_into().unwrap();
                blend_pixel(decode_rgba_pixel(tex.format, dst_px), src, blend)
            }
        };
        let encoded = encode_rgba_pixel(tex.format, final_color);
        tex.data[idx..idx + 4].copy_from_slice(&encoded);
    }

    fn wrap_texel_index(i: i32, dim: u32, mode: GpuAddressMode) -> u32 {
        let d = dim as i32;
        if d <= 1 {
            return 0;
        }
        match mode {
            GpuAddressMode::ClampToEdge => i.clamp(0, d - 1) as u32,
            GpuAddressMode::Repeat => i.rem_euclid(d) as u32,
            GpuAddressMode::MirrorRepeat => {
                let period = d * 2;
                let m = i.rem_euclid(period);
                if m < d {
                    m as u32
                } else {
                    (period - 1 - m) as u32
                }
            }
        }
    }

    fn sample_texel(tex: &SwTexture, x: u32, y: u32) -> [f32; 4] {
        let at = ((y * tex.width + x) * 4) as usize;
        let px: [u8; 4] = tex.data[at..at + 4].try_into().unwrap();
        decode_rgba_pixel(tex.format, px)
    }

    fn sample_texture(tex: &SwTexture, sampler: &GpuSamplerDescriptor, u: f32, v: f32) -> [f32; 4] {
        let linear = sampler.mag_filter == GpuFilterMode::Linear
            || sampler.min_filter == GpuFilterMode::Linear;
        if !linear {
            let fx = (u * tex.width as f32).floor() as i32;
            let fy = (v * tex.height as f32).floor() as i32;
            let sx = wrap_texel_index(fx, tex.width, sampler.address_mode_u);
            let sy = wrap_texel_index(fy, tex.height, sampler.address_mode_v);
            return sample_texel(tex, sx, sy);
        }
        let fx = u * tex.width as f32 - 0.5;
        let fy = v * tex.height as f32 - 0.5;
        let x0i = fx.floor() as i32;
        let y0i = fy.floor() as i32;
        let tx = fx - x0i as f32;
        let ty = fy - y0i as f32;
        let x0 = wrap_texel_index(x0i, tex.width, sampler.address_mode_u);
        let x1 = wrap_texel_index(x0i + 1, tex.width, sampler.address_mode_u);
        let y0 = wrap_texel_index(y0i, tex.height, sampler.address_mode_v);
        let y1 = wrap_texel_index(y0i + 1, tex.height, sampler.address_mode_v);
        let c00 = sample_texel(tex, x0, y0);
        let c10 = sample_texel(tex, x1, y0);
        let c01 = sample_texel(tex, x0, y1);
        let c11 = sample_texel(tex, x1, y1);
        let w00 = (1.0 - tx) * (1.0 - ty);
        let w10 = tx * (1.0 - ty);
        let w01 = (1.0 - tx) * ty;
        let w11 = tx * ty;
        [
            c00[0] * w00 + c10[0] * w10 + c01[0] * w01 + c11[0] * w11,
            c00[1] * w00 + c10[1] * w10 + c01[1] * w01 + c11[1] * w11,
            c00[2] * w00 + c10[2] * w10 + c01[2] * w01 + c11[2] * w11,
            c00[3] * w00 + c10[3] * w10 + c01[3] * w01 + c11[3] * w11,
        ]
    }

    impl GpuBackend for SoftwareBackend {
        fn create_buffer(&mut self, id: u64, desc: &GpuBufferDescriptor) -> Result<(), String> {
            let len = usize::try_from(desc.size)
                .map_err(|_| "gpu buffer size overflows usize".to_string())?;
            self.buffers.insert(
                id,
                SwBuffer {
                    data: vec![0u8; len],
                    usage: desc.usage,
                },
            );
            Ok(())
        }

        fn destroy_buffer(&mut self, id: u64) {
            self.buffers.remove(&id);
        }

        fn write_buffer(&mut self, id: u64, offset: u64, data: &[u8]) -> Result<(), String> {
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| format!("unknown gpu buffer {id}"))?;
            let start = usize::try_from(offset)
                .map_err(|_| "gpu buffer write offset overflow".to_string())?;
            let end = start
                .checked_add(data.len())
                .ok_or_else(|| "gpu buffer write range overflow".to_string())?;
            if end > buf.data.len() {
                return Err(format!(
                    "gpu buffer write {start}..{end} exceeds buffer size {}",
                    buf.data.len()
                ));
            }
            buf.data[start..end].copy_from_slice(data);
            Ok(())
        }

        fn read_buffer(&mut self, id: u64, offset: u64, size: u64) -> Result<Vec<u8>, String> {
            let buf = self
                .buffers
                .get(&id)
                .ok_or_else(|| format!("unknown gpu buffer {id}"))?;
            if !buf.usage.contains(GpuBufferUsage::MAP_READ)
                && !buf.usage.contains(GpuBufferUsage::COPY_SRC)
            {
                return Err("gpu buffer is neither MAP_READ nor COPY_SRC".to_string());
            }
            let start = usize::try_from(offset)
                .map_err(|_| "gpu buffer read offset overflow".to_string())?;
            let len =
                usize::try_from(size).map_err(|_| "gpu buffer read size overflow".to_string())?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| "gpu buffer read range overflow".to_string())?;
            if end > buf.data.len() {
                return Err(format!(
                    "gpu buffer read {start}..{end} exceeds buffer size {}",
                    buf.data.len()
                ));
            }
            Ok(buf.data[start..end].to_vec())
        }

        fn create_texture(&mut self, id: u64, desc: &GpuTextureDescriptor) -> Result<(), String> {
            let len = (desc.width as usize)
                .checked_mul(desc.height as usize)
                .and_then(|px| px.checked_mul(desc.format.bytes_per_pixel() as usize))
                .ok_or_else(|| "gpu texture byte size overflow".to_string())?;
            let mut data = vec![0u8; len];
            if desc.format.is_depth() {
                let one = 1.0f32.to_le_bytes();
                for px in data.as_chunks_mut::<4>().0 {
                    *px = one;
                }
            }
            self.textures.insert(
                id,
                SwTexture {
                    width: desc.width,
                    height: desc.height,
                    format: desc.format,
                    usage: desc.usage,
                    data,
                },
            );
            Ok(())
        }

        fn destroy_texture(&mut self, id: u64) {
            self.textures.remove(&id);
        }

        fn write_texture(
            &mut self,
            id: u64,
            data: &[u8],
            bytes_per_row: u32,
        ) -> Result<(), String> {
            let tex = self
                .textures
                .get_mut(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot write_texture directly to a depth texture".to_string());
            }
            let row_bytes = (tex.width as usize)
                .checked_mul(tex.format.bytes_per_pixel() as usize)
                .ok_or_else(|| "write_texture row byte size overflow".to_string())?;
            if bytes_per_row != 0 && (bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "write_texture bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = (bytes_per_row as usize).max(row_bytes);
            let needed = pitch
                .checked_mul(tex.height as usize)
                .ok_or_else(|| "write_texture byte size overflow".to_string())?;
            if data.len() < needed {
                return Err(format!(
                    "write_texture data length {} smaller than required {needed}",
                    data.len()
                ));
            }
            for y in 0..tex.height as usize {
                let src = &data[y * pitch..y * pitch + row_bytes];
                let dst = &mut tex.data[y * row_bytes..(y + 1) * row_bytes];
                dst.copy_from_slice(src);
            }
            Ok(())
        }

        fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String> {
            let tex = self
                .textures
                .get(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot read_texture directly from a depth texture".to_string());
            }
            if !tex.usage.contains(GpuTextureUsage::COPY_SRC) {
                return Err("gpu texture missing COPY_SRC usage for readback".to_string());
            }
            Ok(tex.data.clone())
        }

        fn create_sampler(&mut self, id: u64, desc: &GpuSamplerDescriptor) -> Result<(), String> {
            self.samplers.insert(id, desc.clone());
            Ok(())
        }

        fn destroy_sampler(&mut self, id: u64) {
            self.samplers.remove(&id);
        }

        fn create_compute_pipeline(
            &mut self,
            id: u64,
            artifact: &ShaderArtifact,
            entry_point: &str,
        ) -> Result<(), String> {
            match artifact {
                ShaderArtifact::Wgsl(wgsl::ParsedModule::Compute(kernel)) => {
                    if kernel.entry_point != entry_point {
                        return Err(format!(
                            "compute entry point '{entry_point}' does not match '{}'",
                            kernel.entry_point
                        ));
                    }
                    self.compute_pipelines.insert(
                        id,
                        SwComputePipeline {
                            kernel: kernel.clone(),
                        },
                    );
                    Ok(())
                }
                _ => Err("software backend requires wgsl compute shader module".to_string()),
            }
        }

        fn create_render_pipeline(
            &mut self,
            id: u64,
            artifact: &ShaderArtifact,
            desc: &GpuRenderPipelineDescriptor,
        ) -> Result<(), String> {
            let kind = match artifact {
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenSolid(c)) => {
                    SwRenderKind::Solid {
                        color: *c,
                        uniform_binding: None,
                    }
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenGradient {
                    top_left,
                    bottom_right,
                }) => SwRenderKind::Gradient {
                    top_left: *top_left,
                    bottom_right: *bottom_right,
                },
                ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles) => {
                    SwRenderKind::VertexColoredTriangles
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles3d) => {
                    SwRenderKind::VertexColoredTriangles3d
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuad) => {
                    SwRenderKind::TexturedQuad {
                        uv_scale: [1.0, 1.0],
                        uv_offset: [0.0, 0.0],
                    }
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuadUv {
                    uv_scale,
                    uv_offset,
                }) => SwRenderKind::TexturedQuad {
                    uv_scale: *uv_scale,
                    uv_offset: *uv_offset,
                },
                ShaderArtifact::Wgsl(wgsl::ParsedModule::RenderSolid {
                    vertex_entry,
                    fragment_entry,
                    color,
                    uniform_binding,
                }) => {
                    if vertex_entry != &desc.vertex_entry || fragment_entry != &desc.fragment_entry
                    {
                        return Err("render entry point mismatch in wgsl module".to_string());
                    }
                    SwRenderKind::Solid {
                        color: *color,
                        uniform_binding: *uniform_binding,
                    }
                }
                _ => {
                    return Err("unsupported render shader module for software backend".to_string());
                }
            };
            self.render_pipelines.insert(
                id,
                SwRenderPipeline {
                    kind,
                    blend: desc.blend,
                    depth_stencil: desc.depth_stencil,
                },
            );
            Ok(())
        }

        fn submit(
            &mut self,
            commands: &[GpuCommand],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            for cmd in commands {
                match cmd {
                    GpuCommand::ComputeDispatch {
                        pipeline,
                        bind_groups: bound,
                        workgroups,
                    } => {
                        self.submit_compute(*pipeline, bound, *workgroups, bind_groups)?;
                    }
                    GpuCommand::RenderPass {
                        attachment,
                        depth_stencil,
                        ops,
                    } => {
                        self.submit_render_pass(*attachment, *depth_stencil, ops, bind_groups)?;
                    }
                    GpuCommand::CopyBufferToBuffer {
                        src,
                        src_offset,
                        dst,
                        dst_offset,
                        size,
                    } => {
                        if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                            return Err("copy_buffer_to_buffer source missing COPY_SRC".to_string());
                        }
                        if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                            return Err(
                                "copy_buffer_to_buffer destination missing COPY_DST".to_string()
                            );
                        }
                        if *size == 0 {
                            continue;
                        }
                        let bytes = self.read_buffer(src.id(), *src_offset, *size)?;
                        self.write_buffer(dst.id(), *dst_offset, &bytes)?;
                    }
                    GpuCommand::CopyTextureToBuffer {
                        src,
                        dst,
                        bytes_per_row,
                    } => {
                        self.submit_copy_texture_to_buffer(*src, *dst, *bytes_per_row)?;
                    }
                    GpuCommand::CopyBufferToTexture {
                        src,
                        bytes_per_row,
                        dst,
                    } => {
                        if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                            return Err(
                                "copy_buffer_to_texture source missing COPY_SRC".to_string()
                            );
                        }
                        if !dst.usage().contains(GpuTextureUsage::COPY_DST) {
                            return Err(
                                "copy_buffer_to_texture destination missing COPY_DST".to_string()
                            );
                        }
                        let buf = self
                            .buffers
                            .get(&src.id())
                            .ok_or_else(|| format!("unknown copy source buffer {}", src.id()))?
                            .data
                            .clone();
                        self.write_texture(dst.id(), &buf, *bytes_per_row)?;
                    }
                }
            }
            Ok(())
        }
    }

    impl SoftwareBackend {
        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_compute(
            &mut self,
            pipeline: GpuComputePipeline,
            bound: &[(u32, GpuBindGroup)],
            workgroups: [u32; 3],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let kernel = self
                .compute_pipelines
                .get(&pipeline.id())
                .ok_or_else(|| format!("unknown compute pipeline {}", pipeline.id()))?
                .kernel
                .clone();
            let mut owned_slices: Vec<(String, u64, usize, usize, wgsl::BindingKind, Vec<u8>)> =
                Vec::new();
            for decl in &kernel.bindings {
                let group_id = bound
                    .iter()
                    .find(|(g, _)| *g == decl.group)
                    .map(|(_, id)| id.id())
                    .ok_or_else(|| format!("missing bind group {}", decl.group))?;
                let entries = bind_groups
                    .get(&group_id)
                    .ok_or_else(|| format!("unknown bind group {group_id}"))?;
                let entry = entries
                    .iter()
                    .find(|e| e.binding == decl.binding)
                    .ok_or_else(|| {
                        format!("missing binding {} in group {}", decl.binding, decl.group)
                    })?;
                let GpuBindingResource::Buffer {
                    buffer,
                    offset,
                    size,
                } = entry.resource
                else {
                    return Err("compute binding expects a buffer resource".to_string());
                };
                let buf = self
                    .buffers
                    .get(&buffer.id())
                    .ok_or_else(|| format!("unknown bound buffer {}", buffer.id()))?;
                let start = usize::try_from(offset)
                    .map_err(|_| "compute buffer binding offset overflow".to_string())?;
                if start > buf.data.len() {
                    return Err("compute buffer binding offset exceeds buffer size".to_string());
                }
                let len = match size {
                    Some(s) => usize::try_from(s)
                        .map_err(|_| "compute buffer binding size overflow".to_string())?,
                    None => buf.data.len() - start,
                };
                let end = start
                    .checked_add(len)
                    .filter(|&e| e <= buf.data.len())
                    .ok_or_else(|| {
                        "compute buffer binding range exceeds buffer size".to_string()
                    })?;
                owned_slices.push((
                    decl.name.clone(),
                    buffer.id(),
                    start,
                    end,
                    decl.kind.clone(),
                    buf.data[start..end].to_vec(),
                ));
            }
            let total_x = workgroups[0].saturating_mul(kernel.workgroup_size[0]);
            let total_y = workgroups[1].saturating_mul(kernel.workgroup_size[1]);
            let total_z = workgroups[2].saturating_mul(kernel.workgroup_size[2]);
            const MAX_SW_INVOCATIONS: u64 = 16 * 1024 * 1024;
            let total_invocations = u64::from(total_x)
                .saturating_mul(u64::from(total_y))
                .saturating_mul(u64::from(total_z));
            if total_invocations > MAX_SW_INVOCATIONS {
                return Err(format!(
                    "software compute invocation count {total_invocations} exceeds {MAX_SW_INVOCATIONS}"
                ));
            }
            {
                let mut map: HashMap<String, wgsl::BoundBufferSlice<'_>> = HashMap::new();
                for (name, _, _, _, kind, slice) in &mut owned_slices {
                    map.insert(
                        name.clone(),
                        wgsl::BoundBufferSlice {
                            bytes: slice.as_mut_slice(),
                            kind: kind.clone(),
                        },
                    );
                }
                for gz in 0..total_z {
                    for gy in 0..total_y {
                        for gx in 0..total_x {
                            wgsl::eval_compute_invocation(&kernel, [gx, gy, gz], &mut map)?;
                        }
                    }
                }
            }
            for (_, buf_id, start, end, kind, data) in owned_slices {
                if matches!(kind, wgsl::BindingKind::StorageReadWrite(_))
                    && let Some(buf) = self.buffers.get_mut(&buf_id)
                {
                    buf.data[start..end].copy_from_slice(&data);
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_buffer(
            &mut self,
            src: GpuTexture,
            dst: GpuBuffer,
            bytes_per_row: u32,
        ) -> Result<(), String> {
            if !src.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_buffer source missing COPY_SRC".to_string());
            }
            if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("copy_texture_to_buffer destination missing COPY_DST".to_string());
            }
            let (row_bytes, height) = {
                let tex = self
                    .textures
                    .get(&src.id())
                    .ok_or_else(|| format!("unknown copy source texture {}", src.id()))?;
                if tex.format.is_depth() {
                    return Err("cannot copy_texture_to_buffer from a depth texture".to_string());
                }
                let rb = (tex.width as usize)
                    .checked_mul(tex.format.bytes_per_pixel() as usize)
                    .ok_or_else(|| "copy_texture_to_buffer row byte size overflow".to_string())?;
                (rb, tex.height as usize)
            };
            if bytes_per_row != 0 && (bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "copy_texture_to_buffer bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = (bytes_per_row as usize).max(row_bytes);
            let total_bytes = pitch
                .checked_mul(height)
                .ok_or_else(|| "copy_texture_to_buffer byte size overflow".to_string())?;
            // validate destination buffer capacity before allocating any staging buffer
            let dst_len = self
                .buffers
                .get(&dst.id())
                .ok_or_else(|| format!("unknown copy dest buffer {}", dst.id()))?
                .data
                .len();
            if total_bytes > dst_len {
                return Err(format!(
                    "copy_texture_to_buffer requires {total_bytes} bytes but destination buffer holds {dst_len}"
                ));
            }
            let tex_data = self.textures.get(&src.id()).unwrap().data.clone();
            let dst_buf = self.buffers.get_mut(&dst.id()).unwrap();
            for y in 0..height {
                dst_buf.data[y * pitch..y * pitch + row_bytes]
                    .copy_from_slice(&tex_data[y * row_bytes..(y + 1) * row_bytes]);
                if pitch > row_bytes {
                    dst_buf.data[y * pitch + row_bytes..(y + 1) * pitch].fill(0);
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_render_pass(
            &mut self,
            attachment: GpuRenderPassColorAttachment,
            depth_stencil: Option<GpuRenderPassDepthStencilAttachment>,
            ops: &[RenderDrawOp],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let target_id = attachment.texture.id();
            let mut target = self
                .textures
                .remove(&target_id)
                .ok_or_else(|| format!("unknown render target texture {target_id}"))?;
            if target.format.is_depth() {
                self.textures.insert(target_id, target);
                return Err("color attachment cannot use a depth texture format".to_string());
            }
            if !target.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                self.textures.insert(target_id, target);
                return Err("render target texture missing RENDER_ATTACHMENT usage".to_string());
            }
            let mut depth_slot: Option<(u64, SwTexture)> = None;
            if let Some(ds_att) = depth_stencil {
                let d_id = ds_att.texture.id();
                if d_id == target_id {
                    self.textures.insert(target_id, target);
                    return Err("depth attachment cannot alias color attachment".to_string());
                }
                let Some(mut dtex) = self.textures.remove(&d_id) else {
                    self.textures.insert(target_id, target);
                    return Err(format!("unknown depth texture {d_id}"));
                };
                if !dtex.format.is_depth()
                    || !dtex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                {
                    self.textures.insert(target_id, target);
                    self.textures.insert(d_id, dtex);
                    return Err(
                        "depth attachment requires depth format and RENDER_ATTACHMENT usage"
                            .to_string(),
                    );
                }
                if dtex.width != target.width || dtex.height != target.height {
                    self.textures.insert(target_id, target);
                    self.textures.insert(d_id, dtex);
                    return Err(
                        "depth attachment dimensions must match color attachment".to_string()
                    );
                }
                if let GpuDepthLoadOp::Clear(clear_z) = ds_att.depth_load_op {
                    let q = quantize_depth(dtex.format, clear_z).to_le_bytes();
                    for px in dtex.data.as_chunks_mut::<4>().0 {
                        *px = q;
                    }
                }
                depth_slot = Some((d_id, dtex));
            }
            if let GpuLoadOp::Clear(rgba) = attachment.load_op {
                let encoded = encode_rgba_pixel(target.format, rgba);
                for px in target.data.as_chunks_mut::<4>().0 {
                    *px = encoded;
                }
            }
            let res = self.execute_render_ops(
                &mut target,
                depth_slot.as_mut().map(|(_, t)| t),
                ops,
                bind_groups,
            );
            self.textures.insert(target_id, target);
            if let Some((d_id, dtex)) = depth_slot {
                self.textures.insert(d_id, dtex);
            }
            res
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn execute_render_ops(
            &self,
            target: &mut SwTexture,
            mut depth_tex: Option<&mut SwTexture>,
            ops: &[RenderDrawOp],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let (tw, th) = (target.width, target.height);
            for op in ops {
                let pipe = self
                    .render_pipelines
                    .get(&op.pipeline.id())
                    .ok_or_else(|| format!("unknown render pipeline {}", op.pipeline.id()))?;
                if let Some(ds) = pipe.depth_stencil {
                    let Some(dt) = depth_tex.as_deref() else {
                        return Err(
                            "render pipeline requires a depth attachment on the render pass"
                                .to_string(),
                        );
                    };
                    if dt.format != ds.format {
                        return Err(format!(
                            "depth attachment format {:?} does not match pipeline {:?}",
                            dt.format, ds.format
                        ));
                    }
                }
                let viewport = op.viewport.unwrap_or([0.0, 0.0, tw as f32, th as f32]);
                let [sx, sy, sw, sh] = op.scissor.unwrap_or([0, 0, tw, th]);
                let bounds = [
                    sx.min(tw),
                    sy.min(th),
                    sx.saturating_add(sw).min(tw),
                    sy.saturating_add(sh).min(th),
                ];
                let [vx, vy, vw, vh] = viewport;
                let [min_x, min_y, max_x, max_y] = bounds;
                match &pipe.kind {
                    SwRenderKind::Solid {
                        color,
                        uniform_binding,
                    } => {
                        let resolved = if let Some((grp, bind)) = uniform_binding {
                            self.read_uniform_vec4(&op.bind_groups, bind_groups, *grp, *bind)?
                        } else {
                            *color
                        };
                        let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
                        let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
                        let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
                        let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
                        for y in y0..y1 {
                            for x in x0..x1 {
                                if test_and_write_depth(
                                    depth_tex.as_deref_mut(),
                                    pipe.depth_stencil,
                                    x,
                                    y,
                                    0.0,
                                ) {
                                    write_texel(target, x, y, resolved, pipe.blend);
                                }
                            }
                        }
                    }
                    SwRenderKind::Gradient {
                        top_left,
                        bottom_right,
                    } => {
                        let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
                        let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
                        let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
                        let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
                        for y in y0..y1 {
                            let v = if vh > 0.0 {
                                ((y as f32 + 0.5 - vy) / vh).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            for x in x0..x1 {
                                let u = if vw > 0.0 {
                                    ((x as f32 + 0.5 - vx) / vw).clamp(0.0, 1.0)
                                } else {
                                    0.0
                                };
                                let t = 0.5 * (u + v);
                                let c = [
                                    top_left[0] + (bottom_right[0] - top_left[0]) * t,
                                    top_left[1] + (bottom_right[1] - top_left[1]) * t,
                                    top_left[2] + (bottom_right[2] - top_left[2]) * t,
                                    top_left[3] + (bottom_right[3] - top_left[3]) * t,
                                ];
                                if test_and_write_depth(
                                    depth_tex.as_deref_mut(),
                                    pipe.depth_stencil,
                                    x,
                                    y,
                                    0.0,
                                ) {
                                    write_texel(target, x, y, c, pipe.blend);
                                }
                            }
                        }
                    }
                    SwRenderKind::VertexColoredTriangles => {
                        self.draw_vertex_triangles(
                            target,
                            depth_tex.as_deref_mut(),
                            op,
                            pipe,
                            viewport,
                            bounds,
                            false,
                        )?;
                    }
                    SwRenderKind::VertexColoredTriangles3d => {
                        self.draw_vertex_triangles(
                            target,
                            depth_tex.as_deref_mut(),
                            op,
                            pipe,
                            viewport,
                            bounds,
                            true,
                        )?;
                    }
                    SwRenderKind::TexturedQuad {
                        uv_scale,
                        uv_offset,
                    } => {
                        self.draw_textured_quad(
                            target,
                            depth_tex.as_deref_mut(),
                            op,
                            pipe,
                            bind_groups,
                            viewport,
                            bounds,
                            *uv_scale,
                            *uv_offset,
                        )?;
                    }
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_vertex_triangles(
            &self,
            target: &mut SwTexture,
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            viewport: [f32; 4],
            bounds: [u32; 4],
            is_3d: bool,
        ) -> Result<(), String> {
            let Some((vb, vb_offset)) = op.vertex_buffer else {
                return Err("vertex colored draw requires a bound vertex buffer".to_string());
            };
            let buf = self
                .buffers
                .get(&vb.id())
                .ok_or_else(|| format!("unknown vertex buffer {}", vb.id()))?;
            let stride = if is_3d { 28usize } else { 24usize };
            let base = usize::try_from(vb_offset)
                .map_err(|_| "vertex buffer offset overflow".to_string())?;
            if base > buf.data.len() {
                return Err("vertex buffer offset exceeds buffer size".to_string());
            }
            let [vx, vy, vw, vh] = viewport;
            let [min_x, min_y, max_x, max_y] = bounds;

            let indices: Option<(Vec<u32>, i32)> = match op.draw {
                RenderDrawKind::NonIndexed { .. } => None,
                RenderDrawKind::Indexed {
                    index_count,
                    first_index,
                    base_vertex,
                } => {
                    let Some((ib, fmt, ib_offset)) = op.index_buffer else {
                        return Err("draw_indexed requires a bound index buffer".to_string());
                    };
                    if !ib.usage().contains(GpuBufferUsage::INDEX) {
                        return Err("index buffer missing INDEX usage".to_string());
                    }
                    let ibuf = self
                        .buffers
                        .get(&ib.id())
                        .ok_or_else(|| format!("unknown index buffer {}", ib.id()))?;
                    let ib_base = usize::try_from(ib_offset)
                        .map_err(|_| "index buffer offset overflow".to_string())?;
                    let elem_size = fmt.byte_size();
                    let mut out = Vec::with_capacity(index_count as usize);
                    for i in 0..index_count {
                        let Some(slot) = first_index.checked_add(i) else {
                            break;
                        };
                        let Some(at) = (slot as usize)
                            .checked_mul(elem_size)
                            .and_then(|o| ib_base.checked_add(o))
                        else {
                            break;
                        };
                        let Some(end) = at.checked_add(elem_size) else {
                            break;
                        };
                        let Some(slice) = ibuf.data.get(at..end) else {
                            break;
                        };
                        let idx = match fmt {
                            GpuIndexFormat::Uint16 => {
                                u32::from(u16::from_le_bytes(slice.try_into().unwrap()))
                            }
                            GpuIndexFormat::Uint32 => u32::from_le_bytes(slice.try_into().unwrap()),
                        };
                        out.push(idx);
                    }
                    Some((out, base_vertex))
                }
            };

            let read_vert = |idx: u32| -> Option<([f32; 3], [f32; 4])> {
                let at = (idx as usize)
                    .checked_mul(stride)
                    .and_then(|o| base.checked_add(o))?;
                let end = at.checked_add(stride)?;
                let slice = buf.data.get(at..end)?;
                let f = |k: usize| f32::from_le_bytes(slice[k * 4..k * 4 + 4].try_into().unwrap());
                let sx = vx + (f(0) * 0.5 + 0.5) * vw;
                let sy = vy + (0.5 - f(1) * 0.5) * vh;
                if is_3d {
                    Some(([sx, sy, f(2)], [f(3), f(4), f(5), f(6)]))
                } else {
                    Some(([sx, sy, 0.0], [f(2), f(3), f(4), f(5)]))
                }
            };

            let tri_count = match (&indices, op.draw) {
                (Some((list, _)), _) => list.len() / 3,
                (None, RenderDrawKind::NonIndexed { vertex_count, .. }) => {
                    (vertex_count / 3) as usize
                }
                _ => 0,
            };

            for tri in 0..tri_count {
                let v_indices = match (&indices, op.draw) {
                    (Some((list, base_v)), _) => {
                        let resolve =
                            |raw: u32| u32::try_from(i64::from(raw) + i64::from(*base_v)).ok();
                        match (
                            resolve(list[tri * 3]),
                            resolve(list[tri * 3 + 1]),
                            resolve(list[tri * 3 + 2]),
                        ) {
                            (Some(a), Some(b), Some(c)) => [a, b, c],
                            _ => continue,
                        }
                    }
                    (None, RenderDrawKind::NonIndexed { first_vertex, .. }) => {
                        let Some(i0) = (tri as u32)
                            .checked_mul(3)
                            .and_then(|o| first_vertex.checked_add(o))
                        else {
                            break;
                        };
                        let (Some(i1), Some(i2)) = (i0.checked_add(1), i0.checked_add(2)) else {
                            break;
                        };
                        [i0, i1, i2]
                    }
                    _ => break,
                };
                let (Some((p0, c0)), Some((p1, c1)), Some((p2, c2))) = (
                    read_vert(v_indices[0]),
                    read_vert(v_indices[1]),
                    read_vert(v_indices[2]),
                ) else {
                    continue;
                };
                let edge = |a: [f32; 3], b: [f32; 3], p: [f32; 2]| -> f32 {
                    (p[0] - a[0]) * (b[1] - a[1]) - (p[1] - a[1]) * (b[0] - a[0])
                };
                let area = edge(p0, p1, [p2[0], p2[1]]);
                if area.abs() < 1e-6 {
                    continue;
                }
                let inv = 1.0 / area;
                let x0 = (p0[0].min(p1[0]).min(p2[0]).floor().max(0.0) as u32)
                    .max(min_x)
                    .min(max_x);
                let y0 = (p0[1].min(p1[1]).min(p2[1]).floor().max(0.0) as u32)
                    .max(min_y)
                    .min(max_y);
                let x1 = (p0[0].max(p1[0]).max(p2[0]).ceil().max(0.0) as u32).min(max_x);
                let y1 = (p0[1].max(p1[1]).max(p2[1]).ceil().max(0.0) as u32).min(max_y);
                for y in y0..y1 {
                    for x in x0..x1 {
                        let p = [x as f32 + 0.5, y as f32 + 0.5];
                        let w0 = edge(p1, p2, p) * inv;
                        let w1 = edge(p2, p0, p) * inv;
                        let w2 = edge(p0, p1, p) * inv;
                        if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
                            let z = w0 * p0[2] + w1 * p1[2] + w2 * p2[2];
                            if !(0.0..=1.0).contains(&z) {
                                continue;
                            }
                            if !test_and_write_depth(
                                depth_tex.as_deref_mut(),
                                pipe.depth_stencil,
                                x,
                                y,
                                z,
                            ) {
                                continue;
                            }
                            let color = [
                                w0 * c0[0] + w1 * c1[0] + w2 * c2[0],
                                w0 * c0[1] + w1 * c1[1] + w2 * c2[1],
                                w0 * c0[2] + w1 * c1[2] + w2 * c2[2],
                                w0 * c0[3] + w1 * c1[3] + w2 * c2[3],
                            ];
                            write_texel(target, x, y, color, pipe.blend);
                        }
                    }
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_textured_quad(
            &self,
            target: &mut SwTexture,
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            viewport: [f32; 4],
            bounds: [u32; 4],
            uv_scale: [f32; 2],
            uv_offset: [f32; 2],
        ) -> Result<(), String> {
            let group_id = op
                .bind_groups
                .iter()
                .find(|(g, _)| *g == 0)
                .map(|(_, id)| id.id())
                .ok_or_else(|| "textured quad requires bind group 0".to_string())?;
            let entries = bind_groups
                .get(&group_id)
                .ok_or_else(|| format!("unknown bind group {group_id}"))?;
            let src_tex_handle = entries
                .iter()
                .find_map(|e| match e.resource {
                    GpuBindingResource::Texture(tex) if e.binding == 0 => Some(tex),
                    _ => None,
                })
                .ok_or_else(|| "textured quad missing texture at binding 0".to_string())?;
            let src_tex = self
                .textures
                .get(&src_tex_handle.id())
                .ok_or_else(|| "unknown sampled source texture".to_string())?;
            let default_sampler = GpuSamplerDescriptor::default();
            let sampler = match entries.iter().find_map(|e| match e.resource {
                GpuBindingResource::Sampler(s) if e.binding == 1 => Some(s),
                _ => None,
            }) {
                Some(handle) => self
                    .samplers
                    .get(&handle.id())
                    .ok_or_else(|| format!("unknown gpu sampler {}", handle.id()))?,
                None => &default_sampler,
            };
            let [vx, vy, vw, vh] = viewport;
            let [min_x, min_y, max_x, max_y] = bounds;
            let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
            let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
            let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
            let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
            for y in y0..y1 {
                let raw_v = if vh > 0.0 {
                    (y as f32 + 0.5 - vy) / vh
                } else {
                    0.0
                };
                let v = raw_v * uv_scale[1] + uv_offset[1];
                for x in x0..x1 {
                    let raw_u = if vw > 0.0 {
                        (x as f32 + 0.5 - vx) / vw
                    } else {
                        0.0
                    };
                    let u = raw_u * uv_scale[0] + uv_offset[0];
                    if test_and_write_depth(depth_tex.as_deref_mut(), pipe.depth_stencil, x, y, 0.0)
                    {
                        let c = sample_texture(src_tex, sampler, u, v);
                        write_texel(target, x, y, c, pipe.blend);
                    }
                }
            }
            Ok(())
        }

        fn read_uniform_vec4(
            &self,
            bound: &[(u32, GpuBindGroup)],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            group: u32,
            binding: u32,
        ) -> Result<[f32; 4], String> {
            let group_id = bound
                .iter()
                .find(|(g, _)| *g == group)
                .map(|(_, id)| id.id())
                .ok_or_else(|| format!("missing uniform bind group {group}"))?;
            let entries = bind_groups
                .get(&group_id)
                .ok_or_else(|| format!("unknown bind group {group_id}"))?;
            let GpuBindingResource::Buffer { buffer, offset, .. } = entries
                .iter()
                .find(|e| e.binding == binding)
                .map(|e| &e.resource)
                .ok_or_else(|| format!("missing uniform binding {binding}"))?
            else {
                return Err("uniform binding requires buffer resource".to_string());
            };
            let buf = self
                .buffers
                .get(&buffer.id())
                .ok_or_else(|| format!("unknown uniform buffer {}", buffer.id()))?;
            let at = usize::try_from(*offset)
                .map_err(|_| "uniform buffer offset overflow".to_string())?;
            let end = at
                .checked_add(16)
                .ok_or_else(|| "uniform buffer range overflow".to_string())?;
            if end > buf.data.len() {
                return Err("uniform vec4 buffer smaller than 16 bytes".to_string());
            }
            let f = |k: usize| {
                f32::from_le_bytes(buf.data[at + k * 4..at + k * 4 + 4].try_into().unwrap())
            };
            Ok([f(0), f(1), f(2), f(3)])
        }
    }
}

// windows d3d11 hardware + warp backend loaded dynamically via d3d11.dll and d3dcompiler_47.dll
#[cfg(target_os = "windows")]
mod d3d11 {
    use super::*;
    use std::ffi::{CString, c_void};
    use std::sync::OnceLock;
    use windows::Win32::Foundation::{HMODULE, RECT};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        D3D_SHADER_MACRO, D3D11_SRV_DIMENSION_BUFFEREX, D3D11_SRV_DIMENSION_TEXTURE2D, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_INDEX_BUFFER,
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
        D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
        D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_BUFFER_UAV,
        D3D11_BUFFER_UAV_FLAG_RAW, D3D11_BUFFEREX_SRV, D3D11_BUFFEREX_SRV_FLAG_RAW,
        D3D11_CLEAR_DEPTH, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_ALWAYS,
        D3D11_COMPARISON_EQUAL, D3D11_COMPARISON_FUNC, D3D11_COMPARISON_GREATER,
        D3D11_COMPARISON_GREATER_EQUAL, D3D11_COMPARISON_LESS, D3D11_COMPARISON_LESS_EQUAL,
        D3D11_COMPARISON_NEVER, D3D11_COMPARISON_NOT_EQUAL, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CULL_NONE,
        D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_WRITE_MASK_ALL, D3D11_DEPTH_WRITE_MASK_ZERO,
        D3D11_FILL_SOLID, D3D11_FILTER_MIN_LINEAR_MAG_MIP_POINT,
        D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FILTER_MIN_MAG_MIP_POINT,
        D3D11_FILTER_MIN_POINT_MAG_LINEAR_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
        D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
        D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_MIRROR, D3D11_TEXTURE_ADDRESS_MODE,
        D3D11_TEXTURE_ADDRESS_WRAP, D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_BUFFER,
        D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11ComputeShader,
        ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device, ID3D11DeviceContext,
        ID3D11InputLayout, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
        ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView,
        ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R16_UINT,
        DXGI_FORMAT_R32_FLOAT, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32_UINT,
        DXGI_FORMAT_R32G32_FLOAT, DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT,
        DXGI_SAMPLE_DESC,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{HRESULT, Interface, PCSTR, s, w};

    const MAX_UAV_SLOTS: usize = wgsl::MAX_UAV_SLOTS as usize;
    const MAX_CB_SLOTS: usize = wgsl::MAX_CB_SLOTS as usize;
    const MAX_SRV_SLOTS: usize = wgsl::MAX_SRV_SLOTS as usize;
    const MAX_SAMPLER_SLOTS: usize = 16;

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

    fn d3d11_create_device_fn() -> Result<CreateDeviceFn, String> {
        static FN: OnceLock<Result<CreateDeviceFn, String>> = OnceLock::new();
        FN.get_or_init(|| {
            // safety: d3d11.dll stays resident for the process lifetime and matches sdk abi
            unsafe {
                let module = LoadLibraryW(w!("d3d11.dll"))
                    .map_err(|e| format!("d3d11.dll load failed: {e}"))?;
                let proc = GetProcAddress(module, s!("D3D11CreateDevice"))
                    .ok_or_else(|| "D3D11CreateDevice export missing".to_string())?;
                Ok(std::mem::transmute::<FarProc, CreateDeviceFn>(proc))
            }
        })
        .as_ref()
        .copied()
        .map_err(Clone::clone)
    }

    fn d3d_compile_fn() -> Result<CompileShaderFn, String> {
        static FN: OnceLock<Result<CompileShaderFn, String>> = OnceLock::new();
        FN.get_or_init(|| {
            // safety: d3dcompiler_47.dll stays resident for process lifetime and matches sdk abi
            unsafe {
                let module = LoadLibraryW(w!("d3dcompiler_47.dll"))
                    .map_err(|e| format!("d3dcompiler_47.dll load failed: {e}"))?;
                let proc = GetProcAddress(module, s!("D3DCompile"))
                    .ok_or_else(|| "D3DCompile export missing".to_string())?;
                Ok(std::mem::transmute::<FarProc, CompileShaderFn>(proc))
            }
        })
        .as_ref()
        .copied()
        .map_err(Clone::clone)
    }

    pub(crate) fn compile_hlsl(source: &str, entry: &str, target: &str) -> Result<Vec<u8>, String> {
        let compile = d3d_compile_fn()?;
        let entry_c = CString::new(entry).map_err(|_| "invalid hlsl entry name".to_string())?;
        let target_c =
            CString::new(target).map_err(|_| "invalid hlsl target profile".to_string())?;
        let mut raw_code: *mut c_void = std::ptr::null_mut();
        let mut raw_errors: *mut c_void = std::ptr::null_mut();
        // safety: source, cstrings, and out-pointers remain valid across the d3dcompile call
        let status = unsafe {
            compile(
                source.as_ptr().cast(),
                source.len(),
                PCSTR::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                PCSTR(entry_c.as_ptr().cast()),
                PCSTR(target_c.as_ptr().cast()),
                0,
                0,
                &mut raw_code,
                &mut raw_errors,
            )
            .ok()
        };
        // safety: non-null com blobs returned by d3dcompile are owned exclusively here
        let code = (!raw_code.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_code) });
        let errors = (!raw_errors.is_null()).then(|| unsafe { ID3DBlob::from_raw(raw_errors) });
        let bytes = |blob: &ID3DBlob| unsafe {
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize())
                .to_vec()
        };
        match (status, code) {
            (Ok(()), Some(blob)) => Ok(bytes(&blob)),
            (status, _) => Err(errors.as_ref().map_or_else(
                || {
                    status
                        .err()
                        .map(|e| format!("hlsl compile failed: {e}"))
                        .unwrap_or_else(|| "hlsl compile produced no bytecode".to_string())
                },
                |err| String::from_utf8_lossy(&bytes(err)).into_owned(),
            )),
        }
    }

    pub(super) fn create_device(warp: bool) -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
        let create = d3d11_create_device_fn()?;
        let driver = if warp {
            D3D_DRIVER_TYPE_WARP
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut raw_dev: *mut c_void = std::ptr::null_mut();
        let mut raw_ctx: *mut c_void = std::ptr::null_mut();
        let mut chosen = D3D_FEATURE_LEVEL_11_0;
        // safety: creates an independent headless d3d11 device and immediate context
        unsafe {
            create(
                std::ptr::null_mut(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                levels.as_ptr(),
                levels.len() as u32,
                D3D11_SDK_VERSION,
                &mut raw_dev,
                &mut chosen,
                &mut raw_ctx,
            )
            .ok()
            .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            if raw_dev.is_null() || raw_ctx.is_null() {
                return Err("D3D11CreateDevice returned null interface".to_string());
            }
            Ok((
                ID3D11Device::from_raw(raw_dev),
                ID3D11DeviceContext::from_raw(raw_ctx),
            ))
        }
    }

    fn dxgi_format(format: GpuTextureFormat) -> DXGI_FORMAT {
        match format {
            GpuTextureFormat::Rgba8Unorm => DXGI_FORMAT_R8G8B8A8_UNORM,
            GpuTextureFormat::Bgra8Unorm => DXGI_FORMAT_B8G8R8A8_UNORM,
            GpuTextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
            GpuTextureFormat::R32Float => DXGI_FORMAT_R32_FLOAT,
            GpuTextureFormat::Depth24Plus => DXGI_FORMAT_D24_UNORM_S8_UINT,
            GpuTextureFormat::Depth32Float => DXGI_FORMAT_D32_FLOAT,
        }
    }

    fn d3d_compare(func: GpuCompareFunction) -> D3D11_COMPARISON_FUNC {
        match func {
            GpuCompareFunction::Never => D3D11_COMPARISON_NEVER,
            GpuCompareFunction::Less => D3D11_COMPARISON_LESS,
            GpuCompareFunction::Equal => D3D11_COMPARISON_EQUAL,
            GpuCompareFunction::LessEqual => D3D11_COMPARISON_LESS_EQUAL,
            GpuCompareFunction::Greater => D3D11_COMPARISON_GREATER,
            GpuCompareFunction::NotEqual => D3D11_COMPARISON_NOT_EQUAL,
            GpuCompareFunction::GreaterEqual => D3D11_COMPARISON_GREATER_EQUAL,
            GpuCompareFunction::Always => D3D11_COMPARISON_ALWAYS,
        }
    }

    fn d3d_address_mode(mode: GpuAddressMode) -> D3D11_TEXTURE_ADDRESS_MODE {
        match mode {
            GpuAddressMode::ClampToEdge => D3D11_TEXTURE_ADDRESS_CLAMP,
            GpuAddressMode::Repeat => D3D11_TEXTURE_ADDRESS_WRAP,
            GpuAddressMode::MirrorRepeat => D3D11_TEXTURE_ADDRESS_MIRROR,
        }
    }

    struct D3dBuffer {
        resource: ID3D11Buffer,
        logical_size: u64,
        byte_width: u32,
        usage: GpuBufferUsage,
        staging: bool,
        uav: Option<ID3D11UnorderedAccessView>,
        srv: Option<ID3D11ShaderResourceView>,
        // shadow buffers for cross-usage or offset constant/vertex/index binds on fl11.0
        shadow_cb: Option<(u32, ID3D11Buffer)>,
        shadow_vb: Option<ID3D11Buffer>,
        shadow_ib: Option<ID3D11Buffer>,
        // cpu mirror for pure constant buffers so partial writes and offset binds stay lossless
        cb_shadow: Option<Vec<u8>>,
    }

    struct D3dTexture {
        resource: ID3D11Texture2D,
        width: u32,
        height: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
        rtv: Option<ID3D11RenderTargetView>,
        dsv: Option<ID3D11DepthStencilView>,
        srv: Option<ID3D11ShaderResourceView>,
    }

    struct D3dComputePipeline {
        shader: ID3D11ComputeShader,
        bindings: Vec<wgsl::BindingDecl>,
    }

    struct D3dRenderPipeline {
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        layout: Option<ID3D11InputLayout>,
        vertex_stride: u32,
        blend: ID3D11BlendState,
        depth_stencil: Option<ID3D11DepthStencilState>,
        depth_format: Option<GpuTextureFormat>,
        uniform_binding: Option<(u32, u32)>,
        uses_texture: bool,
    }

    pub(super) struct D3d11Backend {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        rasterizer: ID3D11RasterizerState,
        sampler: ID3D11SamplerState,
        buffers: HashMap<u64, D3dBuffer>,
        textures: HashMap<u64, D3dTexture>,
        samplers: HashMap<u64, ID3D11SamplerState>,
        compute_pipelines: HashMap<u64, D3dComputePipeline>,
        render_pipelines: HashMap<u64, D3dRenderPipeline>,
    }

    // safety: gpu device serializes all backend access behind a single mutex
    unsafe impl Send for D3d11Backend {}

    impl D3d11Backend {
        pub(super) fn new(warp: bool) -> Result<Self, String> {
            let (device, context) = create_device(warp)?;
            let rs_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            // safety: creates standard solid no-cull scissor-enabled rasterizer state
            unsafe { device.CreateRasterizerState(&rs_desc, Some(&mut rasterizer)) }
                .map_err(|e| format!("CreateRasterizerState failed: {e}"))?;
            let rasterizer = rasterizer.ok_or("CreateRasterizerState returned none")?;

            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler = None;
            // safety: creates standard point-clamp sampler for textured quad draws
            unsafe { device.CreateSamplerState(&samp_desc, Some(&mut sampler)) }
                .map_err(|e| format!("CreateSamplerState failed: {e}"))?;
            let sampler = sampler.ok_or("CreateSamplerState returned none")?;

            Ok(Self {
                device,
                context,
                rasterizer,
                sampler,
                buffers: HashMap::new(),
                textures: HashMap::new(),
                samplers: HashMap::new(),
                compute_pipelines: HashMap::new(),
                render_pipelines: HashMap::new(),
            })
        }

        fn make_blend(&self, mode: GpuBlendState) -> Result<ID3D11BlendState, String> {
            let rt = match mode {
                GpuBlendState::Replace => D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: false.into(),
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                    ..Default::default()
                },
                GpuBlendState::AlphaBlending => D3D11_RENDER_TARGET_BLEND_DESC {
                    BlendEnable: true.into(),
                    SrcBlend: D3D11_BLEND_SRC_ALPHA,
                    DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOp: D3D11_BLEND_OP_ADD,
                    SrcBlendAlpha: D3D11_BLEND_ONE,
                    DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                    BlendOpAlpha: D3D11_BLEND_OP_ADD,
                    RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                },
            };
            let mut desc = D3D11_BLEND_DESC::default();
            desc.RenderTarget[0] = rt;
            let mut blend = None;
            // safety: creates blend state on owned d3d11 device
            unsafe { self.device.CreateBlendState(&desc, Some(&mut blend)) }
                .map_err(|e| format!("CreateBlendState failed: {e}"))?;
            blend.ok_or_else(|| "CreateBlendState returned none".to_string())
        }

        fn make_depth_stencil(
            &self,
            state: GpuDepthStencilState,
        ) -> Result<ID3D11DepthStencilState, String> {
            let desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: if state.depth_write_enabled {
                    D3D11_DEPTH_WRITE_MASK_ALL
                } else {
                    D3D11_DEPTH_WRITE_MASK_ZERO
                },
                DepthFunc: d3d_compare(state.depth_compare),
                StencilEnable: false.into(),
                ..Default::default()
            };
            let mut ds = None;
            // safety: creates depth-stencil state on owned d3d11 device
            unsafe { self.device.CreateDepthStencilState(&desc, Some(&mut ds)) }
                .map_err(|e| format!("CreateDepthStencilState failed: {e}"))?;
            ds.ok_or_else(|| "CreateDepthStencilState returned none".to_string())
        }

        fn unbind_compute(&self) {
            let null_uavs: [Option<ID3D11UnorderedAccessView>; MAX_UAV_SLOTS] = Default::default();
            let null_srvs: [Option<ID3D11ShaderResourceView>; MAX_SRV_SLOTS] = Default::default();
            let null_cbs: [Option<ID3D11Buffer>; MAX_CB_SLOTS] = Default::default();
            let null_samps: [Option<ID3D11SamplerState>; MAX_SAMPLER_SLOTS] = Default::default();
            // safety: clears every bindable compute slot to avoid d3d11 read/write hazards
            unsafe {
                self.context.CSSetUnorderedAccessViews(
                    0,
                    MAX_UAV_SLOTS as u32,
                    Some(null_uavs.as_ptr()),
                    None,
                );
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                self.context.CSSetConstantBuffers(0, Some(&null_cbs));
                self.context.CSSetSamplers(0, Some(&null_samps));
                self.context.CSSetShader(None, None);
            }
        }

        fn unbind_render(&self) {
            let null_srvs: [Option<ID3D11ShaderResourceView>; MAX_SRV_SLOTS] = Default::default();
            let null_cbs: [Option<ID3D11Buffer>; MAX_CB_SLOTS] = Default::default();
            let null_samps: [Option<ID3D11SamplerState>; MAX_SAMPLER_SLOTS] = Default::default();
            // safety: detaches render targets, depth-stencil, index buffer, and all shader slots
            unsafe {
                self.context.OMSetRenderTargets(None, None);
                self.context.OMSetDepthStencilState(None, 0);
                self.context.PSSetShaderResources(0, Some(&null_srvs));
                self.context.PSSetSamplers(0, Some(&null_samps));
                self.context.PSSetConstantBuffers(0, Some(&null_cbs));
                self.context.VSSetConstantBuffers(0, Some(&null_cbs));
                self.context.IASetIndexBuffer(None, DXGI_FORMAT_R32_UINT, 0);
                self.context.VSSetShader(None, None);
                self.context.PSSetShader(None, None);
            }
        }

        fn resolve_cb(
            &mut self,
            buf_id: u64,
            offset: u64,
            size: Option<u64>,
        ) -> Result<ID3D11Buffer, String> {
            let (logical_size, is_storage, byte_width) = {
                let buf = self
                    .buffers
                    .get(&buf_id)
                    .ok_or_else(|| format!("unknown uniform buffer {buf_id}"))?;
                (
                    buf.logical_size,
                    buf.usage.contains(GpuBufferUsage::STORAGE),
                    buf.byte_width,
                )
            };
            if offset > logical_size {
                return Err("uniform buffer binding offset exceeds buffer size".to_string());
            }
            let len = size.unwrap_or(logical_size - offset);
            let end = offset
                .checked_add(len)
                .filter(|&e| e <= logical_size)
                .ok_or_else(|| "uniform buffer binding range exceeds buffer size".to_string())?;
            if offset == 0 && !is_storage && (size.is_none() || end == logical_size) {
                return Ok(self.buffers.get(&buf_id).unwrap().resource.clone());
            }
            let raw_len = u32::try_from(len.max(16))
                .map_err(|_| "uniform buffer slice exceeds d3d11 u32 width".to_string())?;
            let cb_width = raw_len.div_ceil(16) * 16;
            let bytes = if let Some(shadow) =
                self.buffers.get(&buf_id).and_then(|b| b.cb_shadow.as_ref())
            {
                let start = usize::try_from(offset)
                    .map_err(|_| "uniform buffer offset overflow".to_string())?;
                let end_u = usize::try_from(end)
                    .map_err(|_| "uniform buffer range overflow".to_string())?;
                shadow[start..end_u].to_vec()
            } else if offset == 0 && len == logical_size {
                // fast path: full gpu-side copy for offset-0 storage+uniform buffers
                let mut buf = self.buffers.remove(&buf_id).unwrap();
                let cb = match &buf.shadow_cb {
                    Some((w, cb)) if *w == cb_width => cb.clone(),
                    _ => {
                        let desc = D3D11_BUFFER_DESC {
                            ByteWidth: cb_width,
                            Usage: D3D11_USAGE_DEFAULT,
                            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                            ..Default::default()
                        };
                        let mut created = None;
                        // safety: allocates shadow constant buffer aligned to 16 bytes
                        let r =
                            unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) };
                        if let Err(e) = r {
                            self.buffers.insert(buf_id, buf);
                            return Err(format!("CreateBuffer shadow cb failed: {e}"));
                        }
                        let Some(cb) = created else {
                            self.buffers.insert(buf_id, buf);
                            return Err("shadow cb returned none".to_string());
                        };
                        buf.shadow_cb = Some((cb_width, cb.clone()));
                        cb
                    }
                };
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: byte_width,
                    bottom: 1,
                    back: 1,
                };
                // safety: copies source storage buffer into 16-byte-aligned shadow constant buffer
                unsafe {
                    self.context.CopySubresourceRegion(
                        &cb,
                        0,
                        0,
                        0,
                        0,
                        &buf.resource,
                        0,
                        Some(&src_box),
                    );
                }
                self.buffers.insert(buf_id, buf);
                return Ok(cb);
            } else {
                self.read_buffer_unchecked(buf_id, offset, len)?
            };
            let mut padded = vec![0u8; cb_width as usize];
            padded[..bytes.len()].copy_from_slice(&bytes);
            let mut buf = self.buffers.remove(&buf_id).unwrap();
            let cb = match &buf.shadow_cb {
                Some((w, cb)) if *w == cb_width => cb.clone(),
                _ => {
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: cb_width,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    };
                    let mut created = None;
                    // safety: allocates shadow constant buffer aligned to 16 bytes
                    let r = unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) };
                    if let Err(e) = r {
                        self.buffers.insert(buf_id, buf);
                        return Err(format!("CreateBuffer shadow cb failed: {e}"));
                    }
                    let Some(cb) = created else {
                        self.buffers.insert(buf_id, buf);
                        return Err("shadow cb returned none".to_string());
                    };
                    buf.shadow_cb = Some((cb_width, cb.clone()));
                    cb
                }
            };
            // safety: padded covers the entire shadow constant buffer byte width
            unsafe {
                self.context
                    .UpdateSubresource(&cb, 0, None, padded.as_ptr().cast(), 0, 0);
            }
            self.buffers.insert(buf_id, buf);
            Ok(cb)
        }

        fn read_buffer_unchecked(
            &self,
            id: u64,
            offset: u64,
            size: u64,
        ) -> Result<Vec<u8>, String> {
            let buf = self
                .buffers
                .get(&id)
                .ok_or_else(|| format!("unknown gpu buffer {id}"))?;
            let end = offset
                .checked_add(size)
                .ok_or_else(|| "gpu buffer read range overflow".to_string())?;
            if end > buf.logical_size {
                return Err(format!(
                    "gpu buffer read {offset}..{end} exceeds buffer size {}",
                    buf.logical_size
                ));
            }
            if size == 0 {
                return Ok(Vec::new());
            }
            let start = usize::try_from(offset)
                .map_err(|_| "gpu buffer read offset overflow".to_string())?;
            let read_len =
                usize::try_from(size).map_err(|_| "gpu buffer read size overflow".to_string())?;
            let staging = if buf.staging {
                buf.resource.clone()
            } else {
                let desc = D3D11_BUFFER_DESC {
                    ByteWidth: buf.byte_width,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    ..Default::default()
                };
                let mut created = None;
                // safety: creates staging buffer matching source byte width for cpu readback
                unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) }
                    .map_err(|e| format!("staging buffer creation failed: {e}"))?;
                let created = created.ok_or("staging buffer returned none")?;
                // safety: source and staging buffers share identical byte_width
                unsafe {
                    self.context.CopyResource(&created, &buf.resource);
                }
                created
            };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // safety: maps staging buffer for cpu read and unmaps unconditionally before return
            unsafe {
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("staging buffer Map failed: {e}"))?;
                let bytes =
                    std::slice::from_raw_parts(mapped.pData.cast::<u8>().add(start), read_len)
                        .to_vec();
                self.context.Unmap(&staging, 0);
                Ok(bytes)
            }
        }

        fn sync_shadow_vb(&self, buf: &mut D3dBuffer) -> Result<ID3D11Buffer, String> {
            let vb = match &buf.shadow_vb {
                Some(vb) => vb.clone(),
                None => {
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: buf.byte_width,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                        ..Default::default()
                    };
                    let mut created = None;
                    // safety: allocates shadow vertex buffer matching source byte width
                    unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) }
                        .map_err(|e| format!("CreateBuffer shadow vb failed: {e}"))?;
                    let vb = created.ok_or("shadow vb returned none")?;
                    buf.shadow_vb = Some(vb.clone());
                    vb
                }
            };
            // safety: buffers share exact byte width
            unsafe {
                self.context.CopyResource(&vb, &buf.resource);
            }
            Ok(vb)
        }

        fn sync_shadow_ib(&self, buf: &mut D3dBuffer) -> Result<ID3D11Buffer, String> {
            let ib = match &buf.shadow_ib {
                Some(ib) => ib.clone(),
                None => {
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: buf.byte_width,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_INDEX_BUFFER.0 as u32,
                        ..Default::default()
                    };
                    let mut created = None;
                    // safety: allocates shadow index buffer matching source byte width
                    unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) }
                        .map_err(|e| format!("CreateBuffer shadow ib failed: {e}"))?;
                    let ib = created.ok_or("shadow ib returned none")?;
                    buf.shadow_ib = Some(ib.clone());
                    ib
                }
            };
            // safety: buffers share exact byte width
            unsafe {
                self.context.CopyResource(&ib, &buf.resource);
            }
            Ok(ib)
        }
    }

    impl GpuBackend for D3d11Backend {
        fn create_buffer(&mut self, id: u64, desc: &GpuBufferDescriptor) -> Result<(), String> {
            let raw_len = u32::try_from(desc.size.max(4))
                .map_err(|_| "gpu buffer exceeds d3d11 u32 byte width".to_string())?;
            let is_storage = desc.usage.contains(GpuBufferUsage::STORAGE);
            let is_uniform = desc.usage.contains(GpuBufferUsage::UNIFORM);
            let is_vertex = desc.usage.contains(GpuBufferUsage::VERTEX);
            let is_index = desc.usage.contains(GpuBufferUsage::INDEX);
            let staging_only = desc.usage.contains(GpuBufferUsage::MAP_READ)
                && !is_storage
                && !is_uniform
                && !is_vertex
                && !is_index;
            let is_pure_cb = is_uniform && !is_storage;

            let byte_width = if is_pure_cb {
                raw_len.div_ceil(16) * 16
            } else {
                raw_len.div_ceil(4) * 4
            };

            let (usage, bind_flags, cpu_access, misc_flags) = if staging_only {
                (
                    D3D11_USAGE_STAGING,
                    0u32,
                    D3D11_CPU_ACCESS_READ.0 as u32,
                    0u32,
                )
            } else if is_storage {
                (
                    D3D11_USAGE_DEFAULT,
                    (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                    0u32,
                    D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
                )
            } else if is_pure_cb {
                (
                    D3D11_USAGE_DEFAULT,
                    D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    0u32,
                    0u32,
                )
            } else {
                let mut flags = 0u32;
                if is_vertex {
                    flags |= D3D11_BIND_VERTEX_BUFFER.0 as u32;
                }
                if is_index {
                    flags |= D3D11_BIND_INDEX_BUFFER.0 as u32;
                }
                if flags == 0 {
                    // default copyable gpu buffer needs at least one bind flag on d3d11
                    flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
                (D3D11_USAGE_DEFAULT, flags, 0u32, 0u32)
            };

            let buf_desc = D3D11_BUFFER_DESC {
                ByteWidth: byte_width,
                Usage: usage,
                BindFlags: bind_flags,
                CPUAccessFlags: cpu_access,
                MiscFlags: misc_flags,
                StructureByteStride: 0,
            };
            let mut resource = None;
            // safety: creates buffer matching validated d3d11 constraints
            unsafe {
                self.device
                    .CreateBuffer(&buf_desc, None, Some(&mut resource))
            }
            .map_err(|e| format!("d3d11 CreateBuffer failed: {e}"))?;
            let resource = resource.ok_or("d3d11 CreateBuffer returned none")?;

            let (uav, srv) = if is_storage {
                let num_elems = byte_width / 4;
                let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D11_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D11_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: num_elems,
                            Flags: D3D11_BUFFER_UAV_FLAG_RAW.0 as u32,
                        },
                    },
                };
                let mut uav_out = None;
                // safety: buffer was created with allow_raw_views and unordered_access bind flag
                unsafe {
                    self.device.CreateUnorderedAccessView(
                        &resource,
                        Some(&uav_desc),
                        Some(&mut uav_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateUnorderedAccessView failed: {e}"))?;

                let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        BufferEx: D3D11_BUFFEREX_SRV {
                            FirstElement: 0,
                            NumElements: num_elems,
                            Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
                        },
                    },
                };
                let mut srv_out = None;
                // safety: buffer was created with allow_raw_views and shader_resource bind flag
                unsafe {
                    self.device.CreateShaderResourceView(
                        &resource,
                        Some(&srv_desc),
                        Some(&mut srv_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateShaderResourceView failed: {e}"))?;
                (uav_out, srv_out)
            } else {
                (None, None)
            };

            self.buffers.insert(
                id,
                D3dBuffer {
                    resource,
                    logical_size: desc.size,
                    byte_width,
                    usage: desc.usage,
                    staging: staging_only,
                    uav,
                    srv,
                    shadow_cb: None,
                    shadow_vb: None,
                    shadow_ib: None,
                    cb_shadow: is_pure_cb.then(|| vec![0u8; byte_width as usize]),
                },
            );
            Ok(())
        }

        fn destroy_buffer(&mut self, id: u64) {
            self.buffers.remove(&id);
        }

        fn write_buffer(&mut self, id: u64, offset: u64, data: &[u8]) -> Result<(), String> {
            let buf = self
                .buffers
                .get_mut(&id)
                .ok_or_else(|| format!("unknown gpu buffer {id}"))?;
            let end = offset
                .checked_add(data.len() as u64)
                .ok_or_else(|| "gpu buffer write range overflow".to_string())?;
            if end > buf.logical_size {
                return Err(format!(
                    "gpu buffer write {offset}..{end} exceeds buffer size {}",
                    buf.logical_size
                ));
            }
            if data.is_empty() {
                return Ok(());
            }
            let left = u32::try_from(offset)
                .map_err(|_| "gpu buffer write offset overflows u32".to_string())?;
            let right =
                u32::try_from(end).map_err(|_| "gpu buffer write end overflows u32".to_string())?;
            if let Some(shadow) = buf.cb_shadow.as_mut() {
                // d3d11 forbids partial subresource updates on constant buffers without d3d11.1 flag
                let start = left as usize;
                shadow[start..start + data.len()].copy_from_slice(data);
                // safety: shadow covers the entire constant buffer byte width
                unsafe {
                    self.context.UpdateSubresource(
                        &buf.resource,
                        0,
                        None,
                        shadow.as_ptr().cast(),
                        0,
                        0,
                    );
                }
            } else if buf.staging {
                // staging readback buffers cannot take subresource updates; upload via temp buffer
                let tmp_desc = D3D11_BUFFER_DESC {
                    ByteWidth: buf.byte_width,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let mut tmp = None;
                // safety: creates temporary upload buffer for staging initialization
                unsafe { self.device.CreateBuffer(&tmp_desc, None, Some(&mut tmp)) }
                    .map_err(|e| format!("temp upload buffer failed: {e}"))?;
                let tmp = tmp.ok_or("temp upload buffer returned none")?;
                let dst_box = D3D11_BOX {
                    left,
                    top: 0,
                    front: 0,
                    right,
                    bottom: 1,
                    back: 1,
                };
                // safety: dst_box matches data length and lies inside byte_width
                unsafe {
                    self.context.UpdateSubresource(
                        &tmp,
                        0,
                        Some(&dst_box),
                        data.as_ptr().cast(),
                        0,
                        0,
                    );
                    self.context.CopySubresourceRegion(
                        &buf.resource,
                        0,
                        left,
                        0,
                        0,
                        &tmp,
                        0,
                        Some(&dst_box),
                    );
                }
            } else {
                let dst_box = D3D11_BOX {
                    left,
                    top: 0,
                    front: 0,
                    right,
                    bottom: 1,
                    back: 1,
                };
                // safety: dst_box matches exact data length within buffer byte_width
                unsafe {
                    self.context.UpdateSubresource(
                        &buf.resource,
                        0,
                        Some(&dst_box),
                        data.as_ptr().cast(),
                        0,
                        0,
                    );
                }
            }
            Ok(())
        }

        fn read_buffer(&mut self, id: u64, offset: u64, size: u64) -> Result<Vec<u8>, String> {
            let buf = self
                .buffers
                .get(&id)
                .ok_or_else(|| format!("unknown gpu buffer {id}"))?;
            if !buf.usage.contains(GpuBufferUsage::MAP_READ)
                && !buf.usage.contains(GpuBufferUsage::COPY_SRC)
            {
                return Err("gpu buffer is neither MAP_READ nor COPY_SRC".to_string());
            }
            self.read_buffer_unchecked(id, offset, size)
        }

        fn create_texture(&mut self, id: u64, desc: &GpuTextureDescriptor) -> Result<(), String> {
            let is_depth = desc.format.is_depth();
            let fmt = dxgi_format(desc.format);
            let mut bind_flags = 0u32;
            if is_depth {
                bind_flags = D3D11_BIND_DEPTH_STENCIL.0 as u32;
            } else {
                if desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                    bind_flags |= D3D11_BIND_RENDER_TARGET.0 as u32;
                }
                if desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
                    bind_flags |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
                if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
                    bind_flags |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
                }
                if bind_flags == 0 {
                    bind_flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
            }
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.width,
                Height: desc.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind_flags,
                ..Default::default()
            };
            let mut resource = None;
            // safety: creates default 2d texture on owned d3d11 device
            unsafe {
                self.device
                    .CreateTexture2D(&tex_desc, None, Some(&mut resource))
            }
            .map_err(|e| format!("d3d11 CreateTexture2D failed: {e}"))?;
            let resource = resource.ok_or("d3d11 CreateTexture2D returned none")?;

            let dsv = if is_depth {
                let mut dsv_out = None;
                // safety: depth texture created with depth_stencil bind flag
                unsafe {
                    self.device
                        .CreateDepthStencilView(&resource, None, Some(&mut dsv_out))
                }
                .map_err(|e| format!("d3d11 CreateDepthStencilView failed: {e}"))?;
                dsv_out
            } else {
                None
            };
            let rtv = if !is_depth && desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                let mut rtv_out = None;
                // safety: texture created with render_target bind flag
                unsafe {
                    self.device
                        .CreateRenderTargetView(&resource, None, Some(&mut rtv_out))
                }
                .map_err(|e| format!("d3d11 CreateRenderTargetView failed: {e}"))?;
                rtv_out
            } else {
                None
            };
            let srv = if !is_depth && desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
                let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_SRV {
                            MostDetailedMip: 0,
                            MipLevels: 1,
                        },
                    },
                };
                let mut srv_out = None;
                // safety: texture created with shader_resource bind flag
                unsafe {
                    self.device.CreateShaderResourceView(
                        &resource,
                        Some(&srv_desc),
                        Some(&mut srv_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateShaderResourceView failed: {e}"))?;
                srv_out
            } else {
                None
            };
            self.textures.insert(
                id,
                D3dTexture {
                    resource,
                    width: desc.width,
                    height: desc.height,
                    format: desc.format,
                    usage: desc.usage,
                    rtv,
                    dsv,
                    srv,
                },
            );
            Ok(())
        }

        fn destroy_texture(&mut self, id: u64) {
            self.textures.remove(&id);
        }

        fn write_texture(
            &mut self,
            id: u64,
            data: &[u8],
            bytes_per_row: u32,
        ) -> Result<(), String> {
            let tex = self
                .textures
                .get(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot write_texture directly to a depth texture".to_string());
            }
            let row_bytes = tex
                .width
                .checked_mul(tex.format.bytes_per_pixel())
                .ok_or_else(|| "write_texture row byte size overflow".to_string())?;
            if bytes_per_row != 0 && bytes_per_row < row_bytes {
                return Err(format!(
                    "write_texture bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = bytes_per_row.max(row_bytes);
            let needed = (pitch as usize)
                .checked_mul(tex.height as usize)
                .ok_or_else(|| "write_texture byte size overflow".to_string())?;
            if data.len() < needed {
                return Err(format!(
                    "write_texture data length {} smaller than required {needed}",
                    data.len()
                ));
            }
            // safety: data slice has at least pitch * height readable bytes
            unsafe {
                self.context.UpdateSubresource(
                    &tex.resource,
                    0,
                    None,
                    data.as_ptr().cast(),
                    pitch,
                    0,
                );
            }
            Ok(())
        }

        fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String> {
            let tex = self
                .textures
                .get(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot read_texture directly from a depth texture".to_string());
            }
            if !tex.usage.contains(GpuTextureUsage::COPY_SRC) {
                return Err("gpu texture missing COPY_SRC usage for readback".to_string());
            }
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: tex.width,
                Height: tex.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: dxgi_format(tex.format),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging = None;
            // safety: creates cpu-readable staging texture with identical dimensions and format
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            }
            .map_err(|e| format!("staging texture creation failed: {e}"))?;
            let staging = staging.ok_or("staging texture returned none")?;
            // safety: copies default texture into staging and maps row-by-row
            unsafe {
                self.context.CopyResource(&staging, &tex.resource);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("staging texture Map failed: {e}"))?;
                let row_bytes = tex.width as usize * 4;
                let pitch = mapped.RowPitch as usize;
                let mut out = vec![0u8; row_bytes * tex.height as usize];
                for y in 0..tex.height as usize {
                    let src = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * pitch),
                        row_bytes,
                    );
                    out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
                }
                self.context.Unmap(&staging, 0);
                Ok(out)
            }
        }

        fn create_sampler(&mut self, id: u64, desc: &GpuSamplerDescriptor) -> Result<(), String> {
            let filter = match (desc.min_filter, desc.mag_filter) {
                (GpuFilterMode::Nearest, GpuFilterMode::Nearest) => D3D11_FILTER_MIN_MAG_MIP_POINT,
                (GpuFilterMode::Linear, GpuFilterMode::Linear) => {
                    D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT
                }
                (GpuFilterMode::Nearest, GpuFilterMode::Linear) => {
                    D3D11_FILTER_MIN_POINT_MAG_LINEAR_MIP_POINT
                }
                (GpuFilterMode::Linear, GpuFilterMode::Nearest) => {
                    D3D11_FILTER_MIN_LINEAR_MAG_MIP_POINT
                }
            };
            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: filter,
                AddressU: d3d_address_mode(desc.address_mode_u),
                AddressV: d3d_address_mode(desc.address_mode_v),
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut created = None;
            // safety: creates sampler state on owned d3d11 device
            unsafe {
                self.device
                    .CreateSamplerState(&samp_desc, Some(&mut created))
            }
            .map_err(|e| format!("d3d11 CreateSamplerState failed: {e}"))?;
            let sampler = created.ok_or("d3d11 CreateSamplerState returned none")?;
            self.samplers.insert(id, sampler);
            Ok(())
        }

        fn destroy_sampler(&mut self, id: u64) {
            self.samplers.remove(&id);
        }

        fn create_compute_pipeline(
            &mut self,
            id: u64,
            artifact: &ShaderArtifact,
            entry_point: &str,
        ) -> Result<(), String> {
            let (bytecode, bindings) = match artifact {
                ShaderArtifact::Wgsl(wgsl::ParsedModule::Compute(kernel)) => {
                    if kernel.entry_point != entry_point {
                        return Err(format!(
                            "compute entry point '{entry_point}' does not match '{}'",
                            kernel.entry_point
                        ));
                    }
                    let hlsl = wgsl::lower_compute_to_hlsl(kernel)?;
                    let bc = compile_hlsl(&hlsl, &kernel.entry_point, "cs_5_0")?;
                    (bc, kernel.bindings.clone())
                }
                ShaderArtifact::RawHlsl {
                    source,
                    entry_point: hlsl_entry,
                    target,
                } => {
                    let ep = if entry_point.is_empty() {
                        hlsl_entry.as_str()
                    } else {
                        entry_point
                    };
                    let bc = compile_hlsl(source, ep, target)?;
                    (bc, Vec::new())
                }
                _ => return Err("invalid shader module for compute pipeline".to_string()),
            };
            let mut shader = None;
            // safety: bytecode came directly from d3dcompile for cs_5_0
            unsafe {
                self.device
                    .CreateComputeShader(&bytecode, None, Some(&mut shader))
            }
            .map_err(|e| format!("d3d11 CreateComputeShader failed: {e}"))?;
            let shader = shader.ok_or("CreateComputeShader returned none")?;
            self.compute_pipelines
                .insert(id, D3dComputePipeline { shader, bindings });
            Ok(())
        }

        fn create_render_pipeline(
            &mut self,
            id: u64,
            artifact: &ShaderArtifact,
            desc: &GpuRenderPipelineDescriptor,
        ) -> Result<(), String> {
            const FULLSCREEN_VS: &str = r#"
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut vs_main(uint vid : SV_VertexID) {
    float2 p = float2((vid == 1) ? 3.0f : -1.0f, (vid == 2) ? -3.0f : 1.0f);
    VSOut o;
    o.pos = float4(p, 0.0f, 1.0f);
    o.uv = float2(p.x * 0.5f + 0.5f, 0.5f - p.y * 0.5f);
    return o;
}
"#;
            const VERTEX_COLOR_HLSL: &str = r#"
struct VSIn { float2 pos : POSITION; float4 color : COLOR0; };
struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };
VSOut vs_main(VSIn i) {
    VSOut o;
    o.pos = float4(i.pos, 0.0f, 1.0f);
    o.color = i.color;
    return o;
}
float4 ps_main(VSOut i) : SV_Target0 { return i.color; }
"#;
            const VERTEX_COLOR_3D_HLSL: &str = r#"
struct VSIn { float3 pos : POSITION; float4 color : COLOR0; };
struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };
VSOut vs_main(VSIn i) {
    VSOut o;
    o.pos = float4(i.pos, 1.0f);
    o.color = i.color;
    return o;
}
float4 ps_main(VSOut i) : SV_Target0 { return i.color; }
"#;
            const TEXTURED_PS: &str = r#"
Texture2D src_tex : register(t0);
SamplerState src_samp : register(s0);
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
float4 ps_main(VSOut i) : SV_Target0 { return src_tex.Sample(src_samp, i.uv); }
"#;

            let (vs_bc, ps_bc, vertex_stride, uniform_binding, uses_texture) = match artifact {
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenSolid(c)) => {
                    let ps_src = format!(
                        "struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                         float4 ps_main(VSOut i) : SV_Target0 {{ return float4({:.7}f, {:.7}f, {:.7}f, {:.7}f); }}",
                        c[0], c[1], c[2], c[3]
                    );
                    (
                        compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        0u32,
                        None,
                        false,
                    )
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenGradient {
                    top_left: a,
                    bottom_right: b,
                }) => {
                    let ps_src = format!(
                        "struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                         float4 ps_main(VSOut i) : SV_Target0 {{\n\
                             float t = 0.5f * (saturate(i.uv.x) + saturate(i.uv.y));\n\
                             float4 a = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);\n\
                             float4 b = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);\n\
                             return lerp(a, b, t);\n\
                         }}",
                        a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]
                    );
                    (
                        compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        0u32,
                        None,
                        false,
                    )
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles) => (
                    compile_hlsl(VERTEX_COLOR_HLSL, "vs_main", "vs_5_0")?,
                    compile_hlsl(VERTEX_COLOR_HLSL, "ps_main", "ps_5_0")?,
                    24u32,
                    None,
                    false,
                ),
                ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles3d) => (
                    compile_hlsl(VERTEX_COLOR_3D_HLSL, "vs_main", "vs_5_0")?,
                    compile_hlsl(VERTEX_COLOR_3D_HLSL, "ps_main", "ps_5_0")?,
                    28u32,
                    None,
                    false,
                ),
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuad) => (
                    compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                    compile_hlsl(TEXTURED_PS, "ps_main", "ps_5_0")?,
                    0u32,
                    None,
                    true,
                ),
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuadUv {
                    uv_scale,
                    uv_offset,
                }) => {
                    let ps_src = format!(
                        "Texture2D src_tex : register(t0);\n\
                         SamplerState src_samp : register(s0);\n\
                         struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                         float4 ps_main(VSOut i) : SV_Target0 {{\n\
                             float2 uv = i.uv * float2({:.7}f, {:.7}f) + float2({:.7}f, {:.7}f);\n\
                             return src_tex.Sample(src_samp, uv);\n\
                         }}",
                        uv_scale[0], uv_scale[1], uv_offset[0], uv_offset[1]
                    );
                    (
                        compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        0u32,
                        None,
                        true,
                    )
                }
                ShaderArtifact::Wgsl(wgsl::ParsedModule::RenderSolid {
                    vertex_entry,
                    fragment_entry,
                    color,
                    uniform_binding,
                }) => {
                    if vertex_entry != &desc.vertex_entry || fragment_entry != &desc.fragment_entry
                    {
                        return Err("render entry point mismatch in wgsl module".to_string());
                    }
                    let ps_src = if let Some((_, bind)) = uniform_binding {
                        if *bind >= wgsl::MAX_CB_SLOTS {
                            return Err(format!(
                                "render uniform binding {bind} exceeds d3d11 cb slot limit {}",
                                wgsl::MAX_CB_SLOTS
                            ));
                        }
                        format!(
                            "cbuffer _u : register(b{bind}) {{ float4 u_color; }};\n\
                             struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                             float4 ps_main(VSOut i) : SV_Target0 {{ return u_color; }}"
                        )
                    } else {
                        format!(
                            "struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                             float4 ps_main(VSOut i) : SV_Target0 {{ return float4({:.7}f, {:.7}f, {:.7}f, {:.7}f); }}",
                            color[0], color[1], color[2], color[3]
                        )
                    };
                    (
                        compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        0u32,
                        *uniform_binding,
                        false,
                    )
                }
                _ => return Err("unsupported shader module for d3d11 render pipeline".to_string()),
            };

            let mut vs = None;
            let mut ps = None;
            // safety: bytecodes came directly from d3dcompile for vs_5_0 and ps_5_0
            unsafe {
                self.device
                    .CreateVertexShader(&vs_bc, None, Some(&mut vs))
                    .map_err(|e| format!("CreateVertexShader failed: {e}"))?;
                self.device
                    .CreatePixelShader(&ps_bc, None, Some(&mut ps))
                    .map_err(|e| format!("CreatePixelShader failed: {e}"))?;
            }
            let vs = vs.ok_or("CreateVertexShader returned none")?;
            let ps = ps.ok_or("CreatePixelShader returned none")?;

            let layout = if vertex_stride > 0 {
                let (pos_fmt, color_offset) = if vertex_stride == 28 {
                    (DXGI_FORMAT_R32G32B32_FLOAT, 12u32)
                } else {
                    (DXGI_FORMAT_R32G32_FLOAT, 8u32)
                };
                let elems = [
                    D3D11_INPUT_ELEMENT_DESC {
                        SemanticName: s!("POSITION"),
                        SemanticIndex: 0,
                        Format: pos_fmt,
                        InputSlot: 0,
                        AlignedByteOffset: 0,
                        InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                        InstanceDataStepRate: 0,
                    },
                    D3D11_INPUT_ELEMENT_DESC {
                        SemanticName: s!("COLOR"),
                        SemanticIndex: 0,
                        Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                        InputSlot: 0,
                        AlignedByteOffset: color_offset,
                        InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                        InstanceDataStepRate: 0,
                    },
                ];
                let mut layout_out = None;
                // safety: elems match vertex color hlsl input signature
                unsafe {
                    self.device
                        .CreateInputLayout(&elems, &vs_bc, Some(&mut layout_out))
                }
                .map_err(|e| format!("CreateInputLayout failed: {e}"))?;
                layout_out
            } else {
                None
            };
            let blend = self.make_blend(desc.blend)?;
            let depth_stencil = match desc.depth_stencil {
                Some(ds) => Some(self.make_depth_stencil(ds)?),
                None => None,
            };
            self.render_pipelines.insert(
                id,
                D3dRenderPipeline {
                    vs,
                    ps,
                    layout,
                    vertex_stride,
                    blend,
                    depth_stencil,
                    depth_format: desc.depth_stencil.map(|ds| ds.format),
                    uniform_binding,
                    uses_texture,
                },
            );
            Ok(())
        }

        fn submit(
            &mut self,
            commands: &[GpuCommand],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            for cmd in commands {
                match cmd {
                    GpuCommand::ComputeDispatch {
                        pipeline,
                        bind_groups: bound,
                        workgroups,
                    } => {
                        self.submit_compute(*pipeline, bound, *workgroups, bind_groups)?;
                    }
                    GpuCommand::RenderPass {
                        attachment,
                        depth_stencil,
                        ops,
                    } => {
                        self.submit_render_pass(*attachment, *depth_stencil, ops, bind_groups)?;
                    }
                    GpuCommand::CopyBufferToBuffer {
                        src,
                        src_offset,
                        dst,
                        dst_offset,
                        size,
                    } => {
                        if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                            return Err("copy_buffer_to_buffer source missing COPY_SRC".to_string());
                        }
                        if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                            return Err(
                                "copy_buffer_to_buffer destination missing COPY_DST".to_string()
                            );
                        }
                        if src.id() == dst.id() {
                            return Err(
                                "copy_buffer_to_buffer requires distinct source and destination"
                                    .to_string(),
                            );
                        }
                        if *size == 0 {
                            continue;
                        }
                        let s_buf = self
                            .buffers
                            .get(&src.id())
                            .ok_or_else(|| "unknown copy source buffer".to_string())?;
                        let d_buf = self
                            .buffers
                            .get(&dst.id())
                            .ok_or_else(|| "unknown copy dest buffer".to_string())?;
                        let src_end = src_offset
                            .checked_add(*size)
                            .filter(|&end| end <= s_buf.logical_size)
                            .ok_or_else(|| {
                                "copy_buffer_to_buffer source range out of bounds".to_string()
                            })?;
                        let dst_end = dst_offset
                            .checked_add(*size)
                            .filter(|&end| end <= d_buf.logical_size)
                            .ok_or_else(|| {
                                "copy_buffer_to_buffer dest range out of bounds".to_string()
                            })?;
                        let left = u32::try_from(*src_offset)
                            .map_err(|_| "copy_buffer_to_buffer src offset overflow".to_string())?;
                        let right = u32::try_from(src_end)
                            .map_err(|_| "copy_buffer_to_buffer src end overflow".to_string())?;
                        let dst_x = u32::try_from(*dst_offset)
                            .map_err(|_| "copy_buffer_to_buffer dst offset overflow".to_string())?;
                        let _ = dst_end;
                        let s_res = s_buf.resource.clone();
                        let d_res = d_buf.resource.clone();
                        let src_box = D3D11_BOX {
                            left,
                            top: 0,
                            front: 0,
                            right,
                            bottom: 1,
                            back: 1,
                        };
                        // safety: src_box and dst_x are bounds-checked against logical_size <= byte_width
                        unsafe {
                            self.context.CopySubresourceRegion(
                                &d_res,
                                0,
                                dst_x,
                                0,
                                0,
                                &s_res,
                                0,
                                Some(&src_box),
                            );
                        }
                        // keep cpu mirror consistent when copying into a pure constant buffer
                        if self
                            .buffers
                            .get(&dst.id())
                            .is_some_and(|b| b.cb_shadow.is_some())
                        {
                            let copied =
                                self.read_buffer_unchecked(src.id(), *src_offset, *size)?;
                            if let Some(shadow) = self
                                .buffers
                                .get_mut(&dst.id())
                                .and_then(|b| b.cb_shadow.as_mut())
                            {
                                let at = dst_x as usize;
                                shadow[at..at + copied.len()].copy_from_slice(&copied);
                            }
                        }
                    }
                    GpuCommand::CopyTextureToBuffer {
                        src,
                        dst,
                        bytes_per_row,
                    } => {
                        self.submit_copy_texture_to_buffer(*src, *dst, *bytes_per_row)?;
                    }
                    GpuCommand::CopyBufferToTexture {
                        src,
                        bytes_per_row,
                        dst,
                    } => {
                        if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                            return Err(
                                "copy_buffer_to_texture source missing COPY_SRC".to_string()
                            );
                        }
                        if !dst.usage().contains(GpuTextureUsage::COPY_DST) {
                            return Err(
                                "copy_buffer_to_texture destination missing COPY_DST".to_string()
                            );
                        }
                        let size = self
                            .buffers
                            .get(&src.id())
                            .ok_or_else(|| "unknown source buffer".to_string())?
                            .logical_size;
                        let data = self.read_buffer(src.id(), 0, size)?;
                        self.write_texture(dst.id(), &data, *bytes_per_row)?;
                    }
                }
            }
            Ok(())
        }
    }

    impl D3d11Backend {
        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_compute(
            &mut self,
            pipeline: GpuComputePipeline,
            bound: &[(u32, GpuBindGroup)],
            workgroups: [u32; 3],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let (shader, decls) = {
                let p = self
                    .compute_pipelines
                    .get(&pipeline.id())
                    .ok_or_else(|| format!("unknown compute pipeline {}", pipeline.id()))?;
                (p.shader.clone(), p.bindings.clone())
            };
            let mut uavs: Vec<(u32, Option<ID3D11UnorderedAccessView>)> = Vec::new();
            let mut srvs: Vec<(u32, Option<ID3D11ShaderResourceView>)> = Vec::new();
            let mut cbs: Vec<(u32, Option<ID3D11Buffer>)> = Vec::new();

            if decls.is_empty() {
                // raw hlsl compute shader: bind all group-0 buffers by slot and usage
                if let Some((_, gid)) = bound.iter().find(|(g, _)| *g == 0)
                    && let Some(entries) = bind_groups.get(&gid.id())
                {
                    for entry in entries {
                        if let GpuBindingResource::Buffer {
                            buffer,
                            offset,
                            size,
                        } = entry.resource
                        {
                            let (has_uav, is_uniform) = self
                                .buffers
                                .get(&buffer.id())
                                .map(|b| {
                                    (b.uav.is_some(), b.usage.contains(GpuBufferUsage::UNIFORM))
                                })
                                .ok_or_else(|| format!("unknown bound buffer {}", buffer.id()))?;
                            if has_uav {
                                if entry.binding >= wgsl::MAX_UAV_SLOTS {
                                    return Err(format!(
                                        "compute uav slot {} exceeds d3d11 limit {}",
                                        entry.binding,
                                        wgsl::MAX_UAV_SLOTS
                                    ));
                                }
                                let uav = self.buffers.get(&buffer.id()).unwrap().uav.clone();
                                uavs.push((entry.binding, uav));
                            } else if is_uniform {
                                if entry.binding >= wgsl::MAX_CB_SLOTS {
                                    return Err(format!(
                                        "compute cb slot {} exceeds d3d11 limit {}",
                                        entry.binding,
                                        wgsl::MAX_CB_SLOTS
                                    ));
                                }
                                let cb = self.resolve_cb(buffer.id(), offset, size)?;
                                cbs.push((entry.binding, Some(cb)));
                            }
                        }
                    }
                }
            } else {
                for decl in &decls {
                    let group_id = bound
                        .iter()
                        .find(|(g, _)| *g == decl.group)
                        .map(|(_, id)| id.id())
                        .ok_or_else(|| format!("missing bind group {}", decl.group))?;
                    let entries = bind_groups
                        .get(&group_id)
                        .ok_or_else(|| format!("unknown bind group {group_id}"))?;
                    let entry = entries
                        .iter()
                        .find(|e| e.binding == decl.binding)
                        .ok_or_else(|| {
                            format!("missing binding {} in group {}", decl.binding, decl.group)
                        })?;
                    let GpuBindingResource::Buffer {
                        buffer,
                        offset,
                        size,
                    } = entry.resource
                    else {
                        return Err("compute binding requires buffer resource".to_string());
                    };
                    match &decl.kind {
                        wgsl::BindingKind::StorageRead(_) => {
                            if decl.binding >= wgsl::MAX_SRV_SLOTS {
                                return Err(format!(
                                    "compute srv slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_SRV_SLOTS
                                ));
                            }
                            let srv = self
                                .buffers
                                .get(&buffer.id())
                                .and_then(|b| b.srv.clone())
                                .ok_or_else(|| "storage buffer missing srv".to_string())?;
                            srvs.push((decl.binding, Some(srv)));
                        }
                        wgsl::BindingKind::StorageReadWrite(_) => {
                            if decl.binding >= wgsl::MAX_UAV_SLOTS {
                                return Err(format!(
                                    "compute uav slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_UAV_SLOTS
                                ));
                            }
                            let uav = self
                                .buffers
                                .get(&buffer.id())
                                .and_then(|b| b.uav.clone())
                                .ok_or_else(|| "storage buffer missing uav".to_string())?;
                            uavs.push((decl.binding, Some(uav)));
                        }
                        wgsl::BindingKind::UniformVec4(_) | wgsl::BindingKind::UniformStruct(_) => {
                            if decl.binding >= wgsl::MAX_CB_SLOTS {
                                return Err(format!(
                                    "compute cb slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_CB_SLOTS
                                ));
                            }
                            let cb = self.resolve_cb(buffer.id(), offset, size)?;
                            cbs.push((decl.binding, Some(cb)));
                        }
                    }
                }
            }

            // safety: binds validated d3d11 compute shader, views, dispatches, then unbinds
            unsafe {
                self.context.CSSetShader(&shader, None);
                for (slot, srv) in &srvs {
                    self.context
                        .CSSetShaderResources(*slot, Some(std::slice::from_ref(srv)));
                }
                for (slot, uav) in &uavs {
                    self.context.CSSetUnorderedAccessViews(
                        *slot,
                        1,
                        Some(uav as *const Option<ID3D11UnorderedAccessView>),
                        None,
                    );
                }
                for (slot, cb) in &cbs {
                    self.context
                        .CSSetConstantBuffers(*slot, Some(std::slice::from_ref(cb)));
                }
                self.context
                    .Dispatch(workgroups[0], workgroups[1], workgroups[2]);
            }
            self.unbind_compute();
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_buffer(
            &mut self,
            src: GpuTexture,
            dst: GpuBuffer,
            bytes_per_row: u32,
        ) -> Result<(), String> {
            if !src.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_buffer source missing COPY_SRC".to_string());
            }
            if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("copy_texture_to_buffer destination missing COPY_DST".to_string());
            }
            let (row_bytes, th) = {
                let t = self
                    .textures
                    .get(&src.id())
                    .ok_or_else(|| "unknown source texture".to_string())?;
                if t.format.is_depth() {
                    return Err("cannot copy_texture_to_buffer from a depth texture".to_string());
                }
                let rb = (t.width as usize)
                    .checked_mul(t.format.bytes_per_pixel() as usize)
                    .ok_or_else(|| "copy_texture_to_buffer row byte size overflow".to_string())?;
                (rb, t.height as usize)
            };
            if bytes_per_row != 0 && (bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "copy_texture_to_buffer bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = (bytes_per_row as usize).max(row_bytes);
            let total_bytes = pitch
                .checked_mul(th)
                .ok_or_else(|| "copy_texture_to_buffer byte size overflow".to_string())?;
            // validate destination buffer capacity before gpu readback or allocation
            let dst_size = self
                .buffers
                .get(&dst.id())
                .ok_or_else(|| "unknown copy dest buffer".to_string())?
                .logical_size;
            if (total_bytes as u64) > dst_size {
                return Err(format!(
                    "copy_texture_to_buffer requires {total_bytes} bytes but destination buffer holds {dst_size}"
                ));
            }
            let tight = self.read_texture(src.id())?;
            if pitch == row_bytes {
                self.write_buffer(dst.id(), 0, &tight)?;
            } else {
                let mut padded = vec![0u8; total_bytes];
                for y in 0..th {
                    padded[y * pitch..y * pitch + row_bytes]
                        .copy_from_slice(&tight[y * row_bytes..(y + 1) * row_bytes]);
                }
                self.write_buffer(dst.id(), 0, &padded)?;
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_render_pass(
            &mut self,
            attachment: GpuRenderPassColorAttachment,
            depth_stencil: Option<GpuRenderPassDepthStencilAttachment>,
            ops: &[RenderDrawOp],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let (rtv, tw, th) = {
                let tex = self
                    .textures
                    .get(&attachment.texture.id())
                    .ok_or_else(|| "unknown render target texture".to_string())?;
                if tex.format.is_depth() {
                    return Err("color attachment cannot use a depth texture format".to_string());
                }
                let rtv = tex
                    .rtv
                    .clone()
                    .ok_or_else(|| "texture missing RENDER_ATTACHMENT usage".to_string())?;
                (rtv, tex.width, tex.height)
            };
            let dsv_info = if let Some(ds_att) = depth_stencil {
                let dtex = self
                    .textures
                    .get(&ds_att.texture.id())
                    .ok_or_else(|| "unknown depth texture".to_string())?;
                if !dtex.format.is_depth()
                    || !dtex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                {
                    return Err(
                        "depth attachment requires depth format and RENDER_ATTACHMENT usage"
                            .to_string(),
                    );
                }
                if dtex.width != tw || dtex.height != th {
                    return Err(
                        "depth attachment dimensions must match color attachment".to_string()
                    );
                }
                let dsv = dtex
                    .dsv
                    .clone()
                    .ok_or_else(|| "depth texture missing depth-stencil view".to_string())?;
                Some((dsv, dtex.format, ds_att.depth_load_op))
            } else {
                None
            };
            let dsv_ref = dsv_info.as_ref().map(|(dsv, _, _)| dsv);
            // safety: binds render target, optional dsv, and rasterizer for this pass
            unsafe {
                self.context
                    .OMSetRenderTargets(Some(&[Some(rtv.clone())]), dsv_ref);
                self.context.RSSetState(&self.rasterizer);
                if let GpuLoadOp::Clear(rgba) = attachment.load_op {
                    self.context.ClearRenderTargetView(&rtv, &rgba);
                }
                if let Some((dsv, _, GpuDepthLoadOp::Clear(clear_z))) = &dsv_info {
                    self.context.ClearDepthStencilView(
                        dsv,
                        D3D11_CLEAR_DEPTH.0,
                        clear_z.clamp(0.0, 1.0),
                        0,
                    );
                }
            }
            let draw_res = (|| -> Result<(), String> {
                for op in ops {
                    let (
                        vs,
                        ps,
                        layout,
                        vertex_stride,
                        blend,
                        ds_state,
                        ds_fmt,
                        uniform_binding,
                        uses_texture,
                    ) = {
                        let p = self
                            .render_pipelines
                            .get(&op.pipeline.id())
                            .ok_or_else(|| "unknown render pipeline".to_string())?;
                        (
                            p.vs.clone(),
                            p.ps.clone(),
                            p.layout.clone(),
                            p.vertex_stride,
                            p.blend.clone(),
                            p.depth_stencil.clone(),
                            p.depth_format,
                            p.uniform_binding,
                            p.uses_texture,
                        )
                    };
                    if let Some(expected_fmt) = ds_fmt {
                        let Some((_, actual_fmt, _)) = &dsv_info else {
                            return Err(
                                "render pipeline requires a depth attachment on the render pass"
                                    .to_string(),
                            );
                        };
                        if *actual_fmt != expected_fmt {
                            return Err(format!(
                                "depth attachment format {actual_fmt:?} does not match pipeline {expected_fmt:?}"
                            ));
                        }
                    }
                    let [vx, vy, vw, vh] = op.viewport.unwrap_or([0.0, 0.0, tw as f32, th as f32]);
                    let [sx, sy, sw, sh] = op.scissor.unwrap_or([0, 0, tw, th]);
                    let vp = D3D11_VIEWPORT {
                        TopLeftX: vx,
                        TopLeftY: vy,
                        Width: vw,
                        Height: vh,
                        MinDepth: 0.0,
                        MaxDepth: 1.0,
                    };
                    let scissor = RECT {
                        left: sx.min(tw) as i32,
                        top: sy.min(th) as i32,
                        right: sx.saturating_add(sw).min(tw) as i32,
                        bottom: sy.saturating_add(sh).min(th) as i32,
                    };
                    let vb_binding = if let Some((vb_handle, vb_offset)) = op.vertex_buffer {
                        let offset_u32 = u32::try_from(vb_offset)
                            .map_err(|_| "vertex buffer offset overflows u32".to_string())?;
                        let mut buf = self
                            .buffers
                            .remove(&vb_handle.id())
                            .ok_or_else(|| "unknown vertex buffer".to_string())?;
                        if vb_offset > buf.logical_size {
                            self.buffers.insert(vb_handle.id(), buf);
                            return Err("vertex buffer offset exceeds buffer size".to_string());
                        }
                        let vb = if buf.usage.contains(GpuBufferUsage::STORAGE) {
                            let res = self.sync_shadow_vb(&mut buf);
                            self.buffers.insert(vb_handle.id(), buf);
                            res?
                        } else {
                            let res = buf.resource.clone();
                            self.buffers.insert(vb_handle.id(), buf);
                            res
                        };
                        Some((vb, offset_u32))
                    } else {
                        None
                    };
                    let ib_binding = if let RenderDrawKind::Indexed { .. } = op.draw {
                        let Some((ib_handle, fmt, ib_offset)) = op.index_buffer else {
                            return Err("draw_indexed requires a bound index buffer".to_string());
                        };
                        if !ib_handle.usage().contains(GpuBufferUsage::INDEX) {
                            return Err("index buffer missing INDEX usage".to_string());
                        }
                        let offset_u32 = u32::try_from(ib_offset)
                            .map_err(|_| "index buffer offset overflows u32".to_string())?;
                        let mut buf = self
                            .buffers
                            .remove(&ib_handle.id())
                            .ok_or_else(|| "unknown index buffer".to_string())?;
                        if ib_offset > buf.logical_size {
                            self.buffers.insert(ib_handle.id(), buf);
                            return Err("index buffer offset exceeds buffer size".to_string());
                        }
                        let ib = if buf.usage.contains(GpuBufferUsage::STORAGE) {
                            let res = self.sync_shadow_ib(&mut buf);
                            self.buffers.insert(ib_handle.id(), buf);
                            res?
                        } else {
                            let res = buf.resource.clone();
                            self.buffers.insert(ib_handle.id(), buf);
                            res
                        };
                        let dxgi_fmt = match fmt {
                            GpuIndexFormat::Uint16 => DXGI_FORMAT_R16_UINT,
                            GpuIndexFormat::Uint32 => DXGI_FORMAT_R32_UINT,
                        };
                        Some((ib, dxgi_fmt, offset_u32))
                    } else {
                        None
                    };
                    let ps_cb = if let Some((grp, bind)) = uniform_binding {
                        if bind >= wgsl::MAX_CB_SLOTS {
                            return Err(format!(
                                "render cb slot {bind} exceeds d3d11 limit {}",
                                wgsl::MAX_CB_SLOTS
                            ));
                        }
                        let gid = op
                            .bind_groups
                            .iter()
                            .find(|(g, _)| *g == grp)
                            .map(|(_, id)| id.id())
                            .ok_or_else(|| format!("missing uniform bind group {grp}"))?;
                        let entries = bind_groups
                            .get(&gid)
                            .ok_or_else(|| format!("unknown bind group {gid}"))?;
                        let GpuBindingResource::Buffer {
                            buffer,
                            offset,
                            size,
                        } = entries
                            .iter()
                            .find(|e| e.binding == bind)
                            .map(|e| &e.resource)
                            .ok_or_else(|| format!("missing uniform binding {bind}"))?
                        else {
                            return Err("uniform binding requires buffer".to_string());
                        };
                        let cb = self.resolve_cb(buffer.id(), *offset, *size)?;
                        Some((bind, cb))
                    } else {
                        None
                    };
                    let ps_tex = if uses_texture {
                        let gid = op
                            .bind_groups
                            .iter()
                            .find(|(g, _)| *g == 0)
                            .map(|(_, id)| id.id())
                            .ok_or_else(|| "textured quad requires bind group 0".to_string())?;
                        let entries = bind_groups
                            .get(&gid)
                            .ok_or_else(|| format!("unknown bind group {gid}"))?;
                        let tex_handle = entries
                            .iter()
                            .find_map(|e| match e.resource {
                                GpuBindingResource::Texture(tex) if e.binding == 0 => Some(tex),
                                _ => None,
                            })
                            .ok_or_else(|| "textured quad missing texture binding 0".to_string())?;
                        let srv = self
                            .textures
                            .get(&tex_handle.id())
                            .and_then(|t| t.srv.clone())
                            .ok_or_else(|| {
                                "source texture missing TEXTURE_BINDING usage".to_string()
                            })?;
                        let samp = match entries.iter().find_map(|e| match e.resource {
                            GpuBindingResource::Sampler(s) if e.binding == 1 => Some(s),
                            _ => None,
                        }) {
                            Some(handle) => self
                                .samplers
                                .get(&handle.id())
                                .cloned()
                                .ok_or_else(|| format!("unknown gpu sampler {}", handle.id()))?,
                            None => self.sampler.clone(),
                        };
                        Some((srv, samp))
                    } else {
                        None
                    };

                    // safety: binds validated render pipeline state and issues draw
                    unsafe {
                        self.context.RSSetViewports(Some(&[vp]));
                        self.context.RSSetScissorRects(Some(&[scissor]));
                        self.context.OMSetBlendState(&blend, None, u32::MAX);
                        self.context.OMSetDepthStencilState(ds_state.as_ref(), 0);
                        self.context
                            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                        self.context.IASetInputLayout(layout.as_ref());
                        if let Some((vb, offset)) = &vb_binding {
                            let stride = vertex_stride.max(24);
                            self.context.IASetVertexBuffers(
                                0,
                                1,
                                Some(&Some(vb.clone())),
                                Some(&stride),
                                Some(offset),
                            );
                        }
                        if let Some((ib, fmt, offset)) = &ib_binding {
                            self.context.IASetIndexBuffer(ib, *fmt, *offset);
                        }
                        self.context.VSSetShader(&vs, None);
                        self.context.PSSetShader(&ps, None);
                        if let Some((slot, cb)) = &ps_cb {
                            self.context
                                .PSSetConstantBuffers(*slot, Some(&[Some(cb.clone())]));
                        }
                        if let Some((srv, samp)) = &ps_tex {
                            self.context
                                .PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                            self.context.PSSetSamplers(0, Some(&[Some(samp.clone())]));
                        }
                        match op.draw {
                            RenderDrawKind::NonIndexed {
                                vertex_count,
                                first_vertex,
                            } => {
                                let draw_verts = if layout.is_some() {
                                    vertex_count
                                } else {
                                    vertex_count.max(3)
                                };
                                self.context.Draw(draw_verts, first_vertex);
                            }
                            RenderDrawKind::Indexed {
                                index_count,
                                first_index,
                                base_vertex,
                            } => {
                                self.context
                                    .DrawIndexed(index_count, first_index, base_vertex);
                            }
                        }
                    }
                }
                Ok(())
            })();
            self.unbind_render();
            draw_res
        }
    }
}

struct DeviceState {
    info: GpuAdapterInfo,
    limits: GpuLimits,
    next_id: u64,
    shaders: HashMap<u64, ShaderArtifact>,
    bind_groups: HashMap<u64, Vec<GpuBindGroupEntry>>,
    backend: Box<dyn GpuBackend>,
}

impl DeviceState {
    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

#[derive(Clone)]
pub struct GpuDevice {
    state: Arc<Mutex<DeviceState>>,
}

#[derive(Clone)]
pub struct GpuQueue {
    state: Arc<Mutex<DeviceState>>,
}

pub struct GpuAdapter {
    info: GpuAdapterInfo,
    limits: GpuLimits,
}

pub struct HostGpu;

impl HostGpu {
    pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
        let mut out = Vec::with_capacity(3);
        #[cfg(target_os = "windows")]
        {
            if d3d11::create_device(false).is_ok() {
                out.push(GpuAdapterInfo {
                    name: "Direct3D 11 Hardware".to_string(),
                    vendor: "Microsoft Direct3D".to_string(),
                    backend: GpuBackendKind::D3d11Hardware,
                    is_fallback_adapter: false,
                });
            }
            if d3d11::create_device(true).is_ok() {
                out.push(GpuAdapterInfo {
                    name: "Microsoft Basic Render Driver (WARP)".to_string(),
                    vendor: "Microsoft Direct3D".to_string(),
                    backend: GpuBackendKind::D3d11Warp,
                    is_fallback_adapter: true,
                });
            }
        }
        out.push(GpuAdapterInfo {
            name: "Ceri Software GPU".to_string(),
            vendor: "Ceri".to_string(),
            backend: GpuBackendKind::Software,
            is_fallback_adapter: true,
        });
        out
    }

    pub fn request_adapter(options: &GpuAdapterOptions) -> Result<GpuAdapter, String> {
        let limits = GpuLimits::default();
        if options.power_preference == GpuPowerPreference::Software {
            return Ok(GpuAdapter {
                info: GpuAdapterInfo {
                    name: "Ceri Software GPU".to_string(),
                    vendor: "Ceri".to_string(),
                    backend: GpuBackendKind::Software,
                    is_fallback_adapter: true,
                },
                limits,
            });
        }
        #[cfg(target_os = "windows")]
        {
            if options.force_fallback_adapter {
                if d3d11::create_device(true).is_ok() {
                    return Ok(GpuAdapter {
                        info: GpuAdapterInfo {
                            name: "Microsoft Basic Render Driver (WARP)".to_string(),
                            vendor: "Microsoft Direct3D".to_string(),
                            backend: GpuBackendKind::D3d11Warp,
                            is_fallback_adapter: true,
                        },
                        limits,
                    });
                }
            } else if d3d11::create_device(false).is_ok() {
                return Ok(GpuAdapter {
                    info: GpuAdapterInfo {
                        name: "Direct3D 11 Hardware".to_string(),
                        vendor: "Microsoft Direct3D".to_string(),
                        backend: GpuBackendKind::D3d11Hardware,
                        is_fallback_adapter: false,
                    },
                    limits,
                });
            } else if d3d11::create_device(true).is_ok() {
                return Ok(GpuAdapter {
                    info: GpuAdapterInfo {
                        name: "Microsoft Basic Render Driver (WARP)".to_string(),
                        vendor: "Microsoft Direct3D".to_string(),
                        backend: GpuBackendKind::D3d11Warp,
                        is_fallback_adapter: true,
                    },
                    limits,
                });
            }
        }
        Ok(GpuAdapter {
            info: GpuAdapterInfo {
                name: "Ceri Software GPU".to_string(),
                vendor: "Ceri".to_string(),
                backend: GpuBackendKind::Software,
                is_fallback_adapter: true,
            },
            limits,
        })
    }
}

impl GpuAdapter {
    pub fn info(&self) -> &GpuAdapterInfo {
        &self.info
    }

    pub fn limits(&self) -> &GpuLimits {
        &self.limits
    }

    pub fn request_device(&self) -> Result<(GpuDevice, GpuQueue), String> {
        let backend: Box<dyn GpuBackend> = match self.info.backend {
            #[cfg(target_os = "windows")]
            GpuBackendKind::D3d11Hardware => Box::new(d3d11::D3d11Backend::new(false)?),
            #[cfg(target_os = "windows")]
            GpuBackendKind::D3d11Warp => Box::new(d3d11::D3d11Backend::new(true)?),
            #[cfg(not(target_os = "windows"))]
            GpuBackendKind::D3d11Hardware | GpuBackendKind::D3d11Warp => {
                return Err("d3d11 backend is only available on windows".to_string());
            }
            GpuBackendKind::Software => Box::new(software::SoftwareBackend::default()),
        };
        let state = Arc::new(Mutex::new(DeviceState {
            info: self.info.clone(),
            limits: self.limits,
            next_id: 1,
            shaders: HashMap::new(),
            bind_groups: HashMap::new(),
            backend,
        }));
        Ok((
            GpuDevice {
                state: state.clone(),
            },
            GpuQueue { state },
        ))
    }
}

impl GpuDevice {
    fn lock(&self) -> std::sync::MutexGuard<'_, DeviceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn adapter_info(&self) -> GpuAdapterInfo {
        self.lock().info.clone()
    }

    pub fn limits(&self) -> GpuLimits {
        self.lock().limits
    }

    pub fn create_buffer(&self, desc: &GpuBufferDescriptor) -> Result<GpuBuffer, String> {
        let mut state = self.lock();
        if desc.size == 0 || desc.size > state.limits.max_buffer_size {
            return Err(format!(
                "gpu buffer size {} outside 1..={}",
                desc.size, state.limits.max_buffer_size
            ));
        }
        if desc.usage.is_empty() {
            return Err("gpu buffer usage must not be empty".to_string());
        }
        let id = state.alloc_id();
        state.backend.create_buffer(id, desc)?;
        Ok(GpuBuffer {
            id,
            size: desc.size,
            usage: desc.usage,
        })
    }

    pub fn destroy_buffer(&self, buffer: GpuBuffer) {
        self.lock().backend.destroy_buffer(buffer.id());
    }

    pub fn create_texture(&self, desc: &GpuTextureDescriptor) -> Result<GpuTexture, String> {
        let mut state = self.lock();
        let max_dim = state.limits.max_texture_dimension_2d;
        if desc.width == 0 || desc.height == 0 || desc.width > max_dim || desc.height > max_dim {
            return Err(format!(
                "gpu texture dimensions {}x{} outside 1..={max_dim}",
                desc.width, desc.height
            ));
        }
        if desc.usage.is_empty() {
            return Err("gpu texture usage must not be empty".to_string());
        }
        let id = state.alloc_id();
        state.backend.create_texture(id, desc)?;
        Ok(GpuTexture {
            id,
            width: desc.width,
            height: desc.height,
            format: desc.format,
            usage: desc.usage,
        })
    }

    pub fn destroy_texture(&self, texture: GpuTexture) {
        self.lock().backend.destroy_texture(texture.id());
    }

    pub fn create_sampler(&self, desc: &GpuSamplerDescriptor) -> Result<GpuSampler, String> {
        let mut state = self.lock();
        let id = state.alloc_id();
        state.backend.create_sampler(id, desc)?;
        Ok(GpuSampler(id))
    }

    pub fn destroy_sampler(&self, sampler: GpuSampler) {
        self.lock().backend.destroy_sampler(sampler.id());
    }

    pub fn create_shader_module(&self, source: GpuShaderSource) -> Result<GpuShaderModule, String> {
        let artifact = match source {
            GpuShaderSource::Wgsl(code) => ShaderArtifact::Wgsl(wgsl::parse(&code)?),
            GpuShaderSource::Render(prog) => ShaderArtifact::RenderProgram(prog),
            #[cfg(target_os = "windows")]
            GpuShaderSource::Hlsl {
                source,
                entry_point,
                target,
            } => ShaderArtifact::RawHlsl {
                source,
                entry_point,
                target,
            },
            #[cfg(not(target_os = "windows"))]
            GpuShaderSource::Hlsl { .. } => ShaderArtifact::RawHlslUnsupported,
        };
        let mut state = self.lock();
        let id = state.alloc_id();
        state.shaders.insert(id, artifact);
        Ok(GpuShaderModule(id))
    }

    pub fn create_bind_group(&self, desc: &GpuBindGroupDescriptor) -> Result<GpuBindGroup, String> {
        let mut state = self.lock();
        let max_bindings = state.limits.max_bindings_per_bind_group;
        if desc.entries.len() > max_bindings as usize {
            return Err(format!(
                "bind group entry count {} exceeds limit {max_bindings}",
                desc.entries.len(),
            ));
        }
        let mut seen = 0u32;
        for entry in &desc.entries {
            if entry.binding >= max_bindings {
                return Err(format!(
                    "bind group binding {} exceeds limit {max_bindings}",
                    entry.binding
                ));
            }
            let mask = 1u32 << entry.binding;
            if seen & mask != 0 {
                return Err(format!("duplicate binding {} in bind group", entry.binding));
            }
            seen |= mask;
            if let GpuBindingResource::Buffer {
                buffer,
                offset,
                size,
            } = entry.resource
            {
                if offset > buffer.size() {
                    return Err(format!(
                        "bind group buffer offset {offset} exceeds buffer size {}",
                        buffer.size()
                    ));
                }
                let len = size.unwrap_or(buffer.size() - offset);
                if offset
                    .checked_add(len)
                    .is_none_or(|end| end > buffer.size())
                {
                    return Err(format!(
                        "bind group buffer range {offset}..+{len} exceeds buffer size {}",
                        buffer.size()
                    ));
                }
            }
        }
        let id = state.alloc_id();
        state.bind_groups.insert(id, desc.entries.clone());
        Ok(GpuBindGroup(id))
    }

    pub fn create_compute_pipeline(
        &self,
        desc: &GpuComputePipelineDescriptor,
    ) -> Result<GpuComputePipeline, String> {
        let mut state = self.lock();
        let artifact = state
            .shaders
            .get(&desc.module.id())
            .cloned()
            .ok_or_else(|| format!("unknown shader module {}", desc.module.id()))?;
        let id = state.alloc_id();
        state
            .backend
            .create_compute_pipeline(id, &artifact, &desc.entry_point)?;
        Ok(GpuComputePipeline(id))
    }

    pub fn create_render_pipeline(
        &self,
        desc: &GpuRenderPipelineDescriptor,
    ) -> Result<GpuRenderPipeline, String> {
        if desc.target_format.is_depth() {
            return Err("render pipeline target_format cannot be a depth format".to_string());
        }
        if let Some(ds) = desc.depth_stencil
            && !ds.format.is_depth()
        {
            return Err(format!(
                "render pipeline depth_stencil format {:?} is not a depth format",
                ds.format
            ));
        }
        let mut state = self.lock();
        let artifact = state
            .shaders
            .get(&desc.module.id())
            .cloned()
            .ok_or_else(|| format!("unknown shader module {}", desc.module.id()))?;
        let id = state.alloc_id();
        state.backend.create_render_pipeline(id, &artifact, desc)?;
        Ok(GpuRenderPipeline(id))
    }

    pub fn create_command_encoder(&self) -> GpuCommandEncoder {
        GpuCommandEncoder {
            commands: Vec::new(),
        }
    }

    pub fn read_buffer(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        size: u64,
    ) -> Result<Vec<u8>, String> {
        self.lock().backend.read_buffer(buffer.id(), offset, size)
    }

    pub fn read_texture(&self, texture: GpuTexture) -> Result<Vec<u8>, String> {
        self.lock().backend.read_texture(texture.id())
    }
}

impl GpuQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, DeviceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write_buffer(&self, buffer: GpuBuffer, offset: u64, data: &[u8]) -> Result<(), String> {
        if !buffer.usage().contains(GpuBufferUsage::COPY_DST) {
            return Err("write_buffer target missing COPY_DST usage".to_string());
        }
        self.lock().backend.write_buffer(buffer.id(), offset, data)
    }

    pub fn write_texture(
        &self,
        texture: GpuTexture,
        data: &[u8],
        bytes_per_row: u32,
    ) -> Result<(), String> {
        if !texture.usage().contains(GpuTextureUsage::COPY_DST) {
            return Err("write_texture target missing COPY_DST usage".to_string());
        }
        self.lock()
            .backend
            .write_texture(texture.id(), data, bytes_per_row)
    }

    pub fn submit(&self, command_buffers: &[GpuCommandBuffer]) -> Result<(), String> {
        let mut state = self.lock();
        let limits = state.limits;
        for cb in command_buffers {
            for cmd in &cb.commands {
                if let GpuCommand::ComputeDispatch { workgroups, .. } = cmd {
                    for &dim in workgroups {
                        if dim > limits.max_compute_workgroups_per_dimension {
                            return Err(format!(
                                "compute workgroup dispatch {dim} exceeds limit {}",
                                limits.max_compute_workgroups_per_dimension
                            ));
                        }
                    }
                }
            }
        }
        let bind_groups = state.bind_groups.clone();
        for cb in command_buffers {
            state.backend.submit(&cb.commands, &bind_groups)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_compute_uav_and_readback(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> Vec<u32> {
        let adapter = HostGpu::request_adapter(&options).expect("request adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("request device");

        let wgsl_src = r#"
            @group(0) @binding(0) var<storage, read> src: array<u32>;
            @group(0) @binding(1) var<storage, read_write> dst: array<u32>;
            @group(0) @binding(2) var<uniform> params: vec4<u32>;

            @compute @workgroup_size(8, 1, 1)
            fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                let i = id.x;
                if (i < arrayLength(&dst)) {
                    dst[i] = src[i] * params.x + params.y + i;
                }
            }
        "#;
        let module = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl_src.to_string()))
            .expect("compile compute wgsl");
        let pipeline = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("mul-add".to_string()),
                module,
                entry_point: "main".to_string(),
            })
            .expect("create compute pipeline");

        let count = 32usize;
        let byte_len = (count * 4) as u64;
        let src_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("src".to_string()),
                size: byte_len,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("src buffer");
        let dst_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("dst".to_string()),
                size: byte_len,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("dst buffer");
        let readback = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("readback".to_string()),
                size: byte_len,
                usage: GpuBufferUsage::MAP_READ | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("readback buffer");
        let params_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("params".to_string()),
                size: 16,
                usage: GpuBufferUsage::UNIFORM | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("params buffer");

        let input_bytes: Vec<u8> = (0..count as u32)
            .flat_map(|v| (v * 3 + 1).to_le_bytes())
            .collect();
        let params_bytes: Vec<u8> = [5u32, 100, 0, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        queue
            .write_buffer(src_buf, 0, &input_bytes)
            .expect("write src");
        queue
            .write_buffer(params_buf, 0, &params_bytes)
            .expect("write params");

        let bind_group = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Buffer {
                            buffer: src_buf,
                            offset: 0,
                            size: None,
                        },
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Buffer {
                            buffer: dst_buf,
                            offset: 0,
                            size: None,
                        },
                    },
                    GpuBindGroupEntry {
                        binding: 2,
                        resource: GpuBindingResource::Buffer {
                            buffer: params_buf,
                            offset: 0,
                            size: None,
                        },
                    },
                ],
            })
            .expect("bind group");

        let mut encoder = device.create_command_encoder();
        {
            let mut pass = encoder.begin_compute_pass();
            pass.set_pipeline(pipeline);
            pass.set_bind_group(0, bind_group);
            pass.dispatch_workgroups(4, 1, 1);
        }
        encoder.copy_buffer_to_buffer(dst_buf, 0, readback, 0, byte_len);
        queue.submit(&[encoder.finish()]).expect("submit compute");

        let raw = device.read_buffer(readback, 0, byte_len).expect("readback");
        let words: Vec<u32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        for (i, &val) in words.iter().enumerate() {
            let expected = (i as u32 * 3 + 1) * 5 + 100 + i as u32;
            assert_eq!(val, expected, "compute mismatch at index {i}");
        }
        words
    }

    fn run_render_to_texture_and_readback(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> Vec<u8> {
        let adapter = HostGpu::request_adapter(&options).expect("request adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("request device");

        let target = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("color-rt".to_string()),
                width: 32,
                height: 32,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
            })
            .expect("render target");

        let shader = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles,
            ))
            .expect("vertex color shader");
        let pipeline = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("tri".to_string()),
                module: shader,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::AlphaBlending,
                depth_stencil: None,
            })
            .expect("render pipeline");

        // centered triangle covering the middle of the 32x32 target in opaque crimson
        let verts: [[f32; 6]; 3] = [
            [0.0, 0.75, 0.85, 0.10, 0.20, 1.0],
            [0.75, -0.75, 0.85, 0.10, 0.20, 1.0],
            [-0.75, -0.75, 0.85, 0.10, 0.20, 1.0],
        ];
        let vert_bytes: Vec<u8> = verts
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("vb".to_string()),
                size: vert_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vertex buffer");
        queue.write_buffer(vb, 0, &vert_bytes).expect("write vb");

        // also test wgsl uniform-driven solid quad composited in a scissor sub-rect
        let wgsl_quad = r#"
            @group(0) @binding(0) var<uniform> tint: vec4<f32>;
            @vertex fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
                return vec4<f32>(0.0, 0.0, 0.0, 1.0);
            }
            @fragment fn fs_main() -> @location(0) vec4<f32> {
                return tint;
            }
        "#;
        let quad_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl_quad.to_string()))
            .expect("wgsl quad shader");
        let quad_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("quad".to_string()),
                module: quad_mod,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "fs_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
            })
            .expect("quad pipeline");
        let tint_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("tint".to_string()),
                size: 16,
                usage: GpuBufferUsage::UNIFORM | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("tint buffer");
        let tint_bytes: Vec<u8> = [0.0f32, 1.0, 0.0, 1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        queue
            .write_buffer(tint_buf, 0, &tint_bytes)
            .expect("write tint");
        let quad_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: tint_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("quad bind group");

        let mut encoder = device.create_command_encoder();
        {
            let mut pass = encoder.begin_render_pass(GpuRenderPassColorAttachment {
                texture: target,
                load_op: GpuLoadOp::Clear([0.1, 0.2, 0.4, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipeline);
            pass.set_vertex_buffer(vb, 0);
            pass.draw(3, 0);

            pass.set_pipeline(quad_pipe);
            pass.set_bind_group(0, quad_bg);
            pass.set_scissor_rect(0, 0, 6, 6);
            pass.draw(3, 0);
        }
        queue.submit(&[encoder.finish()]).expect("submit render");

        let rgba = device.read_texture(target).expect("readback texture");
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 32 + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
        };
        // top-left scissor box (2, 2) is pure green from wgsl uniform quad
        assert_eq!(px(2, 2), [0, 255, 0, 255]);
        // center (16, 16) lies inside the crimson triangle
        let center = px(16, 16);
        assert!(
            center[0] >= 210 && center[1] <= 35 && center[2] <= 60 && center[3] == 255,
            "{center:?}"
        );
        // bottom-right corner (30, 30) retains the dark blue clear color
        let corner = px(30, 30);
        assert!(
            corner[0] <= 35 && corner[2] >= 95 && corner[3] == 255,
            "{corner:?}"
        );
        rgba
    }

    #[test]
    fn software_gpu_backend_runs_compute_uav_render_to_texture_and_validates_limits() {
        let sw_words =
            run_compute_uav_and_readback(GpuAdapterOptions::software(), GpuBackendKind::Software);
        assert_eq!(sw_words.len(), 32);

        let sw_rgba = run_render_to_texture_and_readback(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        assert_eq!(sw_rgba.len(), 32 * 32 * 4);

        // validate textured quad sampling and buffer/texture copy round-trip
        let adapter = HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("sw adapter");
        let (device, queue) = adapter.request_device().expect("sw device");
        assert!(
            device
                .create_buffer(&GpuBufferDescriptor {
                    label: None,
                    size: 0,
                    usage: GpuBufferUsage::STORAGE,
                    mapped_at_creation: false,
                })
                .is_err()
        );
        let src_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::TEXTURE_BINDING,
                dimension: GpuTextureDimension::D2,
            })
            .expect("src tex");
        let dst_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
            })
            .expect("dst tex");
        let src_pixels: Vec<u8> = [200u8, 120, 40, 255].repeat(16);
        queue
            .write_texture(src_tex, &src_pixels, 16)
            .expect("write src tex");
        let tex_mod = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::TexturedQuad))
            .expect("textured quad shader");
        let tex_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: tex_mod,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
            })
            .expect("textured quad pipeline");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Texture(src_tex),
                }],
            })
            .expect("tex bg");
        let readback_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 64,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("tex readback buf");
        let mut encoder = device.create_command_encoder();
        {
            let mut pass = encoder.begin_render_pass(GpuRenderPassColorAttachment {
                texture: dst_tex,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(tex_pipe);
            pass.set_bind_group(0, bg);
            pass.draw(3, 0);
        }
        encoder.copy_texture_to_buffer(dst_tex, readback_buf, 16);
        queue.submit(&[encoder.finish()]).expect("submit tex quad");
        assert_eq!(
            device
                .read_buffer(readback_buf, 0, 64)
                .expect("read tex buf"),
            src_pixels
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn d3d11_warp_backend_matches_software_for_compute_uav_and_render_to_texture() {
        let warp_words =
            run_compute_uav_and_readback(GpuAdapterOptions::warp(), GpuBackendKind::D3d11Warp);
        let sw_words =
            run_compute_uav_and_readback(GpuAdapterOptions::software(), GpuBackendKind::Software);
        assert_eq!(
            warp_words, sw_words,
            "warp and software compute must match bit-exact"
        );

        let warp_rgba = run_render_to_texture_and_readback(
            GpuAdapterOptions::warp(),
            GpuBackendKind::D3d11Warp,
        );
        let sw_rgba = run_render_to_texture_and_readback(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        // compare sampled interior/corner pixels within 1 lsb rounding between warp and software
        for (x, y) in [(2usize, 2usize), (16, 16), (30, 30)] {
            let at = (y * 32 + x) * 4;
            for c in 0..4 {
                assert!(
                    warp_rgba[at + c].abs_diff(sw_rgba[at + c]) <= 1,
                    "pixel ({x},{y}) ch {c}: warp={} sw={}",
                    warp_rgba[at + c],
                    sw_rgba[at + c]
                );
            }
        }
    }

    #[test]
    fn wgsl_parser_rejects_deep_else_if_and_unary_chains_and_infinite_loops() {
        let adapter = HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("sw adapter");
        let (device, queue) = adapter.request_device().expect("sw device");

        // 70 chained else-if branches exceed the nesting depth limit
        let mut deep_else_if = String::from(
            "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
             @compute @workgroup_size(1)\n\
             fn main(@builtin(global_invocation_id) gid: vec3<u32>) {\n\
                 var x: u32 = gid.x;\n\
                 if (x == 0u) { out[0u] = 1u; }\n",
        );
        for i in 1..=70 {
            deep_else_if.push_str(&format!(" else if (x == {i}u) {{ out[0u] = {i}u; }}"));
        }
        deep_else_if.push_str("\n}");
        let err = device
            .create_shader_module(GpuShaderSource::Wgsl(deep_else_if))
            .expect_err("deep else-if chain must fail cleanly");
        assert!(err.contains("depth"), "unexpected error: {err}");

        // 70 chained unary operators exceed the nesting depth limit
        for op in ["- ", "!", "~"] {
            let chain = op.repeat(70);
            let unary_wgsl = format!(
                "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
                 @compute @workgroup_size(1)\n\
                 fn main(@builtin(global_invocation_id) gid: vec3<u32>) {{\n\
                     let v = {chain}1u;\n\
                     out[gid.x] = v;\n\
                 }}"
            );
            let err = device
                .create_shader_module(GpuShaderSource::Wgsl(unary_wgsl))
                .expect_err("deep unary chain must fail cleanly");
            assert!(err.contains("depth"), "unexpected unary error: {err}");
        }

        // deeply negated float literal in render fragment shader is also rejected
        let negs = "- ".repeat(70);
        let deep_render = format!(
            "@vertex fn vs() -> @builtin(position) vec4<f32> {{ return vec4<f32>(0.0, 0.0, 0.0, 1.0); }}\n\
             @fragment fn fs() -> @location(0) vec4<f32> {{ return vec4<f32>({negs}1.0, 0.0, 0.0, 1.0); }}"
        );
        let err = device
            .create_shader_module(GpuShaderSource::Wgsl(deep_render))
            .expect_err("deep unary minus in fragment literal must fail");
        assert!(err.contains("depth"), "unexpected render error: {err}");

        // infinite while loop terminates cleanly on step budget instead of hanging
        let inf_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                var i: u32 = 0u;
                while (true) {
                    i += 1u;
                }
                out[gid.x] = i;
            }
        "#;
        let inf_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(inf_wgsl.to_string()))
            .expect("parse infinite loop");
        let inf_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: inf_mod,
                entry_point: "main".to_string(),
            })
            .expect("pipeline");
        let buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 16,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("buf");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("bg");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(inf_pipe);
            pass.set_bind_group(0, bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        let err = queue
            .submit(&[enc.finish()])
            .expect_err("infinite loop must hit iteration limit");
        assert!(
            err.contains("iteration limit"),
            "unexpected loop err: {err}"
        );
    }

    fn verify_bounds_and_copy_validation(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        let tex = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_SRC | GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
            })
            .expect("tex");
        let small_dst = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 64,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("small dst");

        // bogus gigantic bytes_per_row must fail validation before any allocation
        let mut enc = device.create_command_encoder();
        enc.copy_texture_to_buffer(tex, small_dst, u32::MAX);
        assert!(queue.submit(&[enc.finish()]).is_err());

        // bytes_per_row smaller than row_bytes (32) must fail
        let mut enc = device.create_command_encoder();
        enc.copy_texture_to_buffer(tex, small_dst, 16);
        assert!(queue.submit(&[enc.finish()]).is_err());

        // valid bytes_per_row (32) that still exceeds small destination buffer (64 < 256) must fail
        let mut enc = device.create_command_encoder();
        enc.copy_texture_to_buffer(tex, small_dst, 32);
        assert!(queue.submit(&[enc.finish()]).is_err());

        // binding >= max_bindings_per_bind_group (16) must be rejected
        assert!(
            device
                .create_bind_group(&GpuBindGroupDescriptor {
                    label: None,
                    entries: vec![GpuBindGroupEntry {
                        binding: 16,
                        resource: GpuBindingResource::Buffer {
                            buffer: small_dst,
                            offset: 0,
                            size: None,
                        },
                    }],
                })
                .is_err()
        );

        // duplicate binding slot in one bind group must be rejected
        assert!(
            device
                .create_bind_group(&GpuBindGroupDescriptor {
                    label: None,
                    entries: vec![
                        GpuBindGroupEntry {
                            binding: 0,
                            resource: GpuBindingResource::Buffer {
                                buffer: small_dst,
                                offset: 0,
                                size: None,
                            },
                        },
                        GpuBindGroupEntry {
                            binding: 0,
                            resource: GpuBindingResource::Buffer {
                                buffer: small_dst,
                                offset: 0,
                                size: None,
                            },
                        },
                    ],
                })
                .is_err()
        );

        // out-of-range buffer offset in bind group must be rejected
        assert!(
            device
                .create_bind_group(&GpuBindGroupDescriptor {
                    label: None,
                    entries: vec![GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Buffer {
                            buffer: small_dst,
                            offset: 48,
                            size: Some(32),
                        },
                    }],
                })
                .is_err()
        );

        // d3d11 fl11.0 uav slot limit (8) and cb slot limit (14) enforced at shader parse time
        let bad_uav = r#"
            @group(0) @binding(8) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) { out[gid.x] = 1u; }
        "#;
        assert!(
            device
                .create_shader_module(GpuShaderSource::Wgsl(bad_uav.to_string()))
                .is_err()
        );
        let bad_cb = r#"
            @group(0) @binding(14) var<uniform> u: vec4<f32>;
            @group(0) @binding(0) var<storage, read_write> out: array<f32>;
            @compute @workgroup_size(1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) { out[gid.x] = u.x; }
        "#;
        assert!(
            device
                .create_shader_module(GpuShaderSource::Wgsl(bad_cb.to_string()))
                .is_err()
        );

        // oversized vertex buffer offset (u64::MAX) must fail cleanly instead of truncating or panicking
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 72,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        let sh = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles,
            ))
            .expect("sh");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: sh,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
            })
            .expect("pipe");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: tex,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe);
            pass.set_vertex_buffer(vb, u64::MAX);
            pass.draw(3, 0);
        }
        assert!(queue.submit(&[enc.finish()]).is_err());
    }

    #[test]
    fn software_gpu_rejects_bogus_copy_stride_and_invalid_bindings() {
        verify_bounds_and_copy_validation(GpuAdapterOptions::software());
    }

    fn run_wgsl_structs_loops_and_math_compute(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> Vec<f32> {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        let wgsl = r#"
            struct Params {
                scale: f32,
                bias: f32,
                iters: u32,
                skip: u32,
            };

            @group(0) @binding(0) var<uniform> params: Params;
            @group(0) @binding(1) var<storage, read_write> out: array<f32>;

            @compute @workgroup_size(1, 1, 1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                // for-loop with continue + break: sum 0..iters excluding skip, stop at 6
                var acc: u32 = 0u;
                for (var i: u32 = 0u; i < params.iters; i++) {
                    if (i == params.skip) {
                        continue;
                    }
                    if (i == 6u) {
                        break;
                    }
                    acc += i;
                }
                // while-loop counting down
                var w: u32 = 3u;
                var wsum: u32 = 0u;
                while (w > 0u) {
                    wsum += w;
                    w--;
                }
                let v1 = vec3<f32>(3.0, 4.0, 0.0);
                let v2 = vec3<f32>(2.0, 5.0, 1.0);
                out[0u] = f32(acc) * params.scale + params.bias;
                out[1u] = f32(wsum);
                out[2u] = abs(-7.25);
                out[3u] = min(9.5, 4.25);
                out[4u] = max(-2.0, 3.5);
                out[5u] = clamp(12.0, 1.0, 5.5);
                out[6u] = sqrt(81.0);
                out[7u] = sin(0.5);
                out[8u] = cos(0.5);
                out[9u] = floor(-1.25);
                out[10u] = ceil(-1.25);
                out[11u] = round(params.scale + 0.5);
                out[12u] = fract(-0.25);
                out[13u] = mix(10.0, 20.0, 0.25);
                out[14u] = step(2.0, 2.0) + step(2.0, 1.5);
                out[15u] = smoothstep(0.0, 4.0, 2.0);
                out[16u] = pow(2.0, 5.0);
                out[17u] = dot(v1, v2);
                out[18u] = length(v1);
                out[19u] = (v1 + v2).y;
            }
        "#;

        let module = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl.to_string()))
            .expect("compile struct/loop/math wgsl");
        let pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("math-loop".to_string()),
                module,
                entry_point: "main".to_string(),
            })
            .expect("compute pipeline");

        // test uniform buffer with non-zero offset (16 bytes) and partial write_buffer updates
        let ubuf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("params".to_string()),
                size: 32,
                usage: GpuBufferUsage::UNIFORM | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("ubuf");
        queue
            .write_buffer(ubuf, 16, &2.0f32.to_le_bytes())
            .expect("write scale");
        queue
            .write_buffer(ubuf, 20, &0.5f32.to_le_bytes())
            .expect("write bias");
        queue
            .write_buffer(ubuf, 24, &10u32.to_le_bytes())
            .expect("write iters");
        queue
            .write_buffer(ubuf, 28, &3u32.to_le_bytes())
            .expect("write skip");

        let out_len = 20u64 * 4;
        let out_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("out".to_string()),
                size: out_len,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("out");
        let readback = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("rb".to_string()),
                size: out_len,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("rb");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Buffer {
                            buffer: ubuf,
                            offset: 16,
                            size: Some(16),
                        },
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Buffer {
                            buffer: out_buf,
                            offset: 0,
                            size: None,
                        },
                    },
                ],
            })
            .expect("bg");

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        enc.copy_buffer_to_buffer(out_buf, 0, readback, 0, out_len);
        queue.submit(&[enc.finish()]).expect("submit math compute");

        let raw = device.read_buffer(readback, 0, out_len).expect("readback");
        let vals: Vec<f32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c))
            .collect();
        // acc = 0 + 1 + 2 + 4 + 5 = 12; 12 * 2.0 + 0.5 = 24.5
        assert!((vals[0] - 24.5).abs() < 1e-5, "acc: {}", vals[0]);
        assert_eq!(vals[1], 6.0);
        assert_eq!(vals[2], 7.25);
        assert_eq!(vals[3], 4.25);
        assert_eq!(vals[4], 3.5);
        assert_eq!(vals[5], 5.5);
        assert_eq!(vals[6], 9.0);
        assert!((vals[7] - 0.5f32.sin()).abs() < 1e-4, "sin: {}", vals[7]);
        assert!((vals[8] - 0.5f32.cos()).abs() < 1e-4, "cos: {}", vals[8]);
        assert_eq!(vals[9], -2.0);
        assert_eq!(vals[10], -1.0);
        assert_eq!(vals[11], 2.0);
        assert!((vals[12] - 0.75).abs() < 1e-5, "fract: {}", vals[12]);
        assert_eq!(vals[13], 12.5);
        assert_eq!(vals[14], 1.0);
        assert_eq!(vals[15], 0.5);
        assert!((vals[16] - 32.0).abs() < 1e-4, "pow: {}", vals[16]);
        assert_eq!(vals[17], 26.0);
        assert_eq!(vals[18], 5.0);
        assert_eq!(vals[19], 9.0);
        vals
    }

    fn run_indexed_depth_3d_render(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
        depth_format: GpuTextureFormat,
        index_format: GpuIndexFormat,
    ) -> Vec<u8> {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        let color = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("color".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
            })
            .expect("color");
        let depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("depth".to_string()),
                width: 16,
                height: 16,
                format: depth_format,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
            })
            .expect("depth");

        let shader = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("3d shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("depth-3d".to_string()),
                module: shader,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: depth_format,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                }),
            })
            .expect("depth pipeline");

        // 3 overlapping quads (4 vertices each = 12 verts):
        // quad 0 (verts 0..4): full viewport in red at z = 0.4
        // quad 1 (verts 4..8): full viewport in green at z = 0.8 (behind red, must fail depth test)
        // quad 2 (verts 8..12): center square in blue at z = 0.2 (in front of red, must pass)
        let verts: [[f32; 7]; 12] = [
            [-1.0, 1.0, 0.4, 1.0, 0.0, 0.0, 1.0],
            [1.0, 1.0, 0.4, 1.0, 0.0, 0.0, 1.0],
            [1.0, -1.0, 0.4, 1.0, 0.0, 0.0, 1.0],
            [-1.0, -1.0, 0.4, 1.0, 0.0, 0.0, 1.0],
            [-1.0, 1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [1.0, 1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [1.0, -1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [-1.0, -1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [-0.5, 0.5, 0.2, 0.0, 0.0, 1.0, 1.0],
            [0.5, 0.5, 0.2, 0.0, 0.0, 1.0, 1.0],
            [0.5, -0.5, 0.2, 0.0, 0.0, 1.0, 1.0],
            [-0.5, -0.5, 0.2, 0.0, 0.0, 1.0, 1.0],
        ];
        let vb_bytes: Vec<u8> = verts
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("vb3d".to_string()),
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb3d");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb3d");

        // reuse a single 6-index quad topology with base_vertex offsets (0, 4, 8)
        let quad_indices: [u32; 6] = [0, 1, 2, 0, 2, 3];
        let ib_bytes: Vec<u8> = match index_format {
            GpuIndexFormat::Uint16 => quad_indices
                .iter()
                .flat_map(|&i| (i as u16).to_le_bytes())
                .collect(),
            GpuIndexFormat::Uint32 => quad_indices.iter().flat_map(|&i| i.to_le_bytes()).collect(),
        };
        let ib = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("ib".to_string()),
                size: ib_bytes.len() as u64,
                usage: GpuBufferUsage::INDEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("ib");
        queue.write_buffer(ib, 0, &ib_bytes).expect("write ib");

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: color,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: depth,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            pass.set_pipeline(pipe);
            pass.set_vertex_buffer(vb, 0);
            pass.set_index_buffer(ib, index_format, 0);
            // draw red (z=0.4), then green (z=0.8 occluded), then blue center (z=0.2 in front)
            pass.draw_indexed(6, 0, 0);
            pass.draw_indexed(6, 0, 4);
            pass.draw_indexed(6, 0, 8);
        }
        queue.submit(&[enc.finish()]).expect("submit depth render");

        let rgba = device.read_texture(color).expect("read depth render");
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
        };
        // outer corner stays red (farther green quad rejected by depth test)
        assert_eq!(px(1, 1), [255, 0, 0, 255]);
        // center square is blue (closer quad beats red)
        assert_eq!(px(8, 8), [0, 0, 255, 255]);
        rgba
    }

    fn run_textured_sampler_modes(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        // 2x2 source texture: [red, green / blue, white]
        let src = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("src2x2".to_string()),
                width: 2,
                height: 2,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::TEXTURE_BINDING,
                dimension: GpuTextureDimension::D2,
            })
            .expect("src2x2");
        let src_px: Vec<u8> = [
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255,
        ]
        .to_vec();
        queue.write_texture(src, &src_px, 8).expect("write src2x2");

        let render_with = |uv_scale: [f32; 2], desc: GpuSamplerDescriptor| -> Vec<u8> {
            let dst = device
                .create_texture(&GpuTextureDescriptor {
                    label: None,
                    width: 4,
                    height: 4,
                    format: GpuTextureFormat::Rgba8Unorm,
                    usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                    dimension: GpuTextureDimension::D2,
                })
                .expect("dst");
            let samp = device.create_sampler(&desc).expect("sampler");
            let sh = device
                .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::TexturedQuadUv {
                    uv_scale,
                    uv_offset: [0.0, 0.0],
                }))
                .expect("shader");
            let pipe = device
                .create_render_pipeline(&GpuRenderPipelineDescriptor {
                    label: None,
                    module: sh,
                    vertex_entry: "vs_main".to_string(),
                    fragment_entry: "ps_main".to_string(),
                    target_format: GpuTextureFormat::Rgba8Unorm,
                    topology: GpuPrimitiveTopology::TriangleList,
                    blend: GpuBlendState::Replace,
                    depth_stencil: None,
                })
                .expect("pipe");
            let bg = device
                .create_bind_group(&GpuBindGroupDescriptor {
                    label: None,
                    entries: vec![
                        GpuBindGroupEntry {
                            binding: 0,
                            resource: GpuBindingResource::Texture(src),
                        },
                        GpuBindGroupEntry {
                            binding: 1,
                            resource: GpuBindingResource::Sampler(samp),
                        },
                    ],
                })
                .expect("bg");
            let mut enc = device.create_command_encoder();
            {
                let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                    texture: dst,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                });
                pass.set_pipeline(pipe);
                pass.set_bind_group(0, bg);
                pass.draw(3, 0);
            }
            queue.submit(&[enc.finish()]).expect("submit sampler quad");
            let out = device.read_texture(dst).expect("read sampler quad");
            device.destroy_sampler(samp);
            out
        };

        let repeat = render_with(
            [2.0, 2.0],
            GpuSamplerDescriptor {
                label: None,
                mag_filter: GpuFilterMode::Nearest,
                min_filter: GpuFilterMode::Nearest,
                address_mode_u: GpuAddressMode::Repeat,
                address_mode_v: GpuAddressMode::Repeat,
            },
        );
        let mirror = render_with(
            [2.0, 2.0],
            GpuSamplerDescriptor {
                label: None,
                mag_filter: GpuFilterMode::Nearest,
                min_filter: GpuFilterMode::Nearest,
                address_mode_u: GpuAddressMode::MirrorRepeat,
                address_mode_v: GpuAddressMode::MirrorRepeat,
            },
        );
        let linear = render_with(
            [1.0, 1.0],
            GpuSamplerDescriptor {
                label: None,
                mag_filter: GpuFilterMode::Linear,
                min_filter: GpuFilterMode::Linear,
                address_mode_u: GpuAddressMode::ClampToEdge,
                address_mode_v: GpuAddressMode::ClampToEdge,
            },
        );

        let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let at = (y * 4 + x) * 4;
            [buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]
        };
        // repeat 2x2 over 4x4: top row is [red, green, red, green]
        assert_eq!(px(&repeat, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&repeat, 1, 0), [0, 255, 0, 255]);
        assert_eq!(px(&repeat, 2, 0), [255, 0, 0, 255]);
        assert_eq!(px(&repeat, 3, 0), [0, 255, 0, 255]);
        // mirror-repeat 2x2 over 4x4: top row is [red, green, green, red]
        assert_eq!(px(&mirror, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&mirror, 1, 0), [0, 255, 0, 255]);
        assert_eq!(px(&mirror, 2, 0), [0, 255, 0, 255]);
        assert_eq!(px(&mirror, 3, 0), [255, 0, 0, 255]);
        // linear filter at (1, 0) blends red and green (both non-zero)
        let lin_10 = px(&linear, 1, 0);
        assert!(
            lin_10[0] > 100 && lin_10[1] > 40,
            "linear (1,0): {lin_10:?}"
        );
        (repeat, mirror, linear)
    }

    #[test]
    fn software_gpu_runs_wgsl_structs_loops_math_indexed_depth_and_samplers() {
        let _ = run_wgsl_structs_loops_and_math_compute(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        let _ = run_indexed_depth_3d_render(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
            GpuTextureFormat::Depth32Float,
            GpuIndexFormat::Uint16,
        );
        let _ = run_indexed_depth_3d_render(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
            GpuTextureFormat::Depth24Plus,
            GpuIndexFormat::Uint32,
        );
        let _ = run_textured_sampler_modes(GpuAdapterOptions::software(), GpuBackendKind::Software);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn d3d11_warp_matches_software_for_structs_loops_math_depth_indexed_and_samplers() {
        verify_bounds_and_copy_validation(GpuAdapterOptions::warp());

        let warp_math = run_wgsl_structs_loops_and_math_compute(
            GpuAdapterOptions::warp(),
            GpuBackendKind::D3d11Warp,
        );
        let sw_math = run_wgsl_structs_loops_and_math_compute(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        assert_eq!(warp_math.len(), sw_math.len());
        for (i, (&w, &s)) in warp_math.iter().zip(sw_math.iter()).enumerate() {
            assert!(
                (w - s).abs() <= 1e-4,
                "wgsl compute math mismatch at [{i}]: warp={w} sw={s}"
            );
        }

        for (dfmt, ifmt) in [
            (GpuTextureFormat::Depth32Float, GpuIndexFormat::Uint16),
            (GpuTextureFormat::Depth24Plus, GpuIndexFormat::Uint32),
        ] {
            let warp_img = run_indexed_depth_3d_render(
                GpuAdapterOptions::warp(),
                GpuBackendKind::D3d11Warp,
                dfmt,
                ifmt,
            );
            let sw_img = run_indexed_depth_3d_render(
                GpuAdapterOptions::software(),
                GpuBackendKind::Software,
                dfmt,
                ifmt,
            );
            assert_eq!(
                warp_img, sw_img,
                "depth/indexed parity mismatch for {dfmt:?}/{ifmt:?}"
            );
        }

        let (w_rep, w_mir, w_lin) =
            run_textured_sampler_modes(GpuAdapterOptions::warp(), GpuBackendKind::D3d11Warp);
        let (s_rep, s_mir, s_lin) =
            run_textured_sampler_modes(GpuAdapterOptions::software(), GpuBackendKind::Software);
        assert_eq!(w_rep, s_rep, "nearest repeat sampler parity mismatch");
        assert_eq!(
            w_mir, s_mir,
            "nearest mirror-repeat sampler parity mismatch"
        );
        for (idx, (&w, &s)) in w_lin.iter().zip(s_lin.iter()).enumerate() {
            assert!(
                w.abs_diff(s) <= 2,
                "linear sampler byte {idx}: warp={w} sw={s}"
            );
        }
    }
}
