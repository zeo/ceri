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
}

impl GpuTextureFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        4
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
    // samples texture bound at group 0 binding 0 across the viewport
    TexturedQuad,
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

#[derive(Clone, Debug)]
struct RenderDrawOp {
    pipeline: GpuRenderPipeline,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
    viewport: Option<[f32; 4]>,
    scissor: Option<[u32; 4]>,
    vertex_count: u32,
    first_vertex: u32,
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
        GpuRenderPass {
            encoder: self,
            attachment,
            pipeline: None,
            bind_groups: Vec::new(),
            vertex_buffer: None,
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
    pipeline: Option<GpuRenderPipeline>,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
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
                viewport: self.viewport,
                scissor: self.scissor,
                vertex_count,
                first_vertex,
            });
        }
    }
}

impl Drop for GpuRenderPass<'_> {
    fn drop(&mut self) {
        let ops = std::mem::take(&mut self.ops);
        self.encoder.commands.push(GpuCommand::RenderPass {
            attachment: self.attachment,
            ops,
        });
    }
}

// wgsl compute/render subset ir lowered to hlsl 5.0 on d3d11 and interpreted on software
mod wgsl {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum ScalarType {
        U32,
        F32,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum BindingKind {
        StorageRead(ScalarType),
        StorageReadWrite(ScalarType),
        UniformVec4(ScalarType),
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

    #[derive(Clone, Debug, PartialEq)]
    pub(super) enum Expr {
        U32(u32),
        F32(f32),
        Bool(bool),
        Ident(String),
        Field {
            base: String,
            field: char,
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
    pub(super) enum Stmt {
        Let {
            name: String,
            value: Expr,
        },
        AssignVar {
            name: String,
            value: Expr,
        },
        StoreIndex {
            array: String,
            index: Expr,
            value: Expr,
        },
        If {
            cond: Expr,
            then_body: Vec<Stmt>,
            else_body: Vec<Stmt>,
        },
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
            match self.next() {
                Some(Token::Float(v)) => Ok(v),
                Some(Token::Uint(v)) => Ok(v as f32),
                Some(Token::Minus) => Ok(-self.expect_f32()?),
                other => Err(format!("wgsl expected number, got {other:?}")),
            }
        }

        fn parse_scalar(&mut self) -> Result<ScalarType, String> {
            match self.expect_ident()?.as_str() {
                "u32" => Ok(ScalarType::U32),
                "f32" => Ok(ScalarType::F32),
                other => Err(format!("unsupported wgsl scalar type '{other}'")),
            }
        }

        fn parse_module(mut self) -> Result<ParsedModule, String> {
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
                    "var" => {
                        let g = group.ok_or("wgsl binding missing @group")?;
                        let b = binding.ok_or("wgsl binding missing @binding")?;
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
                        self.expect(&Token::LAngle)?;
                        let elem = self.parse_scalar()?;
                        self.expect(&Token::RAngle)?;
                        self.expect(&Token::Semi)?;
                        let kind = match (space.as_str(), container.as_str(), read_write) {
                            ("storage", "array", false) => BindingKind::StorageRead(elem),
                            ("storage", "array", true) => BindingKind::StorageReadWrite(elem),
                            ("uniform", "vec4", _) => BindingKind::UniformVec4(elem),
                            _ => {
                                return Err(format!(
                                    "unsupported wgsl binding var<{space}> : {container}"
                                ));
                            }
                        };
                        bindings.push(BindingDecl {
                            group: g,
                            binding: b,
                            name,
                            kind,
                        });
                    }
                    "fn" if is_compute => {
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
                        compute = Some(ComputeKernel {
                            entry_point,
                            workgroup_size,
                            gid_param,
                            bindings: bindings.clone(),
                            body,
                        });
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
                        let entry = self.expect_ident()?;
                        if matches!(self.peek(), Some(Token::LParen)) {
                            self.skip_balanced(Token::LParen, Token::RParen)?;
                        }
                        while !matches!(self.peek(), Some(Token::LBrace) | None) {
                            self.next();
                        }
                        self.expect(&Token::LBrace)?;
                        let mut color = [1.0f32, 1.0, 1.0, 1.0];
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
                        fragment_entry = Some(entry);
                        solid_color = Some(color);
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

        fn parse_stmt(&mut self) -> Result<Stmt, String> {
            match self.peek().cloned() {
                Some(Token::Ident(ref kw)) if kw == "let" || kw == "var" => {
                    self.next();
                    let name = self.expect_ident()?;
                    if matches!(self.peek(), Some(Token::Colon)) {
                        self.next();
                        let _ = self.parse_scalar()?;
                    }
                    self.expect(&Token::Eq)?;
                    let value = self.parse_expr()?;
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Let { name, value })
                }
                Some(Token::Ident(ref kw)) if kw == "return" => {
                    self.next();
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::Return)
                }
                Some(Token::Ident(ref kw)) if kw == "if" => {
                    self.next();
                    let cond = self.parse_expr()?;
                    let then_body = self.parse_block()?;
                    let else_body = if matches!(self.peek(), Some(Token::Ident(s)) if s == "else") {
                        self.next();
                        if matches!(self.peek(), Some(Token::Ident(s)) if s == "if") {
                            vec![self.parse_stmt()?]
                        } else {
                            self.parse_block()?
                        }
                    } else {
                        Vec::new()
                    };
                    Ok(Stmt::If {
                        cond,
                        then_body,
                        else_body,
                    })
                }
                Some(Token::Ident(name)) => {
                    self.next();
                    if matches!(self.peek(), Some(Token::LBracket)) {
                        self.next();
                        let index = self.parse_expr()?;
                        self.expect(&Token::RBracket)?;
                        let op = self.next();
                        let rhs = self.parse_expr()?;
                        self.expect(&Token::Semi)?;
                        let value = match op {
                            Some(Token::Eq) => rhs,
                            Some(Token::PlusEq) => Expr::Binary {
                                op: BinaryOp::Add,
                                lhs: Box::new(Expr::Index {
                                    array: name.clone(),
                                    index: Box::new(index.clone()),
                                }),
                                rhs: Box::new(rhs),
                            },
                            Some(Token::MinusEq) => Expr::Binary {
                                op: BinaryOp::Sub,
                                lhs: Box::new(Expr::Index {
                                    array: name.clone(),
                                    index: Box::new(index.clone()),
                                }),
                                rhs: Box::new(rhs),
                            },
                            Some(Token::StarEq) => Expr::Binary {
                                op: BinaryOp::Mul,
                                lhs: Box::new(Expr::Index {
                                    array: name.clone(),
                                    index: Box::new(index.clone()),
                                }),
                                rhs: Box::new(rhs),
                            },
                            other => {
                                return Err(format!("unsupported assignment operator {other:?}"));
                            }
                        };
                        Ok(Stmt::StoreIndex {
                            array: name,
                            index,
                            value,
                        })
                    } else {
                        let op = self.next();
                        let rhs = self.parse_expr()?;
                        self.expect(&Token::Semi)?;
                        let value = match op {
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
                            other => {
                                return Err(format!("unsupported assignment operator {other:?}"));
                            }
                        };
                        Ok(Stmt::AssignVar { name, value })
                    }
                }
                other => Err(format!("unexpected token in wgsl statement: {other:?}")),
            }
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
            match self.peek() {
                Some(Token::Minus) => {
                    self.next();
                    Ok(Expr::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(self.parse_unary()?),
                    })
                }
                Some(Token::Bang) => {
                    self.next();
                    Ok(Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(self.parse_unary()?),
                    })
                }
                Some(Token::Tilde) => {
                    self.next();
                    Ok(Expr::Unary {
                        op: UnaryOp::BitNot,
                        expr: Box::new(self.parse_unary()?),
                    })
                }
                _ => self.parse_primary(),
            }
        }

        fn parse_primary(&mut self) -> Result<Expr, String> {
            match self.next() {
                Some(Token::Uint(v)) => Ok(Expr::U32(v)),
                Some(Token::Float(v)) => Ok(Expr::F32(v)),
                Some(Token::LParen) => {
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(e)
                }
                Some(Token::Ident(name)) => {
                    if name == "true" {
                        return Ok(Expr::Bool(true));
                    }
                    if name == "false" {
                        return Ok(Expr::Bool(false));
                    }
                    if name == "arrayLength" && matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                        if matches!(self.peek(), Some(Token::Amp)) {
                            self.next();
                        }
                        let target = self.expect_ident()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::ArrayLength(target));
                    }
                    if (name == "u32" || name == "f32")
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
                        return Ok(Expr::Cast {
                            ty,
                            expr: Box::new(inner),
                        });
                    }
                    if matches!(self.peek(), Some(Token::Dot)) {
                        self.next();
                        let field = self.expect_ident()?;
                        let ch = field
                            .chars()
                            .next()
                            .filter(|c| field.len() == 1 && matches!(c, 'x' | 'y' | 'z' | 'w'))
                            .ok_or_else(|| format!("unsupported wgsl field '.{field}'"))?;
                        return Ok(Expr::Field {
                            base: name,
                            field: ch,
                        });
                    }
                    if matches!(self.peek(), Some(Token::LBracket)) {
                        self.next();
                        let index = self.parse_expr()?;
                        self.expect(&Token::RBracket)?;
                        return Ok(Expr::Index {
                            array: name,
                            index: Box::new(index),
                        });
                    }
                    Ok(Expr::Ident(name))
                }
                other => Err(format!("unexpected token in wgsl expression: {other:?}")),
            }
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
    pub(super) fn lower_compute_to_hlsl(kernel: &ComputeKernel) -> Result<String, String> {
        use std::fmt::Write;
        let mut out = String::new();
        for decl in &kernel.bindings {
            match decl.kind {
                BindingKind::StorageRead(_) => {
                    let _ = writeln!(
                        out,
                        "ByteAddressBuffer {} : register(t{});",
                        decl.name, decl.binding
                    );
                }
                BindingKind::StorageReadWrite(_) => {
                    let _ = writeln!(
                        out,
                        "RWByteAddressBuffer {} : register(u{});",
                        decl.name, decl.binding
                    );
                }
                BindingKind::UniformVec4(ScalarType::U32) => {
                    let _ = writeln!(
                        out,
                        "cbuffer _cb_{} : register(b{}) {{ uint4 {}; }};",
                        decl.binding, decl.binding, decl.name
                    );
                }
                BindingKind::UniformVec4(ScalarType::F32) => {
                    let _ = writeln!(
                        out,
                        "cbuffer _cb_{} : register(b{}) {{ float4 {}; }};",
                        decl.binding, decl.binding, decl.name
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
            kernel.entry_point, kernel.gid_param
        );
        for decl in &kernel.bindings {
            if matches!(
                decl.kind,
                BindingKind::StorageRead(_) | BindingKind::StorageReadWrite(_)
            ) {
                let _ = writeln!(
                    out,
                    "    uint _len_{}; {}.GetDimensions(_len_{}); _len_{} /= 4u;",
                    decl.name, decl.name, decl.name, decl.name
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
            .map(|d| match d.kind {
                BindingKind::StorageRead(t)
                | BindingKind::StorageReadWrite(t)
                | BindingKind::UniformVec4(t) => t,
            })
    }

    #[cfg(target_os = "windows")]
    fn infer_expr_type(
        expr: &Expr,
        bindings: &[BindingDecl],
        locals: &std::collections::HashMap<String, ScalarType>,
    ) -> ScalarType {
        match expr {
            Expr::F32(_) => ScalarType::F32,
            Expr::U32(_) | Expr::Bool(_) | Expr::ArrayLength(_) => ScalarType::U32,
            Expr::Ident(n) => locals.get(n).copied().unwrap_or(ScalarType::U32),
            Expr::Field { base, .. } => binding_scalar(bindings, base).unwrap_or(ScalarType::U32),
            Expr::Index { array, .. } => binding_scalar(bindings, array).unwrap_or(ScalarType::U32),
            Expr::Cast { ty, .. } => *ty,
            Expr::Unary { expr, .. } => infer_expr_type(expr, bindings, locals),
            Expr::Binary { lhs, rhs, .. } => {
                if infer_expr_type(lhs, bindings, locals) == ScalarType::F32
                    || infer_expr_type(rhs, bindings, locals) == ScalarType::F32
                {
                    ScalarType::F32
                } else {
                    ScalarType::U32
                }
            }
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
            Expr::Ident(n) => n.clone(),
            Expr::Field { base, field } => format!("{base}.{field}"),
            Expr::ArrayLength(name) => format!("_len_{name}"),
            Expr::Index { array, index } => {
                let idx = emit_expr(index, bindings)?;
                match binding_scalar(bindings, array) {
                    Some(ScalarType::F32) => format!("asfloat({array}.Load(({idx}) * 4u))"),
                    _ => format!("{array}.Load(({idx}) * 4u)"),
                }
            }
            Expr::Cast { ty, expr } => {
                let inner = emit_expr(expr, bindings)?;
                match ty {
                    ScalarType::U32 => format!("((uint)({inner}))"),
                    ScalarType::F32 => format!("((float)({inner}))"),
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
    fn emit_stmt(
        stmt: &Stmt,
        bindings: &[BindingDecl],
        locals: &mut std::collections::HashMap<String, ScalarType>,
        out: &mut String,
        indent: usize,
    ) -> Result<(), String> {
        use std::fmt::Write;
        let pad = "    ".repeat(indent);
        match stmt {
            Stmt::Let { name, value } => {
                let ty = infer_expr_type(value, bindings, locals);
                let rhs = emit_expr(value, bindings)?;
                locals.insert(name.clone(), ty);
                let hlsl_ty = if ty == ScalarType::F32 {
                    "float"
                } else {
                    "uint"
                };
                let _ = writeln!(out, "{pad}{hlsl_ty} {name} = {rhs};");
            }
            Stmt::AssignVar { name, value } => {
                let rhs = emit_expr(value, bindings)?;
                let _ = writeln!(out, "{pad}{name} = {rhs};");
            }
            Stmt::StoreIndex {
                array,
                index,
                value,
            } => {
                let idx = emit_expr(index, bindings)?;
                let rhs = emit_expr(value, bindings)?;
                match binding_scalar(bindings, array) {
                    Some(ScalarType::F32) => {
                        let _ = writeln!(
                            out,
                            "{pad}{array}.Store(({idx}) * 4u, asuint((float)({rhs})));"
                        );
                    }
                    _ => {
                        let _ = writeln!(out, "{pad}{array}.Store(({idx}) * 4u, (uint)({rhs}));");
                    }
                }
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let c = emit_expr(cond, bindings)?;
                let _ = writeln!(out, "{pad}if ({c}) {{");
                for s in then_body {
                    emit_stmt(s, bindings, locals, out, indent + 1)?;
                }
                if else_body.is_empty() {
                    let _ = writeln!(out, "{pad}}}");
                } else {
                    let _ = writeln!(out, "{pad}}} else {{");
                    for s in else_body {
                        emit_stmt(s, bindings, locals, out, indent + 1)?;
                    }
                    let _ = writeln!(out, "{pad}}}");
                }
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
    }

    impl Value {
        fn as_u32(self) -> u32 {
            match self {
                Self::U32(v) => v,
                Self::F32(v) => v as u32,
                Self::Bool(b) => u32::from(b),
            }
        }

        fn as_f32(self) -> f32 {
            match self {
                Self::U32(v) => v as f32,
                Self::F32(v) => v,
                Self::Bool(b) => f32::from(u8::from(b)),
            }
        }

        fn as_bool(self) -> bool {
            match self {
                Self::Bool(b) => b,
                Self::U32(v) => v != 0,
                Self::F32(v) => v != 0.0,
            }
        }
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
        for stmt in &kernel.body {
            if eval_stmt(stmt, &kernel.gid_param, gid, buffers, &mut locals)? {
                break;
            }
        }
        Ok(())
    }

    fn read_word(bytes: &[u8], idx: usize) -> u32 {
        let byte_off = idx.saturating_mul(4);
        match bytes.get(byte_off..byte_off + 4) {
            Some(slice) => u32::from_le_bytes(slice.try_into().unwrap()),
            None => 0,
        }
    }

    fn write_word(bytes: &mut [u8], idx: usize, word: u32) {
        let byte_off = idx.saturating_mul(4);
        if let Some(slice) = bytes.get_mut(byte_off..byte_off + 4) {
            slice.copy_from_slice(&word.to_le_bytes());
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
                if base == gid_name {
                    let v = match field {
                        'x' => gid[0],
                        'y' => gid[1],
                        'z' => gid[2],
                        _ => 0,
                    };
                    Value::U32(v)
                } else if let Some(buf) = buffers.get(base) {
                    let lane = match field {
                        'x' => 0usize,
                        'y' => 1,
                        'z' => 2,
                        'w' => 3,
                        _ => 0,
                    };
                    let raw = read_word(buf.bytes, lane);
                    match buf.kind {
                        BindingKind::UniformVec4(ScalarType::F32) => {
                            Value::F32(f32::from_bits(raw))
                        }
                        _ => Value::U32(raw),
                    }
                } else {
                    return Err(format!("unknown wgsl binding '{base}'"));
                }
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
            Expr::Unary { op, expr } => {
                let v = eval_expr(expr, gid_name, gid, buffers, locals)?;
                match op {
                    UnaryOp::Neg => match v {
                        Value::F32(f) => Value::F32(-f),
                        _ => Value::U32(0u32.wrapping_sub(v.as_u32())),
                    },
                    UnaryOp::Not => Value::Bool(!v.as_bool()),
                    UnaryOp::BitNot => Value::U32(!v.as_u32()),
                }
            }
            Expr::Binary { op, lhs, rhs } => {
                let l = eval_expr(lhs, gid_name, gid, buffers, locals)?;
                let r = eval_expr(rhs, gid_name, gid, buffers, locals)?;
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
    ) -> Result<bool, String> {
        match stmt {
            Stmt::Let { name, value } | Stmt::AssignVar { name, value } => {
                let v = eval_expr(value, gid_name, gid, buffers, locals)?;
                locals.insert(name.clone(), v);
                Ok(false)
            }
            Stmt::StoreIndex {
                array,
                index,
                value,
            } => {
                let idx = eval_expr(index, gid_name, gid, buffers, locals)?.as_u32() as usize;
                let v = eval_expr(value, gid_name, gid, buffers, locals)?;
                let buf = buffers
                    .get_mut(array)
                    .ok_or_else(|| format!("unknown wgsl storage buffer '{array}'"))?;
                let raw = match buf.kind {
                    BindingKind::StorageReadWrite(ScalarType::F32) => v.as_f32().to_bits(),
                    BindingKind::StorageReadWrite(ScalarType::U32) => v.as_u32(),
                    _ => return Err(format!("wgsl buffer '{array}' is not read_write")),
                };
                write_word(buf.bytes, idx, raw);
                Ok(false)
            }
            Stmt::If {
                cond,
                then_body,
                else_body,
            } => {
                let branch = if eval_expr(cond, gid_name, gid, buffers, locals)?.as_bool() {
                    then_body
                } else {
                    else_body
                };
                for s in branch {
                    if eval_stmt(s, gid_name, gid, buffers, locals)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Stmt::Return => Ok(true),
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
        TexturedQuad,
    }

    struct SwRenderPipeline {
        kind: SwRenderKind,
        blend: GpuBlendState,
    }

    #[derive(Default)]
    pub(super) struct SoftwareBackend {
        buffers: HashMap<u64, SwBuffer>,
        textures: HashMap<u64, SwTexture>,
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
            GpuTextureFormat::R32Float => c[0].to_le_bytes(),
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
            GpuTextureFormat::R32Float => [f32::from_le_bytes(px), 0.0, 0.0, 1.0],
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
            self.textures.insert(
                id,
                SwTexture {
                    width: desc.width,
                    height: desc.height,
                    format: desc.format,
                    usage: desc.usage,
                    data: vec![0u8; len],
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
            let row_bytes = tex.width as usize * 4;
            let pitch = (bytes_per_row as usize).max(row_bytes);
            let needed = pitch.saturating_mul(tex.height as usize);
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
            if !tex.usage.contains(GpuTextureUsage::COPY_SRC) {
                return Err("gpu texture missing COPY_SRC usage for readback".to_string());
            }
            Ok(tex.data.clone())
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
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuad) => {
                    SwRenderKind::TexturedQuad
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
                        let kernel = self
                            .compute_pipelines
                            .get(&pipeline.id())
                            .ok_or_else(|| format!("unknown compute pipeline {}", pipeline.id()))?
                            .kernel
                            .clone();
                        let mut owned_slices: Vec<(
                            String,
                            u64,
                            usize,
                            usize,
                            wgsl::BindingKind,
                            Vec<u8>,
                        )> = Vec::new();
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
                                    format!(
                                        "missing binding {} in group {}",
                                        decl.binding, decl.group
                                    )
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
                            let start = (offset as usize).min(buf.data.len());
                            let len = size
                                .map(|s| s as usize)
                                .unwrap_or_else(|| buf.data.len().saturating_sub(start));
                            let end = start.saturating_add(len).min(buf.data.len());
                            owned_slices.push((
                                decl.name.clone(),
                                buffer.id(),
                                start,
                                end,
                                decl.kind,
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
                            let mut map: HashMap<String, wgsl::BoundBufferSlice<'_>> =
                                HashMap::new();
                            for (name, _, _, _, kind, slice) in &mut owned_slices {
                                map.insert(
                                    name.clone(),
                                    wgsl::BoundBufferSlice {
                                        bytes: slice.as_mut_slice(),
                                        kind: *kind,
                                    },
                                );
                            }
                            for gz in 0..total_z {
                                for gy in 0..total_y {
                                    for gx in 0..total_x {
                                        wgsl::eval_compute_invocation(
                                            &kernel,
                                            [gx, gy, gz],
                                            &mut map,
                                        )?;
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
                    }
                    GpuCommand::RenderPass { attachment, ops } => {
                        let target_id = attachment.texture.id();
                        let mut target = self
                            .textures
                            .remove(&target_id)
                            .ok_or_else(|| format!("unknown render target texture {target_id}"))?;
                        if !target.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                            self.textures.insert(target_id, target);
                            return Err(
                                "render target texture missing RENDER_ATTACHMENT usage".to_string()
                            );
                        }
                        if let GpuLoadOp::Clear(rgba) = attachment.load_op {
                            let encoded = encode_rgba_pixel(target.format, rgba);
                            for px in target.data.as_chunks_mut::<4>().0 {
                                *px = encoded;
                            }
                        }
                        let res = self.execute_render_ops(&mut target, ops, bind_groups);
                        self.textures.insert(target_id, target);
                        res?;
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
                        if !src.usage().contains(GpuTextureUsage::COPY_SRC) {
                            return Err(
                                "copy_texture_to_buffer source missing COPY_SRC".to_string()
                            );
                        }
                        if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                            return Err(
                                "copy_texture_to_buffer destination missing COPY_DST".to_string()
                            );
                        }
                        let tex = self
                            .textures
                            .get(&src.id())
                            .ok_or_else(|| format!("unknown copy source texture {}", src.id()))?;
                        let row_bytes = tex.width as usize * 4;
                        let pitch = (*bytes_per_row as usize).max(row_bytes);
                        let height = tex.height as usize;
                        let mut packed = vec![0u8; pitch * height];
                        for y in 0..height {
                            packed[y * pitch..y * pitch + row_bytes]
                                .copy_from_slice(&tex.data[y * row_bytes..(y + 1) * row_bytes]);
                        }
                        self.write_buffer(dst.id(), 0, &packed)?;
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
        fn execute_render_ops(
            &self,
            target: &mut SwTexture,
            ops: &[RenderDrawOp],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let (tw, th) = (target.width, target.height);
            for op in ops {
                let pipe = self
                    .render_pipelines
                    .get(&op.pipeline.id())
                    .ok_or_else(|| format!("unknown render pipeline {}", op.pipeline.id()))?;
                let [vx, vy, vw, vh] = op.viewport.unwrap_or([0.0, 0.0, tw as f32, th as f32]);
                let [sx, sy, sw, sh] = op.scissor.unwrap_or([0, 0, tw, th]);
                let min_x = sx.min(tw);
                let min_y = sy.min(th);
                let max_x = sx.saturating_add(sw).min(tw);
                let max_y = sy.saturating_add(sh).min(th);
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
                                write_texel(target, x, y, resolved, pipe.blend);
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
                                write_texel(target, x, y, c, pipe.blend);
                            }
                        }
                    }
                    SwRenderKind::VertexColoredTriangles => {
                        let Some((vb, vb_offset)) = op.vertex_buffer else {
                            return Err(
                                "vertex colored draw requires a bound vertex buffer".to_string()
                            );
                        };
                        let buf = self
                            .buffers
                            .get(&vb.id())
                            .ok_or_else(|| format!("unknown vertex buffer {}", vb.id()))?;
                        let stride = 24usize;
                        let base = vb_offset as usize;
                        let read_vert = |idx: u32| -> Option<([f32; 2], [f32; 4])> {
                            let at = base + idx as usize * stride;
                            let slice = buf.data.get(at..at + stride)?;
                            let f = |k: usize| {
                                f32::from_le_bytes(slice[k * 4..k * 4 + 4].try_into().unwrap())
                            };
                            let sx = vx + (f(0) * 0.5 + 0.5) * vw;
                            let sy = vy + (0.5 - f(1) * 0.5) * vh;
                            Some(([sx, sy], [f(2), f(3), f(4), f(5)]))
                        };
                        let tri_count = op.vertex_count / 3;
                        for tri in 0..tri_count {
                            let i0 = op.first_vertex + tri * 3;
                            let (Some((p0, c0)), Some((p1, c1)), Some((p2, c2))) =
                                (read_vert(i0), read_vert(i0 + 1), read_vert(i0 + 2))
                            else {
                                break;
                            };
                            let edge = |a: [f32; 2], b: [f32; 2], p: [f32; 2]| -> f32 {
                                (p[0] - a[0]) * (b[1] - a[1]) - (p[1] - a[1]) * (b[0] - a[0])
                            };
                            let area = edge(p0, p1, p2);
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
                            let x1 =
                                (p0[0].max(p1[0]).max(p2[0]).ceil().max(0.0) as u32).min(max_x);
                            let y1 =
                                (p0[1].max(p1[1]).max(p2[1]).ceil().max(0.0) as u32).min(max_y);
                            for y in y0..y1 {
                                for x in x0..x1 {
                                    let p = [x as f32 + 0.5, y as f32 + 0.5];
                                    let w0 = edge(p1, p2, p) * inv;
                                    let w1 = edge(p2, p0, p) * inv;
                                    let w2 = edge(p0, p1, p) * inv;
                                    if w0 >= 0.0 && w1 >= 0.0 && w2 >= 0.0 {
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
                    }
                    SwRenderKind::TexturedQuad => {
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
                            .ok_or_else(|| {
                                "textured quad missing texture at binding 0".to_string()
                            })?;
                        let src_tex = self
                            .textures
                            .get(&src_tex_handle.id())
                            .ok_or_else(|| "unknown sampled source texture".to_string())?;
                        let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
                        let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
                        let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
                        let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
                        for y in y0..y1 {
                            let v = if vh > 0.0 {
                                ((y as f32 + 0.5 - vy) / vh).clamp(0.0, 0.999_999)
                            } else {
                                0.0
                            };
                            let sy_px = ((v * src_tex.height as f32) as u32)
                                .min(src_tex.height.saturating_sub(1));
                            for x in x0..x1 {
                                let u = if vw > 0.0 {
                                    ((x as f32 + 0.5 - vx) / vw).clamp(0.0, 0.999_999)
                                } else {
                                    0.0
                                };
                                let sx_px = ((u * src_tex.width as f32) as u32)
                                    .min(src_tex.width.saturating_sub(1));
                                let at = ((sy_px * src_tex.width + sx_px) * 4) as usize;
                                let px: [u8; 4] = src_tex.data[at..at + 4].try_into().unwrap();
                                let c = decode_rgba_pixel(src_tex.format, px);
                                write_texel(target, x, y, c, pipe.blend);
                            }
                        }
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
            let at = *offset as usize;
            if at + 16 > buf.data.len() {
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
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_INDEX_BUFFER, D3D11_BIND_RENDER_TARGET,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS, D3D11_BIND_VERTEX_BUFFER,
        D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
        D3D11_BLEND_SRC_ALPHA, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_BUFFER_UAV,
        D3D11_BUFFER_UAV_FLAG_RAW, D3D11_BUFFEREX_SRV, D3D11_BUFFEREX_SRV_FLAG_RAW,
        D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CULL_NONE,
        D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
        D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
        D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_UAV_DIMENSION_BUFFER,
        D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11ComputeShader,
        ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader,
        ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState,
        ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11VertexShader,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::core::{HRESULT, Interface, PCSTR, s, w};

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
        // shadow constant/vertex buffer used when a storage buffer is also bound as uniform/vertex
        shadow_cb: Option<ID3D11Buffer>,
        shadow_vb: Option<ID3D11Buffer>,
    }

    struct D3dTexture {
        resource: ID3D11Texture2D,
        width: u32,
        height: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
        rtv: Option<ID3D11RenderTargetView>,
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
        blend: ID3D11BlendState,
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

        fn unbind_compute(&self) {
            let null_uavs: [Option<ID3D11UnorderedAccessView>; 8] = Default::default();
            let null_srvs: [Option<ID3D11ShaderResourceView>; 8] = Default::default();
            let null_cbs: [Option<ID3D11Buffer>; 8] = Default::default();
            // safety: clears compute bindings to avoid d3d11 read/write hazards on subsequent passes
            unsafe {
                self.context
                    .CSSetUnorderedAccessViews(0, 8, Some(null_uavs.as_ptr()), None);
                self.context.CSSetShaderResources(0, Some(&null_srvs));
                self.context.CSSetConstantBuffers(0, Some(&null_cbs));
                self.context.CSSetShader(None, None);
            }
        }

        fn unbind_render(&self) {
            let null_srvs: [Option<ID3D11ShaderResourceView>; 8] = Default::default();
            let null_cbs: [Option<ID3D11Buffer>; 4] = Default::default();
            // safety: detaches render targets and srvs after each render pass
            unsafe {
                self.context.OMSetRenderTargets(None, None);
                self.context.PSSetShaderResources(0, Some(&null_srvs));
                self.context.PSSetConstantBuffers(0, Some(&null_cbs));
                self.context.VSSetShader(None, None);
                self.context.PSSetShader(None, None);
            }
        }

        fn sync_shadow_cb(&self, buf: &mut D3dBuffer) -> Result<ID3D11Buffer, String> {
            let cb_width = buf.byte_width.div_ceil(16) * 16;
            let cb = match &buf.shadow_cb {
                Some(cb) => cb.clone(),
                None => {
                    let desc = D3D11_BUFFER_DESC {
                        ByteWidth: cb_width,
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                        ..Default::default()
                    };
                    let mut created = None;
                    // safety: allocates shadow constant buffer aligned to 16 bytes
                    unsafe { self.device.CreateBuffer(&desc, None, Some(&mut created)) }
                        .map_err(|e| format!("CreateBuffer shadow cb failed: {e}"))?;
                    let cb = created.ok_or("shadow cb returned none")?;
                    buf.shadow_cb = Some(cb.clone());
                    cb
                }
            };
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: buf.byte_width,
                bottom: 1,
                back: 1,
            };
            // safety: copies source buffer bytes into 16-byte-aligned shadow constant buffer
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
            Ok(cb)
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

            let byte_width = if is_uniform && !is_storage {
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
            } else if is_uniform {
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
                .get(&id)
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
            let is_pure_cb = buf.usage.contains(GpuBufferUsage::UNIFORM)
                && !buf.usage.contains(GpuBufferUsage::STORAGE);
            if is_pure_cb {
                // d3d11 forbids partial subresource updates on constant buffers without d3d11.1 flag
                let mut padded = vec![0u8; buf.byte_width as usize];
                let start = offset as usize;
                padded[start..start + data.len()].copy_from_slice(data);
                // safety: padded covers the entire constant buffer byte width
                unsafe {
                    self.context.UpdateSubresource(
                        &buf.resource,
                        0,
                        None,
                        padded.as_ptr().cast(),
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
                    left: offset as u32,
                    top: 0,
                    front: 0,
                    right: (offset as u32) + (data.len() as u32),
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
                        offset as u32,
                        0,
                        0,
                        &tmp,
                        0,
                        Some(&dst_box),
                    );
                }
            } else {
                let dst_box = D3D11_BOX {
                    left: offset as u32,
                    top: 0,
                    front: 0,
                    right: (offset as u32) + (data.len() as u32),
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
            let read_len = size as usize;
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
                let bytes = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>().add(offset as usize),
                    read_len,
                )
                .to_vec();
                self.context.Unmap(&staging, 0);
                Ok(bytes)
            }
        }

        fn create_texture(&mut self, id: u64, desc: &GpuTextureDescriptor) -> Result<(), String> {
            let mut bind_flags = 0u32;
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
            let fmt = dxgi_format(desc.format);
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

            let rtv = if desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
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
            let srv = if desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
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
            let row_bytes = tex.width * 4;
            let pitch = bytes_per_row.max(row_bytes);
            let needed = (pitch as usize).saturating_mul(tex.height as usize);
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
            const TEXTURED_PS: &str = r#"
Texture2D src_tex : register(t0);
SamplerState src_samp : register(s0);
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
float4 ps_main(VSOut i) : SV_Target0 { return src_tex.Sample(src_samp, i.uv); }
"#;

            let (vs_bc, ps_bc, need_vertex_layout, uniform_binding, uses_texture) = match artifact {
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenSolid(c)) => {
                    let ps_src = format!(
                        "struct VSOut {{ float4 pos : SV_Position; float2 uv : TEXCOORD0; }};\n\
                         float4 ps_main(VSOut i) : SV_Target0 {{ return float4({:.7}f, {:.7}f, {:.7}f, {:.7}f); }}",
                        c[0], c[1], c[2], c[3]
                    );
                    (
                        compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        false,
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
                        false,
                        None,
                        false,
                    )
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles) => (
                    compile_hlsl(VERTEX_COLOR_HLSL, "vs_main", "vs_5_0")?,
                    compile_hlsl(VERTEX_COLOR_HLSL, "ps_main", "ps_5_0")?,
                    true,
                    None,
                    false,
                ),
                ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuad) => (
                    compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                    compile_hlsl(TEXTURED_PS, "ps_main", "ps_5_0")?,
                    false,
                    None,
                    true,
                ),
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
                        false,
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

            let layout = if need_vertex_layout {
                let elems = [
                    D3D11_INPUT_ELEMENT_DESC {
                        SemanticName: s!("POSITION"),
                        SemanticIndex: 0,
                        Format: DXGI_FORMAT_R32G32_FLOAT,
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
                        AlignedByteOffset: 8,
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
            self.render_pipelines.insert(
                id,
                D3dRenderPipeline {
                    vs,
                    ps,
                    layout,
                    blend,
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
                        let (shader, decls) = {
                            let p =
                                self.compute_pipelines.get(&pipeline.id()).ok_or_else(|| {
                                    format!("unknown compute pipeline {}", pipeline.id())
                                })?;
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
                                    if let GpuBindingResource::Buffer { buffer, .. } =
                                        entry.resource
                                        && let Some(buf) = self.buffers.get(&buffer.id())
                                    {
                                        if let Some(uav) = &buf.uav {
                                            uavs.push((entry.binding, Some(uav.clone())));
                                        } else if buf.usage.contains(GpuBufferUsage::UNIFORM) {
                                            cbs.push((entry.binding, Some(buf.resource.clone())));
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
                                        format!(
                                            "missing binding {} in group {}",
                                            decl.binding, decl.group
                                        )
                                    })?;
                                let GpuBindingResource::Buffer { buffer, .. } = entry.resource
                                else {
                                    return Err(
                                        "compute binding requires buffer resource".to_string()
                                    );
                                };
                                match decl.kind {
                                    wgsl::BindingKind::StorageRead(_) => {
                                        let srv = self
                                            .buffers
                                            .get(&buffer.id())
                                            .and_then(|b| b.srv.clone())
                                            .ok_or_else(|| {
                                                "storage buffer missing srv".to_string()
                                            })?;
                                        srvs.push((decl.binding, Some(srv)));
                                    }
                                    wgsl::BindingKind::StorageReadWrite(_) => {
                                        let uav = self
                                            .buffers
                                            .get(&buffer.id())
                                            .and_then(|b| b.uav.clone())
                                            .ok_or_else(|| {
                                                "storage buffer missing uav".to_string()
                                            })?;
                                        uavs.push((decl.binding, Some(uav)));
                                    }
                                    wgsl::BindingKind::UniformVec4(_) => {
                                        let mut buf = self
                                            .buffers
                                            .remove(&buffer.id())
                                            .ok_or_else(|| "unknown uniform buffer".to_string())?;
                                        let cb = if buf.usage.contains(GpuBufferUsage::STORAGE) {
                                            let res = self.sync_shadow_cb(&mut buf);
                                            self.buffers.insert(buffer.id(), buf);
                                            res?
                                        } else {
                                            let res = buf.resource.clone();
                                            self.buffers.insert(buffer.id(), buf);
                                            res
                                        };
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
                    }
                    GpuCommand::RenderPass { attachment, ops } => {
                        let (rtv, tw, th) = {
                            let tex = self
                                .textures
                                .get(&attachment.texture.id())
                                .ok_or_else(|| "unknown render target texture".to_string())?;
                            let rtv = tex.rtv.clone().ok_or_else(|| {
                                "texture missing RENDER_ATTACHMENT usage".to_string()
                            })?;
                            (rtv, tex.width, tex.height)
                        };
                        // safety: binds render target and rasterizer for this pass
                        unsafe {
                            self.context
                                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
                            self.context.RSSetState(&self.rasterizer);
                            if let GpuLoadOp::Clear(rgba) = attachment.load_op {
                                self.context.ClearRenderTargetView(&rtv, &rgba);
                            }
                        }
                        for op in ops {
                            let (vs, ps, layout, blend, uniform_binding, uses_texture) = {
                                let p = self
                                    .render_pipelines
                                    .get(&op.pipeline.id())
                                    .ok_or_else(|| "unknown render pipeline".to_string())?;
                                (
                                    p.vs.clone(),
                                    p.ps.clone(),
                                    p.layout.clone(),
                                    p.blend.clone(),
                                    p.uniform_binding,
                                    p.uses_texture,
                                )
                            };
                            let [vx, vy, vw, vh] =
                                op.viewport.unwrap_or([0.0, 0.0, tw as f32, th as f32]);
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
                            let vb_binding = if let Some((vb_handle, vb_offset)) = op.vertex_buffer
                            {
                                let mut buf = self
                                    .buffers
                                    .remove(&vb_handle.id())
                                    .ok_or_else(|| "unknown vertex buffer".to_string())?;
                                let vb = if buf.usage.contains(GpuBufferUsage::STORAGE) {
                                    let res = self.sync_shadow_vb(&mut buf);
                                    self.buffers.insert(vb_handle.id(), buf);
                                    res?
                                } else {
                                    let res = buf.resource.clone();
                                    self.buffers.insert(vb_handle.id(), buf);
                                    res
                                };
                                Some((vb, vb_offset as u32))
                            } else {
                                None
                            };
                            let ps_cb = if let Some((grp, bind)) = uniform_binding {
                                let gid = op
                                    .bind_groups
                                    .iter()
                                    .find(|(g, _)| *g == grp)
                                    .map(|(_, id)| id.id())
                                    .ok_or_else(|| format!("missing uniform bind group {grp}"))?;
                                let entries = bind_groups
                                    .get(&gid)
                                    .ok_or_else(|| format!("unknown bind group {gid}"))?;
                                let GpuBindingResource::Buffer { buffer, .. } = entries
                                    .iter()
                                    .find(|e| e.binding == bind)
                                    .map(|e| &e.resource)
                                    .ok_or_else(|| format!("missing uniform binding {bind}"))?
                                else {
                                    return Err("uniform binding requires buffer".to_string());
                                };
                                let mut buf = self
                                    .buffers
                                    .remove(&buffer.id())
                                    .ok_or_else(|| "unknown uniform buffer".to_string())?;
                                let cb = if buf.usage.contains(GpuBufferUsage::STORAGE) {
                                    let res = self.sync_shadow_cb(&mut buf);
                                    self.buffers.insert(buffer.id(), buf);
                                    res?
                                } else {
                                    let res = buf.resource.clone();
                                    self.buffers.insert(buffer.id(), buf);
                                    res
                                };
                                Some((bind, cb))
                            } else {
                                None
                            };
                            let ps_srv = if uses_texture {
                                let gid = op
                                    .bind_groups
                                    .iter()
                                    .find(|(g, _)| *g == 0)
                                    .map(|(_, id)| id.id())
                                    .ok_or_else(|| {
                                        "textured quad requires bind group 0".to_string()
                                    })?;
                                let entries = bind_groups
                                    .get(&gid)
                                    .ok_or_else(|| format!("unknown bind group {gid}"))?;
                                let tex_handle = entries
                                    .iter()
                                    .find_map(|e| match e.resource {
                                        GpuBindingResource::Texture(tex) if e.binding == 0 => {
                                            Some(tex)
                                        }
                                        _ => None,
                                    })
                                    .ok_or_else(|| {
                                        "textured quad missing texture binding 0".to_string()
                                    })?;
                                let srv = self
                                    .textures
                                    .get(&tex_handle.id())
                                    .and_then(|t| t.srv.clone())
                                    .ok_or_else(|| {
                                        "source texture missing TEXTURE_BINDING usage".to_string()
                                    })?;
                                Some(srv)
                            } else {
                                None
                            };

                            // safety: binds validated render pipeline state and issues draw
                            unsafe {
                                self.context.RSSetViewports(Some(&[vp]));
                                self.context.RSSetScissorRects(Some(&[scissor]));
                                self.context.OMSetBlendState(&blend, None, u32::MAX);
                                self.context
                                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                                self.context.IASetInputLayout(layout.as_ref());
                                if let Some((vb, offset)) = &vb_binding {
                                    let stride = 24u32;
                                    self.context.IASetVertexBuffers(
                                        0,
                                        1,
                                        Some(&Some(vb.clone())),
                                        Some(&stride),
                                        Some(offset),
                                    );
                                }
                                self.context.VSSetShader(&vs, None);
                                self.context.PSSetShader(&ps, None);
                                if let Some((slot, cb)) = &ps_cb {
                                    self.context
                                        .PSSetConstantBuffers(*slot, Some(&[Some(cb.clone())]));
                                }
                                if let Some(srv) = &ps_srv {
                                    self.context
                                        .PSSetShaderResources(0, Some(&[Some(srv.clone())]));
                                    self.context
                                        .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                                }
                                let draw_verts = if layout.is_some() {
                                    op.vertex_count
                                } else {
                                    op.vertex_count.max(3)
                                };
                                self.context.Draw(draw_verts, op.first_vertex);
                            }
                        }
                        self.unbind_render();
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
                        let _ = dst_end;
                        let s_res = s_buf.resource.clone();
                        let d_res = d_buf.resource.clone();
                        let src_box = D3D11_BOX {
                            left: *src_offset as u32,
                            top: 0,
                            front: 0,
                            right: src_end as u32,
                            bottom: 1,
                            back: 1,
                        };
                        // safety: src_box and dst_offset are bounds-checked against logical_size <= byte_width
                        unsafe {
                            self.context.CopySubresourceRegion(
                                &d_res,
                                0,
                                *dst_offset as u32,
                                0,
                                0,
                                &s_res,
                                0,
                                Some(&src_box),
                            );
                        }
                    }
                    GpuCommand::CopyTextureToBuffer {
                        src,
                        dst,
                        bytes_per_row,
                    } => {
                        if !src.usage().contains(GpuTextureUsage::COPY_SRC) {
                            return Err(
                                "copy_texture_to_buffer source missing COPY_SRC".to_string()
                            );
                        }
                        if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                            return Err(
                                "copy_texture_to_buffer destination missing COPY_DST".to_string()
                            );
                        }
                        let (tw, th) = {
                            let t = self
                                .textures
                                .get(&src.id())
                                .ok_or_else(|| "unknown source texture".to_string())?;
                            (t.width, t.height)
                        };
                        let tight = self.read_texture(src.id())?;
                        let row_bytes = tw as usize * 4;
                        let pitch = (*bytes_per_row as usize).max(row_bytes);
                        if pitch == row_bytes {
                            self.write_buffer(dst.id(), 0, &tight)?;
                        } else {
                            let mut padded = vec![0u8; pitch * th as usize];
                            for y in 0..th as usize {
                                padded[y * pitch..y * pitch + row_bytes]
                                    .copy_from_slice(&tight[y * row_bytes..(y + 1) * row_bytes]);
                            }
                            self.write_buffer(dst.id(), 0, &padded)?;
                        }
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
        if desc.entries.len() > state.limits.max_bindings_per_bind_group as usize {
            return Err(format!(
                "bind group entry count {} exceeds limit {}",
                desc.entries.len(),
                state.limits.max_bindings_per_bind_group
            ));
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
}
