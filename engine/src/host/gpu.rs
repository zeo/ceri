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

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GpuLinuxSurfaceCaps {
    pub egl: bool,
    pub opengl: bool,
    pub vulkan: bool,
    pub wayland_egl: bool,
    pub gbm_dmabuf: bool,
    pub dmabuf_import: bool,
    pub dmabuf_export: bool,
    pub egl_platform_wayland: bool,
    pub egl_platform_x11: bool,
    pub egl_platform_gbm: bool,
    pub vaapi: bool,
    pub render_nodes: Vec<String>,
}

impl GpuLinuxSurfaceCaps {
    pub fn supports_wayland_dmabuf_zero_copy(&self) -> bool {
        self.gbm_dmabuf
            && self.egl
            && self.dmabuf_import
            && self.dmabuf_export
            && self.egl_platform_gbm
    }

    pub fn supports_wayland_egl(&self) -> bool {
        self.egl && (self.wayland_egl || self.egl_platform_wayland)
    }

    pub fn supports_x11_egl(&self) -> bool {
        self.egl && (self.opengl || self.egl_platform_x11)
    }

    pub fn supports_vulkan_present(&self) -> bool {
        self.vulkan && !self.render_nodes.is_empty()
    }
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct LinuxEglExtensions {
    dmabuf_import: bool,
    dmabuf_export: bool,
    platform_wayland: bool,
    platform_x11: bool,
    platform_gbm: bool,
}

#[cfg(any(target_os = "linux", test))]
fn parse_egl_extensions(extensions: &str) -> LinuxEglExtensions {
    let mut parsed = LinuxEglExtensions::default();
    for token in extensions.split_ascii_whitespace() {
        match token {
            "EGL_EXT_image_dma_buf_import" => parsed.dmabuf_import = true,
            "EGL_MESA_image_dma_buf_export" => parsed.dmabuf_export = true,
            "EGL_KHR_platform_wayland" | "EGL_EXT_platform_wayland" => {
                parsed.platform_wayland = true
            }
            "EGL_KHR_platform_x11" | "EGL_EXT_platform_x11" => parsed.platform_x11 = true,
            "EGL_MESA_platform_gbm" | "EGL_KHR_platform_gbm" => parsed.platform_gbm = true,
            _ => {}
        }
    }
    parsed
}

#[cfg(all(target_os = "windows", feature = "windowed"))]
pub(crate) struct SharedD3d11TextureHandle {
    handle: usize,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[cfg(all(target_os = "windows", feature = "windowed"))]
impl SharedD3d11TextureHandle {
    pub(crate) fn raw_handle(&self) -> usize {
        self.handle
    }
}

#[cfg(all(target_os = "windows", feature = "windowed"))]
impl Drop for SharedD3d11TextureHandle {
    fn drop(&mut self) {
        if self.handle != 0 {
            // safety: handle was created by CreateSharedHandle and is owned exclusively here
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(
                    windows::Win32::Foundation::HANDLE(self.handle as *mut _),
                );
            }
            self.handle = 0;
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
    pub const INDIRECT: Self = Self(1 << 8);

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GpuMapMode(u32);

impl GpuMapMode {
    pub const READ: Self = Self(1 << 0);
    pub const WRITE: Self = Self(1 << 1);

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

impl BitOr for GpuMapMode {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuBufferMapState {
    #[default]
    Unmapped,
    Pending,
    Mapped,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuMapTicket {
    buffer_id: u64,
    generation: u64,
}

impl GpuMapTicket {
    pub const fn buffer_id(self) -> u64 {
        self.buffer_id
    }

    pub const fn generation(self) -> u64 {
        self.generation
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDrawIndirectArgs {
    pub vertex_count: u32,
    pub instance_count: u32,
    pub first_vertex: u32,
    pub first_instance: u32,
}

impl GpuDrawIndirectArgs {
    pub const BYTE_SIZE: u64 = 16;

    pub const fn to_bytes(self) -> [u8; 16] {
        let a = self.vertex_count.to_le_bytes();
        let b = self.instance_count.to_le_bytes();
        let c = self.first_vertex.to_le_bytes();
        let d = self.first_instance.to_le_bytes();
        [
            a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3], c[0], c[1], c[2], c[3], d[0], d[1],
            d[2], d[3],
        ]
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::BYTE_SIZE as usize {
            return None;
        }
        Some(Self {
            vertex_count: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            instance_count: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            first_vertex: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            first_instance: u32::from_le_bytes(bytes[12..16].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDrawIndexedIndirectArgs {
    pub index_count: u32,
    pub instance_count: u32,
    pub first_index: u32,
    pub base_vertex: i32,
    pub first_instance: u32,
}

impl GpuDrawIndexedIndirectArgs {
    pub const BYTE_SIZE: u64 = 20;

    pub const fn to_bytes(self) -> [u8; 20] {
        let a = self.index_count.to_le_bytes();
        let b = self.instance_count.to_le_bytes();
        let c = self.first_index.to_le_bytes();
        let d = self.base_vertex.to_le_bytes();
        let e = self.first_instance.to_le_bytes();
        [
            a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3], c[0], c[1], c[2], c[3], d[0], d[1],
            d[2], d[3], e[0], e[1], e[2], e[3],
        ]
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::BYTE_SIZE as usize {
            return None;
        }
        Some(Self {
            index_count: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            instance_count: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            first_index: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
            base_vertex: i32::from_le_bytes(bytes[12..16].try_into().ok()?),
            first_instance: u32::from_le_bytes(bytes[16..20].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuDispatchIndirectArgs {
    pub workgroup_count_x: u32,
    pub workgroup_count_y: u32,
    pub workgroup_count_z: u32,
}

impl GpuDispatchIndirectArgs {
    pub const BYTE_SIZE: u64 = 12;

    pub const fn to_bytes(self) -> [u8; 12] {
        let a = self.workgroup_count_x.to_le_bytes();
        let b = self.workgroup_count_y.to_le_bytes();
        let c = self.workgroup_count_z.to_le_bytes();
        [
            a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3], c[0], c[1], c[2], c[3],
        ]
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::BYTE_SIZE as usize {
            return None;
        }
        Some(Self {
            workgroup_count_x: u32::from_le_bytes(bytes[0..4].try_into().ok()?),
            workgroup_count_y: u32::from_le_bytes(bytes[4..8].try_into().ok()?),
            workgroup_count_z: u32::from_le_bytes(bytes[8..12].try_into().ok()?),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuTextureFormat {
    Rgba8Unorm,
    Bgra8Unorm,
    Rgba16Float,
    Rgb10a2Unorm,
    R32Uint,
    R32Float,
    Depth24Plus,
    Depth24PlusStencil8,
    Depth32Float,
}

impl GpuTextureFormat {
    pub const fn bytes_per_pixel(self) -> u32 {
        match self {
            Self::Rgba16Float => 8,
            _ => 4,
        }
    }

    pub const fn is_hdr(self) -> bool {
        matches!(self, Self::Rgba16Float | Self::Rgb10a2Unorm)
    }

    pub const fn is_presentable(self) -> bool {
        matches!(
            self,
            Self::Rgba8Unorm | Self::Bgra8Unorm | Self::Rgba16Float | Self::Rgb10a2Unorm
        )
    }

    pub const fn is_depth(self) -> bool {
        matches!(
            self,
            Self::Depth24Plus | Self::Depth24PlusStencil8 | Self::Depth32Float
        )
    }

    pub const fn has_stencil(self) -> bool {
        matches!(self, Self::Depth24PlusStencil8)
    }
}

// ieee 754 binary16 round-to-nearest-even encoding for scrgb hdr surfaces
pub fn f32_to_f16(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32;
    let mant = bits & 0x007f_ffff;
    if exp == 0xff {
        if mant == 0 {
            return sign | 0x7c00;
        }
        let nan_payload = ((mant >> 13) as u16).max(1);
        return sign | 0x7c00 | nan_payload;
    }
    let half_exp = exp - 127 + 15;
    if half_exp >= 0x1f {
        return sign | 0x7c00;
    }
    if half_exp <= 0 {
        if half_exp < -10 {
            return sign;
        }
        let full_mant = mant | 0x0080_0000;
        let shift = (14 - half_exp) as u32;
        let truncated = full_mant >> shift;
        let remainder = full_mant & ((1u32 << shift) - 1);
        let half_lsb = 1u32 << (shift - 1);
        let rounded = if remainder > half_lsb || (remainder == half_lsb && (truncated & 1) != 0) {
            truncated + 1
        } else {
            truncated
        };
        return sign | (rounded as u16);
    }
    let truncated = mant >> 13;
    let remainder = mant & 0x1fff;
    let rounded = if remainder > 0x1000 || (remainder == 0x1000 && (truncated & 1) != 0) {
        truncated + 1
    } else {
        truncated
    };
    if rounded == 0x0400 {
        let next_exp = (half_exp + 1) as u16;
        if next_exp >= 0x1f {
            sign | 0x7c00
        } else {
            sign | (next_exp << 10)
        }
    } else {
        sign | ((half_exp as u16) << 10) | (rounded as u16)
    }
}

pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x03ff);
    let out = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e: i32 = -14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            let f_exp = ((e + 127) as u32) << 23;
            sign | f_exp | (m << 13)
        }
    } else if exp == 0x1f {
        if mant == 0 {
            sign | 0x7f80_0000
        } else {
            sign | 0x7fc0_0000 | (mant << 13)
        }
    } else {
        let f_exp = (exp + (127 - 15)) << 23;
        sign | f_exp | (mant << 13)
    };
    f32::from_bits(out)
}

pub fn pack_rgb10a2_unorm(c: [f32; 4]) -> u32 {
    let to_u10 = |v: f32| (v.clamp(0.0, 1.0) * 1023.0 + 0.5).floor() as u32;
    let to_u2 = |v: f32| (v.clamp(0.0, 1.0) * 3.0 + 0.5).floor() as u32;
    to_u10(c[0]) | (to_u10(c[1]) << 10) | (to_u10(c[2]) << 20) | (to_u2(c[3]) << 30)
}

pub fn unpack_rgb10a2_unorm(word: u32) -> [f32; 4] {
    [
        (word & 0x3ff) as f32 / 1023.0,
        ((word >> 10) & 0x3ff) as f32 / 1023.0,
        ((word >> 20) & 0x3ff) as f32 / 1023.0,
        ((word >> 30) & 0x3) as f32 / 3.0,
    ]
}

pub fn srgb_to_linear(v: f32) -> f32 {
    let c = v.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

pub fn linear_to_srgb(v: f32) -> f32 {
    let c = v.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

// smpte st 2084 pq oetf mapping linear luminance normalized to 10000 nits into 0..=1
pub fn pq_oetf_st2084(linear_norm: f32) -> f32 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let y = f64::from(linear_norm.clamp(0.0, 1.0));
    let ym1 = y.powf(M1);
    let num = C1 + C2 * ym1;
    let den = 1.0 + C3 * ym1;
    (num / den).powf(M2) as f32
}

// smpte st 2084 pq eotf mapping pq signal 0..=1 back to linear luminance normalized to 10000 nits
pub fn pq_eotf_st2084(pq: f32) -> f32 {
    const M1: f64 = 2610.0 / 16384.0;
    const M2: f64 = 2523.0 / 4096.0 * 128.0;
    const C1: f64 = 3424.0 / 4096.0;
    const C2: f64 = 2413.0 / 4096.0 * 32.0;
    const C3: f64 = 2392.0 / 4096.0 * 32.0;
    let n = f64::from(pq.clamp(0.0, 1.0)).powf(1.0 / M2);
    let num = (n - C1).max(0.0);
    let den = (C2 - C3 * n).max(1e-12);
    (num / den).powf(1.0 / M1).clamp(0.0, 1.0) as f32
}

// itu-r bt.2087 linear bt.709/srgb primaries to bt.2020 primaries
pub fn bt709_to_bt2020(rgb: [f32; 3]) -> [f32; 3] {
    [
        0.627_404 * rgb[0] + 0.329_283 * rgb[1] + 0.043_313 * rgb[2],
        0.069_097 * rgb[0] + 0.919_540 * rgb[1] + 0.011_362 * rgb[2],
        0.016_391 * rgb[0] + 0.088_013 * rgb[1] + 0.895_595 * rgb[2],
    ]
}

// itu-r bt.2087 linear bt.2020 primaries back to bt.709/srgb primaries
pub fn bt2020_to_bt709(rgb: [f32; 3]) -> [f32; 3] {
    [
        1.660_491 * rgb[0] - 0.587_641 * rgb[1] - 0.072_850 * rgb[2],
        -0.124_550 * rgb[0] + 1.132_9 * rgb[1] - 0.008_349 * rgb[2],
        -0.018_151 * rgb[0] - 0.100_579 * rgb[1] + 1.118_73 * rgb[2],
    ]
}

pub fn decode_pixel_slice(format: GpuTextureFormat, px: &[u8]) -> [f32; 4] {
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
        GpuTextureFormat::Rgba16Float => [
            f16_to_f32(u16::from_le_bytes([px[0], px[1]])),
            f16_to_f32(u16::from_le_bytes([px[2], px[3]])),
            f16_to_f32(u16::from_le_bytes([px[4], px[5]])),
            f16_to_f32(u16::from_le_bytes([px[6], px[7]])),
        ],
        GpuTextureFormat::Rgb10a2Unorm => {
            unpack_rgb10a2_unorm(u32::from_le_bytes([px[0], px[1], px[2], px[3]]))
        }
        GpuTextureFormat::R32Uint => [
            u32::from_le_bytes([px[0], px[1], px[2], px[3]]) as f32,
            0.0,
            0.0,
            1.0,
        ],
        GpuTextureFormat::R32Float
        | GpuTextureFormat::Depth24Plus
        | GpuTextureFormat::Depth24PlusStencil8
        | GpuTextureFormat::Depth32Float => [
            f32::from_le_bytes([px[0], px[1], px[2], px[3]]),
            0.0,
            0.0,
            1.0,
        ],
    }
}

pub fn encode_pixel_slice(format: GpuTextureFormat, c: [f32; 4], dst: &mut [u8]) {
    let to_u8 = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5).floor() as u8;
    match format {
        GpuTextureFormat::Rgba8Unorm => {
            dst[..4].copy_from_slice(&[to_u8(c[0]), to_u8(c[1]), to_u8(c[2]), to_u8(c[3])]);
        }
        GpuTextureFormat::Bgra8Unorm => {
            dst[..4].copy_from_slice(&[to_u8(c[2]), to_u8(c[1]), to_u8(c[0]), to_u8(c[3])]);
        }
        GpuTextureFormat::Rgba16Float => {
            dst[0..2].copy_from_slice(&f32_to_f16(c[0]).to_le_bytes());
            dst[2..4].copy_from_slice(&f32_to_f16(c[1]).to_le_bytes());
            dst[4..6].copy_from_slice(&f32_to_f16(c[2]).to_le_bytes());
            dst[6..8].copy_from_slice(&f32_to_f16(c[3]).to_le_bytes());
        }
        GpuTextureFormat::Rgb10a2Unorm => {
            dst[..4].copy_from_slice(&pack_rgb10a2_unorm(c).to_le_bytes());
        }
        GpuTextureFormat::R32Uint => {
            dst[..4].copy_from_slice(&(to_u8(c[0]) as u32).to_le_bytes());
        }
        GpuTextureFormat::R32Float
        | GpuTextureFormat::Depth24Plus
        | GpuTextureFormat::Depth24PlusStencil8
        | GpuTextureFormat::Depth32Float => {
            dst[..4].copy_from_slice(&c[0].to_le_bytes());
        }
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuStencilOperation {
    #[default]
    Keep,
    Zero,
    Replace,
    Invert,
    IncrementClamp,
    DecrementClamp,
    IncrementWrap,
    DecrementWrap,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuStencilFaceState {
    pub compare: GpuCompareFunction,
    pub fail_op: GpuStencilOperation,
    pub depth_fail_op: GpuStencilOperation,
    pub pass_op: GpuStencilOperation,
}

impl Default for GpuStencilFaceState {
    fn default() -> Self {
        Self {
            compare: GpuCompareFunction::Always,
            fail_op: GpuStencilOperation::Keep,
            depth_fail_op: GpuStencilOperation::Keep,
            pass_op: GpuStencilOperation::Keep,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuDepthStencilState {
    pub format: GpuTextureFormat,
    pub depth_write_enabled: bool,
    pub depth_compare: GpuCompareFunction,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuDepthStencilExState {
    pub format: GpuTextureFormat,
    pub depth_write_enabled: bool,
    pub depth_compare: GpuCompareFunction,
    pub stencil_front: GpuStencilFaceState,
    pub stencil_back: GpuStencilFaceState,
    pub stencil_read_mask: u32,
    pub stencil_write_mask: u32,
    pub depth_bias: i32,
    pub depth_bias_slope_scale: f32,
    pub depth_bias_clamp: f32,
}

impl GpuDepthStencilExState {
    pub const fn from_depth(state: GpuDepthStencilState) -> Self {
        let face = GpuStencilFaceState {
            compare: GpuCompareFunction::Always,
            fail_op: GpuStencilOperation::Keep,
            depth_fail_op: GpuStencilOperation::Keep,
            pass_op: GpuStencilOperation::Keep,
        };
        Self {
            format: state.format,
            depth_write_enabled: state.depth_write_enabled,
            depth_compare: state.depth_compare,
            stencil_front: face,
            stencil_back: face,
            stencil_read_mask: 0xff,
            stencil_write_mask: 0xff,
            depth_bias: 0,
            depth_bias_slope_scale: 0.0,
            depth_bias_clamp: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GpuDepthLoadOp {
    Clear(f32),
    Load,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuStencilLoadOp {
    Clear(u32),
    Load,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuRenderPassDepthStencilAttachment {
    pub texture: GpuTexture,
    pub depth_load_op: GpuDepthLoadOp,
    pub depth_store_op: GpuStoreOp,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuRenderPassDepthStencilExAttachment {
    pub texture: GpuTexture,
    pub depth_load_op: GpuDepthLoadOp,
    pub depth_store_op: GpuStoreOp,
    pub stencil_load_op: Option<GpuStencilLoadOp>,
    pub stencil_store_op: Option<GpuStoreOp>,
}

impl GpuRenderPassDepthStencilExAttachment {
    pub const fn from_depth(att: GpuRenderPassDepthStencilAttachment) -> Self {
        Self {
            texture: att.texture,
            depth_load_op: att.depth_load_op,
            depth_store_op: att.depth_store_op,
            stencil_load_op: None,
            stencil_store_op: None,
        }
    }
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
    pub address_mode_w: GpuAddressMode,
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
    D3,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuTextureViewDimension {
    #[default]
    D2,
    D2Array,
    Cube,
    D3,
}

pub const fn max_mip_levels(width: u32, height: u32) -> u32 {
    let max_dim = if width > height { width } else { height };
    if max_dim == 0 {
        0
    } else {
        32 - max_dim.leading_zeros()
    }
}

pub const fn max_mip_levels_3d(width: u32, height: u32, depth: u32) -> u32 {
    let max_xy = if width > height { width } else { height };
    let max_dim = if max_xy > depth { max_xy } else { depth };
    if max_dim == 0 {
        0
    } else {
        32 - max_dim.leading_zeros()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTextureDescriptor {
    pub label: Option<String>,
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub dimension: GpuTextureDimension,
    pub sample_count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuTextureExDescriptor {
    pub label: Option<String>,
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
    pub mip_level_count: u32,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub view_dimension: GpuTextureViewDimension,
    pub sample_count: u32,
}

impl GpuTextureExDescriptor {
    pub fn from_2d(desc: &GpuTextureDescriptor) -> Self {
        Self {
            label: desc.label.clone(),
            width: desc.width,
            height: desc.height,
            depth_or_array_layers: 1,
            mip_level_count: 1,
            format: desc.format,
            usage: desc.usage,
            view_dimension: GpuTextureViewDimension::D2,
            sample_count: desc.sample_count,
        }
    }

    pub fn d2_mipmapped(
        width: u32,
        height: u32,
        mip_level_count: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
    ) -> Self {
        Self {
            label: None,
            width,
            height,
            depth_or_array_layers: 1,
            mip_level_count,
            format,
            usage,
            view_dimension: GpuTextureViewDimension::D2,
            sample_count: 1,
        }
    }

    pub fn d2_array(
        width: u32,
        height: u32,
        array_layers: u32,
        mip_level_count: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
    ) -> Self {
        Self {
            label: None,
            width,
            height,
            depth_or_array_layers: array_layers,
            mip_level_count,
            format,
            usage,
            view_dimension: GpuTextureViewDimension::D2Array,
            sample_count: 1,
        }
    }

    pub fn cube(
        size: u32,
        mip_level_count: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
    ) -> Self {
        Self {
            label: None,
            width: size,
            height: size,
            depth_or_array_layers: 6,
            mip_level_count,
            format,
            usage,
            view_dimension: GpuTextureViewDimension::Cube,
            sample_count: 1,
        }
    }

    pub fn d3(
        width: u32,
        height: u32,
        depth: u32,
        mip_level_count: u32,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
    ) -> Self {
        Self {
            label: None,
            width,
            height,
            depth_or_array_layers: depth,
            mip_level_count,
            format,
            usage,
            view_dimension: GpuTextureViewDimension::D3,
            sample_count: 1,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuTexture {
    id: u64,
    width: u32,
    height: u32,
    mip_level_count: u32,
    array_layers: u32,
    view_dimension: GpuTextureViewDimension,
    format: GpuTextureFormat,
    usage: GpuTextureUsage,
    sample_count: u32,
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

    pub const fn mip_level_count(self) -> u32 {
        self.mip_level_count
    }

    pub const fn array_layers(self) -> u32 {
        self.array_layers
    }

    pub const fn view_dimension(self) -> GpuTextureViewDimension {
        self.view_dimension
    }

    pub const fn mip_size(self, mip_level: u32) -> (u32, u32) {
        let w = match self.width.checked_shr(mip_level) {
            Some(v) if v > 0 => v,
            _ => 1,
        };
        let h = match self.height.checked_shr(mip_level) {
            Some(v) if v > 0 => v,
            _ => 1,
        };
        (w, h)
    }

    pub const fn depth(self) -> u32 {
        match self.view_dimension {
            GpuTextureViewDimension::D3 => self.array_layers,
            _ => 1,
        }
    }

    pub const fn mip_size_3d(self, mip_level: u32) -> (u32, u32, u32) {
        let (w, h) = self.mip_size(mip_level);
        let d = match self.view_dimension {
            GpuTextureViewDimension::D3 => match self.array_layers.checked_shr(mip_level) {
                Some(v) if v > 0 => v,
                _ => 1,
            },
            _ => self.array_layers,
        };
        (w, h, d)
    }

    pub const fn format(self) -> GpuTextureFormat {
        self.format
    }

    pub const fn usage(self) -> GpuTextureUsage {
        self.usage
    }

    pub const fn sample_count(self) -> u32 {
        self.sample_count
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuTexelCopyBufferLayout {
    pub offset: u64,
    pub bytes_per_row: u32,
    pub rows_per_image: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuTexelCopyTextureInfo {
    pub texture: GpuTexture,
    pub mip_level: u32,
    pub origin: [u32; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuExtent3d {
    pub width: u32,
    pub height: u32,
    pub depth_or_array_layers: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GpuQueryType {
    Occlusion,
    Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuQuerySetDescriptor {
    pub label: Option<String>,
    pub query_type: GpuQueryType,
    pub count: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuQuerySet {
    id: u64,
    query_type: GpuQueryType,
    count: u32,
}

impl GpuQuerySet {
    pub const fn id(self) -> u64 {
        self.id
    }

    pub const fn query_type(self) -> GpuQueryType {
        self.query_type
    }

    pub const fn count(self) -> u32 {
        self.count
    }
}

pub struct GpuExternalTexture {
    device: GpuDevice,
    texture: GpuTexture,
    source_width: u32,
    source_height: u32,
    timestamp_secs: f64,
    zero_copy: bool,
    expired: bool,
}

impl GpuExternalTexture {
    pub const fn texture(&self) -> GpuTexture {
        self.texture
    }

    pub const fn width(&self) -> u32 {
        self.source_width
    }

    pub const fn height(&self) -> u32 {
        self.source_height
    }

    pub const fn timestamp_secs(&self) -> f64 {
        self.timestamp_secs
    }

    pub const fn is_zero_copy(&self) -> bool {
        self.zero_copy
    }

    pub const fn is_expired(&self) -> bool {
        self.expired
    }

    pub fn expire(&mut self) {
        if !self.expired {
            self.expired = true;
            self.device.destroy_texture(self.texture);
        }
    }
}

impl Drop for GpuExternalTexture {
    fn drop(&mut self) {
        self.expire();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuCanvasAlphaMode {
    #[default]
    Opaque,
    Premultiplied,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuColorSpace {
    #[default]
    Srgb,
    ScRgbLinear,
    Hdr10Pq,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuToneMappingMode {
    #[default]
    Standard,
    Extended,
    Reinhard,
    AcesFilmic,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuHdrMetadata {
    pub max_content_light_level_nits: f32,
    pub max_frame_average_light_level_nits: f32,
    pub sdr_white_level_nits: f32,
}

impl Default for GpuHdrMetadata {
    fn default() -> Self {
        Self {
            max_content_light_level_nits: 1000.0,
            max_frame_average_light_level_nits: 400.0,
            sdr_white_level_nits: 80.0,
        }
    }
}

pub fn tone_map_rgb(rgb: [f32; 3], mode: GpuToneMappingMode, peak_sdr_ratio: f32) -> [f32; 3] {
    match mode {
        GpuToneMappingMode::Standard => [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ],
        GpuToneMappingMode::Extended => rgb,
        GpuToneMappingMode::Reinhard => {
            let l_white = peak_sdr_ratio.max(1.0);
            let l_white_sq = l_white * l_white;
            let map = |v: f32| {
                let x = v.max(0.0);
                ((x * (1.0 + x / l_white_sq)) / (1.0 + x)).clamp(0.0, 1.0)
            };
            [map(rgb[0]), map(rgb[1]), map(rgb[2])]
        }
        GpuToneMappingMode::AcesFilmic => {
            let map = |v: f32| {
                let x = v.max(0.0);
                let num = x * (2.51 * x + 0.03);
                let den = x * (2.43 * x + 0.59) + 0.14;
                (num / den).clamp(0.0, 1.0)
            };
            [map(rgb[0]), map(rgb[1]), map(rgb[2])]
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuCanvasConfiguration {
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub alpha_mode: GpuCanvasAlphaMode,
}

impl GpuCanvasConfiguration {
    pub const fn new(width: u32, height: u32, format: GpuTextureFormat) -> Self {
        Self {
            width,
            height,
            format,
            usage: GpuTextureUsage::from_bits(
                GpuTextureUsage::RENDER_ATTACHMENT.bits() | GpuTextureUsage::COPY_SRC.bits(),
            ),
            alpha_mode: GpuCanvasAlphaMode::Opaque,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuHdrCanvasConfiguration {
    pub width: u32,
    pub height: u32,
    pub format: GpuTextureFormat,
    pub usage: GpuTextureUsage,
    pub alpha_mode: GpuCanvasAlphaMode,
    pub color_space: GpuColorSpace,
    pub tone_mapping: GpuToneMappingMode,
    pub hdr_metadata: GpuHdrMetadata,
}

impl GpuHdrCanvasConfiguration {
    pub fn scrgb_f16(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            format: GpuTextureFormat::Rgba16Float,
            usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
            alpha_mode: GpuCanvasAlphaMode::Opaque,
            color_space: GpuColorSpace::ScRgbLinear,
            tone_mapping: GpuToneMappingMode::Extended,
            hdr_metadata: GpuHdrMetadata::default(),
        }
    }

    pub fn hdr10_rgb10a2(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            format: GpuTextureFormat::Rgb10a2Unorm,
            usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
            alpha_mode: GpuCanvasAlphaMode::Opaque,
            color_space: GpuColorSpace::Hdr10Pq,
            tone_mapping: GpuToneMappingMode::Extended,
            hdr_metadata: GpuHdrMetadata::default(),
        }
    }
}

pub struct GpuCanvasSurface {
    device: GpuDevice,
    label: Option<String>,
    config: Option<GpuCanvasConfiguration>,
    color_space: GpuColorSpace,
    tone_mapping: GpuToneMappingMode,
    hdr_metadata: GpuHdrMetadata,
    textures: Vec<GpuTexture>,
    current_slot: usize,
    acquired: bool,
    frame_revision: u64,
}

impl GpuCanvasSurface {
    const SWAPCHAIN_SLOTS: usize = 2;

    fn new(device: GpuDevice, label: Option<&str>) -> Self {
        Self {
            device,
            label: label.map(ToOwned::to_owned),
            config: None,
            color_space: GpuColorSpace::Srgb,
            tone_mapping: GpuToneMappingMode::Standard,
            hdr_metadata: GpuHdrMetadata::default(),
            textures: Vec::new(),
            current_slot: 0,
            acquired: false,
            frame_revision: 0,
        }
    }

    pub fn configure(&mut self, config: GpuCanvasConfiguration) -> Result<(), String> {
        let color_space = match config.format {
            GpuTextureFormat::Rgba16Float => GpuColorSpace::ScRgbLinear,
            GpuTextureFormat::Rgb10a2Unorm => GpuColorSpace::Hdr10Pq,
            _ => GpuColorSpace::Srgb,
        };
        let tone_mapping = if config.format.is_hdr() {
            GpuToneMappingMode::Extended
        } else {
            GpuToneMappingMode::Standard
        };
        self.configure_hdr(GpuHdrCanvasConfiguration {
            width: config.width,
            height: config.height,
            format: config.format,
            usage: config.usage,
            alpha_mode: config.alpha_mode,
            color_space,
            tone_mapping,
            hdr_metadata: GpuHdrMetadata::default(),
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn configure_hdr(&mut self, config: GpuHdrCanvasConfiguration) -> Result<(), String> {
        if !config.format.is_presentable() {
            return Err(format!(
                "gpu canvas surface format must be Rgba8Unorm, Bgra8Unorm, Rgba16Float, or Rgb10a2Unorm, got {:?}",
                config.format
            ));
        }
        if config.color_space == GpuColorSpace::Hdr10Pq && !config.format.is_hdr() {
            return Err(format!(
                "hdr10 pq color space requires Rgba16Float or Rgb10a2Unorm, got {:?}",
                config.format
            ));
        }
        if !config.hdr_metadata.sdr_white_level_nits.is_finite()
            || config.hdr_metadata.sdr_white_level_nits <= 0.0
            || !config.hdr_metadata.max_content_light_level_nits.is_finite()
            || config.hdr_metadata.max_content_light_level_nits <= 0.0
        {
            return Err("gpu canvas hdr metadata light levels must be finite and positive".into());
        }
        if config.usage.is_empty() {
            return Err("gpu canvas surface usage must not be empty".to_string());
        }
        let max_dim = self.device.limits().max_texture_dimension_2d;
        if config.width == 0
            || config.height == 0
            || config.width > max_dim
            || config.height > max_dim
        {
            return Err(format!(
                "gpu canvas surface dimensions {}x{} outside 1..={max_dim}",
                config.width, config.height
            ));
        }
        let mut allocated = Vec::with_capacity(Self::SWAPCHAIN_SLOTS);
        for slot in 0..Self::SWAPCHAIN_SLOTS {
            let slot_label = match &self.label {
                Some(base) => format!("{base}[{slot}]"),
                None => format!("gpu-canvas[{slot}]"),
            };
            let desc = GpuTextureDescriptor {
                label: Some(slot_label),
                width: config.width,
                height: config.height,
                format: config.format,
                usage: config.usage,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            };
            match self.device.create_texture(&desc) {
                Ok(tex) => allocated.push(tex),
                Err(err) => {
                    for tex in allocated {
                        self.device.destroy_texture(tex);
                    }
                    return Err(err);
                }
            }
        }
        self.unconfigure();
        self.textures = allocated;
        self.config = Some(GpuCanvasConfiguration {
            width: config.width,
            height: config.height,
            format: config.format,
            usage: config.usage,
            alpha_mode: config.alpha_mode,
        });
        self.color_space = config.color_space;
        self.tone_mapping = config.tone_mapping;
        self.hdr_metadata = config.hdr_metadata;
        self.current_slot = 0;
        self.acquired = false;
        Ok(())
    }

    pub fn configure_default(&mut self, width: u32, height: u32) -> Result<(), String> {
        let format = self.device.preferred_canvas_format();
        self.configure(GpuCanvasConfiguration::new(width, height, format))
    }

    pub fn unconfigure(&mut self) {
        for tex in self.textures.drain(..) {
            self.device.destroy_texture(tex);
        }
        self.config = None;
        self.color_space = GpuColorSpace::Srgb;
        self.tone_mapping = GpuToneMappingMode::Standard;
        self.hdr_metadata = GpuHdrMetadata::default();
        self.current_slot = 0;
        self.acquired = false;
    }

    pub fn is_configured(&self) -> bool {
        self.config.is_some() && !self.textures.is_empty()
    }

    pub fn configuration(&self) -> Option<&GpuCanvasConfiguration> {
        self.config.as_ref()
    }

    pub fn color_space(&self) -> GpuColorSpace {
        self.color_space
    }

    pub fn tone_mapping(&self) -> GpuToneMappingMode {
        self.tone_mapping
    }

    pub fn hdr_metadata(&self) -> GpuHdrMetadata {
        self.hdr_metadata
    }

    pub fn is_hdr(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|cfg| cfg.format.is_hdr() || self.color_space != GpuColorSpace::Srgb)
    }

    pub fn alpha_mode(&self) -> GpuCanvasAlphaMode {
        self.config
            .as_ref()
            .map_or(GpuCanvasAlphaMode::Opaque, |cfg| cfg.alpha_mode)
    }

    pub fn device(&self) -> &GpuDevice {
        &self.device
    }

    pub fn frame_revision(&self) -> u64 {
        self.frame_revision
    }

    pub fn has_acquired_frame(&self) -> bool {
        self.acquired && !self.textures.is_empty()
    }

    pub fn get_current_texture(&mut self) -> Result<GpuTexture, String> {
        let tex = *self
            .textures
            .get(self.current_slot)
            .ok_or_else(|| "gpu canvas surface is not configured".to_string())?;
        self.acquired = true;
        Ok(tex)
    }

    pub fn present_texture(&self) -> Result<GpuTexture, String> {
        if self.textures.is_empty() {
            return Err("gpu canvas surface is not configured".to_string());
        }
        if !self.acquired {
            return Err("gpu canvas surface has no acquired frame to present".to_string());
        }
        Ok(self.textures[self.current_slot])
    }

    fn decode_acquired_scrgb_linear(&self) -> Result<Vec<[f32; 4]>, String> {
        let tex = self.present_texture()?;
        let raw = self.device.read_texture(tex)?;
        let fmt = tex.format();
        let bpp = fmt.bytes_per_pixel() as usize;
        let alpha_opaque = self.alpha_mode() == GpuCanvasAlphaMode::Opaque;
        let sdr_white = self.hdr_metadata.sdr_white_level_nits.max(1.0);
        let mut pixels = Vec::with_capacity(raw.len() / bpp);
        for chunk in raw.chunks_exact(bpp) {
            let c = decode_pixel_slice(fmt, chunk);
            let alpha = if alpha_opaque { 1.0 } else { c[3] };
            let lin = match self.color_space {
                GpuColorSpace::Srgb => [
                    srgb_to_linear(c[0]),
                    srgb_to_linear(c[1]),
                    srgb_to_linear(c[2]),
                ],
                GpuColorSpace::ScRgbLinear => [c[0], c[1], c[2]],
                GpuColorSpace::Hdr10Pq => {
                    let scale = 10_000.0 / sdr_white;
                    let bt2020 = [
                        pq_eotf_st2084(c[0]) * scale,
                        pq_eotf_st2084(c[1]) * scale,
                        pq_eotf_st2084(c[2]) * scale,
                    ];
                    bt2020_to_bt709(bt2020)
                }
            };
            pixels.push([lin[0], lin[1], lin[2], alpha]);
        }
        Ok(pixels)
    }

    // reads the acquired swapchain frame and tone-maps into sdr srgb rgba8
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn present_rgba8_sdr(&self) -> Result<Vec<u8>, String> {
        let pixels = self.decode_acquired_scrgb_linear()?;
        let peak_ratio = (self.hdr_metadata.max_content_light_level_nits
            / self.hdr_metadata.sdr_white_level_nits.max(1.0))
        .max(1.0);
        let mode = match self.tone_mapping {
            GpuToneMappingMode::Extended => GpuToneMappingMode::Reinhard,
            other => other,
        };
        let mut out = vec![0u8; pixels.len() * 4];
        for (i, px) in pixels.iter().enumerate() {
            let mapped = tone_map_rgb([px[0], px[1], px[2]], mode, peak_ratio);
            let srgb = [
                linear_to_srgb(mapped[0]),
                linear_to_srgb(mapped[1]),
                linear_to_srgb(mapped[2]),
                px[3].clamp(0.0, 1.0),
            ];
            encode_pixel_slice(
                GpuTextureFormat::Rgba8Unorm,
                srgb,
                &mut out[i * 4..i * 4 + 4],
            );
        }
        Ok(out)
    }

    // reads the acquired swapchain frame and encodes scrgb linear rgba16float
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn present_scrgb_f16(&self) -> Result<Vec<u8>, String> {
        let pixels = self.decode_acquired_scrgb_linear()?;
        let mut out = vec![0u8; pixels.len() * 8];
        for (i, &px) in pixels.iter().enumerate() {
            encode_pixel_slice(
                GpuTextureFormat::Rgba16Float,
                px,
                &mut out[i * 8..i * 8 + 8],
            );
        }
        Ok(out)
    }

    // reads the acquired swapchain frame and encodes bt.2020 smpte st 2084 pq rgb10a2unorm
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn present_hdr10_rgb10a2(&self) -> Result<Vec<u8>, String> {
        let pixels = self.decode_acquired_scrgb_linear()?;
        let nits_scale = self.hdr_metadata.sdr_white_level_nits.max(1.0) / 10_000.0;
        let mut out = vec![0u8; pixels.len() * 4];
        for (i, px) in pixels.iter().enumerate() {
            let bt2020 = bt709_to_bt2020([px[0].max(0.0), px[1].max(0.0), px[2].max(0.0)]);
            let pq = [
                pq_oetf_st2084(bt2020[0] * nits_scale),
                pq_oetf_st2084(bt2020[1] * nits_scale),
                pq_oetf_st2084(bt2020[2] * nits_scale),
                px[3].clamp(0.0, 1.0),
            ];
            encode_pixel_slice(
                GpuTextureFormat::Rgb10a2Unorm,
                pq,
                &mut out[i * 4..i * 4 + 4],
            );
        }
        Ok(out)
    }

    pub fn mark_presented(&mut self) -> u64 {
        self.frame_revision = self.frame_revision.wrapping_add(1).max(1);
        self.acquired = false;
        if !self.textures.is_empty() {
            self.current_slot = (self.current_slot + 1) % self.textures.len();
        }
        self.frame_revision
    }
}

impl Drop for GpuCanvasSurface {
    fn drop(&mut self) {
        self.unconfigure();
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
    // samples a specific mip level of a 2d texture at group 0 binding 0
    SampleTextureMip {
        mip_level: f32,
    },
    // samples a specific layer and mip of a texture_2d_array at group 0 binding 0
    SampleTextureArray {
        array_layer: u32,
        mip_level: f32,
    },
    // samples one cube face (0=+x, 1=-x, 2=+y, 3=-y, 4=+z, 5=-z) and mip of a texture_cube
    SampleTextureCube {
        face: u32,
        mip_level: f32,
    },
    // samples a 3d texture slice at normalized z coordinate and explicit mip level
    SampleTexture3d {
        depth_coord: f32,
        mip_level: f32,
    },
    // outputs distinct solid rgba colors to up to 4 mrt color targets
    FullscreenMrtSolid(Vec<[f32; 4]>),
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
    StorageTexture(GpuTexture),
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GpuPrimitiveTopology {
    #[default]
    TriangleList,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuColorWrite(u8);

impl GpuColorWrite {
    pub const NONE: Self = Self(0);
    pub const RED: Self = Self(1 << 0);
    pub const GREEN: Self = Self(1 << 1);
    pub const BLUE: Self = Self(1 << 2);
    pub const ALPHA: Self = Self(1 << 3);
    pub const ALL: Self = Self(0x0f);

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & 0x0f)
    }

    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
}

impl Default for GpuColorWrite {
    fn default() -> Self {
        Self::ALL
    }
}

impl BitOr for GpuColorWrite {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self((self.0 | rhs.0) & 0x0f)
    }
}

impl BitOrAssign for GpuColorWrite {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 = (self.0 | rhs.0) & 0x0f;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuColorTargetState {
    pub format: GpuTextureFormat,
    pub blend: GpuBlendState,
    pub write_mask: GpuColorWrite,
}

impl GpuColorTargetState {
    pub const fn new(
        format: GpuTextureFormat,
        blend: GpuBlendState,
        write_mask: GpuColorWrite,
    ) -> Self {
        Self {
            format,
            blend,
            write_mask,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GpuRenderPassColorAttachment {
    pub texture: GpuTexture,
    pub resolve_target: Option<GpuTexture>,
    pub load_op: GpuLoadOp,
    pub store_op: GpuStoreOp,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuRenderPassDescriptor {
    pub color_attachments: Vec<GpuRenderPassColorAttachment>,
    pub depth_stencil_attachment: Option<GpuRenderPassDepthStencilExAttachment>,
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
    pub sample_count: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GpuRenderPipelineExDescriptor {
    pub label: Option<String>,
    pub module: GpuShaderModule,
    pub vertex_entry: String,
    pub fragment_entry: String,
    pub targets: Vec<GpuColorTargetState>,
    pub topology: GpuPrimitiveTopology,
    pub depth_stencil: Option<GpuDepthStencilExState>,
    pub sample_count: u32,
}

impl GpuRenderPipelineExDescriptor {
    pub fn from_basic(desc: &GpuRenderPipelineDescriptor) -> Self {
        Self {
            label: desc.label.clone(),
            module: desc.module,
            vertex_entry: desc.vertex_entry.clone(),
            fragment_entry: desc.fragment_entry.clone(),
            targets: vec![GpuColorTargetState::new(
                desc.target_format,
                desc.blend,
                GpuColorWrite::ALL,
            )],
            topology: desc.topology,
            depth_stencil: desc.depth_stencil.map(GpuDepthStencilExState::from_depth),
            sample_count: desc.sample_count,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GpuRenderPipeline(u64);

impl GpuRenderPipeline {
    pub const fn id(self) -> u64 {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GpuPipelineCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub entries: usize,
    pub invalidations: u64,
}

#[derive(Clone, Debug)]
enum GpuCommand {
    ComputeDispatch {
        pipeline: GpuComputePipeline,
        bind_groups: Vec<(u32, GpuBindGroup)>,
        workgroups: [u32; 3],
    },
    ComputeDispatchIndirect {
        pipeline: GpuComputePipeline,
        bind_groups: Vec<(u32, GpuBindGroup)>,
        indirect_buffer: GpuBuffer,
        indirect_offset: u64,
    },
    RenderPass {
        color_attachments: Vec<GpuRenderPassColorAttachment>,
        depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
        ops: Vec<RenderDrawOp>,
        occlusion_resets: Vec<(GpuQuerySet, u32)>,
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
    CopyBufferToTextureEx {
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
    CopyTextureToBufferEx {
        src: GpuTexelCopyTextureInfo,
        dst: GpuBuffer,
        layout: GpuTexelCopyBufferLayout,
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
    Indirect {
        buffer: GpuBuffer,
        offset: u64,
    },
    IndexedIndirect {
        buffer: GpuBuffer,
        offset: u64,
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
    stencil_reference: u32,
    occlusion_query: Option<(GpuQuerySet, u32)>,
    draw: RenderDrawKind,
}

#[derive(Clone, Debug, Default)]
pub struct GpuCommandBuffer {
    commands: Vec<GpuCommand>,
}

impl GpuCommandBuffer {
    pub fn command_count(&self) -> usize {
        self.commands.len()
    }
}

pub struct GpuCommandEncoder {
    commands: Vec<GpuCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuRenderBundleEncoderDescriptor {
    pub label: Option<String>,
    pub color_format: GpuTextureFormat,
    pub depth_stencil_format: Option<GpuTextureFormat>,
    pub sample_count: u32,
}

#[derive(Clone, Debug)]
pub struct GpuRenderBundle {
    color_format: GpuTextureFormat,
    depth_stencil_format: Option<GpuTextureFormat>,
    sample_count: u32,
    ops: Vec<RenderDrawOp>,
}

impl GpuRenderBundle {
    pub fn draw_count(&self) -> usize {
        self.ops.len()
    }

    pub const fn color_format(&self) -> GpuTextureFormat {
        self.color_format
    }

    pub const fn depth_stencil_format(&self) -> Option<GpuTextureFormat> {
        self.depth_stencil_format
    }

    pub const fn sample_count(&self) -> u32 {
        self.sample_count
    }
}

pub struct GpuRenderBundleEncoder {
    color_format: GpuTextureFormat,
    depth_stencil_format: Option<GpuTextureFormat>,
    sample_count: u32,
    pipeline: Option<GpuRenderPipeline>,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
    index_buffer: Option<(GpuBuffer, GpuIndexFormat, u64)>,
    ops: Vec<RenderDrawOp>,
}

impl GpuRenderBundleEncoder {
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

    pub fn draw(&mut self, vertex_count: u32, first_vertex: u32) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: None,
                viewport: None,
                scissor: None,
                stencil_reference: 0,
                occlusion_query: None,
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
                viewport: None,
                scissor: None,
                stencil_reference: 0,
                occlusion_query: None,
                draw: RenderDrawKind::Indexed {
                    index_count,
                    first_index,
                    base_vertex,
                },
            });
        }
    }

    pub fn draw_indirect(&mut self, indirect_buffer: GpuBuffer, indirect_offset: u64) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: None,
                viewport: None,
                scissor: None,
                stencil_reference: 0,
                occlusion_query: None,
                draw: RenderDrawKind::Indirect {
                    buffer: indirect_buffer,
                    offset: indirect_offset,
                },
            });
        }
    }

    pub fn draw_indexed_indirect(&mut self, indirect_buffer: GpuBuffer, indirect_offset: u64) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: self.index_buffer,
                viewport: None,
                scissor: None,
                stencil_reference: 0,
                occlusion_query: None,
                draw: RenderDrawKind::IndexedIndirect {
                    buffer: indirect_buffer,
                    offset: indirect_offset,
                },
            });
        }
    }

    pub fn finish(self) -> GpuRenderBundle {
        GpuRenderBundle {
            color_format: self.color_format,
            depth_stencil_format: self.depth_stencil_format,
            sample_count: self.sample_count,
            ops: self.ops,
        }
    }
}

impl GpuCommandEncoder {
    pub fn command_count(&self) -> usize {
        self.commands.len()
    }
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
        self.begin_render_pass_ex(GpuRenderPassDescriptor {
            color_attachments: vec![attachment],
            depth_stencil_attachment: depth_stencil
                .map(GpuRenderPassDepthStencilExAttachment::from_depth),
        })
    }

    pub fn begin_render_pass_ex(&mut self, desc: GpuRenderPassDescriptor) -> GpuRenderPass<'_> {
        GpuRenderPass {
            encoder: self,
            color_attachments: desc.color_attachments,
            depth_stencil: desc.depth_stencil_attachment,
            pipeline: None,
            bind_groups: Vec::new(),
            vertex_buffer: None,
            index_buffer: None,
            viewport: None,
            scissor: None,
            stencil_reference: 0,
            active_occlusion: None,
            occlusion_resets: Vec::new(),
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

    pub fn copy_buffer_to_texture_ex(
        &mut self,
        src: GpuBuffer,
        layout: GpuTexelCopyBufferLayout,
        dst: GpuTexelCopyTextureInfo,
        size: GpuExtent3d,
    ) {
        self.commands.push(GpuCommand::CopyBufferToTextureEx {
            src,
            layout,
            dst,
            size,
        });
    }

    pub fn copy_texture_to_texture(
        &mut self,
        src: GpuTexelCopyTextureInfo,
        dst: GpuTexelCopyTextureInfo,
        size: GpuExtent3d,
    ) {
        self.commands
            .push(GpuCommand::CopyTextureToTexture { src, dst, size });
    }

    pub fn copy_texture_to_buffer_ex(
        &mut self,
        src: GpuTexelCopyTextureInfo,
        dst: GpuBuffer,
        layout: GpuTexelCopyBufferLayout,
        size: GpuExtent3d,
    ) {
        self.commands.push(GpuCommand::CopyTextureToBufferEx {
            src,
            dst,
            layout,
            size,
        });
    }

    pub fn write_timestamp(&mut self, query_set: GpuQuerySet, query_index: u32) {
        self.commands.push(GpuCommand::WriteTimestamp {
            query_set,
            query_index,
        });
    }

    pub fn resolve_query_set(
        &mut self,
        query_set: GpuQuerySet,
        first_query: u32,
        query_count: u32,
        destination: GpuBuffer,
        destination_offset: u64,
    ) {
        self.commands.push(GpuCommand::ResolveQuerySet {
            query_set,
            first_query,
            query_count,
            destination,
            destination_offset,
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

    pub fn dispatch_workgroups_indirect(
        &mut self,
        indirect_buffer: GpuBuffer,
        indirect_offset: u64,
    ) {
        if let Some(pipeline) = self.pipeline {
            self.encoder
                .commands
                .push(GpuCommand::ComputeDispatchIndirect {
                    pipeline,
                    bind_groups: self.bind_groups.clone(),
                    indirect_buffer,
                    indirect_offset,
                });
        }
    }
}

pub struct GpuRenderPass<'a> {
    encoder: &'a mut GpuCommandEncoder,
    color_attachments: Vec<GpuRenderPassColorAttachment>,
    depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
    pipeline: Option<GpuRenderPipeline>,
    bind_groups: Vec<(u32, GpuBindGroup)>,
    vertex_buffer: Option<(GpuBuffer, u64)>,
    index_buffer: Option<(GpuBuffer, GpuIndexFormat, u64)>,
    viewport: Option<[f32; 4]>,
    scissor: Option<[u32; 4]>,
    stencil_reference: u32,
    active_occlusion: Option<(GpuQuerySet, u32)>,
    occlusion_resets: Vec<(GpuQuerySet, u32)>,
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

    pub fn set_stencil_reference(&mut self, reference: u32) {
        self.stencil_reference = reference & 0xff;
    }

    pub fn begin_occlusion_query(&mut self, query_set: GpuQuerySet, query_index: u32) {
        self.active_occlusion = Some((query_set, query_index));
        self.occlusion_resets.push((query_set, query_index));
    }

    pub fn end_occlusion_query(&mut self) {
        self.active_occlusion = None;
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
                stencil_reference: self.stencil_reference,
                occlusion_query: self.active_occlusion,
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
                stencil_reference: self.stencil_reference,
                occlusion_query: self.active_occlusion,
                draw: RenderDrawKind::Indexed {
                    index_count,
                    first_index,
                    base_vertex,
                },
            });
        }
    }

    pub fn draw_indirect(&mut self, indirect_buffer: GpuBuffer, indirect_offset: u64) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: None,
                viewport: self.viewport,
                scissor: self.scissor,
                stencil_reference: self.stencil_reference,
                occlusion_query: self.active_occlusion,
                draw: RenderDrawKind::Indirect {
                    buffer: indirect_buffer,
                    offset: indirect_offset,
                },
            });
        }
    }

    pub fn draw_indexed_indirect(&mut self, indirect_buffer: GpuBuffer, indirect_offset: u64) {
        if let Some(pipeline) = self.pipeline {
            self.ops.push(RenderDrawOp {
                pipeline,
                bind_groups: self.bind_groups.clone(),
                vertex_buffer: self.vertex_buffer,
                index_buffer: self.index_buffer,
                viewport: self.viewport,
                scissor: self.scissor,
                stencil_reference: self.stencil_reference,
                occlusion_query: self.active_occlusion,
                draw: RenderDrawKind::IndexedIndirect {
                    buffer: indirect_buffer,
                    offset: indirect_offset,
                },
            });
        }
    }

    pub fn execute_bundles(&mut self, bundles: &[&GpuRenderBundle]) -> Result<(), String> {
        if self.color_attachments.len() != 1 {
            return Err("execute_bundles requires a single color attachment pass".to_string());
        }
        let color_fmt = self.color_attachments[0].texture.format();
        let depth_fmt = self.depth_stencil.map(|d| d.texture.format());
        let sample_count = self.color_attachments[0].texture.sample_count();
        for bundle in bundles {
            if bundle.color_format != color_fmt {
                return Err(format!(
                    "render bundle color format {:?} does not match pass {:?}",
                    bundle.color_format, color_fmt
                ));
            }
            if bundle.depth_stencil_format != depth_fmt {
                return Err(format!(
                    "render bundle depth format {:?} does not match pass {:?}",
                    bundle.depth_stencil_format, depth_fmt
                ));
            }
            if bundle.sample_count != sample_count {
                return Err(format!(
                    "render bundle sample_count {} does not match pass {sample_count}",
                    bundle.sample_count
                ));
            }
        }
        for bundle in bundles {
            for op in &bundle.ops {
                let mut cloned = op.clone();
                cloned.viewport = self.viewport;
                cloned.scissor = self.scissor;
                cloned.stencil_reference = self.stencil_reference;
                cloned.occlusion_query = self.active_occlusion;
                self.ops.push(cloned);
            }
        }
        // webgpu resets pass pipeline, bind group, and vertex/index bindings after execute_bundles
        self.pipeline = None;
        self.bind_groups.clear();
        self.vertex_buffer = None;
        self.index_buffer = None;
        Ok(())
    }
}

impl Drop for GpuRenderPass<'_> {
    fn drop(&mut self) {
        let color_attachments = std::mem::take(&mut self.color_attachments);
        let ops = std::mem::take(&mut self.ops);
        let occlusion_resets = std::mem::take(&mut self.occlusion_resets);
        self.encoder.commands.push(GpuCommand::RenderPass {
            color_attachments,
            depth_stencil: self.depth_stencil,
            ops,
            occlusion_resets,
        });
    }
}

// wgsl compute/render subset ir lowered to hlsl 5.0 on d3d11 and interpreted on software
mod wgsl {
    pub(super) const MAX_UAV_SLOTS: u32 = 8;
    pub(super) const MAX_CB_SLOTS: u32 = 14;
    pub(super) const MAX_SRV_SLOTS: u32 = 16;
    pub(super) const MAX_SAMPLER_SLOTS: u32 = 16;
    const MAX_STRUCT_FIELDS: usize = 64;
    const MAX_WGSL_LOOP_STEPS: usize = 1_000_000;
    const MAX_WORKGROUP_STORAGE_BYTES: usize = 16 * 1024;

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
        UVec2,
        Vec3,
        UVec3,
        Vec4,
        #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
        AtomicCompareResult,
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
        StorageAtomicU32,
        UniformVec4(ScalarType),
        UniformStruct(StructDef),
        Texture2dF32,
        Texture3dF32,
        StorageTexture2dRgba8Write,
        StorageTexture3dRgba8Write,
        Sampler,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct WorkgroupVar {
        pub(super) name: String,
        pub(super) elem: ScalarType,
        pub(super) len: u32,
        pub(super) atomic: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum AtomicOp {
        Store,
        Add,
        Sub,
        Min,
        Max,
        And,
        Or,
        Xor,
        Exchange,
        CompareExchangeWeak,
    }

    impl AtomicOp {
        fn parse(name: &str) -> Option<Self> {
            Some(match name {
                "atomicStore" => Self::Store,
                "atomicAdd" => Self::Add,
                "atomicSub" => Self::Sub,
                "atomicMin" => Self::Min,
                "atomicMax" => Self::Max,
                "atomicAnd" => Self::And,
                "atomicOr" => Self::Or,
                "atomicXor" => Self::Xor,
                "atomicExchange" => Self::Exchange,
                "atomicCompareExchangeWeak" => Self::CompareExchangeWeak,
                _ => return None,
            })
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct AtomicTarget {
        pub(super) base: String,
        pub(super) index: Option<Box<Expr>>,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct AtomicStmt {
        pub(super) op: AtomicOp,
        pub(super) target: AtomicTarget,
        pub(super) arg0: Expr,
        pub(super) arg1: Option<Expr>,
        pub(super) bind_let: Option<String>,
        pub(super) assign_var: Option<String>,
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
        Vec2u,
        Vec3,
        Vec3u,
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
                "vec2u" => Self::Vec2u,
                "vec3" => Self::Vec3,
                "vec3u" => Self::Vec3u,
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
                Self::Vec2 | Self::Vec2u => (1, 2),
                Self::Vec3 | Self::Vec3u => (1, 3),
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
        TextureDimensions {
            texture: String,
            level: Option<Box<Expr>>,
        },
        TextureLoad {
            texture: String,
            coords: Box<Expr>,
            level: Box<Expr>,
        },
        TextureSampleLevel {
            texture: String,
            sampler: String,
            coords: Box<Expr>,
            level: Box<Expr>,
        },
        AtomicLoad(AtomicTarget),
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
    pub(super) struct TextureStoreStmt {
        pub(super) texture: String,
        pub(super) coords: Expr,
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
        TextureStore(Box<TextureStoreStmt>),
        Atomic(Box<AtomicStmt>),
        WorkgroupBarrier,
        StorageBarrier,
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
        pub(super) gid_param: Option<String>,
        pub(super) lid_param: Option<String>,
        pub(super) lidx_param: Option<String>,
        pub(super) wid_param: Option<String>,
        pub(super) workgroup_vars: Vec<WorkgroupVar>,
        pub(super) bindings: Vec<BindingDecl>,
        pub(super) body: Vec<Stmt>,
    }

    #[derive(Clone, Debug)]
    pub(super) enum ParsedModule {
        Compute(ComputeKernel),
        RenderSolid {
            vertex_entry: String,
            fragment_entry: String,
            colors: Vec<[f32; 4]>,
            uniform_binding: Option<(u32, u32)>,
            pos_param: Option<String>,
            bindings: Vec<BindingDecl>,
            stmts: Vec<Stmt>,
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
        colors: Vec<[f32; 4]>,
        uniform_color_binding: Option<(u32, u32)>,
        pos_param: Option<String>,
        stmts: Vec<Stmt>,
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

        fn expect_rangle(&mut self) -> Result<(), String> {
            match self.peek() {
                Some(Token::RAngle) => {
                    self.next();
                    Ok(())
                }
                Some(Token::Shr) => {
                    // split `>>` in nested template types like array<atomic<u32>>
                    self.tokens[self.pos] = Token::RAngle;
                    Ok(())
                }
                other => Err(format!("wgsl expected RAngle, got {other:?}")),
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
                "vec2u" => Ok(LocalType::UVec2),
                "vec3u" => Ok(LocalType::UVec3),
                ty @ ("vec2" | "vec3" | "vec4") => {
                    let mut elem = ScalarType::F32;
                    if matches!(self.peek(), Some(Token::LAngle)) {
                        self.next();
                        elem = self.parse_scalar()?;
                        self.expect(&Token::RAngle)?;
                    }
                    match (ty, elem) {
                        ("vec2", ScalarType::U32) => Ok(LocalType::UVec2),
                        ("vec2", ScalarType::F32) => Ok(LocalType::Vec2),
                        ("vec3", ScalarType::U32) => Ok(LocalType::UVec3),
                        ("vec3", ScalarType::F32) => Ok(LocalType::Vec3),
                        ("vec4", ScalarType::F32) => Ok(LocalType::Vec4),
                        _ => Err(
                            "wgsl vector local annotations support f32 or vec2/vec3<u32>"
                                .to_string(),
                        ),
                    }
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
                // allow @location(n) attributes on mrt fragment output structs
                while matches!(self.peek(), Some(Token::At)) {
                    self.next();
                    let _ = self.expect_ident()?;
                    if matches!(self.peek(), Some(Token::LParen)) {
                        self.skip_balanced(Token::LParen, Token::RParen)?;
                    }
                }
                let field_name = self.expect_ident()?;
                self.expect(&Token::Colon)?;
                let scalar = if matches!(self.peek(), Some(Token::Ident(t)) if t == "vec4") {
                    self.next();
                    if matches!(self.peek(), Some(Token::LAngle)) {
                        self.skip_balanced(Token::LAngle, Token::RAngle)?;
                    }
                    ScalarType::F32
                } else {
                    self.parse_scalar()?
                };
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
            workgroup_vars: &mut Vec<WorkgroupVar>,
            bindings: &mut Vec<BindingDecl>,
        ) -> Result<(), String> {
            if matches!(self.peek(), Some(Token::LAngle)) {
                self.next();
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
                if space == "workgroup" {
                    let container = self.expect_ident()?;
                    let (elem, len, atomic) = if container == "array" {
                        self.expect(&Token::LAngle)?;
                        let (elem, atomic) = if matches!(self.peek(), Some(Token::Ident(s)) if s == "atomic")
                        {
                            self.next();
                            self.expect(&Token::LAngle)?;
                            let inner = self.parse_scalar()?;
                            self.expect(&Token::RAngle)?;
                            if inner != ScalarType::U32 {
                                return Err("wgsl atomic supports u32 only".to_string());
                            }
                            (ScalarType::U32, true)
                        } else {
                            (self.parse_scalar()?, false)
                        };
                        self.expect(&Token::Comma)?;
                        let len = self.expect_u32()?;
                        self.expect(&Token::RAngle)?;
                        (elem, len, atomic)
                    } else if container == "atomic" {
                        self.expect(&Token::LAngle)?;
                        let inner = self.parse_scalar()?;
                        self.expect(&Token::RAngle)?;
                        if inner != ScalarType::U32 {
                            return Err("wgsl atomic supports u32 only".to_string());
                        }
                        (ScalarType::U32, 1, true)
                    } else {
                        return Err(format!(
                            "unsupported wgsl var<workgroup> container '{container}'"
                        ));
                    };
                    self.expect(&Token::Semi)?;
                    if len == 0 {
                        return Err(format!("wgsl workgroup array '{name}' length must be >= 1"));
                    }
                    if workgroup_vars.iter().any(|w| w.name == name) {
                        return Err(format!("duplicate wgsl workgroup variable '{name}'"));
                    }
                    let used_bytes = workgroup_vars
                        .iter()
                        .try_fold(0usize, |acc, w| {
                            acc.checked_add((w.len as usize).checked_mul(4)?)
                        })
                        .and_then(|acc| acc.checked_add((len as usize).checked_mul(4)?))
                        .ok_or_else(|| "wgsl workgroup storage size overflow".to_string())?;
                    if used_bytes > MAX_WORKGROUP_STORAGE_BYTES {
                        return Err(format!(
                            "wgsl workgroup storage {used_bytes} bytes exceeds {MAX_WORKGROUP_STORAGE_BYTES} byte limit"
                        ));
                    }
                    workgroup_vars.push(WorkgroupVar {
                        name,
                        elem,
                        len,
                        atomic,
                    });
                    return Ok(());
                }
                let g = group.ok_or("wgsl binding missing @group")?;
                let b = binding.ok_or("wgsl binding missing @binding")?;
                if g >= 4 {
                    return Err(format!("wgsl @group({g}) exceeds limit 4"));
                }
                if b >= MAX_SRV_SLOTS {
                    return Err(format!("wgsl @binding({b}) exceeds limit {MAX_SRV_SLOTS}"));
                }
                let container = self.expect_ident()?;
                let kind = if matches!(self.peek(), Some(Token::LAngle)) {
                    self.next();
                    let is_atomic_elem =
                        matches!(self.peek(), Some(Token::Ident(s)) if s == "atomic");
                    let elem = if is_atomic_elem {
                        self.next();
                        self.expect(&Token::LAngle)?;
                        let inner = self.parse_scalar()?;
                        self.expect_rangle()?;
                        if inner != ScalarType::U32 {
                            return Err("wgsl atomic supports u32 only".to_string());
                        }
                        ScalarType::U32
                    } else {
                        self.parse_scalar()?
                    };
                    self.expect_rangle()?;
                    match (
                        space.as_str(),
                        container.as_str(),
                        read_write,
                        is_atomic_elem,
                    ) {
                        ("storage", "array", true, true) => BindingKind::StorageAtomicU32,
                        ("storage", "atomic", true, false) if elem == ScalarType::U32 => {
                            BindingKind::StorageAtomicU32
                        }
                        ("storage", "array" | "atomic", false, true)
                        | ("storage", "atomic", false, false) => {
                            return Err("wgsl atomic storage binding requires read_write access"
                                .to_string());
                        }
                        ("storage", "array", false, false) => BindingKind::StorageRead(elem),
                        ("storage", "array", true, false) => BindingKind::StorageReadWrite(elem),
                        ("uniform", "vec4", _, false) => BindingKind::UniformVec4(elem),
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
                    BindingKind::StorageReadWrite(_) | BindingKind::StorageAtomicU32
                        if b >= MAX_UAV_SLOTS =>
                    {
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
                bindings.push(BindingDecl {
                    group: g,
                    binding: b,
                    name,
                    kind,
                });
                return Ok(());
            }

            // handle-space texture and sampler bindings
            let g = group.ok_or("wgsl texture binding missing @group")?;
            let b = binding.ok_or("wgsl texture binding missing @binding")?;
            if g >= 4 {
                return Err(format!("wgsl @group({g}) exceeds limit 4"));
            }
            let name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let container = self.expect_ident()?;
            let kind = match container.as_str() {
                "texture_2d" => {
                    self.expect(&Token::LAngle)?;
                    let elem = self.parse_scalar()?;
                    self.expect(&Token::RAngle)?;
                    if elem != ScalarType::F32 {
                        return Err("wgsl texture_2d supports f32 only".to_string());
                    }
                    if b >= MAX_SRV_SLOTS {
                        return Err(format!(
                            "wgsl texture binding {b} exceeds limit {MAX_SRV_SLOTS}"
                        ));
                    }
                    BindingKind::Texture2dF32
                }
                "texture_3d" => {
                    self.expect(&Token::LAngle)?;
                    let elem = self.parse_scalar()?;
                    self.expect(&Token::RAngle)?;
                    if elem != ScalarType::F32 {
                        return Err("wgsl texture_3d supports f32 only".to_string());
                    }
                    if b >= MAX_SRV_SLOTS {
                        return Err(format!(
                            "wgsl texture binding {b} exceeds limit {MAX_SRV_SLOTS}"
                        ));
                    }
                    BindingKind::Texture3dF32
                }
                "texture_storage_2d" => {
                    self.expect(&Token::LAngle)?;
                    let fmt = self.expect_ident()?;
                    self.expect(&Token::Comma)?;
                    let access = self.expect_ident()?;
                    self.expect(&Token::RAngle)?;
                    if fmt != "rgba8unorm" || access != "write" {
                        return Err(format!(
                            "wgsl texture_storage_2d<{fmt}, {access}> unsupported (expected rgba8unorm, write)"
                        ));
                    }
                    if b >= MAX_UAV_SLOTS {
                        return Err(format!(
                            "wgsl storage texture binding {b} exceeds limit {MAX_UAV_SLOTS}"
                        ));
                    }
                    BindingKind::StorageTexture2dRgba8Write
                }
                "texture_storage_3d" => {
                    self.expect(&Token::LAngle)?;
                    let fmt = self.expect_ident()?;
                    self.expect(&Token::Comma)?;
                    let access = self.expect_ident()?;
                    self.expect(&Token::RAngle)?;
                    if fmt != "rgba8unorm" || access != "write" {
                        return Err(format!(
                            "wgsl texture_storage_3d<{fmt}, {access}> unsupported (expected rgba8unorm, write)"
                        ));
                    }
                    if b >= MAX_UAV_SLOTS {
                        return Err(format!(
                            "wgsl storage texture binding {b} exceeds limit {MAX_UAV_SLOTS}"
                        ));
                    }
                    BindingKind::StorageTexture3dRgba8Write
                }
                "sampler" => {
                    if b >= MAX_SAMPLER_SLOTS {
                        return Err(format!(
                            "wgsl sampler binding {b} exceeds limit {MAX_SAMPLER_SLOTS}"
                        ));
                    }
                    BindingKind::Sampler
                }
                other => {
                    return Err(format!("unsupported wgsl handle binding type '{other}'"));
                }
            };
            self.expect(&Token::Semi)?;
            bindings.push(BindingDecl {
                group: g,
                binding: b,
                name,
                kind,
            });
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_compute_fn(
            &mut self,
            workgroup_size: [u32; 3],
            workgroup_vars: &[WorkgroupVar],
            bindings: &[BindingDecl],
        ) -> Result<ComputeKernel, String> {
            let entry_point = self.expect_ident()?;
            self.expect(&Token::LParen)?;
            let mut gid_param: Option<String> = None;
            let mut lid_param: Option<String> = None;
            let mut lidx_param: Option<String> = None;
            let mut wid_param: Option<String> = None;
            while !matches!(self.peek(), Some(Token::RParen) | None) {
                let mut builtin_name: Option<String> = None;
                while matches!(self.peek(), Some(Token::At)) {
                    self.next();
                    let attr = self.expect_ident()?;
                    if attr == "builtin" && matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                        builtin_name = Some(self.expect_ident()?);
                        self.expect(&Token::RParen)?;
                    } else if matches!(self.peek(), Some(Token::LParen)) {
                        self.skip_balanced(Token::LParen, Token::RParen)?;
                    }
                }
                let param = self.expect_ident()?;
                self.expect(&Token::Colon)?;
                let _ty = self.expect_ident()?;
                if matches!(self.peek(), Some(Token::LAngle)) {
                    self.skip_balanced(Token::LAngle, Token::RAngle)?;
                }
                match builtin_name.as_deref() {
                    Some("global_invocation_id") | None => gid_param = Some(param),
                    Some("local_invocation_id") => lid_param = Some(param),
                    Some("local_invocation_index") => lidx_param = Some(param),
                    Some("workgroup_id") => wid_param = Some(param),
                    Some(other) => {
                        return Err(format!("unsupported wgsl compute @builtin({other})"));
                    }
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
                lid_param,
                lidx_param,
                wid_param,
                workgroup_vars: workgroup_vars.to_vec(),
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
            let mut pos_param = None;
            if matches!(self.peek(), Some(Token::LParen)) {
                self.next();
                while !matches!(self.peek(), Some(Token::RParen) | None) {
                    let mut is_pos = false;
                    while matches!(self.peek(), Some(Token::At)) {
                        self.next();
                        let attr = self.expect_ident()?;
                        if attr == "builtin" && matches!(self.peek(), Some(Token::LParen)) {
                            self.next();
                            if self.expect_ident()? == "position" {
                                is_pos = true;
                            }
                            self.expect(&Token::RParen)?;
                        } else if matches!(self.peek(), Some(Token::LParen)) {
                            self.skip_balanced(Token::LParen, Token::RParen)?;
                        }
                    }
                    if matches!(self.peek(), Some(Token::RParen)) {
                        break;
                    }
                    let param = self.expect_ident()?;
                    self.expect(&Token::Colon)?;
                    let _ty = self.expect_ident()?;
                    if matches!(self.peek(), Some(Token::LAngle)) {
                        self.skip_balanced(Token::LAngle, Token::RAngle)?;
                    }
                    if is_pos {
                        pos_param = Some(param);
                    }
                    if matches!(self.peek(), Some(Token::Comma)) {
                        self.next();
                    }
                }
                self.expect(&Token::RParen)?;
            }
            while !matches!(self.peek(), Some(Token::LBrace) | None) {
                self.next();
            }
            self.expect(&Token::LBrace)?;
            let mut colors = vec![[1.0f32, 1.0, 1.0, 1.0]];
            let mut uniform_color_binding = None;
            let mut stmts = Vec::new();
            while !matches!(self.peek(), Some(Token::RBrace) | None) {
                if matches!(self.peek(), Some(Token::Ident(s)) if s == "return") {
                    self.next();
                    if matches!(self.peek(), Some(Token::Ident(s)) if s == "vec4") {
                        colors = vec![self.parse_vec4_literal()?];
                    } else if let Some(Token::Ident(name)) = self.peek().cloned() {
                        self.next();
                        if matches!(self.peek(), Some(Token::LParen)) {
                            // mrt struct constructor return: FragOut(vec4(...), vec4(...), ...)
                            self.next();
                            let mut mrt_colors = Vec::new();
                            while !matches!(self.peek(), Some(Token::RParen) | None) {
                                if mrt_colors.len() >= 4 {
                                    return Err(
                                        "wgsl mrt fragment output exceeds 4 targets".to_string()
                                    );
                                }
                                mrt_colors.push(self.parse_vec4_literal()?);
                                if matches!(self.peek(), Some(Token::Comma)) {
                                    self.next();
                                } else {
                                    break;
                                }
                            }
                            self.expect(&Token::RParen)?;
                            if mrt_colors.is_empty() {
                                return Err(
                                    "wgsl mrt fragment output must have at least one target"
                                        .to_string(),
                                );
                            }
                            colors = mrt_colors;
                        } else if let Some(decl) = bindings.iter().find(|d| d.name == name) {
                            uniform_color_binding = Some((decl.group, decl.binding));
                        }
                    }
                    if matches!(self.peek(), Some(Token::Semi)) {
                        self.next();
                    }
                } else {
                    stmts.push(self.parse_stmt()?);
                }
            }
            self.expect(&Token::RBrace)?;
            Ok(ParsedFragmentFn {
                entry,
                colors,
                uniform_color_binding,
                pos_param,
                stmts,
            })
        }

        fn parse_vec4_literal(&mut self) -> Result<[f32; 4], String> {
            let ident = self.expect_ident()?;
            if ident != "vec4" {
                return Err(format!(
                    "expected vec4 literal in fragment return, got '{ident}'"
                ));
            }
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
            Ok([r, g, b, a])
        }

        fn parse_module(mut self) -> Result<ParsedModule, String> {
            let mut structs = Vec::new();
            let mut workgroup_vars = Vec::new();
            let mut bindings = Vec::new();
            let mut compute: Option<ComputeKernel> = None;
            let mut vertex_entry: Option<String> = None;
            let mut fragment_entry: Option<String> = None;
            let mut solid_colors: Option<Vec<[f32; 4]>> = None;
            let mut uniform_color_binding: Option<(u32, u32)> = None;
            let mut frag_pos_param: Option<String> = None;
            let mut frag_stmts: Vec<Stmt> = Vec::new();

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
                        self.parse_var_decl(
                            group,
                            binding,
                            &structs,
                            &mut workgroup_vars,
                            &mut bindings,
                        )?;
                    }
                    "fn" if is_compute => {
                        compute = Some(self.parse_compute_fn(
                            workgroup_size,
                            &workgroup_vars,
                            &bindings,
                        )?);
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
                        solid_colors = Some(parsed.colors);
                        if parsed.uniform_color_binding.is_some() {
                            uniform_color_binding = parsed.uniform_color_binding;
                        }
                        frag_pos_param = parsed.pos_param;
                        frag_stmts = parsed.stmts;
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
                    colors: solid_colors.unwrap_or_else(|| vec![[1.0, 1.0, 1.0, 1.0]]),
                    uniform_binding: uniform_color_binding,
                    pos_param: frag_pos_param,
                    bindings,
                    stmts: frag_stmts,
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
        fn parse_atomic_target(&mut self) -> Result<AtomicTarget, String> {
            if matches!(self.peek(), Some(Token::Amp)) {
                self.next();
            }
            let base = self.expect_ident()?;
            let index = if matches!(self.peek(), Some(Token::LBracket)) {
                self.next();
                let idx = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                Some(Box::new(idx))
            } else {
                None
            };
            Ok(AtomicTarget { base, index })
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn parse_atomic_stmt(
            &mut self,
            op: AtomicOp,
            bind_let: Option<String>,
            assign_var: Option<String>,
            expect_semi: bool,
        ) -> Result<Stmt, String> {
            self.expect(&Token::LParen)?;
            let target = self.parse_atomic_target()?;
            self.expect(&Token::Comma)?;
            let arg0 = self.parse_expr()?;
            let arg1 = if op == AtomicOp::CompareExchangeWeak {
                self.expect(&Token::Comma)?;
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(&Token::RParen)?;
            if expect_semi {
                self.expect(&Token::Semi)?;
            }
            if op == AtomicOp::Store && (bind_let.is_some() || assign_var.is_some()) {
                return Err("wgsl atomicStore does not return a value".to_string());
            }
            Ok(Stmt::Atomic(Box::new(AtomicStmt {
                op,
                target,
                arg0,
                arg1,
                bind_let,
                assign_var,
            })))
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
            if let Some(Token::Ident(fn_name)) = self.peek().cloned()
                && let Some(op) = AtomicOp::parse(&fn_name)
                && matches!(self.tokens.get(self.pos + 1), Some(Token::LParen))
            {
                self.next();
                return self.parse_atomic_stmt(op, Some(name), None, expect_semi);
            }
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
                    if matches!(other, Some(Token::Eq))
                        && let Some(Token::Ident(fn_name)) = self.peek().cloned()
                        && let Some(op) = AtomicOp::parse(&fn_name)
                        && matches!(self.tokens.get(self.pos + 1), Some(Token::LParen))
                    {
                        self.next();
                        return self.parse_atomic_stmt(op, None, Some(name), expect_semi);
                    }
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
                Some(Token::Ident(ref kw)) if kw == "workgroupBarrier" => {
                    self.next();
                    self.expect(&Token::LParen)?;
                    self.expect(&Token::RParen)?;
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::WorkgroupBarrier)
                }
                Some(Token::Ident(ref kw)) if kw == "storageBarrier" => {
                    self.next();
                    self.expect(&Token::LParen)?;
                    self.expect(&Token::RParen)?;
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::StorageBarrier)
                }
                Some(Token::Ident(ref kw)) if AtomicOp::parse(kw).is_some() => {
                    let op = AtomicOp::parse(kw).unwrap();
                    self.next();
                    self.parse_atomic_stmt(op, None, None, true)
                }
                Some(Token::Ident(ref kw)) if kw == "textureStore" => {
                    self.next();
                    self.expect(&Token::LParen)?;
                    let texture = self.expect_ident()?;
                    self.expect(&Token::Comma)?;
                    let coords = self.parse_expr()?;
                    self.expect(&Token::Comma)?;
                    let value = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    self.expect(&Token::Semi)?;
                    Ok(Stmt::TextureStore(Box::new(TextureStoreStmt {
                        texture,
                        coords,
                        value,
                    })))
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
                    } else if name == "textureDimensions"
                        && matches!(self.peek(), Some(Token::LParen))
                    {
                        self.next();
                        let target = self.expect_ident()?;
                        let level = if matches!(self.peek(), Some(Token::Comma)) {
                            self.next();
                            Some(Box::new(self.parse_expr()?))
                        } else {
                            None
                        };
                        self.expect(&Token::RParen)?;
                        Expr::TextureDimensions {
                            texture: target,
                            level,
                        }
                    } else if name == "textureLoad" && matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                        let texture = self.expect_ident()?;
                        self.expect(&Token::Comma)?;
                        let coords = self.parse_expr()?;
                        let level = if matches!(self.peek(), Some(Token::Comma)) {
                            self.next();
                            self.parse_expr()?
                        } else {
                            Expr::U32(0)
                        };
                        self.expect(&Token::RParen)?;
                        Expr::TextureLoad {
                            texture,
                            coords: Box::new(coords),
                            level: Box::new(level),
                        }
                    } else if name == "textureSampleLevel"
                        && matches!(self.peek(), Some(Token::LParen))
                    {
                        self.next();
                        let texture = self.expect_ident()?;
                        self.expect(&Token::Comma)?;
                        let sampler = self.expect_ident()?;
                        self.expect(&Token::Comma)?;
                        let coords = self.parse_expr()?;
                        self.expect(&Token::Comma)?;
                        let level = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        Expr::TextureSampleLevel {
                            texture,
                            sampler,
                            coords: Box::new(coords),
                            level: Box::new(level),
                        }
                    } else if name == "atomicLoad" && matches!(self.peek(), Some(Token::LParen)) {
                        self.next();
                        let target = self.parse_atomic_target()?;
                        self.expect(&Token::RParen)?;
                        Expr::AtomicLoad(target)
                    } else if (name == "u32" || name == "f32" || name == "i32")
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
                    } else if let Some(mut func) = BuiltinFn::parse(&name)
                        && (matches!(self.peek(), Some(Token::LParen))
                            || (matches!(
                                func,
                                BuiltinFn::Vec2 | BuiltinFn::Vec3 | BuiltinFn::Vec4
                            ) && matches!(self.peek(), Some(Token::LAngle))))
                    {
                        if matches!(self.peek(), Some(Token::LAngle)) {
                            self.next();
                            let elem = self.parse_scalar()?;
                            self.expect(&Token::RAngle)?;
                            if func == BuiltinFn::Vec2 && elem == ScalarType::U32 {
                                func = BuiltinFn::Vec2u;
                            } else if func == BuiltinFn::Vec3 && elem == ScalarType::U32 {
                                func = BuiltinFn::Vec3u;
                            }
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
        out.push_str("struct _w_atomic_cas_u32 { uint old_value; bool exchanged; };\n");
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
        for wvar in &kernel.workgroup_vars {
            let hlsl_ty = if wvar.elem == ScalarType::F32 {
                "float"
            } else {
                "uint"
            };
            let _ = writeln!(
                out,
                "groupshared {hlsl_ty} {}[{}];",
                hlsl_ident(&wvar.name),
                wvar.len
            );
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
                BindingKind::StorageReadWrite(_) | BindingKind::StorageAtomicU32 => {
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
                BindingKind::Texture2dF32 => {
                    if decl.binding >= MAX_SRV_SLOTS {
                        return Err(format!(
                            "texture binding {} exceeds d3d11 srv slot limit {MAX_SRV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "Texture2D<float4> {ident} : register(t{});",
                        decl.binding
                    );
                }
                BindingKind::Texture3dF32 => {
                    if decl.binding >= MAX_SRV_SLOTS {
                        return Err(format!(
                            "texture binding {} exceeds d3d11 srv slot limit {MAX_SRV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "Texture3D<float4> {ident} : register(t{});",
                        decl.binding
                    );
                }
                BindingKind::StorageTexture2dRgba8Write => {
                    if decl.binding >= MAX_UAV_SLOTS {
                        return Err(format!(
                            "storage texture binding {} exceeds d3d11 uav slot limit {MAX_UAV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "RWTexture2D<unorm float4> {ident} : register(u{});",
                        decl.binding
                    );
                }
                BindingKind::StorageTexture3dRgba8Write => {
                    if decl.binding >= MAX_UAV_SLOTS {
                        return Err(format!(
                            "storage texture binding {} exceeds d3d11 uav slot limit {MAX_UAV_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(
                        out,
                        "RWTexture3D<unorm float4> {ident} : register(u{});",
                        decl.binding
                    );
                }
                BindingKind::Sampler => {
                    if decl.binding >= MAX_SAMPLER_SLOTS {
                        return Err(format!(
                            "sampler binding {} exceeds d3d11 sampler slot limit {MAX_SAMPLER_SLOTS}",
                            decl.binding
                        ));
                    }
                    let _ = writeln!(out, "SamplerState {ident} : register(s{});", decl.binding);
                }
            }
        }
        let mut sig_params: Vec<String> = Vec::new();
        if let Some(p) = &kernel.gid_param {
            sig_params.push(format!("uint3 {} : SV_DispatchThreadID", hlsl_ident(p)));
        }
        if let Some(p) = &kernel.lid_param {
            sig_params.push(format!("uint3 {} : SV_GroupThreadID", hlsl_ident(p)));
        }
        if let Some(p) = &kernel.lidx_param {
            sig_params.push(format!("uint {} : SV_GroupIndex", hlsl_ident(p)));
        } else if !kernel.workgroup_vars.is_empty() {
            sig_params.push("uint _wg_lidx : SV_GroupIndex".to_string());
        }
        if let Some(p) = &kernel.wid_param {
            sig_params.push(format!("uint3 {} : SV_GroupID", hlsl_ident(p)));
        }
        let _ = writeln!(
            out,
            "[numthreads({}, {}, {})]",
            kernel.workgroup_size[0], kernel.workgroup_size[1], kernel.workgroup_size[2]
        );
        let _ = writeln!(
            out,
            "void {}({}) {{",
            kernel.entry_point,
            sig_params.join(", ")
        );
        if !kernel.workgroup_vars.is_empty() {
            let lidx_ident = kernel
                .lidx_param
                .as_deref()
                .map(hlsl_ident)
                .unwrap_or_else(|| "_wg_lidx".to_string());
            let wg_threads = kernel.workgroup_size[0]
                .saturating_mul(kernel.workgroup_size[1])
                .saturating_mul(kernel.workgroup_size[2])
                .max(1);
            // zero-initialize groupshared storage to match wgsl var<workgroup> semantics and fxc analysis
            for wvar in &kernel.workgroup_vars {
                let ident = hlsl_ident(&wvar.name);
                let zero = if wvar.elem == ScalarType::F32 {
                    "0.0f"
                } else {
                    "0u"
                };
                let _ = writeln!(
                    out,
                    "    for (uint _zi = {lidx_ident}; _zi < {}u; _zi += {wg_threads}u) {{ {ident}[_zi] = {zero}; }}",
                    wvar.len
                );
            }
            out.push_str("    GroupMemoryBarrierWithGroupSync();\n");
        }
        for decl in &kernel.bindings {
            let ident = hlsl_ident(&decl.name);
            match decl.kind {
                BindingKind::StorageRead(_)
                | BindingKind::StorageReadWrite(_)
                | BindingKind::StorageAtomicU32 => {
                    let _ = writeln!(
                        out,
                        "    uint _len_{}; {ident}.GetDimensions(_len_{}); _len_{} /= 4u;",
                        decl.name, decl.name, decl.name
                    );
                }
                BindingKind::Texture2dF32 | BindingKind::StorageTexture2dRgba8Write => {
                    let _ = writeln!(
                        out,
                        "    uint2 _dim_{}; {ident}.GetDimensions(_dim_{}.x, _dim_{}.y);",
                        decl.name, decl.name, decl.name
                    );
                }
                BindingKind::Texture3dF32 | BindingKind::StorageTexture3dRgba8Write => {
                    let _ = writeln!(
                        out,
                        "    uint3 _dim_{}; {ident}.GetDimensions(_dim_{}.x, _dim_{}.y, _dim_{}.z);",
                        decl.name, decl.name, decl.name, decl.name
                    );
                }
                _ => {}
            }
        }
        let mut locals = std::collections::HashMap::new();
        for stmt in &kernel.body {
            emit_stmt(
                stmt,
                &kernel.bindings,
                &kernel.workgroup_vars,
                &mut locals,
                &mut out,
                1,
            )?;
        }
        out.push_str("}\n");
        Ok(out)
    }

    #[cfg(target_os = "windows")]
    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn lower_fragment_to_hlsl(
        colors: &[[f32; 4]],
        target_count: usize,
        uniform_binding: Option<(u32, u32)>,
        pos_param: Option<&str>,
        bindings: &[BindingDecl],
        stmts: &[Stmt],
    ) -> Result<(String, Vec<(u32, u32)>), String> {
        use std::fmt::Write;
        let out_targets = target_count.clamp(1, 4);
        let mut out = String::new();
        out.push_str("struct _w_atomic_cas_u32 { uint old_value; bool exchanged; };\n");
        let mut uav_bindings: Vec<(u32, u32)> = Vec::new();
        let mut next_uav_slot = out_targets as u32;
        for decl in bindings {
            if matches!(
                decl.kind,
                BindingKind::StorageAtomicU32 | BindingKind::StorageReadWrite(_)
            ) {
                // d3d11 pixel shader uavs share output slots with rtvs so uavs start after rtvs
                if next_uav_slot >= MAX_UAV_SLOTS {
                    return Err(format!(
                        "fragment shader uav count exceeds d3d11 limit {}",
                        MAX_UAV_SLOTS.saturating_sub(out_targets as u32)
                    ));
                }
                let _ = writeln!(
                    out,
                    "RWByteAddressBuffer {} : register(u{next_uav_slot});",
                    hlsl_ident(&decl.name)
                );
                uav_bindings.push((decl.group, decl.binding));
                next_uav_slot += 1;
            }
        }
        if let Some((_, bind)) = uniform_binding {
            if bind >= MAX_CB_SLOTS {
                return Err(format!(
                    "render uniform binding {bind} exceeds d3d11 cb slot limit {MAX_CB_SLOTS}"
                ));
            }
            let _ = writeln!(out, "cbuffer _u : register(b{bind}) {{ float4 u_color; }};");
        }
        out.push_str("struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n");
        if out_targets > 1 {
            out.push_str("struct PSOut {\n");
            for t in 0..out_targets {
                let _ = writeln!(out, "    float4 c{t} : SV_Target{t};");
            }
            out.push_str("};\n");
            out.push_str("[earlydepthstencil]\n");
            out.push_str("PSOut ps_main(VSOut i) {\n");
        } else {
            out.push_str("[earlydepthstencil]\n");
            out.push_str("float4 ps_main(VSOut i) : SV_Target0 {\n");
        }
        let mut locals = std::collections::HashMap::new();
        if let Some(pos) = pos_param {
            let _ = writeln!(out, "    float4 {} = i.pos;", hlsl_ident(pos));
            locals.insert(pos.to_string(), LocalType::Vec4);
        }
        for decl in bindings {
            if matches!(
                decl.kind,
                BindingKind::StorageAtomicU32 | BindingKind::StorageReadWrite(_)
            ) {
                let ident = hlsl_ident(&decl.name);
                let _ = writeln!(
                    out,
                    "    uint _len_{}; {ident}.GetDimensions(_len_{}); _len_{} /= 4u;",
                    decl.name, decl.name, decl.name
                );
            }
        }
        for stmt in stmts {
            emit_stmt(stmt, bindings, &[], &mut locals, &mut out, 1)?;
        }
        if out_targets > 1 {
            out.push_str("    PSOut _o;\n");
            for t in 0..out_targets {
                if uniform_binding.is_some() {
                    let _ = writeln!(out, "    _o.c{t} = u_color;");
                } else {
                    let c = colors
                        .get(t)
                        .or_else(|| colors.first())
                        .copied()
                        .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                    let _ = writeln!(
                        out,
                        "    _o.c{t} = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);",
                        c[0], c[1], c[2], c[3]
                    );
                }
            }
            out.push_str("    return _o;\n}\n");
        } else if uniform_binding.is_some() {
            out.push_str("    return u_color;\n}\n");
        } else {
            let color = colors.first().copied().unwrap_or([1.0, 1.0, 1.0, 1.0]);
            let _ = writeln!(
                out,
                "    return float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);\n}}",
                color[0], color[1], color[2], color[3]
            );
        }
        Ok((out, uav_bindings))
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
                BindingKind::StorageAtomicU32 => Some(ScalarType::U32),
                BindingKind::UniformStruct(_)
                | BindingKind::Texture2dF32
                | BindingKind::Texture3dF32
                | BindingKind::StorageTexture2dRgba8Write
                | BindingKind::StorageTexture3dRgba8Write
                | BindingKind::Sampler => None,
            })
    }

    #[cfg(target_os = "windows")]
    fn is_texture_3d(bindings: &[BindingDecl], name: &str) -> bool {
        bindings.iter().any(|d| {
            d.name == name
                && matches!(
                    d.kind,
                    BindingKind::Texture3dF32 | BindingKind::StorageTexture3dRgba8Write
                )
        })
    }

    #[cfg(target_os = "windows")]
    fn workgroup_var<'a>(vars: &'a [WorkgroupVar], name: &str) -> Option<&'a WorkgroupVar> {
        vars.iter().find(|v| v.name == name)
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
        workgroup_vars: &[WorkgroupVar],
        locals: &std::collections::HashMap<String, LocalType>,
    ) -> LocalType {
        match expr {
            Expr::F32(_) => LocalType::F32,
            Expr::U32(_) | Expr::ArrayLength(_) | Expr::AtomicLoad(_) => LocalType::U32,
            Expr::TextureDimensions { texture, .. } => {
                if is_texture_3d(bindings, texture) {
                    LocalType::UVec3
                } else {
                    LocalType::UVec2
                }
            }
            Expr::TextureLoad { .. } | Expr::TextureSampleLevel { .. } => LocalType::Vec4,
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
                            LocalType::UVec2 | LocalType::UVec3 => LocalType::U32,
                            LocalType::AtomicCompareResult => {
                                if field == "exchanged" {
                                    LocalType::Bool
                                } else {
                                    LocalType::U32
                                }
                            }
                            other => *other,
                        };
                    }
                    LocalType::U32
                } else {
                    match infer_expr_type(base, bindings, workgroup_vars, locals) {
                        LocalType::UVec2 | LocalType::UVec3 => LocalType::U32,
                        LocalType::AtomicCompareResult => {
                            if field == "exchanged" {
                                LocalType::Bool
                            } else {
                                LocalType::U32
                            }
                        }
                        _ => LocalType::F32,
                    }
                }
            }
            Expr::Index { array, .. } => {
                if let Some(wv) = workgroup_var(workgroup_vars, array) {
                    return if wv.elem == ScalarType::F32 {
                        LocalType::F32
                    } else {
                        LocalType::U32
                    };
                }
                match binding_scalar(bindings, array) {
                    Some(ScalarType::F32) => LocalType::F32,
                    _ => LocalType::U32,
                }
            }
            Expr::Cast { ty, .. } => match ty {
                ScalarType::F32 => LocalType::F32,
                ScalarType::U32 => LocalType::U32,
            },
            Expr::Call { func, args } => match func {
                BuiltinFn::Vec2 => LocalType::Vec2,
                BuiltinFn::Vec2u => LocalType::UVec2,
                BuiltinFn::Vec3 => LocalType::Vec3,
                BuiltinFn::Vec3u => LocalType::UVec3,
                BuiltinFn::Vec4 => LocalType::Vec4,
                BuiltinFn::Dot | BuiltinFn::Length => LocalType::F32,
                BuiltinFn::Abs | BuiltinFn::Min | BuiltinFn::Max | BuiltinFn::Clamp => args
                    .first()
                    .map(|a| infer_expr_type(a, bindings, workgroup_vars, locals))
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
                | BuiltinFn::Pow => match args
                    .first()
                    .map(|a| infer_expr_type(a, bindings, workgroup_vars, locals))
                {
                    Some(v @ (LocalType::Vec2 | LocalType::Vec3 | LocalType::Vec4)) => v,
                    _ => LocalType::F32,
                },
            },
            Expr::Unary { op, expr } => match op {
                UnaryOp::Not => LocalType::Bool,
                _ => infer_expr_type(expr, bindings, workgroup_vars, locals),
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
                    let lt = infer_expr_type(lhs, bindings, workgroup_vars, locals);
                    let rt = infer_expr_type(rhs, bindings, workgroup_vars, locals);
                    match (lt, rt) {
                        (LocalType::Vec4, _) | (_, LocalType::Vec4) => LocalType::Vec4,
                        (LocalType::Vec3, _) | (_, LocalType::Vec3) => LocalType::Vec3,
                        (LocalType::Vec2, _) | (_, LocalType::Vec2) => LocalType::Vec2,
                        (LocalType::UVec3, _) | (_, LocalType::UVec3) => LocalType::UVec3,
                        (LocalType::UVec2, _) | (_, LocalType::UVec2) => LocalType::UVec2,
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
            LocalType::UVec2 => "uint2",
            LocalType::Vec3 => "float3",
            LocalType::UVec3 => "uint3",
            LocalType::Vec4 => "float4",
            LocalType::AtomicCompareResult => "_w_atomic_cas_u32",
        }
    }

    #[cfg(target_os = "windows")]
    fn emit_expr(
        expr: &Expr,
        bindings: &[BindingDecl],
        workgroup_vars: &[WorkgroupVar],
    ) -> Result<String, String> {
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
                other => format!("({}).{field}", emit_expr(other, bindings, workgroup_vars)?),
            },
            Expr::ArrayLength(name) => format!("_len_{name}"),
            Expr::TextureDimensions { texture, level } => match level {
                None => format!("_dim_{texture}"),
                Some(lvl) => {
                    let l = emit_expr(lvl, bindings, workgroup_vars)?;
                    if is_texture_3d(bindings, texture) {
                        format!(
                            "uint3(max(1u, _dim_{texture}.x >> (uint)({l})), max(1u, _dim_{texture}.y >> (uint)({l})), max(1u, _dim_{texture}.z >> (uint)({l})))"
                        )
                    } else {
                        format!(
                            "uint2(max(1u, _dim_{texture}.x >> (uint)({l})), max(1u, _dim_{texture}.y >> (uint)({l})))"
                        )
                    }
                }
            },
            Expr::TextureLoad {
                texture,
                coords,
                level,
            } => {
                let c = emit_expr(coords, bindings, workgroup_vars)?;
                let l = emit_expr(level, bindings, workgroup_vars)?;
                let ident = hlsl_ident(texture);
                if is_texture_3d(bindings, texture) {
                    format!(
                        "{ident}.Load(int4((int)(({c}).x), (int)(({c}).y), (int)(({c}).z), (int)({l})))"
                    )
                } else {
                    format!("{ident}.Load(int3((int)(({c}).x), (int)(({c}).y), (int)({l})))")
                }
            }
            Expr::TextureSampleLevel {
                texture,
                sampler,
                coords,
                level,
            } => {
                let c = emit_expr(coords, bindings, workgroup_vars)?;
                let l = emit_expr(level, bindings, workgroup_vars)?;
                let tex_id = hlsl_ident(texture);
                let samp_id = hlsl_ident(sampler);
                if is_texture_3d(bindings, texture) {
                    format!(
                        "{tex_id}.SampleLevel({samp_id}, float3((float)(({c}).x), (float)(({c}).y), (float)(({c}).z)), (float)({l}))"
                    )
                } else {
                    format!(
                        "{tex_id}.SampleLevel({samp_id}, float2((float)(({c}).x), (float)(({c}).y)), (float)({l}))"
                    )
                }
            }
            Expr::AtomicLoad(target) => {
                let idx = match &target.index {
                    Some(e) => emit_expr(e, bindings, workgroup_vars)?,
                    None => "0u".to_string(),
                };
                let ident = hlsl_ident(&target.base);
                if let Some(wv) = workgroup_var(workgroup_vars, &target.base) {
                    format!(
                        "(((uint)({idx}) < {}u) ? {ident}[(uint)({idx})] : 0u)",
                        wv.len
                    )
                } else {
                    format!("{ident}.Load((uint)({idx}) * 4u)")
                }
            }
            Expr::Index { array, index } => {
                let idx = emit_expr(index, bindings, workgroup_vars)?;
                let ident = hlsl_ident(array);
                if let Some(wv) = workgroup_var(workgroup_vars, array) {
                    let zero = if wv.elem == ScalarType::F32 {
                        "0.0f"
                    } else {
                        "0u"
                    };
                    format!(
                        "(((uint)({idx}) < {}u) ? {ident}[(uint)({idx})] : {zero})",
                        wv.len
                    )
                } else {
                    match binding_scalar(bindings, array) {
                        Some(ScalarType::F32) => format!("asfloat({ident}.Load(({idx}) * 4u))"),
                        _ => format!("{ident}.Load(({idx}) * 4u)"),
                    }
                }
            }
            Expr::Cast { ty, expr } => {
                let inner = emit_expr(expr, bindings, workgroup_vars)?;
                match ty {
                    ScalarType::U32 => format!("((uint)({inner}))"),
                    ScalarType::F32 => format!("((float)({inner}))"),
                }
            }
            Expr::Call { func, args } => {
                let mut parts = Vec::with_capacity(args.len());
                for a in args {
                    parts.push(emit_expr(a, bindings, workgroup_vars)?);
                }
                if matches!(
                    func,
                    BuiltinFn::Vec2
                        | BuiltinFn::Vec2u
                        | BuiltinFn::Vec3
                        | BuiltinFn::Vec3u
                        | BuiltinFn::Vec4
                ) && parts.len() == 1
                {
                    let ty = match func {
                        BuiltinFn::Vec2 => "float2",
                        BuiltinFn::Vec2u => "uint2",
                        BuiltinFn::Vec3 => "float3",
                        BuiltinFn::Vec3u => "uint3",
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
                        BuiltinFn::Vec2u => "uint2",
                        BuiltinFn::Vec3 => "float3",
                        BuiltinFn::Vec3u => "uint3",
                        BuiltinFn::Vec4 => "float4",
                    };
                    format!("{name}({})", parts.join(", "))
                }
            }
            Expr::Unary { op, expr } => {
                let inner = emit_expr(expr, bindings, workgroup_vars)?;
                let sym = match op {
                    UnaryOp::Neg => "-",
                    UnaryOp::Not => "!",
                    UnaryOp::BitNot => "~",
                };
                format!("({sym}({inner}))")
            }
            Expr::Binary { op, lhs, rhs } => {
                let l = emit_expr(lhs, bindings, workgroup_vars)?;
                let r = emit_expr(rhs, bindings, workgroup_vars)?;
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
    fn emit_for_update(
        stmt: &Stmt,
        bindings: &[BindingDecl],
        workgroup_vars: &[WorkgroupVar],
    ) -> Result<String, String> {
        match stmt {
            Stmt::AssignVar { name, value } => {
                let rhs = emit_expr(value, bindings, workgroup_vars)?;
                Ok(format!("{} = {rhs}", hlsl_ident(name)))
            }
            _ => Err("wgsl for-loop update must be a variable assignment".to_string()),
        }
    }

    #[cfg(target_os = "windows")]
    #[cfg_attr(debug_assertions, inline(never))]
    fn emit_atomic_stmt(
        astmt: &AtomicStmt,
        bindings: &[BindingDecl],
        workgroup_vars: &[WorkgroupVar],
        locals: &mut std::collections::HashMap<String, LocalType>,
        out: &mut String,
        indent: usize,
    ) -> Result<(), String> {
        use std::fmt::Write;
        let pad = "    ".repeat(indent);
        let idx = match &astmt.target.index {
            Some(e) => emit_expr(e, bindings, workgroup_vars)?,
            None => "0u".to_string(),
        };
        let a0 = emit_expr(&astmt.arg0, bindings, workgroup_vars)?;
        let a1 = match &astmt.arg1 {
            Some(e) => Some(emit_expr(e, bindings, workgroup_vars)?),
            None => None,
        };
        let ident = hlsl_ident(&astmt.target.base);
        let wg_len = workgroup_var(workgroup_vars, &astmt.target.base).map(|w| w.len);
        if wg_len.is_none()
            && !bindings.iter().any(|b| {
                b.name == astmt.target.base
                    && matches!(
                        b.kind,
                        BindingKind::StorageAtomicU32
                            | BindingKind::StorageReadWrite(ScalarType::U32)
                    )
            })
        {
            return Err(format!(
                "wgsl atomic target '{}' must be an atomic storage or workgroup variable",
                astmt.target.base
            ));
        }
        let result_ty = if astmt.op == AtomicOp::CompareExchangeWeak {
            LocalType::AtomicCompareResult
        } else {
            LocalType::U32
        };
        if let Some(name) = &astmt.bind_let {
            locals.insert(name.clone(), result_ty);
            let hlsl_ty = hlsl_type_name(result_ty);
            let _ = writeln!(out, "{pad}{hlsl_ty} {};", hlsl_ident(name));
        }
        let target_lhs = astmt
            .bind_let
            .as_deref()
            .or(astmt.assign_var.as_deref())
            .map(hlsl_ident);
        let _ = writeln!(out, "{pad}{{");
        let ip = "    ".repeat(indent + 1);
        let _ = writeln!(out, "{ip}uint _a_idx = (uint)({idx});");
        let _ = writeln!(out, "{ip}uint _a_v0 = (uint)({a0});");
        let _ = writeln!(out, "{ip}uint _a_old = 0u;");
        if astmt.op == AtomicOp::CompareExchangeWeak {
            let v1 = a1.as_deref().unwrap_or("0u");
            let _ = writeln!(out, "{ip}uint _a_v1 = (uint)({v1});");
            if let Some(len) = wg_len {
                let _ = writeln!(
                    out,
                    "{ip}if (_a_idx < {len}u) {{ InterlockedCompareExchange({ident}[_a_idx], _a_v0, _a_v1, _a_old); }}"
                );
            } else {
                let _ = writeln!(
                    out,
                    "{ip}{ident}.InterlockedCompareExchange(_a_idx * 4u, _a_v0, _a_v1, _a_old);"
                );
            }
            if let Some(lhs) = target_lhs {
                let _ = writeln!(out, "{ip}{lhs}.old_value = _a_old;");
                let _ = writeln!(out, "{ip}{lhs}.exchanged = (_a_old == _a_v0);");
            }
        } else {
            let (fn_name, rhs_arg) = match astmt.op {
                AtomicOp::Store | AtomicOp::Exchange => ("InterlockedExchange", "_a_v0"),
                AtomicOp::Add => ("InterlockedAdd", "_a_v0"),
                AtomicOp::Sub => ("InterlockedAdd", "(0u - _a_v0)"),
                AtomicOp::Min => ("InterlockedMin", "_a_v0"),
                AtomicOp::Max => ("InterlockedMax", "_a_v0"),
                AtomicOp::And => ("InterlockedAnd", "_a_v0"),
                AtomicOp::Or => ("InterlockedOr", "_a_v0"),
                AtomicOp::Xor => ("InterlockedXor", "_a_v0"),
                AtomicOp::CompareExchangeWeak => unreachable!(),
            };
            if let Some(len) = wg_len {
                if astmt.op == AtomicOp::Store {
                    let _ = writeln!(
                        out,
                        "{ip}if (_a_idx < {len}u) {{ {ident}[_a_idx] = _a_v0; }}"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "{ip}if (_a_idx < {len}u) {{ {fn_name}({ident}[_a_idx], {rhs_arg}, _a_old); }}"
                    );
                }
            } else {
                let _ = writeln!(
                    out,
                    "{ip}{ident}.{fn_name}(_a_idx * 4u, {rhs_arg}, _a_old);"
                );
            }
            if let Some(lhs) = target_lhs {
                let _ = writeln!(out, "{ip}{lhs} = _a_old;");
            }
        }
        let _ = writeln!(out, "{pad}}}");
        Ok(())
    }

    #[cfg(target_os = "windows")]
    fn emit_stmt(
        stmt: &Stmt,
        bindings: &[BindingDecl],
        workgroup_vars: &[WorkgroupVar],
        locals: &mut std::collections::HashMap<String, LocalType>,
        out: &mut String,
        indent: usize,
    ) -> Result<(), String> {
        use std::fmt::Write;
        let pad = "    ".repeat(indent);
        match stmt {
            Stmt::Let { name, ty, value } => {
                let inferred =
                    ty.unwrap_or_else(|| infer_expr_type(value, bindings, workgroup_vars, locals));
                let rhs = emit_expr(value, bindings, workgroup_vars)?;
                locals.insert(name.clone(), inferred);
                let hlsl_ty = hlsl_type_name(inferred);
                let _ = writeln!(out, "{pad}{hlsl_ty} {} = {rhs};", hlsl_ident(name));
            }
            Stmt::AssignVar { name, value } => {
                let rhs = emit_expr(value, bindings, workgroup_vars)?;
                let _ = writeln!(out, "{pad}{} = {rhs};", hlsl_ident(name));
            }
            Stmt::StoreIndex(store) => {
                let idx = emit_expr(&store.index, bindings, workgroup_vars)?;
                let rhs = emit_expr(&store.value, bindings, workgroup_vars)?;
                let ident = hlsl_ident(&store.array);
                if let Some(wv) = workgroup_var(workgroup_vars, &store.array) {
                    let cast = if wv.elem == ScalarType::F32 {
                        "float"
                    } else {
                        "uint"
                    };
                    let _ = writeln!(
                        out,
                        "{pad}if ((uint)({idx}) < {}u) {{ {ident}[(uint)({idx})] = ({cast})({rhs}); }}",
                        wv.len
                    );
                } else {
                    match binding_scalar(bindings, &store.array) {
                        Some(ScalarType::F32) => {
                            let _ = writeln!(
                                out,
                                "{pad}{ident}.Store(({idx}) * 4u, asuint((float)({rhs})));"
                            );
                        }
                        _ => {
                            let _ =
                                writeln!(out, "{pad}{ident}.Store(({idx}) * 4u, (uint)({rhs}));");
                        }
                    }
                }
            }
            Stmt::TextureStore(store) => {
                let c = emit_expr(&store.coords, bindings, workgroup_vars)?;
                let val = emit_expr(&store.value, bindings, workgroup_vars)?;
                let ident = hlsl_ident(&store.texture);
                if is_texture_3d(bindings, &store.texture) {
                    let _ = writeln!(
                        out,
                        "{pad}{ident}[uint3((uint)(({c}).x), (uint)(({c}).y), (uint)(({c}).z))] = ({val});"
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "{pad}{ident}[uint2((uint)(({c}).x), (uint)(({c}).y))] = ({val});"
                    );
                }
            }
            Stmt::Atomic(astmt) => {
                emit_atomic_stmt(astmt, bindings, workgroup_vars, locals, out, indent)?;
            }
            Stmt::WorkgroupBarrier => {
                let _ = writeln!(out, "{pad}GroupMemoryBarrierWithGroupSync();");
            }
            Stmt::StorageBarrier => {
                let _ = writeln!(out, "{pad}AllMemoryBarrierWithGroupSync();");
            }
            Stmt::If(if_stmt) => {
                let c = emit_expr(&if_stmt.cond, bindings, workgroup_vars)?;
                let _ = writeln!(out, "{pad}if ({c}) {{");
                let mut then_locals = locals.clone();
                for s in &if_stmt.then_body {
                    emit_stmt(
                        s,
                        bindings,
                        workgroup_vars,
                        &mut then_locals,
                        out,
                        indent + 1,
                    )?;
                }
                if if_stmt.else_body.is_empty() {
                    let _ = writeln!(out, "{pad}}}");
                } else {
                    let _ = writeln!(out, "{pad}}} else {{");
                    let mut else_locals = locals.clone();
                    for s in &if_stmt.else_body {
                        emit_stmt(
                            s,
                            bindings,
                            workgroup_vars,
                            &mut else_locals,
                            out,
                            indent + 1,
                        )?;
                    }
                    let _ = writeln!(out, "{pad}}}");
                }
            }
            Stmt::While(while_stmt) => {
                let c = emit_expr(&while_stmt.cond, bindings, workgroup_vars)?;
                let _ = writeln!(out, "{pad}while ({c}) {{");
                let mut body_locals = locals.clone();
                for s in &while_stmt.body {
                    emit_stmt(
                        s,
                        bindings,
                        workgroup_vars,
                        &mut body_locals,
                        out,
                        indent + 1,
                    )?;
                }
                let _ = writeln!(out, "{pad}}}");
            }
            Stmt::For(for_stmt) => {
                let _ = writeln!(out, "{pad}{{");
                let mut loop_locals = locals.clone();
                if let Some(init) = &for_stmt.init {
                    emit_stmt(
                        init,
                        bindings,
                        workgroup_vars,
                        &mut loop_locals,
                        out,
                        indent + 1,
                    )?;
                }
                let cond = match &for_stmt.cond {
                    Some(c) => emit_expr(c, bindings, workgroup_vars)?,
                    None => "true".to_string(),
                };
                let update = match &for_stmt.update {
                    Some(u) => emit_for_update(u, bindings, workgroup_vars)?,
                    None => String::new(),
                };
                let inner_pad = "    ".repeat(indent + 1);
                let _ = writeln!(out, "{inner_pad}for (; {cond}; {update}) {{");
                let mut body_locals = loop_locals.clone();
                for s in &for_stmt.body {
                    emit_stmt(
                        s,
                        bindings,
                        workgroup_vars,
                        &mut body_locals,
                        out,
                        indent + 2,
                    )?;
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
        UVec2([u32; 2]),
        Vec3([f32; 3]),
        UVec3([u32; 3]),
        Vec4([f32; 4]),
        AtomicCas { old_value: u32, exchanged: bool },
    }

    impl Value {
        fn as_u32(self) -> u32 {
            match self {
                Self::U32(v) => v,
                Self::F32(v) => v as u32,
                Self::Bool(b) => u32::from(b),
                Self::Vec2(v) => v[0] as u32,
                Self::UVec2(v) => v[0],
                Self::Vec3(v) => v[0] as u32,
                Self::UVec3(v) => v[0],
                Self::Vec4(v) => v[0] as u32,
                Self::AtomicCas { old_value, .. } => old_value,
            }
        }

        fn as_f32(self) -> f32 {
            match self {
                Self::U32(v) => v as f32,
                Self::F32(v) => v,
                Self::Bool(b) => f32::from(u8::from(b)),
                Self::Vec2(v) => v[0],
                Self::UVec2(v) => v[0] as f32,
                Self::Vec3(v) => v[0],
                Self::UVec3(v) => v[0] as f32,
                Self::Vec4(v) => v[0],
                Self::AtomicCas { old_value, .. } => old_value as f32,
            }
        }

        fn as_bool(self) -> bool {
            match self {
                Self::Bool(b) => b,
                Self::U32(v) => v != 0,
                Self::F32(v) => v != 0.0,
                Self::Vec2(v) => v[0] != 0.0,
                Self::UVec2(v) => v[0] != 0,
                Self::Vec3(v) => v[0] != 0.0,
                Self::UVec3(v) => v[0] != 0,
                Self::Vec4(v) => v[0] != 0.0,
                Self::AtomicCas { exchanged, .. } => exchanged,
            }
        }

        fn as_uvec2(self) -> Result<[u32; 2], String> {
            match self {
                Self::UVec2(v) => Ok(v),
                Self::Vec2(v) => Ok([v[0] as u32, v[1] as u32]),
                _ => Err("expected vec2 texture coordinates in wgsl".to_string()),
            }
        }

        fn as_uvec3(self) -> Result<[u32; 3], String> {
            match self {
                Self::UVec3(v) => Ok(v),
                Self::Vec3(v) => Ok([v[0] as u32, v[1] as u32, v[2] as u32]),
                _ => Err("expected vec3 texture coordinates in wgsl".to_string()),
            }
        }

        fn as_vec2(self) -> Result<[f32; 2], String> {
            match self {
                Self::Vec2(v) => Ok(v),
                Self::UVec2(v) => Ok([v[0] as f32, v[1] as f32]),
                _ => Err("expected vec2<f32> uv coordinates in wgsl".to_string()),
            }
        }

        fn as_vec3(self) -> Result<[f32; 3], String> {
            match self {
                Self::Vec3(v) => Ok(v),
                Self::UVec3(v) => Ok([v[0] as f32, v[1] as f32, v[2] as f32]),
                _ => Err("expected vec3<f32> uvw coordinates in wgsl".to_string()),
            }
        }

        fn as_vec4(self) -> Result<[f32; 4], String> {
            match self {
                Self::Vec4(v) => Ok(v),
                _ => Err("expected vec4<f32> value for textureStore".to_string()),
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
            matches!(
                self,
                Self::Vec2(_) | Self::UVec2(_) | Self::Vec3(_) | Self::UVec3(_) | Self::Vec4(_)
            )
        }
    }

    pub(super) struct BoundBufferSlice<'a> {
        pub(super) bytes: &'a mut [u8],
        pub(super) kind: BindingKind,
    }

    pub(super) struct BoundTextureSlice<'a> {
        pub(super) width: u32,
        pub(super) height: u32,
        pub(super) depth: u32,
        pub(super) mip_level_count: u32,
        pub(super) view_dimension: super::GpuTextureViewDimension,
        pub(super) format: super::GpuTextureFormat,
        pub(super) writable: bool,
        pub(super) subresources: &'a mut [Vec<u8>],
    }

    impl BoundTextureSlice<'_> {
        fn mip_dims(&self, mip: u32) -> (u32, u32) {
            let w = self.width.checked_shr(mip).unwrap_or(0).max(1);
            let h = self.height.checked_shr(mip).unwrap_or(0).max(1);
            (w, h)
        }

        fn mip_dims_3d(&self, mip: u32) -> (u32, u32, u32) {
            let (w, h) = self.mip_dims(mip);
            let d = if self.view_dimension == super::GpuTextureViewDimension::D3 {
                self.depth.checked_shr(mip).unwrap_or(0).max(1)
            } else {
                1
            };
            (w, h, d)
        }
    }

    struct InvocationIds {
        gid: [u32; 3],
        lid: [u32; 3],
        lidx: u32,
        wid: [u32; 3],
    }

    type WorkgroupMem = std::collections::HashMap<String, (ScalarType, Vec<u32>)>;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ForPhase {
        Init,
        Cond,
        Update,
    }

    enum ExecFrame<'a> {
        Block { stmts: &'a [Stmt], pc: usize },
        While { stmt: &'a WhileStmt },
        For { stmt: &'a ForStmt, phase: ForPhase },
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum StepStop {
        Barrier,
        Done,
    }

    struct InvState<'a> {
        ids: InvocationIds,
        locals: std::collections::HashMap<String, Value>,
        frames: Vec<ExecFrame<'a>>,
        steps: usize,
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn eval_compute_workgroup(
        kernel: &ComputeKernel,
        wid: [u32; 3],
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
        textures: &mut std::collections::HashMap<String, BoundTextureSlice<'_>>,
        samplers: &std::collections::HashMap<String, super::GpuSamplerDescriptor>,
    ) -> Result<(), String> {
        let [wx, wy, wz] = kernel.workgroup_size;
        let inv_count = (wx as usize)
            .saturating_mul(wy as usize)
            .saturating_mul(wz as usize);
        let mut wg_mem: WorkgroupMem = std::collections::HashMap::new();
        for wv in &kernel.workgroup_vars {
            wg_mem.insert(wv.name.clone(), (wv.elem, vec![0u32; wv.len as usize]));
        }
        let mut states: Vec<InvState<'_>> = Vec::with_capacity(inv_count);
        for lz in 0..wz {
            for ly in 0..wy {
                for lx in 0..wx {
                    let lidx = lz * wy * wx + ly * wx + lx;
                    let gid = [
                        wid[0].saturating_mul(wx).saturating_add(lx),
                        wid[1].saturating_mul(wy).saturating_add(ly),
                        wid[2].saturating_mul(wz).saturating_add(lz),
                    ];
                    states.push(InvState {
                        ids: InvocationIds {
                            gid,
                            lid: [lx, ly, lz],
                            lidx,
                            wid,
                        },
                        locals: std::collections::HashMap::new(),
                        frames: vec![ExecFrame::Block {
                            stmts: &kernel.body,
                            pc: 0,
                        }],
                        steps: 0,
                    });
                }
            }
        }
        loop {
            let mut barriers = 0usize;
            let mut dones = 0usize;
            for inv in &mut states {
                match step_invocation(kernel, inv, buffers, textures, samplers, &mut wg_mem)? {
                    StepStop::Barrier => barriers += 1,
                    StepStop::Done => dones += 1,
                }
            }
            if dones == inv_count {
                return Ok(());
            }
            if barriers != inv_count {
                return Err(
                    "wgsl workgroupBarrier() reached in non-uniform control flow".to_string(),
                );
            }
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub(super) fn eval_fragment_stmts(
        pos_param: Option<&str>,
        pos: [f32; 4],
        bindings: &[BindingDecl],
        stmts: &[Stmt],
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
    ) -> Result<(), String> {
        let kernel = ComputeKernel {
            entry_point: String::new(),
            workgroup_size: [1, 1, 1],
            gid_param: None,
            lid_param: None,
            lidx_param: None,
            wid_param: None,
            workgroup_vars: Vec::new(),
            bindings: bindings.to_vec(),
            body: Vec::new(),
        };
        let mut locals = std::collections::HashMap::new();
        if let Some(name) = pos_param {
            locals.insert(name.to_string(), Value::Vec4(pos));
        }
        let mut inv = InvState {
            ids: InvocationIds {
                gid: [0, 0, 0],
                lid: [0, 0, 0],
                lidx: 0,
                wid: [0, 0, 0],
            },
            locals,
            frames: vec![ExecFrame::Block { stmts, pc: 0 }],
            steps: 0,
        };
        let mut textures = std::collections::HashMap::new();
        let samplers = std::collections::HashMap::new();
        let mut wg_mem = std::collections::HashMap::new();
        match step_invocation(
            &kernel,
            &mut inv,
            buffers,
            &mut textures,
            &samplers,
            &mut wg_mem,
        )? {
            StepStop::Done => Ok(()),
            StepStop::Barrier => Err("barriers are not valid in fragment shaders".to_string()),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn exec_atomic_stmt(
        astmt: &AtomicStmt,
        kernel: &ComputeKernel,
        inv: &mut InvState<'_>,
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
        textures: &std::collections::HashMap<String, BoundTextureSlice<'_>>,
        samplers: &std::collections::HashMap<String, super::GpuSamplerDescriptor>,
        wg_mem: &mut WorkgroupMem,
    ) -> Result<(), String> {
        let idx = match &astmt.target.index {
            Some(e) => eval_expr(
                e,
                kernel,
                &inv.ids,
                buffers,
                textures,
                samplers,
                wg_mem,
                &inv.locals,
            )?
            .as_u32() as usize,
            None => 0usize,
        };
        let v0 = eval_expr(
            &astmt.arg0,
            kernel,
            &inv.ids,
            buffers,
            textures,
            samplers,
            wg_mem,
            &inv.locals,
        )?
        .as_u32();
        let v1 = match &astmt.arg1 {
            Some(e) => eval_expr(
                e,
                kernel,
                &inv.ids,
                buffers,
                textures,
                samplers,
                wg_mem,
                &inv.locals,
            )?
            .as_u32(),
            None => 0u32,
        };
        let apply = |old: u32| -> (u32, Value) {
            match astmt.op {
                AtomicOp::Store | AtomicOp::Exchange => (v0, Value::U32(old)),
                AtomicOp::Add => (old.wrapping_add(v0), Value::U32(old)),
                AtomicOp::Sub => (old.wrapping_sub(v0), Value::U32(old)),
                AtomicOp::Min => (old.min(v0), Value::U32(old)),
                AtomicOp::Max => (old.max(v0), Value::U32(old)),
                AtomicOp::And => (old & v0, Value::U32(old)),
                AtomicOp::Or => (old | v0, Value::U32(old)),
                AtomicOp::Xor => (old ^ v0, Value::U32(old)),
                AtomicOp::CompareExchangeWeak => {
                    let exchanged = old == v0;
                    let next = if exchanged { v1 } else { old };
                    (
                        next,
                        Value::AtomicCas {
                            old_value: old,
                            exchanged,
                        },
                    )
                }
            }
        };
        let result = if let Some((_, words)) = wg_mem.get_mut(&astmt.target.base) {
            if let Some(slot) = words.get_mut(idx) {
                let (next, res) = apply(*slot);
                *slot = next;
                res
            } else if astmt.op == AtomicOp::CompareExchangeWeak {
                Value::AtomicCas {
                    old_value: 0,
                    exchanged: v0 == 0,
                }
            } else {
                Value::U32(0)
            }
        } else {
            let buf = buffers
                .get_mut(&astmt.target.base)
                .ok_or_else(|| format!("unknown wgsl atomic target '{}'", astmt.target.base))?;
            if !matches!(
                buf.kind,
                BindingKind::StorageAtomicU32 | BindingKind::StorageReadWrite(ScalarType::U32)
            ) {
                return Err(format!(
                    "wgsl buffer '{}' is not an atomic u32 read_write buffer",
                    astmt.target.base
                ));
            }
            let in_bounds = idx
                .checked_mul(4)
                .and_then(|off| off.checked_add(4))
                .is_some_and(|end| end <= buf.bytes.len());
            if in_bounds {
                let old = read_word(buf.bytes, idx);
                let (next, res) = apply(old);
                write_word(buf.bytes, idx, next);
                res
            } else if astmt.op == AtomicOp::CompareExchangeWeak {
                Value::AtomicCas {
                    old_value: 0,
                    exchanged: v0 == 0,
                }
            } else {
                Value::U32(0)
            }
        };
        if let Some(name) = astmt.bind_let.as_ref().or(astmt.assign_var.as_ref()) {
            inv.locals.insert(name.clone(), result);
        }
        Ok(())
    }

    fn exec_simple_stmt(
        stmt: &Stmt,
        kernel: &ComputeKernel,
        inv: &mut InvState<'_>,
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
        textures: &mut std::collections::HashMap<String, BoundTextureSlice<'_>>,
        samplers: &std::collections::HashMap<String, super::GpuSamplerDescriptor>,
        wg_mem: &mut WorkgroupMem,
    ) -> Result<(), String> {
        match stmt {
            Stmt::Let { name, ty, value } => {
                let mut v = eval_expr(
                    value,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?;
                match ty {
                    Some(LocalType::F32) => v = Value::F32(v.as_f32()),
                    Some(LocalType::U32) => v = Value::U32(v.as_u32()),
                    Some(LocalType::Bool) => v = Value::Bool(v.as_bool()),
                    Some(LocalType::UVec2) => v = Value::UVec2(v.as_uvec2()?),
                    Some(LocalType::UVec3) => v = Value::UVec3(v.as_uvec3()?),
                    _ => {}
                }
                inv.locals.insert(name.clone(), v);
                Ok(())
            }
            Stmt::AssignVar { name, value } => {
                let v = eval_expr(
                    value,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?;
                inv.locals.insert(name.clone(), v);
                Ok(())
            }
            Stmt::StoreIndex(store) => {
                let idx = eval_expr(
                    &store.index,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?
                .as_u32() as usize;
                let v = eval_expr(
                    &store.value,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?;
                if let Some((elem, words)) = wg_mem.get_mut(&store.array) {
                    if let Some(slot) = words.get_mut(idx) {
                        *slot = match elem {
                            ScalarType::F32 => v.as_f32().to_bits(),
                            ScalarType::U32 => v.as_u32(),
                        };
                    }
                    return Ok(());
                }
                let buf = buffers
                    .get_mut(&store.array)
                    .ok_or_else(|| format!("unknown wgsl storage buffer '{}'", store.array))?;
                let raw = match buf.kind {
                    BindingKind::StorageReadWrite(ScalarType::F32) => v.as_f32().to_bits(),
                    BindingKind::StorageReadWrite(ScalarType::U32) => v.as_u32(),
                    _ => return Err(format!("wgsl buffer '{}' is not read_write", store.array)),
                };
                write_word(buf.bytes, idx, raw);
                Ok(())
            }
            Stmt::TextureStore(store) => {
                let coords_val = eval_expr(
                    &store.coords,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?;
                let rgba = eval_expr(
                    &store.value,
                    kernel,
                    &inv.ids,
                    buffers,
                    textures,
                    samplers,
                    wg_mem,
                    &inv.locals,
                )?
                .as_vec4()?;
                let tex = textures
                    .get_mut(&store.texture)
                    .ok_or_else(|| format!("unknown wgsl storage texture '{}'", store.texture))?;
                if !tex.writable {
                    return Err(format!("wgsl texture '{}' is not writable", store.texture));
                }
                let q = |c: f32| (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let px = [q(rgba[0]), q(rgba[1]), q(rgba[2]), q(rgba[3])];
                if tex.view_dimension == super::GpuTextureViewDimension::D3 {
                    let coords = coords_val.as_uvec3()?;
                    if coords[0] < tex.width
                        && coords[1] < tex.height
                        && coords[2] < tex.depth
                        && let Some(slice) = tex.subresources.get_mut(coords[2] as usize)
                    {
                        let at =
                            ((coords[1] as usize) * (tex.width as usize) + coords[0] as usize) * 4;
                        if at + 4 <= slice.len() {
                            slice[at..at + 4].copy_from_slice(&px);
                        }
                    }
                } else {
                    let coords = coords_val.as_uvec2()?;
                    if coords[0] < tex.width
                        && coords[1] < tex.height
                        && let Some(level0) = tex.subresources.first_mut()
                    {
                        let at =
                            ((coords[1] as usize) * (tex.width as usize) + coords[0] as usize) * 4;
                        if at + 4 <= level0.len() {
                            level0[at..at + 4].copy_from_slice(&px);
                        }
                    }
                }
                Ok(())
            }
            Stmt::Atomic(astmt) => {
                exec_atomic_stmt(astmt, kernel, inv, buffers, textures, samplers, wg_mem)
            }
            _ => Err("unexpected compound statement in wgsl simple context".to_string()),
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn step_invocation<'a>(
        kernel: &'a ComputeKernel,
        inv: &mut InvState<'a>,
        buffers: &mut std::collections::HashMap<String, BoundBufferSlice<'_>>,
        textures: &mut std::collections::HashMap<String, BoundTextureSlice<'_>>,
        samplers: &std::collections::HashMap<String, super::GpuSamplerDescriptor>,
        wg_mem: &mut WorkgroupMem,
    ) -> Result<StepStop, String> {
        loop {
            let Some(frame) = inv.frames.last_mut() else {
                return Ok(StepStop::Done);
            };
            match frame {
                ExecFrame::Block { stmts, pc } => {
                    if *pc >= stmts.len() {
                        inv.frames.pop();
                        continue;
                    }
                    let stmt = &stmts[*pc];
                    *pc += 1;
                    match stmt {
                        Stmt::Let { .. }
                        | Stmt::AssignVar { .. }
                        | Stmt::StoreIndex(_)
                        | Stmt::TextureStore(_)
                        | Stmt::Atomic(_) => {
                            exec_simple_stmt(
                                stmt, kernel, inv, buffers, textures, samplers, wg_mem,
                            )?;
                        }
                        Stmt::WorkgroupBarrier | Stmt::StorageBarrier => {
                            return Ok(StepStop::Barrier);
                        }
                        Stmt::If(if_stmt) => {
                            let cond = eval_expr(
                                &if_stmt.cond,
                                kernel,
                                &inv.ids,
                                buffers,
                                textures,
                                samplers,
                                wg_mem,
                                &inv.locals,
                            )?
                            .as_bool();
                            let branch = if cond {
                                &if_stmt.then_body
                            } else {
                                &if_stmt.else_body
                            };
                            if !branch.is_empty() {
                                inv.frames.push(ExecFrame::Block {
                                    stmts: branch,
                                    pc: 0,
                                });
                            }
                        }
                        Stmt::While(while_stmt) => {
                            inv.frames.push(ExecFrame::While { stmt: while_stmt });
                        }
                        Stmt::For(for_stmt) => {
                            inv.frames.push(ExecFrame::For {
                                stmt: for_stmt,
                                phase: ForPhase::Init,
                            });
                        }
                        Stmt::Break => {
                            while let Some(top) = inv.frames.pop() {
                                if matches!(top, ExecFrame::While { .. } | ExecFrame::For { .. }) {
                                    break;
                                }
                            }
                        }
                        Stmt::Continue => {
                            while let Some(top) = inv.frames.last() {
                                if matches!(top, ExecFrame::While { .. } | ExecFrame::For { .. }) {
                                    break;
                                }
                                inv.frames.pop();
                            }
                        }
                        Stmt::Return => {
                            inv.frames.clear();
                            return Ok(StepStop::Done);
                        }
                    }
                }
                ExecFrame::While { stmt } => {
                    let stmt = *stmt;
                    let cond = eval_expr(
                        &stmt.cond,
                        kernel,
                        &inv.ids,
                        buffers,
                        textures,
                        samplers,
                        wg_mem,
                        &inv.locals,
                    )?
                    .as_bool();
                    if !cond {
                        inv.frames.pop();
                        continue;
                    }
                    inv.steps += 1;
                    if inv.steps > MAX_WGSL_LOOP_STEPS {
                        return Err("wgsl loop iteration limit exceeded".to_string());
                    }
                    inv.frames.push(ExecFrame::Block {
                        stmts: &stmt.body,
                        pc: 0,
                    });
                }
                ExecFrame::For { stmt, phase } => {
                    let stmt = *stmt;
                    let cur_phase = *phase;
                    match cur_phase {
                        ForPhase::Init => {
                            *phase = ForPhase::Cond;
                            if let Some(init) = &stmt.init {
                                exec_simple_stmt(
                                    init, kernel, inv, buffers, textures, samplers, wg_mem,
                                )?;
                            }
                        }
                        ForPhase::Cond => {
                            let cond_ok = match &stmt.cond {
                                Some(c) => eval_expr(
                                    c,
                                    kernel,
                                    &inv.ids,
                                    buffers,
                                    textures,
                                    samplers,
                                    wg_mem,
                                    &inv.locals,
                                )?
                                .as_bool(),
                                None => true,
                            };
                            if !cond_ok {
                                inv.frames.pop();
                                continue;
                            }
                            inv.steps += 1;
                            if inv.steps > MAX_WGSL_LOOP_STEPS {
                                return Err("wgsl loop iteration limit exceeded".to_string());
                            }
                            *phase = ForPhase::Update;
                            inv.frames.push(ExecFrame::Block {
                                stmts: &stmt.body,
                                pc: 0,
                            });
                        }
                        ForPhase::Update => {
                            *phase = ForPhase::Cond;
                            if let Some(update) = &stmt.update {
                                exec_simple_stmt(
                                    update, kernel, inv, buffers, textures, samplers, wg_mem,
                                )?;
                            }
                        }
                    }
                }
            }
        }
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
        if let Value::AtomicCas {
            old_value,
            exchanged,
        } = v
        {
            return match field {
                "old_value" => Ok(Value::U32(old_value)),
                "exchanged" => Ok(Value::Bool(exchanged)),
                _ => Err(format!(
                    "unsupported wgsl atomic compare-exchange field '.{field}'"
                )),
            };
        }
        let idx = match field {
            "x" | "r" => 0usize,
            "y" | "g" => 1,
            "z" | "b" => 2,
            "w" | "a" => 3,
            _ => return Err(format!("unsupported wgsl vector field '.{field}'")),
        };
        if let Value::UVec2(a) = v {
            return a
                .get(idx)
                .copied()
                .map(Value::U32)
                .ok_or_else(|| format!("vector field '.{field}' out of bounds"));
        }
        if let Value::UVec3(a) = v {
            return a
                .get(idx)
                .copied()
                .map(Value::U32)
                .ok_or_else(|| format!("vector field '.{field}' out of bounds"));
        }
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
            BuiltinFn::Vec2u => {
                if vals.len() == 1 {
                    let s = vals[0].as_u32();
                    Ok(Value::UVec2([s, s]))
                } else {
                    Ok(Value::UVec2([vals[0].as_u32(), vals[1].as_u32()]))
                }
            }
            BuiltinFn::Vec3 => {
                let c = flatten_vec(3)?;
                Ok(Value::Vec3([c[0], c[1], c[2]]))
            }
            BuiltinFn::Vec3u => {
                if vals.len() == 1 {
                    let s = vals[0].as_u32();
                    Ok(Value::UVec3([s, s, s]))
                } else {
                    let mut out = [0u32; 3];
                    let mut n = 0usize;
                    for &v in vals {
                        match v {
                            Value::UVec2(a) => {
                                for lane in a {
                                    if n < 3 {
                                        out[n] = lane;
                                        n += 1;
                                    }
                                }
                            }
                            Value::UVec3(a) => {
                                out = a;
                                n = 3;
                            }
                            other => {
                                if n < 3 {
                                    out[n] = other.as_u32();
                                    n += 1;
                                }
                            }
                        }
                    }
                    if n != 3 {
                        return Err(format!(
                            "wgsl vec3u constructor expected 3 components, got {n}"
                        ));
                    }
                    Ok(Value::UVec3(out))
                }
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

    fn sample_bound_texture_level(
        tex: &BoundTextureSlice<'_>,
        mip: u32,
        sampler: &super::GpuSamplerDescriptor,
        u: f32,
        v: f32,
    ) -> [f32; 4] {
        let clamped_mip = mip.min(tex.mip_level_count.saturating_sub(1));
        let Some(data) = tex.subresources.get(clamped_mip as usize) else {
            return [0.0; 4];
        };
        let (w, h) = tex.mip_dims(clamped_mip);
        let bpp = tex.format.bytes_per_pixel() as usize;
        let wrap = |i: i32, dim: u32, mode: super::GpuAddressMode| -> u32 {
            let d = dim as i32;
            if d <= 1 {
                return 0;
            }
            match mode {
                super::GpuAddressMode::ClampToEdge => i.clamp(0, d - 1) as u32,
                super::GpuAddressMode::Repeat => i.rem_euclid(d) as u32,
                super::GpuAddressMode::MirrorRepeat => {
                    let period = d * 2;
                    let m = i.rem_euclid(period);
                    if m < d {
                        m as u32
                    } else {
                        (period - 1 - m) as u32
                    }
                }
            }
        };
        let fetch = |x: u32, y: u32| -> [f32; 4] {
            let at = (y as usize * w as usize + x as usize) * bpp;
            if at + bpp <= data.len() {
                super::decode_pixel_slice(tex.format, &data[at..at + bpp])
            } else {
                [0.0; 4]
            }
        };
        let linear = sampler.mag_filter == super::GpuFilterMode::Linear
            || sampler.min_filter == super::GpuFilterMode::Linear;
        if !linear {
            let fx = (u * w as f32).floor() as i32;
            let fy = (v * h as f32).floor() as i32;
            return fetch(
                wrap(fx, w, sampler.address_mode_u),
                wrap(fy, h, sampler.address_mode_v),
            );
        }
        let fx = u * w as f32 - 0.5;
        let fy = v * h as f32 - 0.5;
        let x0i = fx.floor() as i32;
        let y0i = fy.floor() as i32;
        let tx = fx - x0i as f32;
        let ty = fy - y0i as f32;
        let x0 = wrap(x0i, w, sampler.address_mode_u);
        let x1 = wrap(x0i + 1, w, sampler.address_mode_u);
        let y0 = wrap(y0i, h, sampler.address_mode_v);
        let y1 = wrap(y0i + 1, h, sampler.address_mode_v);
        let c00 = fetch(x0, y0);
        let c10 = fetch(x1, y0);
        let c01 = fetch(x0, y1);
        let c11 = fetch(x1, y1);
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

    #[cfg_attr(debug_assertions, inline(never))]
    fn sample_bound_texture_3d_level(
        tex: &BoundTextureSlice<'_>,
        mip: u32,
        sampler: &super::GpuSamplerDescriptor,
        u: f32,
        v: f32,
        w_coord: f32,
    ) -> [f32; 4] {
        let clamped_mip = mip.min(tex.mip_level_count.saturating_sub(1));
        let Some(data) = tex.subresources.get(clamped_mip as usize) else {
            return [0.0; 4];
        };
        let (w, h, d) = tex.mip_dims_3d(clamped_mip);
        let bpp = tex.format.bytes_per_pixel() as usize;
        let wrap = |i: i32, dim: u32, mode: super::GpuAddressMode| -> u32 {
            let dm = dim as i32;
            if dm <= 1 {
                return 0;
            }
            match mode {
                super::GpuAddressMode::ClampToEdge => i.clamp(0, dm - 1) as u32,
                super::GpuAddressMode::Repeat => i.rem_euclid(dm) as u32,
                super::GpuAddressMode::MirrorRepeat => {
                    let period = dm * 2;
                    let m = i.rem_euclid(period);
                    if m < dm {
                        m as u32
                    } else {
                        (period - 1 - m) as u32
                    }
                }
            }
        };
        let slice_elems = w as usize * h as usize;
        let fetch = |x: u32, y: u32, z: u32| -> [f32; 4] {
            let at = (z as usize * slice_elems + y as usize * w as usize + x as usize) * bpp;
            if at + bpp <= data.len() {
                super::decode_pixel_slice(tex.format, &data[at..at + bpp])
            } else {
                [0.0; 4]
            }
        };
        let linear = sampler.mag_filter == super::GpuFilterMode::Linear
            || sampler.min_filter == super::GpuFilterMode::Linear;
        if !linear {
            let fx = (u * w as f32).floor() as i32;
            let fy = (v * h as f32).floor() as i32;
            let fz = (w_coord * d as f32).floor() as i32;
            return fetch(
                wrap(fx, w, sampler.address_mode_u),
                wrap(fy, h, sampler.address_mode_v),
                wrap(fz, d, sampler.address_mode_w),
            );
        }
        let fx = u * w as f32 - 0.5;
        let fy = v * h as f32 - 0.5;
        let fz = w_coord * d as f32 - 0.5;
        let x0i = fx.floor() as i32;
        let y0i = fy.floor() as i32;
        let z0i = fz.floor() as i32;
        let tx = fx - x0i as f32;
        let ty = fy - y0i as f32;
        let tz = fz - z0i as f32;
        let x0 = wrap(x0i, w, sampler.address_mode_u);
        let x1 = wrap(x0i + 1, w, sampler.address_mode_u);
        let y0 = wrap(y0i, h, sampler.address_mode_v);
        let y1 = wrap(y0i + 1, h, sampler.address_mode_v);
        let z0 = wrap(z0i, d, sampler.address_mode_w);
        let z1 = wrap(z0i + 1, d, sampler.address_mode_w);
        let lerp4 = |a: [f32; 4], b: [f32; 4], t: f32| -> [f32; 4] {
            [
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
                a[3] + (b[3] - a[3]) * t,
            ]
        };
        let c000 = fetch(x0, y0, z0);
        let c100 = fetch(x1, y0, z0);
        let c010 = fetch(x0, y1, z0);
        let c110 = fetch(x1, y1, z0);
        let c001 = fetch(x0, y0, z1);
        let c101 = fetch(x1, y0, z1);
        let c011 = fetch(x0, y1, z1);
        let c111 = fetch(x1, y1, z1);
        let z_lo = lerp4(lerp4(c000, c100, tx), lerp4(c010, c110, tx), ty);
        let z_hi = lerp4(lerp4(c001, c101, tx), lerp4(c011, c111, tx), ty);
        lerp4(z_lo, z_hi, tz)
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_expr(
        expr: &Expr,
        kernel: &ComputeKernel,
        ids: &InvocationIds,
        buffers: &std::collections::HashMap<String, BoundBufferSlice<'_>>,
        textures: &std::collections::HashMap<String, BoundTextureSlice<'_>>,
        samplers: &std::collections::HashMap<String, super::GpuSamplerDescriptor>,
        wg_mem: &WorkgroupMem,
        locals: &std::collections::HashMap<String, Value>,
    ) -> Result<Value, String> {
        Ok(match expr {
            Expr::U32(v) => Value::U32(*v),
            Expr::F32(v) => Value::F32(*v),
            Expr::Bool(b) => Value::Bool(*b),
            Expr::Ident(n) => {
                if kernel.lidx_param.as_deref() == Some(n.as_str()) {
                    return Ok(Value::U32(ids.lidx));
                }
                locals
                    .get(n)
                    .copied()
                    .ok_or_else(|| format!("undefined wgsl variable '{n}'"))?
            }
            Expr::Field { base, field } => {
                if let Expr::Ident(base_name) = base.as_ref() {
                    let builtin_vec = if kernel.gid_param.as_deref() == Some(base_name.as_str()) {
                        Some(ids.gid)
                    } else if kernel.lid_param.as_deref() == Some(base_name.as_str()) {
                        Some(ids.lid)
                    } else if kernel.wid_param.as_deref() == Some(base_name.as_str()) {
                        Some(ids.wid)
                    } else {
                        None
                    };
                    if let Some(vec3) = builtin_vec {
                        let v = match field.as_str() {
                            "x" => vec3[0],
                            "y" => vec3[1],
                            "z" => vec3[2],
                            _ => return Err(format!("unsupported builtin vec3 field '.{field}'")),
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
                let v = eval_expr(
                    base, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
                vec_lane(v, field)?
            }
            Expr::ArrayLength(name) => {
                let len = buffers
                    .get(name)
                    .map(|b| (b.bytes.len() / 4) as u32)
                    .ok_or_else(|| format!("unknown wgsl buffer '{name}'"))?;
                Value::U32(len)
            }
            Expr::TextureDimensions { texture, level } => {
                let lvl = match level {
                    Some(l) => {
                        eval_expr(l, kernel, ids, buffers, textures, samplers, wg_mem, locals)?
                            .as_u32()
                    }
                    None => 0,
                };
                let tex = textures
                    .get(texture)
                    .ok_or_else(|| format!("unknown wgsl texture '{texture}'"))?;
                if tex.view_dimension == super::GpuTextureViewDimension::D3 {
                    let (mw, mh, md) = tex.mip_dims_3d(lvl);
                    Value::UVec3([mw, mh, md])
                } else {
                    let (mw, mh) = tex.mip_dims(lvl);
                    Value::UVec2([mw, mh])
                }
            }
            Expr::TextureLoad {
                texture,
                coords,
                level,
            } => {
                let c_val = eval_expr(
                    coords, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
                let lvl = eval_expr(
                    level, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?
                .as_u32();
                let tex = textures
                    .get(texture)
                    .ok_or_else(|| format!("unknown wgsl texture '{texture}'"))?;
                if lvl >= tex.mip_level_count {
                    return Ok(Value::Vec4([0.0, 0.0, 0.0, 0.0]));
                }
                let Some(sub) = tex.subresources.get(lvl as usize) else {
                    return Ok(Value::Vec4([0.0, 0.0, 0.0, 0.0]));
                };
                let bpp = tex.format.bytes_per_pixel() as usize;
                let at = if tex.view_dimension == super::GpuTextureViewDimension::D3 {
                    let c = c_val.as_uvec3()?;
                    let (mw, mh, md) = tex.mip_dims_3d(lvl);
                    if c[0] >= mw || c[1] >= mh || c[2] >= md {
                        return Ok(Value::Vec4([0.0, 0.0, 0.0, 0.0]));
                    }
                    ((c[2] as usize * mh as usize + c[1] as usize) * mw as usize + c[0] as usize)
                        * bpp
                } else {
                    let c = c_val.as_uvec2()?;
                    let (mw, mh) = tex.mip_dims(lvl);
                    if c[0] >= mw || c[1] >= mh {
                        return Ok(Value::Vec4([0.0, 0.0, 0.0, 0.0]));
                    }
                    ((c[1] as usize) * (mw as usize) + c[0] as usize) * bpp
                };
                if at + bpp > sub.len() {
                    return Ok(Value::Vec4([0.0, 0.0, 0.0, 0.0]));
                }
                let rgba = super::decode_pixel_slice(tex.format, &sub[at..at + bpp]);
                Value::Vec4(rgba)
            }
            Expr::TextureSampleLevel {
                texture,
                sampler,
                coords,
                level,
            } => {
                let c_val = eval_expr(
                    coords, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
                let lvl_f = eval_expr(
                    level, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?
                .as_f32();
                let tex = textures
                    .get(texture)
                    .ok_or_else(|| format!("unknown wgsl texture '{texture}'"))?;
                let samp = samplers
                    .get(sampler)
                    .ok_or_else(|| format!("unknown wgsl sampler '{sampler}'"))?;
                let max_mip = tex.mip_level_count.saturating_sub(1);
                let mip = if lvl_f.is_finite() {
                    (lvl_f.max(0.0).floor() + if lvl_f.fract() >= 0.5 { 1.0 } else { 0.0 })
                        .min(max_mip as f32) as u32
                } else {
                    0
                };
                if tex.view_dimension == super::GpuTextureViewDimension::D3 {
                    let uvw = c_val.as_vec3()?;
                    Value::Vec4(sample_bound_texture_3d_level(
                        tex, mip, samp, uvw[0], uvw[1], uvw[2],
                    ))
                } else {
                    let uv = c_val.as_vec2()?;
                    Value::Vec4(sample_bound_texture_level(tex, mip, samp, uv[0], uv[1]))
                }
            }
            Expr::AtomicLoad(target) => {
                let idx = match &target.index {
                    Some(e) => {
                        eval_expr(e, kernel, ids, buffers, textures, samplers, wg_mem, locals)?
                            .as_u32() as usize
                    }
                    None => 0usize,
                };
                if let Some((_, words)) = wg_mem.get(&target.base) {
                    return Ok(Value::U32(words.get(idx).copied().unwrap_or(0)));
                }
                let buf = buffers
                    .get(&target.base)
                    .ok_or_else(|| format!("unknown wgsl atomic target '{}'", target.base))?;
                Value::U32(read_word(buf.bytes, idx))
            }
            Expr::Index { array, index } => {
                let idx = eval_expr(
                    index, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?
                .as_u32() as usize;
                if let Some((elem, words)) = wg_mem.get(array) {
                    let raw = words.get(idx).copied().unwrap_or(0);
                    return Ok(match elem {
                        ScalarType::F32 => Value::F32(f32::from_bits(raw)),
                        ScalarType::U32 => Value::U32(raw),
                    });
                }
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
                let v = eval_expr(
                    expr, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
                match ty {
                    ScalarType::U32 => Value::U32(v.as_u32()),
                    ScalarType::F32 => Value::F32(v.as_f32()),
                }
            }
            Expr::Call { func, args } => {
                let mut vals = Vec::with_capacity(args.len());
                for a in args {
                    vals.push(eval_expr(
                        a, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                    )?);
                }
                eval_builtin(*func, &vals)?
            }
            Expr::Unary { op, expr } => {
                let v = eval_expr(
                    expr, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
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
                let l = eval_expr(
                    lhs, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
                let r = eval_expr(
                    rhs, kernel, ids, buffers, textures, samplers, wg_mem, locals,
                )?;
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

    fn create_texture_ex(&mut self, id: u64, desc: &GpuTextureExDescriptor) -> Result<(), String>;
    fn destroy_texture(&mut self, id: u64);
    fn write_texture(&mut self, id: u64, data: &[u8], bytes_per_row: u32) -> Result<(), String>;
    fn write_texture_subresource(
        &mut self,
        id: u64,
        mip_level: u32,
        array_layer: u32,
        data: &[u8],
        bytes_per_row: u32,
    ) -> Result<(), String>;
    fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String>;
    fn read_texture_subresource(
        &mut self,
        id: u64,
        mip_level: u32,
        array_layer: u32,
    ) -> Result<Vec<u8>, String>;

    #[cfg(target_os = "windows")]
    fn import_shared_d3d11_texture(
        &mut self,
        _id: u64,
        _shared_handle: isize,
        _width: u32,
        _height: u32,
    ) -> Result<Option<GpuTextureFormat>, String> {
        Ok(None)
    }

    #[cfg(all(target_os = "windows", feature = "windowed"))]
    fn export_shared_texture(
        &mut self,
        _id: u64,
    ) -> Result<Option<SharedD3d11TextureHandle>, String> {
        Ok(None)
    }

    fn create_query_set(&mut self, id: u64, desc: &GpuQuerySetDescriptor) -> Result<(), String>;
    fn destroy_query_set(&mut self, id: u64);
    fn timestamp_period_ns(&mut self) -> Result<f64, String>;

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
        desc: &GpuRenderPipelineExDescriptor,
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
        mip_level_count: u32,
        array_layers: u32,
        view_dimension: GpuTextureViewDimension,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
        sample_count: u32,
        // 2d/array/cube: indexed as array_layer * mip_level_count + mip_level;
        // 3d: indexed as mip_level with depth slices packed back-to-back
        subresources: Vec<Vec<u8>>,
        // dedicated 8-bit stencil storage per pixel sample for stencil-capable formats
        stencil: Vec<u8>,
    }

    impl SwTexture {
        fn mip_dims(&self, mip_level: u32) -> (u32, u32) {
            let w = self.width.checked_shr(mip_level).unwrap_or(0).max(1);
            let h = self.height.checked_shr(mip_level).unwrap_or(0).max(1);
            (w, h)
        }

        fn mip_dims_3d(&self, mip_level: u32) -> (u32, u32, u32) {
            let (w, h) = self.mip_dims(mip_level);
            let d = if self.view_dimension == GpuTextureViewDimension::D3 {
                self.array_layers.checked_shr(mip_level).unwrap_or(0).max(1)
            } else {
                self.array_layers
            };
            (w, h, d)
        }

        fn subresource_index(&self, mip_level: u32, array_layer: u32) -> Option<usize> {
            if self.view_dimension == GpuTextureViewDimension::D3 {
                return (mip_level < self.mip_level_count).then_some(mip_level as usize);
            }
            if mip_level >= self.mip_level_count || array_layer >= self.array_layers {
                return None;
            }
            (array_layer as usize)
                .checked_mul(self.mip_level_count as usize)?
                .checked_add(mip_level as usize)
        }

        fn slice_bytes(&self, mip_level: u32, layer_or_z: u32) -> Option<&[u8]> {
            if mip_level >= self.mip_level_count {
                return None;
            }
            if self.view_dimension == GpuTextureViewDimension::D3 {
                let (mw, mh, md) = self.mip_dims_3d(mip_level);
                if layer_or_z >= md {
                    return None;
                }
                let slice_len = mw as usize * mh as usize * self.format.bytes_per_pixel() as usize;
                let start = layer_or_z as usize * slice_len;
                self.subresources
                    .get(mip_level as usize)?
                    .get(start..start + slice_len)
            } else {
                let idx = self.subresource_index(mip_level, layer_or_z)?;
                self.subresources.get(idx).map(Vec::as_slice)
            }
        }

        fn slice_bytes_mut(&mut self, mip_level: u32, layer_or_z: u32) -> Option<&mut [u8]> {
            if mip_level >= self.mip_level_count {
                return None;
            }
            if self.view_dimension == GpuTextureViewDimension::D3 {
                let (mw, mh, md) = self.mip_dims_3d(mip_level);
                if layer_or_z >= md {
                    return None;
                }
                let slice_len = mw as usize * mh as usize * self.format.bytes_per_pixel() as usize;
                let start = layer_or_z as usize * slice_len;
                self.subresources
                    .get_mut(mip_level as usize)?
                    .get_mut(start..start + slice_len)
            } else {
                let idx = self.subresource_index(mip_level, layer_or_z)?;
                self.subresources.get_mut(idx).map(Vec::as_mut_slice)
            }
        }

        fn level0(&self) -> &[u8] {
            &self.subresources[0]
        }

        fn level0_mut(&mut self) -> &mut [u8] {
            &mut self.subresources[0]
        }
    }

    struct SwQuerySet {
        query_type: GpuQueryType,
        values: Vec<u64>,
    }

    struct SwComputePipeline {
        kernel: wgsl::ComputeKernel,
    }

    #[derive(Clone)]
    enum SwRenderKind {
        Solid {
            colors: Vec<[f32; 4]>,
            uniform_binding: Option<(u32, u32)>,
            pos_param: Option<String>,
            frag_bindings: Vec<wgsl::BindingDecl>,
            frag_stmts: Vec<wgsl::Stmt>,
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
        SampleSubresource {
            array_layer: u32,
            depth_coord: f32,
            mip_level: f32,
            expected_dim: GpuTextureViewDimension,
        },
    }

    #[derive(Clone)]
    struct SwRenderPipeline {
        kind: SwRenderKind,
        targets: Vec<GpuColorTargetState>,
        depth_stencil: Option<GpuDepthStencilExState>,
        sample_count: u32,
    }

    #[derive(Default)]
    pub(super) struct SoftwareBackend {
        buffers: HashMap<u64, SwBuffer>,
        textures: HashMap<u64, SwTexture>,
        samplers: HashMap<u64, GpuSamplerDescriptor>,
        query_sets: HashMap<u64, SwQuerySet>,
        compute_pipelines: HashMap<u64, SwComputePipeline>,
        render_pipelines: HashMap<u64, SwRenderPipeline>,
        clock_origin: Option<std::time::Instant>,
        last_timestamp_ns: u64,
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
            GpuTextureFormat::Depth24Plus | GpuTextureFormat::Depth24PlusStencil8 => {
                (clamped * 16_777_215.0).round() / 16_777_215.0
            }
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

    fn compare_u8(func: GpuCompareFunction, lhs: u8, rhs: u8) -> bool {
        match func {
            GpuCompareFunction::Never => false,
            GpuCompareFunction::Less => lhs < rhs,
            GpuCompareFunction::Equal => lhs == rhs,
            GpuCompareFunction::LessEqual => lhs <= rhs,
            GpuCompareFunction::Greater => lhs > rhs,
            GpuCompareFunction::NotEqual => lhs != rhs,
            GpuCompareFunction::GreaterEqual => lhs >= rhs,
            GpuCompareFunction::Always => true,
        }
    }

    fn apply_stencil_op(op: GpuStencilOperation, cur: u8, ref_val: u8) -> u8 {
        match op {
            GpuStencilOperation::Keep => cur,
            GpuStencilOperation::Zero => 0,
            GpuStencilOperation::Replace => ref_val,
            GpuStencilOperation::Invert => !cur,
            GpuStencilOperation::IncrementClamp => cur.saturating_add(1),
            GpuStencilOperation::DecrementClamp => cur.saturating_sub(1),
            GpuStencilOperation::IncrementWrap => cur.wrapping_add(1),
            GpuStencilOperation::DecrementWrap => cur.wrapping_sub(1),
        }
    }

    // exact d3d11 standard 4x multisample offsets relative to pixel center
    const MSAA4_OFFSETS: [(f32, f32); 4] = [
        (-0.125, -0.375),
        (0.375, -0.125),
        (-0.375, 0.125),
        (0.125, 0.375),
    ];

    #[allow(clippy::too_many_arguments)]
    fn test_and_write_depth_stencil_sample(
        depth_tex: Option<&mut SwTexture>,
        state: Option<GpuDepthStencilExState>,
        stencil_ref: u32,
        is_front_facing: bool,
        x: u32,
        y: u32,
        sample: u32,
        z: f32,
    ) -> bool {
        let (Some(dtex), Some(ds)) = (depth_tex, state) else {
            return true;
        };
        let sc = dtex.sample_count as usize;
        let format = dtex.format;
        let sample_slot =
            ((y as usize) * (dtex.width as usize) + (x as usize)) * sc + sample as usize;
        let idx = sample_slot * 4;
        let has_stencil = format.has_stencil() && sample_slot < dtex.stencil.len();
        let face = if is_front_facing {
            ds.stencil_front
        } else {
            ds.stencil_back
        };
        let r_val = (stencil_ref & 0xff) as u8;
        let r_mask = (ds.stencil_read_mask & 0xff) as u8;
        let w_mask = (ds.stencil_write_mask & 0xff) as u8;

        let write_stencil = |stencil_buf: &mut [u8], op: GpuStencilOperation| {
            let cur = stencil_buf[sample_slot];
            let next = apply_stencil_op(op, cur, r_val);
            stencil_buf[sample_slot] = (next & w_mask) | (cur & !w_mask);
        };

        if has_stencil {
            let cur = dtex.stencil[sample_slot];
            // webgpu and d3d11 both evaluate (ref & read_mask) <op> (buf & read_mask)
            if !compare_u8(face.compare, r_val & r_mask, cur & r_mask) {
                write_stencil(&mut dtex.stencil, face.fail_op);
                return false;
            }
        }

        let incoming = quantize_depth(format, z);
        let depth_pass = {
            let data = &dtex.subresources[0];
            if idx + 4 > data.len() {
                return false;
            }
            let existing = f32::from_le_bytes(data[idx..idx + 4].try_into().unwrap());
            compare_depth(ds.depth_compare, incoming, existing)
        };
        if !depth_pass {
            if has_stencil {
                write_stencil(&mut dtex.stencil, face.depth_fail_op);
            }
            return false;
        }
        if ds.depth_write_enabled {
            dtex.subresources[0][idx..idx + 4].copy_from_slice(&incoming.to_le_bytes());
        }
        if has_stencil {
            write_stencil(&mut dtex.stencil, face.pass_op);
        }
        true
    }

    // matches d3d11/webgpu depth bias formula for both unorm24 and float32 depth formats
    fn compute_triangle_depth_bias(
        state: Option<GpuDepthStencilExState>,
        p0: [f32; 3],
        p1: [f32; 3],
        p2: [f32; 3],
        inv_area: f32,
    ) -> f32 {
        let Some(ds) = state else {
            return 0.0;
        };
        if ds.depth_bias == 0 && ds.depth_bias_slope_scale == 0.0 {
            return 0.0;
        }
        let dw0_dx = (p2[1] - p1[1]) * inv_area;
        let dw1_dx = (p0[1] - p2[1]) * inv_area;
        let dw2_dx = (p1[1] - p0[1]) * inv_area;
        let dw0_dy = -(p2[0] - p1[0]) * inv_area;
        let dw1_dy = -(p0[0] - p2[0]) * inv_area;
        let dw2_dy = -(p1[0] - p0[0]) * inv_area;
        let dz_dx = dw0_dx * p0[2] + dw1_dx * p1[2] + dw2_dx * p2[2];
        let dz_dy = dw0_dy * p0[2] + dw1_dy * p1[2] + dw2_dy * p2[2];
        let max_slope = dz_dx.abs().max(dz_dy.abs());
        let unit = match ds.format {
            GpuTextureFormat::Depth32Float => {
                let max_z = p0[2].abs().max(p1[2].abs()).max(p2[2].abs());
                let exp = if max_z == 0.0 {
                    -126
                } else {
                    ((max_z.to_bits() >> 23) & 0xff) as i32 - 127
                };
                2.0_f32.powi(exp - 23)
            }
            GpuTextureFormat::Depth24Plus | GpuTextureFormat::Depth24PlusStencil8 => {
                1.0 / 16_777_215.0_f32
            }
            _ => 0.0,
        };
        let mut bias = (ds.depth_bias as f32) * unit + ds.depth_bias_slope_scale * max_slope;
        if ds.depth_bias_clamp > 0.0 {
            bias = bias.min(ds.depth_bias_clamp);
        } else if ds.depth_bias_clamp < 0.0 {
            bias = bias.max(ds.depth_bias_clamp);
        }
        bias
    }

    fn write_texel_sample(
        tex: &mut SwTexture,
        x: u32,
        y: u32,
        sample: u32,
        src: [f32; 4],
        blend: GpuBlendState,
        write_mask: GpuColorWrite,
    ) {
        if write_mask == GpuColorWrite::NONE {
            return;
        }
        let sc = tex.sample_count as usize;
        let format = tex.format;
        let bpp = format.bytes_per_pixel() as usize;
        let idx =
            (((y as usize) * (tex.width as usize) + (x as usize)) * sc + sample as usize) * bpp;
        let data = tex.level0_mut();
        if idx + bpp > data.len() {
            return;
        }
        let dst_c = if blend != GpuBlendState::Replace || write_mask != GpuColorWrite::ALL {
            decode_pixel_slice(format, &data[idx..idx + bpp])
        } else {
            [0.0; 4]
        };
        let blended = match blend {
            GpuBlendState::Replace => src,
            GpuBlendState::AlphaBlending => blend_pixel(dst_c, src, blend),
        };
        if write_mask == GpuColorWrite::ALL {
            encode_pixel_slice(format, blended, &mut data[idx..idx + bpp]);
            return;
        }
        let mut encoded = [0u8; 8];
        encode_pixel_slice(format, blended, &mut encoded[..bpp]);
        let dst_slice = &mut data[idx..idx + bpp];
        match format {
            GpuTextureFormat::Rgba8Unorm => {
                if write_mask.contains(GpuColorWrite::RED) {
                    dst_slice[0] = encoded[0];
                }
                if write_mask.contains(GpuColorWrite::GREEN) {
                    dst_slice[1] = encoded[1];
                }
                if write_mask.contains(GpuColorWrite::BLUE) {
                    dst_slice[2] = encoded[2];
                }
                if write_mask.contains(GpuColorWrite::ALPHA) {
                    dst_slice[3] = encoded[3];
                }
            }
            GpuTextureFormat::Bgra8Unorm => {
                if write_mask.contains(GpuColorWrite::BLUE) {
                    dst_slice[0] = encoded[0];
                }
                if write_mask.contains(GpuColorWrite::GREEN) {
                    dst_slice[1] = encoded[1];
                }
                if write_mask.contains(GpuColorWrite::RED) {
                    dst_slice[2] = encoded[2];
                }
                if write_mask.contains(GpuColorWrite::ALPHA) {
                    dst_slice[3] = encoded[3];
                }
            }
            GpuTextureFormat::Rgba16Float => {
                if write_mask.contains(GpuColorWrite::RED) {
                    dst_slice[0..2].copy_from_slice(&encoded[0..2]);
                }
                if write_mask.contains(GpuColorWrite::GREEN) {
                    dst_slice[2..4].copy_from_slice(&encoded[2..4]);
                }
                if write_mask.contains(GpuColorWrite::BLUE) {
                    dst_slice[4..6].copy_from_slice(&encoded[4..6]);
                }
                if write_mask.contains(GpuColorWrite::ALPHA) {
                    dst_slice[6..8].copy_from_slice(&encoded[6..8]);
                }
            }
            GpuTextureFormat::Rgb10a2Unorm => {
                let old_w = u32::from_le_bytes(dst_slice[..4].try_into().unwrap());
                let new_w = u32::from_le_bytes(encoded[..4].try_into().unwrap());
                let mut bit_mask = 0u32;
                if write_mask.contains(GpuColorWrite::RED) {
                    bit_mask |= 0x0000_03ff;
                }
                if write_mask.contains(GpuColorWrite::GREEN) {
                    bit_mask |= 0x000f_fc00;
                }
                if write_mask.contains(GpuColorWrite::BLUE) {
                    bit_mask |= 0x3ff0_0000;
                }
                if write_mask.contains(GpuColorWrite::ALPHA) {
                    bit_mask |= 0xc000_0000;
                }
                let merged = (new_w & bit_mask) | (old_w & !bit_mask);
                dst_slice[..4].copy_from_slice(&merged.to_le_bytes());
            }
            GpuTextureFormat::R32Uint | GpuTextureFormat::R32Float => {
                if write_mask.contains(GpuColorWrite::RED) {
                    dst_slice[..4].copy_from_slice(&encoded[..4]);
                }
            }
            GpuTextureFormat::Depth24Plus
            | GpuTextureFormat::Depth24PlusStencil8
            | GpuTextureFormat::Depth32Float => {}
        }
    }

    fn write_mrt_sample(
        targets: &mut [SwTexture],
        target_states: &[GpuColorTargetState],
        x: u32,
        y: u32,
        sample: u32,
        colors: &[[f32; 4]],
    ) {
        for (i, target) in targets.iter_mut().enumerate() {
            let c = colors
                .get(i)
                .or_else(|| colors.first())
                .copied()
                .unwrap_or([0.0; 4]);
            let st = target_states[i];
            write_texel_sample(target, x, y, sample, c, st.blend, st.write_mask);
        }
    }

    fn resolve_msaa_texture(src: &SwTexture, dst: &mut SwTexture) {
        let sc = src.sample_count as usize;
        let pixels = (src.width as usize) * (src.height as usize);
        let format = src.format;
        let dst_format = dst.format;
        let bpp = format.bytes_per_pixel() as usize;
        let src_data = src.level0();
        let dst_data = dst.level0_mut();
        if matches!(
            format,
            GpuTextureFormat::Rgba8Unorm | GpuTextureFormat::Bgra8Unorm
        ) {
            let half = sc / 2;
            for px in 0..pixels {
                let mut sums = [0usize; 4];
                let base = px * sc * 4;
                for s in 0..sc {
                    let off = base + s * 4;
                    for (c, sum) in sums.iter_mut().enumerate() {
                        *sum += src_data[off + c] as usize;
                    }
                }
                let out_off = px * 4;
                for (c, &sum) in sums.iter().enumerate() {
                    dst_data[out_off + c] = ((sum + half) / sc) as u8;
                }
            }
            return;
        }
        let inv = 1.0 / (sc as f32);
        for px in 0..pixels {
            let mut sums = [0.0f32; 4];
            let base = px * sc * bpp;
            for s in 0..sc {
                let off = base + s * bpp;
                let sample = decode_pixel_slice(format, &src_data[off..off + bpp]);
                for c in 0..4 {
                    sums[c] += sample[c];
                }
            }
            let avg = [sums[0] * inv, sums[1] * inv, sums[2] * inv, sums[3] * inv];
            let out_off = px * bpp;
            encode_pixel_slice(dst_format, avg, &mut dst_data[out_off..out_off + bpp]);
        }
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

    fn sample_texel_subresource(
        data: &[u8],
        width: u32,
        format: GpuTextureFormat,
        x: u32,
        y: u32,
    ) -> [f32; 4] {
        let bpp = format.bytes_per_pixel() as usize;
        let at = (y as usize * width as usize + x as usize) * bpp;
        decode_pixel_slice(format, &data[at..at + bpp])
    }

    fn sample_texture_subresource(
        tex: &SwTexture,
        mip_level: u32,
        array_layer: u32,
        sampler: &GpuSamplerDescriptor,
        u: f32,
        v: f32,
    ) -> [f32; 4] {
        let mip = mip_level.min(tex.mip_level_count.saturating_sub(1));
        let layer = array_layer.min(tex.array_layers.saturating_sub(1));
        let (w, h) = tex.mip_dims(mip);
        let idx = tex.subresource_index(mip, layer).unwrap_or(0);
        let data = &tex.subresources[idx];
        let linear = sampler.mag_filter == GpuFilterMode::Linear
            || sampler.min_filter == GpuFilterMode::Linear;
        if !linear {
            let fx = (u * w as f32).floor() as i32;
            let fy = (v * h as f32).floor() as i32;
            let sx = wrap_texel_index(fx, w, sampler.address_mode_u);
            let sy = wrap_texel_index(fy, h, sampler.address_mode_v);
            return sample_texel_subresource(data, w, tex.format, sx, sy);
        }
        let fx = u * w as f32 - 0.5;
        let fy = v * h as f32 - 0.5;
        let x0i = fx.floor() as i32;
        let y0i = fy.floor() as i32;
        let tx = fx - x0i as f32;
        let ty = fy - y0i as f32;
        let x0 = wrap_texel_index(x0i, w, sampler.address_mode_u);
        let x1 = wrap_texel_index(x0i + 1, w, sampler.address_mode_u);
        let y0 = wrap_texel_index(y0i, h, sampler.address_mode_v);
        let y1 = wrap_texel_index(y0i + 1, h, sampler.address_mode_v);
        let c00 = sample_texel_subresource(data, w, tex.format, x0, y0);
        let c10 = sample_texel_subresource(data, w, tex.format, x1, y0);
        let c01 = sample_texel_subresource(data, w, tex.format, x0, y1);
        let c11 = sample_texel_subresource(data, w, tex.format, x1, y1);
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

    fn sample_texture(tex: &SwTexture, sampler: &GpuSamplerDescriptor, u: f32, v: f32) -> [f32; 4] {
        sample_texture_subresource(tex, 0, 0, sampler, u, v)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn sample_texture_3d(
        tex: &SwTexture,
        mip_level: u32,
        sampler: &GpuSamplerDescriptor,
        u: f32,
        v: f32,
        w_coord: f32,
    ) -> [f32; 4] {
        let mip = mip_level.min(tex.mip_level_count.saturating_sub(1));
        let (w, h, d) = tex.mip_dims_3d(mip);
        let Some(data) = tex.subresources.get(mip as usize) else {
            return [0.0; 4];
        };
        let bpp = tex.format.bytes_per_pixel() as usize;
        let slice_elems = w as usize * h as usize;
        let fetch = |x: u32, y: u32, z: u32| -> [f32; 4] {
            let at = (z as usize * slice_elems + y as usize * w as usize + x as usize) * bpp;
            if at + bpp <= data.len() {
                decode_pixel_slice(tex.format, &data[at..at + bpp])
            } else {
                [0.0; 4]
            }
        };
        let linear = sampler.mag_filter == GpuFilterMode::Linear
            || sampler.min_filter == GpuFilterMode::Linear;
        if !linear {
            let fx = (u * w as f32).floor() as i32;
            let fy = (v * h as f32).floor() as i32;
            let fz = (w_coord * d as f32).floor() as i32;
            return fetch(
                wrap_texel_index(fx, w, sampler.address_mode_u),
                wrap_texel_index(fy, h, sampler.address_mode_v),
                wrap_texel_index(fz, d, sampler.address_mode_w),
            );
        }
        let fx = u * w as f32 - 0.5;
        let fy = v * h as f32 - 0.5;
        let fz = w_coord * d as f32 - 0.5;
        let x0i = fx.floor() as i32;
        let y0i = fy.floor() as i32;
        let z0i = fz.floor() as i32;
        let tx = fx - x0i as f32;
        let ty = fy - y0i as f32;
        let tz = fz - z0i as f32;
        let x0 = wrap_texel_index(x0i, w, sampler.address_mode_u);
        let x1 = wrap_texel_index(x0i + 1, w, sampler.address_mode_u);
        let y0 = wrap_texel_index(y0i, h, sampler.address_mode_v);
        let y1 = wrap_texel_index(y0i + 1, h, sampler.address_mode_v);
        let z0 = wrap_texel_index(z0i, d, sampler.address_mode_w);
        let z1 = wrap_texel_index(z0i + 1, d, sampler.address_mode_w);
        let lerp4 = |a: [f32; 4], b: [f32; 4], t: f32| -> [f32; 4] {
            [
                a[0] + (b[0] - a[0]) * t,
                a[1] + (b[1] - a[1]) * t,
                a[2] + (b[2] - a[2]) * t,
                a[3] + (b[3] - a[3]) * t,
            ]
        };
        let z_lo = lerp4(
            lerp4(fetch(x0, y0, z0), fetch(x1, y0, z0), tx),
            lerp4(fetch(x0, y1, z0), fetch(x1, y1, z0), tx),
            ty,
        );
        let z_hi = lerp4(
            lerp4(fetch(x0, y0, z1), fetch(x1, y0, z1), tx),
            lerp4(fetch(x0, y1, z1), fetch(x1, y1, z1), tx),
            ty,
        );
        lerp4(z_lo, z_hi, tz)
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

        #[cfg_attr(debug_assertions, inline(never))]
        fn create_texture_ex(
            &mut self,
            id: u64,
            desc: &GpuTextureExDescriptor,
        ) -> Result<(), String> {
            let bpp = desc.format.bytes_per_pixel() as usize;
            let one = 1.0f32.to_le_bytes();
            let subresources = if desc.view_dimension == GpuTextureViewDimension::D3 {
                let mut subs = Vec::with_capacity(desc.mip_level_count as usize);
                for mip in 0..desc.mip_level_count {
                    let mw = desc.width.checked_shr(mip).unwrap_or(0).max(1) as usize;
                    let mh = desc.height.checked_shr(mip).unwrap_or(0).max(1) as usize;
                    let md = desc
                        .depth_or_array_layers
                        .checked_shr(mip)
                        .unwrap_or(0)
                        .max(1) as usize;
                    let len = mw
                        .checked_mul(mh)
                        .and_then(|px| px.checked_mul(md))
                        .and_then(|px| px.checked_mul(bpp))
                        .ok_or_else(|| "gpu 3d texture byte size overflow".to_string())?;
                    subs.push(vec![0u8; len]);
                }
                subs
            } else {
                let total_sub = (desc.depth_or_array_layers as usize)
                    .checked_mul(desc.mip_level_count as usize)
                    .ok_or_else(|| "gpu texture subresource count overflow".to_string())?;
                let mut subs = Vec::with_capacity(total_sub);
                for _layer in 0..desc.depth_or_array_layers {
                    for mip in 0..desc.mip_level_count {
                        let mw = desc.width.checked_shr(mip).unwrap_or(0).max(1) as usize;
                        let mh = desc.height.checked_shr(mip).unwrap_or(0).max(1) as usize;
                        let len = mw
                            .checked_mul(mh)
                            .and_then(|px| px.checked_mul(desc.sample_count as usize))
                            .and_then(|px| px.checked_mul(bpp))
                            .ok_or_else(|| "gpu texture byte size overflow".to_string())?;
                        let mut data = vec![0u8; len];
                        if desc.format.is_depth() {
                            for px in data.as_chunks_mut::<4>().0 {
                                *px = one;
                            }
                        }
                        subs.push(data);
                    }
                }
                subs
            };
            let stencil = if desc.format.has_stencil() {
                let len = (desc.width as usize)
                    .checked_mul(desc.height as usize)
                    .and_then(|px| px.checked_mul(desc.sample_count as usize))
                    .ok_or_else(|| "gpu stencil buffer size overflow".to_string())?;
                vec![0u8; len]
            } else {
                Vec::new()
            };
            self.textures.insert(
                id,
                SwTexture {
                    width: desc.width,
                    height: desc.height,
                    mip_level_count: desc.mip_level_count,
                    array_layers: desc.depth_or_array_layers,
                    view_dimension: desc.view_dimension,
                    format: desc.format,
                    usage: desc.usage,
                    sample_count: desc.sample_count,
                    subresources,
                    stencil,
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
            self.write_texture_subresource(id, 0, 0, data, bytes_per_row)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn write_texture_subresource(
            &mut self,
            id: u64,
            mip_level: u32,
            array_layer: u32,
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
            if tex.sample_count != 1 {
                return Err("cannot write_texture directly to a multisampled texture".to_string());
            }
            let (mw, mh) = tex.mip_dims(mip_level);
            let row_bytes = (mw as usize)
                .checked_mul(tex.format.bytes_per_pixel() as usize)
                .ok_or_else(|| "write_texture row byte size overflow".to_string())?;
            if bytes_per_row != 0 && (bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "write_texture bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = (bytes_per_row as usize).max(row_bytes);
            let needed = pitch
                .checked_mul(mh as usize)
                .ok_or_else(|| "write_texture byte size overflow".to_string())?;
            if data.len() < needed {
                return Err(format!(
                    "write_texture data length {} smaller than required {needed}",
                    data.len()
                ));
            }
            let dst_sub = tex.slice_bytes_mut(mip_level, array_layer).ok_or_else(|| {
                format!("texture subresource mip={mip_level} layer={array_layer} out of range")
            })?;
            for y in 0..mh as usize {
                let src = &data[y * pitch..y * pitch + row_bytes];
                let dst = &mut dst_sub[y * row_bytes..(y + 1) * row_bytes];
                dst.copy_from_slice(src);
            }
            Ok(())
        }

        fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String> {
            self.read_texture_subresource(id, 0, 0)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn read_texture_subresource(
            &mut self,
            id: u64,
            mip_level: u32,
            array_layer: u32,
        ) -> Result<Vec<u8>, String> {
            let tex = self
                .textures
                .get(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot read_texture directly from a depth texture".to_string());
            }
            if tex.sample_count != 1 {
                return Err("cannot read_texture directly from a multisampled texture".to_string());
            }
            if !tex.usage.contains(GpuTextureUsage::COPY_SRC) {
                return Err("gpu texture missing COPY_SRC usage for readback".to_string());
            }
            let slice = tex.slice_bytes(mip_level, array_layer).ok_or_else(|| {
                format!("texture subresource mip={mip_level} layer={array_layer} out of range")
            })?;
            Ok(slice.to_vec())
        }

        fn create_query_set(
            &mut self,
            id: u64,
            desc: &GpuQuerySetDescriptor,
        ) -> Result<(), String> {
            self.query_sets.insert(
                id,
                SwQuerySet {
                    query_type: desc.query_type,
                    values: vec![0u64; desc.count as usize],
                },
            );
            Ok(())
        }

        fn destroy_query_set(&mut self, id: u64) {
            self.query_sets.remove(&id);
        }

        fn timestamp_period_ns(&mut self) -> Result<f64, String> {
            Ok(1.0)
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
            desc: &GpuRenderPipelineExDescriptor,
        ) -> Result<(), String> {
            let kind = match artifact {
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenSolid(c)) => {
                    SwRenderKind::Solid {
                        colors: vec![*c],
                        uniform_binding: None,
                        pos_param: None,
                        frag_bindings: Vec::new(),
                        frag_stmts: Vec::new(),
                    }
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenMrtSolid(colors)) => {
                    if colors.is_empty() || colors.len() > 4 {
                        return Err(format!(
                            "FullscreenMrtSolid color count {} outside 1..=4",
                            colors.len()
                        ));
                    }
                    SwRenderKind::Solid {
                        colors: colors.clone(),
                        uniform_binding: None,
                        pos_param: None,
                        frag_bindings: Vec::new(),
                        frag_stmts: Vec::new(),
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
                ShaderArtifact::RenderProgram(GpuRenderProgram::SampleTextureMip { mip_level }) => {
                    SwRenderKind::SampleSubresource {
                        array_layer: 0,
                        depth_coord: 0.0,
                        mip_level: *mip_level,
                        expected_dim: GpuTextureViewDimension::D2,
                    }
                }
                ShaderArtifact::RenderProgram(GpuRenderProgram::SampleTextureArray {
                    array_layer,
                    mip_level,
                }) => SwRenderKind::SampleSubresource {
                    array_layer: *array_layer,
                    depth_coord: 0.0,
                    mip_level: *mip_level,
                    expected_dim: GpuTextureViewDimension::D2Array,
                },
                ShaderArtifact::RenderProgram(GpuRenderProgram::SampleTextureCube {
                    face,
                    mip_level,
                }) => SwRenderKind::SampleSubresource {
                    array_layer: (*face).min(5),
                    depth_coord: 0.0,
                    mip_level: *mip_level,
                    expected_dim: GpuTextureViewDimension::Cube,
                },
                ShaderArtifact::RenderProgram(GpuRenderProgram::SampleTexture3d {
                    depth_coord,
                    mip_level,
                }) => SwRenderKind::SampleSubresource {
                    array_layer: 0,
                    depth_coord: *depth_coord,
                    mip_level: *mip_level,
                    expected_dim: GpuTextureViewDimension::D3,
                },
                ShaderArtifact::Wgsl(wgsl::ParsedModule::RenderSolid {
                    vertex_entry,
                    fragment_entry,
                    colors,
                    uniform_binding,
                    pos_param,
                    bindings,
                    stmts,
                }) => {
                    if vertex_entry != &desc.vertex_entry || fragment_entry != &desc.fragment_entry
                    {
                        return Err("render entry point mismatch in wgsl module".to_string());
                    }
                    SwRenderKind::Solid {
                        colors: colors.clone(),
                        uniform_binding: *uniform_binding,
                        pos_param: pos_param.clone(),
                        frag_bindings: bindings.clone(),
                        frag_stmts: stmts.clone(),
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
                    targets: desc.targets.clone(),
                    depth_stencil: desc.depth_stencil,
                    sample_count: desc.sample_count,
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
                    GpuCommand::ComputeDispatchIndirect {
                        pipeline,
                        bind_groups: bound,
                        indirect_buffer,
                        indirect_offset,
                    } => {
                        let workgroups =
                            self.read_indirect_u32::<3>(*indirect_buffer, *indirect_offset)?;
                        let max_wg = GpuLimits::default().max_compute_workgroups_per_dimension;
                        if workgroups.iter().any(|&w| w > max_wg) {
                            return Err(format!(
                                "indirect dispatch workgroups {workgroups:?} exceed limit {max_wg}"
                            ));
                        }
                        if workgroups[0] > 0 && workgroups[1] > 0 && workgroups[2] > 0 {
                            self.submit_compute(*pipeline, bound, workgroups, bind_groups)?;
                        }
                    }
                    GpuCommand::RenderPass {
                        color_attachments,
                        depth_stencil,
                        ops,
                        occlusion_resets,
                    } => {
                        self.submit_render_pass(
                            color_attachments,
                            *depth_stencil,
                            ops,
                            occlusion_resets,
                            bind_groups,
                        )?;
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
                    GpuCommand::CopyBufferToTextureEx {
                        src,
                        layout,
                        dst,
                        size,
                    } => {
                        self.submit_copy_buffer_to_texture_ex(*src, *layout, *dst, *size)?;
                    }
                    GpuCommand::CopyTextureToTexture { src, dst, size } => {
                        self.submit_copy_texture_to_texture(*src, *dst, *size)?;
                    }
                    GpuCommand::CopyTextureToBufferEx {
                        src,
                        dst,
                        layout,
                        size,
                    } => {
                        self.submit_copy_texture_to_buffer_ex(*src, *dst, *layout, *size)?;
                    }
                    GpuCommand::WriteTimestamp {
                        query_set,
                        query_index,
                    } => {
                        self.submit_write_timestamp(*query_set, *query_index)?;
                    }
                    GpuCommand::ResolveQuerySet {
                        query_set,
                        first_query,
                        query_count,
                        destination,
                        destination_offset,
                    } => {
                        self.submit_resolve_query_set(
                            *query_set,
                            *first_query,
                            *query_count,
                            *destination,
                            *destination_offset,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }

    impl SoftwareBackend {
        fn read_indirect_bytes<const N: usize>(
            &self,
            buffer: GpuBuffer,
            offset: u64,
        ) -> Result<[u8; N], String> {
            if !buffer.usage().contains(GpuBufferUsage::INDIRECT) {
                return Err("indirect buffer missing INDIRECT usage".to_string());
            }
            if !offset.is_multiple_of(4) {
                return Err(format!("indirect offset {offset} must be 4-byte aligned"));
            }
            let buf = self
                .buffers
                .get(&buffer.id())
                .ok_or_else(|| format!("unknown indirect buffer {}", buffer.id()))?;
            let start = usize::try_from(offset)
                .map_err(|_| "indirect buffer offset overflow".to_string())?;
            let end = start
                .checked_add(N)
                .filter(|&e| e <= buf.data.len())
                .ok_or_else(|| {
                    format!(
                        "indirect buffer range {start}..+{N} exceeds buffer size {}",
                        buf.data.len()
                    )
                })?;
            Ok(buf.data[start..end].try_into().unwrap())
        }

        fn read_dispatch_indirect_args(
            &self,
            buffer: GpuBuffer,
            offset: u64,
        ) -> Result<GpuDispatchIndirectArgs, String> {
            let bytes = self.read_indirect_bytes::<12>(buffer, offset)?;
            GpuDispatchIndirectArgs::from_bytes(&bytes)
                .ok_or_else(|| "invalid dispatch indirect args".to_string())
        }

        fn read_draw_indirect_args(
            &self,
            buffer: GpuBuffer,
            offset: u64,
        ) -> Result<GpuDrawIndirectArgs, String> {
            let bytes = self.read_indirect_bytes::<16>(buffer, offset)?;
            GpuDrawIndirectArgs::from_bytes(&bytes)
                .ok_or_else(|| "invalid draw indirect args".to_string())
        }

        fn read_draw_indexed_indirect_args(
            &self,
            buffer: GpuBuffer,
            offset: u64,
        ) -> Result<GpuDrawIndexedIndirectArgs, String> {
            let bytes = self.read_indirect_bytes::<20>(buffer, offset)?;
            GpuDrawIndexedIndirectArgs::from_bytes(&bytes)
                .ok_or_else(|| "invalid draw indexed indirect args".to_string())
        }

        fn read_indirect_u32<const N: usize>(
            &self,
            buffer: GpuBuffer,
            offset: u64,
        ) -> Result<[u32; N], String> {
            match N {
                3 => {
                    let a = self.read_dispatch_indirect_args(buffer, offset)?;
                    let mut out = [0u32; N];
                    out[0] = a.workgroup_count_x;
                    out[1] = a.workgroup_count_y;
                    out[2] = a.workgroup_count_z;
                    Ok(out)
                }
                4 => {
                    let a = self.read_draw_indirect_args(buffer, offset)?;
                    let mut out = [0u32; N];
                    out[0] = a.vertex_count;
                    out[1] = a.instance_count;
                    out[2] = a.first_vertex;
                    out[3] = a.first_instance;
                    Ok(out)
                }
                5 => {
                    let a = self.read_draw_indexed_indirect_args(buffer, offset)?;
                    let mut out = [0u32; N];
                    out[0] = a.index_count;
                    out[1] = a.instance_count;
                    out[2] = a.first_index;
                    out[3] = a.base_vertex as u32;
                    out[4] = a.first_instance;
                    Ok(out)
                }
                _ => Err("unsupported indirect word count".to_string()),
            }
        }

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
            struct OwnedComputeTex {
                name: String,
                tex_id: u64,
                width: u32,
                height: u32,
                depth: u32,
                mip_level_count: u32,
                view_dimension: GpuTextureViewDimension,
                format: GpuTextureFormat,
                writable: bool,
                subresources: Vec<Vec<u8>>,
            }
            let mut owned_slices: Vec<(String, u64, usize, usize, wgsl::BindingKind, Vec<u8>)> =
                Vec::new();
            let mut owned_textures: Vec<OwnedComputeTex> = Vec::new();
            let mut owned_samplers: HashMap<String, GpuSamplerDescriptor> = HashMap::new();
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
                match &decl.kind {
                    wgsl::BindingKind::Texture2dF32 => {
                        let GpuBindingResource::Texture(tex_handle) = entry.resource else {
                            return Err(
                                "compute texture_2d binding expects Texture resource".to_string()
                            );
                        };
                        let tex = self
                            .textures
                            .get(&tex_handle.id())
                            .ok_or_else(|| format!("unknown bound texture {}", tex_handle.id()))?;
                        if !tex.usage.contains(GpuTextureUsage::TEXTURE_BINDING)
                            || tex.sample_count != 1
                            || tex.format.is_depth()
                            || tex.view_dimension == GpuTextureViewDimension::D3
                        {
                            return Err(
                                "compute texture_2d requires non-MSAA 2d color texture with TEXTURE_BINDING"
                                    .to_string(),
                            );
                        }
                        let mip_count = tex.mip_level_count as usize;
                        owned_textures.push(OwnedComputeTex {
                            name: decl.name.clone(),
                            tex_id: tex_handle.id(),
                            width: tex.width,
                            height: tex.height,
                            depth: 1,
                            mip_level_count: tex.mip_level_count,
                            view_dimension: tex.view_dimension,
                            format: tex.format,
                            writable: false,
                            subresources: tex.subresources[..mip_count].to_vec(),
                        });
                    }
                    wgsl::BindingKind::Texture3dF32 => {
                        let GpuBindingResource::Texture(tex_handle) = entry.resource else {
                            return Err(
                                "compute texture_3d binding expects Texture resource".to_string()
                            );
                        };
                        let tex = self
                            .textures
                            .get(&tex_handle.id())
                            .ok_or_else(|| format!("unknown bound texture {}", tex_handle.id()))?;
                        if !tex.usage.contains(GpuTextureUsage::TEXTURE_BINDING)
                            || tex.sample_count != 1
                            || tex.format.is_depth()
                            || tex.view_dimension != GpuTextureViewDimension::D3
                        {
                            return Err(
                                "compute texture_3d requires non-MSAA 3d color texture with TEXTURE_BINDING"
                                    .to_string(),
                            );
                        }
                        owned_textures.push(OwnedComputeTex {
                            name: decl.name.clone(),
                            tex_id: tex_handle.id(),
                            width: tex.width,
                            height: tex.height,
                            depth: tex.array_layers,
                            mip_level_count: tex.mip_level_count,
                            view_dimension: GpuTextureViewDimension::D3,
                            format: tex.format,
                            writable: false,
                            subresources: tex.subresources.clone(),
                        });
                    }
                    wgsl::BindingKind::StorageTexture2dRgba8Write => {
                        let GpuBindingResource::StorageTexture(tex_handle) = entry.resource else {
                            return Err(
                                "compute texture_storage_2d binding expects StorageTexture resource"
                                    .to_string(),
                            );
                        };
                        let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                            format!("unknown bound storage texture {}", tex_handle.id())
                        })?;
                        if !tex.usage.contains(GpuTextureUsage::STORAGE_BINDING)
                            || tex.sample_count != 1
                            || tex.format != GpuTextureFormat::Rgba8Unorm
                            || tex.view_dimension != GpuTextureViewDimension::D2
                        {
                            return Err(
                                "compute texture_storage_2d requires non-MSAA 2D Rgba8Unorm texture with STORAGE_BINDING"
                                    .to_string(),
                            );
                        }
                        owned_textures.push(OwnedComputeTex {
                            name: decl.name.clone(),
                            tex_id: tex_handle.id(),
                            width: tex.width,
                            height: tex.height,
                            depth: 1,
                            mip_level_count: 1,
                            view_dimension: GpuTextureViewDimension::D2,
                            format: tex.format,
                            writable: true,
                            subresources: vec![tex.level0().to_vec()],
                        });
                    }
                    wgsl::BindingKind::StorageTexture3dRgba8Write => {
                        let GpuBindingResource::StorageTexture(tex_handle) = entry.resource else {
                            return Err(
                                "compute texture_storage_3d binding expects StorageTexture resource"
                                    .to_string(),
                            );
                        };
                        let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                            format!("unknown bound storage texture {}", tex_handle.id())
                        })?;
                        if !tex.usage.contains(GpuTextureUsage::STORAGE_BINDING)
                            || tex.sample_count != 1
                            || tex.format != GpuTextureFormat::Rgba8Unorm
                            || tex.view_dimension != GpuTextureViewDimension::D3
                        {
                            return Err(
                                "compute texture_storage_3d requires non-MSAA 3D Rgba8Unorm texture with STORAGE_BINDING"
                                    .to_string(),
                            );
                        }
                        let mut slices = Vec::with_capacity(tex.array_layers as usize);
                        for z in 0..tex.array_layers {
                            let s = tex
                                .slice_bytes(0, z)
                                .ok_or_else(|| "missing 3d storage texture slice".to_string())?;
                            slices.push(s.to_vec());
                        }
                        owned_textures.push(OwnedComputeTex {
                            name: decl.name.clone(),
                            tex_id: tex_handle.id(),
                            width: tex.width,
                            height: tex.height,
                            depth: tex.array_layers,
                            mip_level_count: 1,
                            view_dimension: GpuTextureViewDimension::D3,
                            format: tex.format,
                            writable: true,
                            subresources: slices,
                        });
                    }
                    wgsl::BindingKind::Sampler => {
                        let GpuBindingResource::Sampler(samp_handle) = entry.resource else {
                            return Err(
                                "compute sampler binding expects Sampler resource".to_string()
                            );
                        };
                        let samp = self
                            .samplers
                            .get(&samp_handle.id())
                            .cloned()
                            .ok_or_else(|| format!("unknown bound sampler {}", samp_handle.id()))?;
                        owned_samplers.insert(decl.name.clone(), samp);
                    }
                    _ => {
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
                            return Err(
                                "compute buffer binding offset exceeds buffer size".to_string()
                            );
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
                }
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
                let mut tex_map: HashMap<String, wgsl::BoundTextureSlice<'_>> = HashMap::new();
                for owned in &mut owned_textures {
                    tex_map.insert(
                        owned.name.clone(),
                        wgsl::BoundTextureSlice {
                            width: owned.width,
                            height: owned.height,
                            depth: owned.depth,
                            mip_level_count: owned.mip_level_count,
                            view_dimension: owned.view_dimension,
                            format: owned.format,
                            writable: owned.writable,
                            subresources: owned.subresources.as_mut_slice(),
                        },
                    );
                }
                for wz in 0..workgroups[2] {
                    for wy in 0..workgroups[1] {
                        for wx in 0..workgroups[0] {
                            wgsl::eval_compute_workgroup(
                                &kernel,
                                [wx, wy, wz],
                                &mut map,
                                &mut tex_map,
                                &owned_samplers,
                            )?;
                        }
                    }
                }
            }
            for (_, buf_id, start, end, kind, data) in owned_slices {
                if matches!(
                    kind,
                    wgsl::BindingKind::StorageReadWrite(_) | wgsl::BindingKind::StorageAtomicU32
                ) && let Some(buf) = self.buffers.get_mut(&buf_id)
                {
                    buf.data[start..end].copy_from_slice(&data);
                }
            }
            for owned in owned_textures {
                if owned.writable
                    && let Some(tex) = self.textures.get_mut(&owned.tex_id)
                {
                    if owned.view_dimension == GpuTextureViewDimension::D3 {
                        for (z, slice) in owned.subresources.iter().enumerate() {
                            if let Some(dst) = tex.slice_bytes_mut(0, z as u32) {
                                dst.copy_from_slice(slice);
                            }
                        }
                    } else if let Some(level0) = owned.subresources.first() {
                        tex.level0_mut().copy_from_slice(level0);
                    }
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
                if tex.sample_count != 1 {
                    return Err(
                        "cannot copy_texture_to_buffer from a multisampled texture".to_string()
                    );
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
            let tex_data = self.textures.get(&src.id()).unwrap().level0().to_vec();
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
        fn submit_copy_buffer_to_texture_ex(
            &mut self,
            src: GpuBuffer,
            layout: GpuTexelCopyBufferLayout,
            dst: GpuTexelCopyTextureInfo,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                return Err("copy_buffer_to_texture source missing COPY_SRC".to_string());
            }
            if !dst.texture.usage().contains(GpuTextureUsage::COPY_DST) {
                return Err("copy_buffer_to_texture destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (bpp, dst_mw) = {
                let tex = self
                    .textures
                    .get(&dst.texture.id())
                    .ok_or_else(|| format!("unknown copy dest texture {}", dst.texture.id()))?;
                if tex.format.is_depth() || tex.sample_count != 1 {
                    return Err(
                        "copy_buffer_to_texture requires single-sampled color texture".to_string(),
                    );
                }
                if dst.mip_level >= tex.mip_level_count {
                    return Err(format!(
                        "copy dest mip_level {} out of range",
                        dst.mip_level
                    ));
                }
                let (mw, mh, md) = tex.mip_dims_3d(dst.mip_level);
                let layer_end = dst.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy dest layer range overflow".to_string())?;
                if layer_end > md {
                    return Err(format!(
                        "copy dest layers {}..{} exceed depth/layers {md}",
                        dst.origin[2], layer_end
                    ));
                }
                if dst.origin[0]
                    .checked_add(size.width)
                    .is_none_or(|end| end > mw)
                    || dst.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|end| end > mh)
                {
                    return Err(format!(
                        "copy dest rect ({},{})+({}x{}) exceeds mip size {}x{}",
                        dst.origin[0], dst.origin[1], size.width, size.height, mw, mh
                    ));
                }
                (tex.format.bytes_per_pixel() as usize, mw as usize)
            };
            let row_bytes = (size.width as usize)
                .checked_mul(bpp)
                .ok_or_else(|| "copy_buffer_to_texture row byte overflow".to_string())?;
            if layout.bytes_per_row != 0 && (layout.bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "copy_buffer_to_texture bytes_per_row {} smaller than row size {row_bytes}",
                    layout.bytes_per_row
                ));
            }
            let pitch = (layout.bytes_per_row as usize).max(row_bytes);
            let rows_per_image = layout.rows_per_image.unwrap_or(size.height);
            if rows_per_image < size.height {
                return Err(format!(
                    "copy_buffer_to_texture rows_per_image {rows_per_image} smaller than height {}",
                    size.height
                ));
            }
            let slice_bytes = pitch
                .checked_mul(rows_per_image as usize)
                .ok_or_else(|| "copy_buffer_to_texture slice byte overflow".to_string())?;
            let base_off = usize::try_from(layout.offset)
                .map_err(|_| "copy_buffer_to_texture buffer offset overflow".to_string())?;
            let last_slice_bytes = pitch
                .checked_mul((size.height - 1) as usize)
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or_else(|| "copy_buffer_to_texture byte size overflow".to_string())?;
            let needed = slice_bytes
                .checked_mul((size.depth_or_array_layers - 1) as usize)
                .and_then(|v| v.checked_add(last_slice_bytes))
                .and_then(|v| base_off.checked_add(v))
                .ok_or_else(|| "copy_buffer_to_texture end offset overflow".to_string())?;
            let src_data = {
                let buf = self
                    .buffers
                    .get(&src.id())
                    .ok_or_else(|| format!("unknown copy source buffer {}", src.id()))?;
                if needed > buf.data.len() {
                    return Err(format!(
                        "copy_buffer_to_texture needs {needed} bytes but buffer holds {}",
                        buf.data.len()
                    ));
                }
                buf.data[base_off..needed].to_vec()
            };
            let tex = self.textures.get_mut(&dst.texture.id()).unwrap();
            let dst_stride = dst_mw * bpp;
            let dst_x_off = dst.origin[0] as usize * bpp;
            for l in 0..size.depth_or_array_layers {
                let dst_sub = tex
                    .slice_bytes_mut(dst.mip_level, dst.origin[2] + l)
                    .ok_or_else(|| {
                        "copy_buffer_to_texture destination slice out of range".to_string()
                    })?;
                let src_layer = l as usize * slice_bytes;
                for y in 0..size.height as usize {
                    let s_at = src_layer + y * pitch;
                    let d_at = (dst.origin[1] as usize + y) * dst_stride + dst_x_off;
                    dst_sub[d_at..d_at + row_bytes]
                        .copy_from_slice(&src_data[s_at..s_at + row_bytes]);
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_texture(
            &mut self,
            src: GpuTexelCopyTextureInfo,
            dst: GpuTexelCopyTextureInfo,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.texture.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_texture source missing COPY_SRC".to_string());
            }
            if !dst.texture.usage().contains(GpuTextureUsage::COPY_DST) {
                return Err("copy_texture_to_texture destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (bpp, dst_mw, staged) = {
                let stex = self
                    .textures
                    .get(&src.texture.id())
                    .ok_or_else(|| format!("unknown copy source texture {}", src.texture.id()))?;
                let dtex = self
                    .textures
                    .get(&dst.texture.id())
                    .ok_or_else(|| format!("unknown copy dest texture {}", dst.texture.id()))?;
                if stex.format != dtex.format {
                    return Err(format!(
                        "copy_texture_to_texture format mismatch {:?} vs {:?}",
                        stex.format, dtex.format
                    ));
                }
                if stex.format.is_depth() || stex.sample_count != 1 || dtex.sample_count != 1 {
                    return Err(
                        "copy_texture_to_texture requires single-sampled color textures"
                            .to_string(),
                    );
                }
                if src.mip_level >= stex.mip_level_count || dst.mip_level >= dtex.mip_level_count {
                    return Err("copy_texture_to_texture mip_level out of range".to_string());
                }
                let (smw, smh, smd) = stex.mip_dims_3d(src.mip_level);
                let (dmw, dmh, dmd) = dtex.mip_dims_3d(dst.mip_level);
                let src_layer_end = src.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy source layer overflow".to_string())?;
                let dst_layer_end = dst.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy dest layer overflow".to_string())?;
                if src_layer_end > smd || dst_layer_end > dmd {
                    return Err("copy_texture_to_texture array layers out of range".to_string());
                }
                if src.origin[0]
                    .checked_add(size.width)
                    .is_none_or(|e| e > smw)
                    || src.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > smh)
                    || dst.origin[0]
                        .checked_add(size.width)
                        .is_none_or(|e| e > dmw)
                    || dst.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > dmh)
                {
                    return Err("copy_texture_to_texture region out of bounds".to_string());
                }
                let bpp = stex.format.bytes_per_pixel() as usize;
                let row_bytes = size.width as usize * bpp;
                let src_stride = smw as usize * bpp;
                let sx_off = src.origin[0] as usize * bpp;
                let mut staged = Vec::with_capacity(
                    size.depth_or_array_layers as usize * size.height as usize * row_bytes,
                );
                for l in 0..size.depth_or_array_layers {
                    let sub = stex
                        .slice_bytes(src.mip_level, src.origin[2] + l)
                        .ok_or_else(|| {
                            "copy_texture_to_texture source slice out of range".to_string()
                        })?;
                    for y in 0..size.height as usize {
                        let at = (src.origin[1] as usize + y) * src_stride + sx_off;
                        staged.extend_from_slice(&sub[at..at + row_bytes]);
                    }
                }
                (bpp, dmw as usize, staged)
            };
            let row_bytes = size.width as usize * bpp;
            let dst_stride = dst_mw * bpp;
            let dx_off = dst.origin[0] as usize * bpp;
            let dtex = self.textures.get_mut(&dst.texture.id()).unwrap();
            let mut cursor = 0usize;
            for l in 0..size.depth_or_array_layers {
                let sub = dtex
                    .slice_bytes_mut(dst.mip_level, dst.origin[2] + l)
                    .ok_or_else(|| {
                        "copy_texture_to_texture destination slice out of range".to_string()
                    })?;
                for y in 0..size.height as usize {
                    let at = (dst.origin[1] as usize + y) * dst_stride + dx_off;
                    sub[at..at + row_bytes].copy_from_slice(&staged[cursor..cursor + row_bytes]);
                    cursor += row_bytes;
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_buffer_ex(
            &mut self,
            src: GpuTexelCopyTextureInfo,
            dst: GpuBuffer,
            layout: GpuTexelCopyBufferLayout,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.texture.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_buffer source missing COPY_SRC".to_string());
            }
            if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("copy_texture_to_buffer destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (bpp, src_mw) = {
                let stex = self
                    .textures
                    .get(&src.texture.id())
                    .ok_or_else(|| format!("unknown copy source texture {}", src.texture.id()))?;
                if stex.format.is_depth() || stex.sample_count != 1 {
                    return Err(
                        "copy_texture_to_buffer requires single-sampled color texture".to_string(),
                    );
                }
                if src.mip_level >= stex.mip_level_count {
                    return Err(format!(
                        "copy source mip_level {} out of range",
                        src.mip_level
                    ));
                }
                let (smw, smh, smd) = stex.mip_dims_3d(src.mip_level);
                let layer_end = src.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy source layer overflow".to_string())?;
                if layer_end > smd {
                    return Err("copy_texture_to_buffer array layers out of range".to_string());
                }
                if src.origin[0]
                    .checked_add(size.width)
                    .is_none_or(|e| e > smw)
                    || src.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > smh)
                {
                    return Err("copy_texture_to_buffer region out of bounds".to_string());
                }
                (stex.format.bytes_per_pixel() as usize, smw as usize)
            };
            let row_bytes = (size.width as usize)
                .checked_mul(bpp)
                .ok_or_else(|| "copy_texture_to_buffer row byte overflow".to_string())?;
            if layout.bytes_per_row != 0 && (layout.bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "copy_texture_to_buffer bytes_per_row {} smaller than row size {row_bytes}",
                    layout.bytes_per_row
                ));
            }
            let pitch = (layout.bytes_per_row as usize).max(row_bytes);
            let rows_per_image = layout.rows_per_image.unwrap_or(size.height);
            if rows_per_image < size.height {
                return Err(format!(
                    "copy_texture_to_buffer rows_per_image {rows_per_image} smaller than height {}",
                    size.height
                ));
            }
            let slice_bytes = pitch
                .checked_mul(rows_per_image as usize)
                .ok_or_else(|| "copy_texture_to_buffer slice byte overflow".to_string())?;
            let base_off = usize::try_from(layout.offset)
                .map_err(|_| "copy_texture_to_buffer offset overflow".to_string())?;
            let last_slice_bytes = pitch
                .checked_mul((size.height - 1) as usize)
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or_else(|| "copy_texture_to_buffer byte size overflow".to_string())?;
            let needed = slice_bytes
                .checked_mul((size.depth_or_array_layers - 1) as usize)
                .and_then(|v| v.checked_add(last_slice_bytes))
                .and_then(|v| base_off.checked_add(v))
                .ok_or_else(|| "copy_texture_to_buffer end offset overflow".to_string())?;
            let dst_len = self
                .buffers
                .get(&dst.id())
                .ok_or_else(|| format!("unknown copy dest buffer {}", dst.id()))?
                .data
                .len();
            if needed > dst_len {
                return Err(format!(
                    "copy_texture_to_buffer needs {needed} bytes but buffer holds {dst_len}"
                ));
            }
            let src_stride = src_mw * bpp;
            let sx_off = src.origin[0] as usize * bpp;
            let mut staged = Vec::with_capacity(
                size.depth_or_array_layers as usize * size.height as usize * row_bytes,
            );
            {
                let stex = self.textures.get(&src.texture.id()).unwrap();
                for l in 0..size.depth_or_array_layers {
                    let sub = stex
                        .slice_bytes(src.mip_level, src.origin[2] + l)
                        .ok_or_else(|| {
                            "copy_texture_to_buffer source slice out of range".to_string()
                        })?;
                    for y in 0..size.height as usize {
                        let at = (src.origin[1] as usize + y) * src_stride + sx_off;
                        staged.extend_from_slice(&sub[at..at + row_bytes]);
                    }
                }
            }
            let dst_buf = self.buffers.get_mut(&dst.id()).unwrap();
            let mut cursor = 0usize;
            for l in 0..size.depth_or_array_layers as usize {
                let d_layer = base_off + l * slice_bytes;
                for y in 0..size.height as usize {
                    let d_at = d_layer + y * pitch;
                    dst_buf.data[d_at..d_at + row_bytes]
                        .copy_from_slice(&staged[cursor..cursor + row_bytes]);
                    if pitch > row_bytes && d_at + pitch <= dst_buf.data.len() {
                        dst_buf.data[d_at + row_bytes..d_at + pitch].fill(0);
                    }
                    cursor += row_bytes;
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_write_timestamp(
            &mut self,
            query_set: GpuQuerySet,
            query_index: u32,
        ) -> Result<(), String> {
            let origin = *self
                .clock_origin
                .get_or_insert_with(std::time::Instant::now);
            let now_ns = (origin.elapsed().as_nanos() as u64).max(self.last_timestamp_ns);
            self.last_timestamp_ns = now_ns;
            let qs = self
                .query_sets
                .get_mut(&query_set.id())
                .ok_or_else(|| format!("unknown gpu query set {}", query_set.id()))?;
            if qs.query_type != GpuQueryType::Timestamp {
                return Err("write_timestamp requires a Timestamp query set".to_string());
            }
            let count = qs.values.len();
            let slot = qs.values.get_mut(query_index as usize).ok_or_else(|| {
                format!("timestamp query index {query_index} exceeds count {count}")
            })?;
            *slot = now_ns;
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_resolve_query_set(
            &mut self,
            query_set: GpuQuerySet,
            first_query: u32,
            query_count: u32,
            destination: GpuBuffer,
            destination_offset: u64,
        ) -> Result<(), String> {
            if !destination.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("resolve_query_set destination missing COPY_DST".to_string());
            }
            if !destination_offset.is_multiple_of(8) {
                return Err(format!(
                    "resolve_query_set destination_offset {destination_offset} must be 8-byte aligned"
                ));
            }
            let end_query = first_query
                .checked_add(query_count)
                .ok_or_else(|| "resolve_query_set query range overflow".to_string())?;
            let bytes: Vec<u8> = {
                let qs = self
                    .query_sets
                    .get(&query_set.id())
                    .ok_or_else(|| format!("unknown gpu query set {}", query_set.id()))?;
                if (end_query as usize) > qs.values.len() {
                    return Err(format!(
                        "resolve_query_set range {first_query}..{end_query} exceeds count {}",
                        qs.values.len()
                    ));
                }
                let mut out = Vec::with_capacity(query_count as usize * 8);
                for &v in &qs.values[first_query as usize..end_query as usize] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out
            };
            if bytes.is_empty() {
                return Ok(());
            }
            self.write_buffer(destination.id(), destination_offset, &bytes)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_render_pass(
            &mut self,
            color_attachments: &[GpuRenderPassColorAttachment],
            depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
            ops: &[RenderDrawOp],
            occlusion_resets: &[(GpuQuerySet, u32)],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            if color_attachments.is_empty() || color_attachments.len() > 4 {
                return Err(format!(
                    "render pass color attachment count {} outside 1..=4",
                    color_attachments.len()
                ));
            }
            for &(qs, idx) in occlusion_resets {
                let set = self
                    .query_sets
                    .get_mut(&qs.id())
                    .ok_or_else(|| format!("unknown gpu occlusion query set {}", qs.id()))?;
                if set.query_type != GpuQueryType::Occlusion {
                    return Err(
                        "render pass occlusion query requires Occlusion query set".to_string()
                    );
                }
                let count = set.values.len();
                let slot = set
                    .values
                    .get_mut(idx as usize)
                    .ok_or_else(|| format!("occlusion query index {idx} exceeds count {count}"))?;
                *slot = 0;
            }
            let mut color_ids: Vec<u64> = Vec::with_capacity(color_attachments.len());
            let mut targets: Vec<SwTexture> = Vec::with_capacity(color_attachments.len());
            let mut resolve_slots: Vec<Option<(u64, SwTexture)>> =
                Vec::with_capacity(color_attachments.len());
            let mut depth_slot: Option<(u64, SwTexture)> = None;

            let restore_all = |textures: &mut HashMap<u64, SwTexture>,
                               color_ids: Vec<u64>,
                               targets: Vec<SwTexture>,
                               resolve_slots: Vec<Option<(u64, SwTexture)>>,
                               depth_slot: Option<(u64, SwTexture)>| {
                for (id, tex) in color_ids.into_iter().zip(targets) {
                    textures.insert(id, tex);
                }
                for slot in resolve_slots.into_iter().flatten() {
                    textures.insert(slot.0, slot.1);
                }
                if let Some((d_id, dtex)) = depth_slot {
                    textures.insert(d_id, dtex);
                }
            };

            let mut pass_dims: Option<(u32, u32, u32)> = None;
            let mut used_ids: Vec<u64> = Vec::with_capacity(color_attachments.len() * 2 + 1);
            for att in color_attachments {
                let tid = att.texture.id();
                if used_ids.contains(&tid) {
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err("color attachments cannot alias each other".to_string());
                }
                let Some(tex) = self.textures.remove(&tid) else {
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(format!("unknown render target texture {tid}"));
                };
                if tex.format.is_depth() || tex.view_dimension == GpuTextureViewDimension::D3 {
                    self.textures.insert(tid, tex);
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(
                        "color attachment cannot use a depth or 3d texture format".to_string()
                    );
                }
                if !tex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                    self.textures.insert(tid, tex);
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err("render target texture missing RENDER_ATTACHMENT usage".to_string());
                }
                let dims = (tex.width, tex.height, tex.sample_count);
                if let Some(expected) = pass_dims {
                    if dims != expected {
                        self.textures.insert(tid, tex);
                        restore_all(
                            &mut self.textures,
                            color_ids,
                            targets,
                            resolve_slots,
                            depth_slot,
                        );
                        return Err(
                            "all render pass color attachments must share dimensions and sample_count"
                                .to_string(),
                        );
                    }
                } else {
                    pass_dims = Some(dims);
                }
                used_ids.push(tid);
                let mut res_entry: Option<(u64, SwTexture)> = None;
                if let Some(res_handle) = att.resolve_target {
                    let rid = res_handle.id();
                    if tex.sample_count <= 1 || used_ids.contains(&rid) {
                        let not_msaa = tex.sample_count <= 1;
                        self.textures.insert(tid, tex);
                        restore_all(
                            &mut self.textures,
                            color_ids,
                            targets,
                            resolve_slots,
                            depth_slot,
                        );
                        return Err(if not_msaa {
                            "resolve_target requires a multisampled color attachment".to_string()
                        } else {
                            "resolve_target cannot alias another attachment".to_string()
                        });
                    }
                    let Some(rtex) = self.textures.remove(&rid) else {
                        self.textures.insert(tid, tex);
                        restore_all(
                            &mut self.textures,
                            color_ids,
                            targets,
                            resolve_slots,
                            depth_slot,
                        );
                        return Err(format!("unknown resolve target texture {rid}"));
                    };
                    if rtex.format.is_depth()
                        || rtex.sample_count != 1
                        || rtex.width != tex.width
                        || rtex.height != tex.height
                        || rtex.format != tex.format
                        || !rtex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                    {
                        self.textures.insert(tid, tex);
                        self.textures.insert(rid, rtex);
                        restore_all(
                            &mut self.textures,
                            color_ids,
                            targets,
                            resolve_slots,
                            depth_slot,
                        );
                        return Err(
                            "resolve_target must be a single-sampled RENDER_ATTACHMENT matching color dimensions and format"
                                .to_string(),
                        );
                    }
                    used_ids.push(rid);
                    res_entry = Some((rid, rtex));
                }
                color_ids.push(tid);
                targets.push(tex);
                resolve_slots.push(res_entry);
            }
            let (tw, th, tsc) = pass_dims.unwrap();

            if let Some(ds_att) = depth_stencil {
                let d_id = ds_att.texture.id();
                if used_ids.contains(&d_id) {
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(
                        "depth attachment cannot alias color or resolve attachment".to_string()
                    );
                }
                let Some(mut dtex) = self.textures.remove(&d_id) else {
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(format!("unknown depth texture {d_id}"));
                };
                if !dtex.format.is_depth()
                    || !dtex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                {
                    self.textures.insert(d_id, dtex);
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(
                        "depth attachment requires depth format and RENDER_ATTACHMENT usage"
                            .to_string(),
                    );
                }
                if dtex.width != tw || dtex.height != th || dtex.sample_count != tsc {
                    self.textures.insert(d_id, dtex);
                    restore_all(
                        &mut self.textures,
                        color_ids,
                        targets,
                        resolve_slots,
                        depth_slot,
                    );
                    return Err(
                        "depth attachment dimensions and sample_count must match color attachment"
                            .to_string(),
                    );
                }
                if let GpuDepthLoadOp::Clear(clear_z) = ds_att.depth_load_op {
                    if !clear_z.is_finite() || !(0.0..=1.0).contains(&clear_z) {
                        self.textures.insert(d_id, dtex);
                        restore_all(
                            &mut self.textures,
                            color_ids,
                            targets,
                            resolve_slots,
                            depth_slot,
                        );
                        return Err(format!(
                            "depth clear value {clear_z} must be finite and within 0.0..=1.0"
                        ));
                    }
                    let q = quantize_depth(dtex.format, clear_z).to_le_bytes();
                    for px in dtex.level0_mut().as_chunks_mut::<4>().0 {
                        *px = q;
                    }
                }
                if dtex.format.has_stencil()
                    && let Some(GpuStencilLoadOp::Clear(clear_s)) = ds_att.stencil_load_op
                {
                    dtex.stencil.fill((clear_s & 0xff) as u8);
                }
                depth_slot = Some((d_id, dtex));
            }
            for (att, target) in color_attachments.iter().zip(targets.iter_mut()) {
                if let GpuLoadOp::Clear(rgba) = att.load_op {
                    let fmt = target.format;
                    let bpp = fmt.bytes_per_pixel() as usize;
                    let mut encoded = [0u8; 8];
                    encode_pixel_slice(fmt, rgba, &mut encoded[..bpp]);
                    for px in target.level0_mut().chunks_exact_mut(bpp) {
                        px.copy_from_slice(&encoded[..bpp]);
                    }
                }
            }
            let mut occlusion_deltas: Vec<(u64, u32, u64)> = Vec::new();
            let res = self.execute_render_ops(
                &mut targets,
                depth_slot.as_mut().map(|(_, t)| t),
                ops,
                bind_groups,
                &mut occlusion_deltas,
            );
            if res.is_ok() {
                for (qs_id, idx, samples) in occlusion_deltas {
                    if let Some(set) = self.query_sets.get_mut(&qs_id)
                        && let Some(slot) = set.values.get_mut(idx as usize)
                    {
                        *slot = slot.saturating_add(samples);
                    }
                }
                // resolve msaa color before applying color or depth store discard
                for ((att, target), res_slot) in color_attachments
                    .iter()
                    .zip(targets.iter_mut())
                    .zip(resolve_slots.iter_mut())
                {
                    if let Some((_, rtex)) = res_slot {
                        resolve_msaa_texture(target, rtex);
                    }
                    if att.store_op == GpuStoreOp::Discard {
                        target.level0_mut().fill(0);
                    }
                }
                if let (Some(ds_att), Some((_, dtex))) = (depth_stencil, depth_slot.as_mut()) {
                    if ds_att.depth_store_op == GpuStoreOp::Discard {
                        let q = quantize_depth(dtex.format, 1.0).to_le_bytes();
                        for px in dtex.level0_mut().as_chunks_mut::<4>().0 {
                            *px = q;
                        }
                    }
                    if dtex.format.has_stencil()
                        && ds_att.stencil_store_op == Some(GpuStoreOp::Discard)
                    {
                        dtex.stencil.fill(0);
                    }
                }
            }
            restore_all(
                &mut self.textures,
                color_ids,
                targets,
                resolve_slots,
                depth_slot,
            );
            res
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn execute_render_ops(
            &mut self,
            targets: &mut [SwTexture],
            mut depth_tex: Option<&mut SwTexture>,
            ops: &[RenderDrawOp],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            occlusion_deltas: &mut Vec<(u64, u32, u64)>,
        ) -> Result<(), String> {
            let (tw, th, tsc) = (targets[0].width, targets[0].height, targets[0].sample_count);
            for op in ops {
                let pipe = self
                    .render_pipelines
                    .get(&op.pipeline.id())
                    .cloned()
                    .ok_or_else(|| format!("unknown render pipeline {}", op.pipeline.id()))?;
                if pipe.sample_count != tsc {
                    return Err(format!(
                        "render pipeline sample_count {} does not match color attachment {tsc}",
                        pipe.sample_count
                    ));
                }
                if pipe.targets.len() != targets.len() {
                    return Err(format!(
                        "render pipeline color target count {} does not match pass {}",
                        pipe.targets.len(),
                        targets.len()
                    ));
                }
                for (i, (pt, att)) in pipe.targets.iter().zip(targets.iter()).enumerate() {
                    if pt.format != att.format {
                        return Err(format!(
                            "render pipeline target {i} format {:?} does not match attachment {:?}",
                            pt.format, att.format
                        ));
                    }
                }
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
                let mut passed = 0u64;
                match &pipe.kind {
                    SwRenderKind::Solid {
                        colors,
                        uniform_binding,
                        pos_param,
                        frag_bindings,
                        frag_stmts,
                    } => {
                        let skip = match op.draw {
                            RenderDrawKind::Indirect { buffer, offset } => {
                                let [vc, ic, _, _] = self.read_indirect_u32::<4>(buffer, offset)?;
                                vc == 0 || ic == 0
                            }
                            RenderDrawKind::IndexedIndirect { buffer, offset } => {
                                let [idc, ic, _, _, _] =
                                    self.read_indirect_u32::<5>(buffer, offset)?;
                                idc == 0 || ic == 0
                            }
                            _ => false,
                        };
                        if skip {
                            continue;
                        }
                        let resolved: Vec<[f32; 4]> = if let Some((grp, bind)) = uniform_binding {
                            vec![self.read_uniform_vec4(
                                &op.bind_groups,
                                bind_groups,
                                *grp,
                                *bind,
                            )?]
                        } else {
                            colors.clone()
                        };
                        passed = self.draw_solid_with_atomics(
                            targets,
                            depth_tex.as_deref_mut(),
                            op,
                            &pipe,
                            &resolved,
                            pos_param.as_deref(),
                            frag_bindings,
                            frag_stmts,
                            bind_groups,
                            viewport,
                            bounds,
                        )?;
                    }
                    SwRenderKind::Gradient {
                        top_left,
                        bottom_right,
                    } => {
                        let skip = match op.draw {
                            RenderDrawKind::Indirect { buffer, offset } => {
                                let [vc, ic, _, _] = self.read_indirect_u32::<4>(buffer, offset)?;
                                vc == 0 || ic == 0
                            }
                            RenderDrawKind::IndexedIndirect { buffer, offset } => {
                                let [idc, ic, _, _, _] =
                                    self.read_indirect_u32::<5>(buffer, offset)?;
                                idc == 0 || ic == 0
                            }
                            _ => false,
                        };
                        if skip {
                            continue;
                        }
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
                                for s in 0..tsc {
                                    if test_and_write_depth_stencil_sample(
                                        depth_tex.as_deref_mut(),
                                        pipe.depth_stencil,
                                        op.stencil_reference,
                                        true,
                                        x,
                                        y,
                                        s,
                                        0.0,
                                    ) {
                                        write_mrt_sample(targets, &pipe.targets, x, y, s, &[c]);
                                        passed += 1;
                                    }
                                }
                            }
                        }
                    }
                    SwRenderKind::VertexColoredTriangles => {
                        passed = self.draw_vertex_triangles(
                            targets,
                            depth_tex.as_deref_mut(),
                            op,
                            &pipe,
                            viewport,
                            bounds,
                            false,
                        )?;
                    }
                    SwRenderKind::VertexColoredTriangles3d => {
                        passed = self.draw_vertex_triangles(
                            targets,
                            depth_tex.as_deref_mut(),
                            op,
                            &pipe,
                            viewport,
                            bounds,
                            true,
                        )?;
                    }
                    SwRenderKind::TexturedQuad {
                        uv_scale,
                        uv_offset,
                    } => {
                        passed = self.draw_textured_quad(
                            targets,
                            depth_tex.as_deref_mut(),
                            op,
                            &pipe,
                            bind_groups,
                            viewport,
                            bounds,
                            *uv_scale,
                            *uv_offset,
                        )?;
                    }
                    SwRenderKind::SampleSubresource {
                        array_layer,
                        depth_coord,
                        mip_level,
                        expected_dim,
                    } => {
                        passed = self.draw_sampled_subresource(
                            targets,
                            depth_tex.as_deref_mut(),
                            op,
                            &pipe,
                            bind_groups,
                            viewport,
                            bounds,
                            *array_layer,
                            *depth_coord,
                            *mip_level,
                            *expected_dim,
                        )?;
                    }
                }
                if let Some((qs, idx)) = op.occlusion_query {
                    occlusion_deltas.push((qs.id(), idx, passed));
                }
            }
            Ok(())
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_solid_with_atomics(
            &mut self,
            targets: &mut [SwTexture],
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            resolved: &[[f32; 4]],
            pos_param: Option<&str>,
            frag_bindings: &[wgsl::BindingDecl],
            frag_stmts: &[wgsl::Stmt],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            viewport: [f32; 4],
            bounds: [u32; 4],
        ) -> Result<u64, String> {
            let tsc = targets[0].sample_count;
            let [vx, vy, vw, vh] = viewport;
            let [min_x, min_y, max_x, max_y] = bounds;
            let mut frag_slices: Vec<(String, u64, usize, usize, wgsl::BindingKind, Vec<u8>)> =
                Vec::new();
            if !frag_stmts.is_empty() {
                for decl in frag_bindings {
                    if !matches!(
                        decl.kind,
                        wgsl::BindingKind::StorageAtomicU32
                            | wgsl::BindingKind::StorageReadWrite(_)
                    ) {
                        continue;
                    }
                    let group_id = op
                        .bind_groups
                        .iter()
                        .find(|(g, _)| *g == decl.group)
                        .map(|(_, id)| id.id())
                        .ok_or_else(|| format!("missing fragment bind group {}", decl.group))?;
                    let entries = bind_groups
                        .get(&group_id)
                        .ok_or_else(|| format!("unknown fragment bind group {group_id}"))?;
                    let entry = entries
                        .iter()
                        .find(|e| e.binding == decl.binding)
                        .ok_or_else(|| {
                            format!(
                                "missing fragment binding {} in group {}",
                                decl.binding, decl.group
                            )
                        })?;
                    let GpuBindingResource::Buffer {
                        buffer,
                        offset,
                        size,
                    } = entry.resource
                    else {
                        return Err("fragment storage binding expects buffer resource".to_string());
                    };
                    let buf = self.buffers.get(&buffer.id()).ok_or_else(|| {
                        format!("unknown fragment storage buffer {}", buffer.id())
                    })?;
                    let start = usize::try_from(offset)
                        .map_err(|_| "fragment buffer binding offset overflow".to_string())?;
                    if start > buf.data.len() {
                        return Err(
                            "fragment buffer binding offset exceeds buffer size".to_string()
                        );
                    }
                    let len = match size {
                        Some(s) => usize::try_from(s)
                            .map_err(|_| "fragment buffer binding size overflow".to_string())?,
                        None => buf.data.len() - start,
                    };
                    let end = start
                        .checked_add(len)
                        .filter(|&e| e <= buf.data.len())
                        .ok_or_else(|| {
                            "fragment buffer binding range exceeds buffer size".to_string()
                        })?;
                    frag_slices.push((
                        decl.name.clone(),
                        buffer.id(),
                        start,
                        end,
                        decl.kind.clone(),
                        buf.data[start..end].to_vec(),
                    ));
                }
            }
            let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
            let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
            let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
            let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
            let mut passed = 0u64;
            {
                let mut frag_map: HashMap<String, wgsl::BoundBufferSlice<'_>> = HashMap::new();
                for (name, _, _, _, kind, slice) in &mut frag_slices {
                    frag_map.insert(
                        name.clone(),
                        wgsl::BoundBufferSlice {
                            bytes: slice.as_mut_slice(),
                            kind: kind.clone(),
                        },
                    );
                }
                for y in y0..y1 {
                    for x in x0..x1 {
                        let mut pixel_passed = false;
                        for s in 0..tsc {
                            if test_and_write_depth_stencil_sample(
                                depth_tex.as_deref_mut(),
                                pipe.depth_stencil,
                                op.stencil_reference,
                                true,
                                x,
                                y,
                                s,
                                0.0,
                            ) {
                                write_mrt_sample(targets, &pipe.targets, x, y, s, resolved);
                                passed += 1;
                                pixel_passed = true;
                            }
                        }
                        if pixel_passed && !frag_stmts.is_empty() {
                            wgsl::eval_fragment_stmts(
                                pos_param,
                                [x as f32 + 0.5, y as f32 + 0.5, 0.0, 1.0],
                                frag_bindings,
                                frag_stmts,
                                &mut frag_map,
                            )?;
                        }
                    }
                }
            }
            for (_, buf_id, start, end, _, data) in frag_slices {
                if let Some(buf) = self.buffers.get_mut(&buf_id) {
                    buf.data[start..end].copy_from_slice(&data);
                }
            }
            Ok(passed)
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_vertex_triangles(
            &self,
            targets: &mut [SwTexture],
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            viewport: [f32; 4],
            bounds: [u32; 4],
            is_3d: bool,
        ) -> Result<u64, String> {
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

            let (resolved_draw, instance_count) = match op.draw {
                RenderDrawKind::NonIndexed {
                    vertex_count,
                    first_vertex,
                } => (
                    RenderDrawKind::NonIndexed {
                        vertex_count,
                        first_vertex,
                    },
                    1u32,
                ),
                RenderDrawKind::Indexed {
                    index_count,
                    first_index,
                    base_vertex,
                } => (
                    RenderDrawKind::Indexed {
                        index_count,
                        first_index,
                        base_vertex,
                    },
                    1u32,
                ),
                RenderDrawKind::Indirect { buffer, offset } => {
                    let [vertex_count, instance_count, first_vertex, _] =
                        self.read_indirect_u32::<4>(buffer, offset)?;
                    (
                        RenderDrawKind::NonIndexed {
                            vertex_count,
                            first_vertex,
                        },
                        instance_count,
                    )
                }
                RenderDrawKind::IndexedIndirect { buffer, offset } => {
                    let [index_count, instance_count, first_index, base_vertex_u32, _] =
                        self.read_indirect_u32::<5>(buffer, offset)?;
                    (
                        RenderDrawKind::Indexed {
                            index_count,
                            first_index,
                            base_vertex: base_vertex_u32 as i32,
                        },
                        instance_count,
                    )
                }
            };
            if instance_count == 0 {
                return Ok(0);
            }

            let indices: Option<(Vec<u32>, i32)> = match resolved_draw {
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
                _ => None,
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

            let tri_count = match (&indices, resolved_draw) {
                (Some((list, _)), _) => list.len() / 3,
                (None, RenderDrawKind::NonIndexed { vertex_count, .. }) => {
                    (vertex_count / 3) as usize
                }
                _ => 0,
            };

            let sample_offsets: &[(f32, f32)] = if targets[0].sample_count == 4 {
                &MSAA4_OFFSETS
            } else {
                &[(0.0, 0.0)]
            };

            let mut passed = 0u64;
            for _ in 0..instance_count.min(65_536) {
                for tri in 0..tri_count {
                    let v_indices = match (&indices, resolved_draw) {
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
                            let (Some(i1), Some(i2)) = (i0.checked_add(1), i0.checked_add(2))
                            else {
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
                    // d3d11 default FrontCounterClockwise=false treats screen-space cw (area < 0) as front
                    let is_front_facing = area < 0.0;
                    let inv = 1.0 / area;
                    let tri_bias = compute_triangle_depth_bias(pipe.depth_stencil, p0, p1, p2, inv);
                    // d3d11 top-left fill rule prevents double-rasterizing shared triangle edges
                    let is_top_left = |a: [f32; 3], b: [f32; 3]| -> bool {
                        b[1] < a[1] || (b[1] == a[1] && b[0] > a[0])
                    };
                    let (tl0, tl1, tl2) = if is_front_facing {
                        (
                            is_top_left(p1, p2),
                            is_top_left(p2, p0),
                            is_top_left(p0, p1),
                        )
                    } else {
                        (
                            is_top_left(p2, p1),
                            is_top_left(p0, p2),
                            is_top_left(p1, p0),
                        )
                    };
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
                            for (s_idx, &(ox, oy)) in sample_offsets.iter().enumerate() {
                                let p = [x as f32 + 0.5 + ox, y as f32 + 0.5 + oy];
                                let w0 = edge(p1, p2, p) * inv;
                                let w1 = edge(p2, p0, p) * inv;
                                let w2 = edge(p0, p1, p) * inv;
                                let in0 = w0 > 0.0 || (w0 == 0.0 && tl0);
                                let in1 = w1 > 0.0 || (w1 == 0.0 && tl1);
                                let in2 = w2 > 0.0 || (w2 == 0.0 && tl2);
                                if in0 && in1 && in2 {
                                    let raw_z = w0 * p0[2] + w1 * p1[2] + w2 * p2[2];
                                    if !(0.0..=1.0).contains(&raw_z) {
                                        continue;
                                    }
                                    let z = (raw_z + tri_bias).clamp(0.0, 1.0);
                                    if !test_and_write_depth_stencil_sample(
                                        depth_tex.as_deref_mut(),
                                        pipe.depth_stencil,
                                        op.stencil_reference,
                                        is_front_facing,
                                        x,
                                        y,
                                        s_idx as u32,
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
                                    write_mrt_sample(
                                        targets,
                                        &pipe.targets,
                                        x,
                                        y,
                                        s_idx as u32,
                                        &[color],
                                    );
                                    passed += 1;
                                }
                            }
                        }
                    }
                }
            }
            Ok(passed)
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_textured_quad(
            &self,
            targets: &mut [SwTexture],
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            viewport: [f32; 4],
            bounds: [u32; 4],
            uv_scale: [f32; 2],
            uv_offset: [f32; 2],
        ) -> Result<u64, String> {
            let tsc = targets[0].sample_count;
            let skip = match op.draw {
                RenderDrawKind::Indirect { buffer, offset } => {
                    let [vc, ic, _, _] = self.read_indirect_u32::<4>(buffer, offset)?;
                    vc == 0 || ic == 0
                }
                RenderDrawKind::IndexedIndirect { buffer, offset } => {
                    let [idc, ic, _, _, _] = self.read_indirect_u32::<5>(buffer, offset)?;
                    idc == 0 || ic == 0
                }
                _ => false,
            };
            if skip {
                return Ok(0);
            }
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
            let mut passed = 0u64;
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
                    let c = sample_texture(src_tex, sampler, u, v);
                    for s in 0..tsc {
                        if test_and_write_depth_stencil_sample(
                            depth_tex.as_deref_mut(),
                            pipe.depth_stencil,
                            op.stencil_reference,
                            true,
                            x,
                            y,
                            s,
                            0.0,
                        ) {
                            write_mrt_sample(targets, &pipe.targets, x, y, s, &[c]);
                            passed += 1;
                        }
                    }
                }
            }
            Ok(passed)
        }

        #[allow(clippy::too_many_arguments)]
        #[cfg_attr(debug_assertions, inline(never))]
        fn draw_sampled_subresource(
            &self,
            targets: &mut [SwTexture],
            mut depth_tex: Option<&mut SwTexture>,
            op: &RenderDrawOp,
            pipe: &SwRenderPipeline,
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
            viewport: [f32; 4],
            bounds: [u32; 4],
            array_layer: u32,
            depth_coord: f32,
            mip_level: f32,
            expected_dim: GpuTextureViewDimension,
        ) -> Result<u64, String> {
            let tsc = targets[0].sample_count;
            let group_id = op
                .bind_groups
                .iter()
                .find(|(g, _)| *g == 0)
                .map(|(_, id)| id.id())
                .ok_or_else(|| "subresource sample requires bind group 0".to_string())?;
            let entries = bind_groups
                .get(&group_id)
                .ok_or_else(|| format!("unknown bind group {group_id}"))?;
            let src_tex_handle = entries
                .iter()
                .find_map(|e| match e.resource {
                    GpuBindingResource::Texture(tex) if e.binding == 0 => Some(tex),
                    _ => None,
                })
                .ok_or_else(|| "subresource sample missing texture at binding 0".to_string())?;
            let src_tex = self
                .textures
                .get(&src_tex_handle.id())
                .ok_or_else(|| "unknown sampled source texture".to_string())?;
            if src_tex.view_dimension != expected_dim {
                return Err(format!(
                    "render pipeline expects {expected_dim:?} texture, got {:?}",
                    src_tex.view_dimension
                ));
            }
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
            let mip_u32 = mip_level.max(0.0).round() as u32;
            let [vx, vy, vw, vh] = viewport;
            let [min_x, min_y, max_x, max_y] = bounds;
            let x0 = (vx.max(0.0).floor() as u32).max(min_x).min(max_x);
            let y0 = (vy.max(0.0).floor() as u32).max(min_y).min(max_y);
            let x1 = ((vx + vw).ceil().max(0.0) as u32).min(max_x);
            let y1 = ((vy + vh).ceil().max(0.0) as u32).min(max_y);
            let mut passed = 0u64;
            for y in y0..y1 {
                let v = if vh > 0.0 {
                    (y as f32 + 0.5 - vy) / vh
                } else {
                    0.0
                };
                for x in x0..x1 {
                    let u = if vw > 0.0 {
                        (x as f32 + 0.5 - vx) / vw
                    } else {
                        0.0
                    };
                    let c = if expected_dim == GpuTextureViewDimension::D3 {
                        sample_texture_3d(src_tex, mip_u32, sampler, u, v, depth_coord)
                    } else {
                        sample_texture_subresource(src_tex, mip_u32, array_layer, sampler, u, v)
                    };
                    for s in 0..tsc {
                        if test_and_write_depth_stencil_sample(
                            depth_tex.as_deref_mut(),
                            pipe.depth_stencil,
                            op.stencil_reference,
                            true,
                            x,
                            y,
                            s,
                            0.0,
                        ) {
                            write_mrt_sample(targets, &pipe.targets, x, y, s, &[c]);
                            passed += 1;
                        }
                    }
                }
            }
            Ok(passed)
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
    use windows::Win32::Foundation::{HANDLE, HMODULE, RECT, S_FALSE, S_OK};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
        D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
        D3D_SHADER_MACRO, D3D11_SRV_DIMENSION_BUFFEREX, D3D11_SRV_DIMENSION_TEXTURE2D,
        D3D11_SRV_DIMENSION_TEXTURE2DARRAY, D3D11_SRV_DIMENSION_TEXTURE3D,
        D3D11_SRV_DIMENSION_TEXTURECUBE, ID3DBlob,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DEPTH_STENCIL, D3D11_BIND_INDEX_BUFFER,
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
        D3D11_BIND_VERTEX_BUFFER, D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE,
        D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_BUFFER_UAV,
        D3D11_BUFFER_UAV_FLAG_RAW, D3D11_BUFFEREX_SRV, D3D11_BUFFEREX_SRV_FLAG_RAW,
        D3D11_CLEAR_DEPTH, D3D11_CLEAR_STENCIL, D3D11_COMPARISON_ALWAYS, D3D11_COMPARISON_EQUAL,
        D3D11_COMPARISON_FUNC, D3D11_COMPARISON_GREATER, D3D11_COMPARISON_GREATER_EQUAL,
        D3D11_COMPARISON_LESS, D3D11_COMPARISON_LESS_EQUAL, D3D11_COMPARISON_NEVER,
        D3D11_COMPARISON_NOT_EQUAL, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_FLAG, D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC,
        D3D11_DEPTH_STENCIL_VIEW_DESC, D3D11_DEPTH_STENCIL_VIEW_DESC_0, D3D11_DEPTH_STENCILOP_DESC,
        D3D11_DEPTH_WRITE_MASK_ALL, D3D11_DEPTH_WRITE_MASK_ZERO, D3D11_DSV_DIMENSION_TEXTURE2DMS,
        D3D11_FILL_SOLID, D3D11_FILTER_MIN_LINEAR_MAG_MIP_POINT,
        D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT, D3D11_FILTER_MIN_MAG_MIP_POINT,
        D3D11_FILTER_MIN_POINT_MAG_LINEAR_MIP_POINT, D3D11_INPUT_ELEMENT_DESC,
        D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC, D3D11_QUERY_OCCLUSION,
        D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_RASTERIZER_DESC,
        D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
        D3D11_RENDER_TARGET_VIEW_DESC_0, D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS,
        D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS, D3D11_RESOURCE_MISC_TEXTURECUBE,
        D3D11_RTV_DIMENSION_TEXTURE2DMS, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
        D3D11_STANDARD_MULTISAMPLE_PATTERN, D3D11_STENCIL_OP, D3D11_STENCIL_OP_DECR,
        D3D11_STENCIL_OP_DECR_SAT, D3D11_STENCIL_OP_INCR, D3D11_STENCIL_OP_INCR_SAT,
        D3D11_STENCIL_OP_INVERT, D3D11_STENCIL_OP_KEEP, D3D11_STENCIL_OP_REPLACE,
        D3D11_STENCIL_OP_ZERO, D3D11_TEX2D_ARRAY_SRV, D3D11_TEX2D_SRV, D3D11_TEX2D_UAV,
        D3D11_TEX2DMS_DSV, D3D11_TEX2DMS_RTV, D3D11_TEX3D_SRV, D3D11_TEX3D_UAV, D3D11_TEXCUBE_SRV,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE_ADDRESS_MIRROR, D3D11_TEXTURE_ADDRESS_MODE,
        D3D11_TEXTURE_ADDRESS_WRAP, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE3D_DESC,
        D3D11_UAV_DIMENSION_BUFFER, D3D11_UAV_DIMENSION_TEXTURE2D, D3D11_UAV_DIMENSION_TEXTURE3D,
        D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_UNORDERED_ACCESS_VIEW_DESC_0, D3D11_USAGE_DEFAULT,
        D3D11_USAGE_STAGING, D3D11_VIEWPORT, ID3D11Asynchronous, ID3D11BlendState, ID3D11Buffer,
        ID3D11ComputeShader, ID3D11DepthStencilState, ID3D11DepthStencilView, ID3D11Device,
        ID3D11Device1, ID3D11DeviceContext, ID3D11InputLayout, ID3D11PixelShader, ID3D11Query,
        ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11Resource, ID3D11SamplerState,
        ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11Texture3D, ID3D11UnorderedAccessView,
        ID3D11VertexShader,
    };
    #[cfg(feature = "windowed")]
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_D24_UNORM_S8_UINT,
        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32_UINT, DXGI_FORMAT_R32G32_FLOAT,
        DXGI_FORMAT_R32G32B32_FLOAT, DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;
    #[cfg(feature = "windowed")]
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIResource1,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    #[cfg(feature = "windowed")]
    use windows::core::PCWSTR;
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
            GpuTextureFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
            GpuTextureFormat::Rgb10a2Unorm => DXGI_FORMAT_R10G10B10A2_UNORM,
            GpuTextureFormat::R32Uint => DXGI_FORMAT_R32_UINT,
            GpuTextureFormat::R32Float => DXGI_FORMAT_R32_FLOAT,
            GpuTextureFormat::Depth24Plus | GpuTextureFormat::Depth24PlusStencil8 => {
                DXGI_FORMAT_D24_UNORM_S8_UINT
            }
            GpuTextureFormat::Depth32Float => DXGI_FORMAT_D32_FLOAT,
        }
    }

    fn d3d_stencil_op(op: GpuStencilOperation) -> D3D11_STENCIL_OP {
        match op {
            GpuStencilOperation::Keep => D3D11_STENCIL_OP_KEEP,
            GpuStencilOperation::Zero => D3D11_STENCIL_OP_ZERO,
            GpuStencilOperation::Replace => D3D11_STENCIL_OP_REPLACE,
            GpuStencilOperation::Invert => D3D11_STENCIL_OP_INVERT,
            GpuStencilOperation::IncrementClamp => D3D11_STENCIL_OP_INCR_SAT,
            GpuStencilOperation::DecrementClamp => D3D11_STENCIL_OP_DECR_SAT,
            GpuStencilOperation::IncrementWrap => D3D11_STENCIL_OP_INCR,
            GpuStencilOperation::DecrementWrap => D3D11_STENCIL_OP_DECR,
        }
    }

    fn d3d_stencil_face(face: GpuStencilFaceState) -> D3D11_DEPTH_STENCILOP_DESC {
        D3D11_DEPTH_STENCILOP_DESC {
            StencilFailOp: d3d_stencil_op(face.fail_op),
            StencilDepthFailOp: d3d_stencil_op(face.depth_fail_op),
            StencilPassOp: d3d_stencil_op(face.pass_op),
            StencilFunc: d3d_compare(face.compare),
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

    #[derive(Clone)]
    enum D3dTextureResource {
        Tex2D(ID3D11Texture2D),
        Tex3D(ID3D11Texture3D),
    }

    impl D3dTextureResource {
        fn as_resource(&self) -> Result<ID3D11Resource, String> {
            match self {
                Self::Tex2D(t) => t
                    .cast()
                    .map_err(|e| format!("d3d11 Texture2D resource cast failed: {e}")),
                Self::Tex3D(t) => t
                    .cast()
                    .map_err(|e| format!("d3d11 Texture3D resource cast failed: {e}")),
            }
        }

        fn as_tex2d(&self) -> Result<&ID3D11Texture2D, String> {
            match self {
                Self::Tex2D(t) => Ok(t),
                Self::Tex3D(_) => Err("operation requires a 2d texture resource".to_string()),
            }
        }
    }

    struct D3dTexture {
        resource: D3dTextureResource,
        width: u32,
        height: u32,
        mip_level_count: u32,
        array_layers: u32,
        view_dimension: GpuTextureViewDimension,
        format: GpuTextureFormat,
        usage: GpuTextureUsage,
        sample_count: u32,
        rtv: Option<ID3D11RenderTargetView>,
        dsv: Option<ID3D11DepthStencilView>,
        srv: Option<ID3D11ShaderResourceView>,
        uav: Option<ID3D11UnorderedAccessView>,
        // lazily created keyed-mutex shared export surface for zero-readback presenter handoff
        #[cfg(feature = "windowed")]
        shared_export: Option<(ID3D11Texture2D, IDXGIKeyedMutex)>,
    }

    impl D3dTexture {
        fn mip_dims(&self, mip_level: u32) -> (u32, u32) {
            let w = self.width.checked_shr(mip_level).unwrap_or(0).max(1);
            let h = self.height.checked_shr(mip_level).unwrap_or(0).max(1);
            (w, h)
        }

        fn mip_dims_3d(&self, mip_level: u32) -> (u32, u32, u32) {
            let (w, h) = self.mip_dims(mip_level);
            let d = if self.view_dimension == GpuTextureViewDimension::D3 {
                self.array_layers.checked_shr(mip_level).unwrap_or(0).max(1)
            } else {
                self.array_layers
            };
            (w, h, d)
        }

        fn subresource(&self, mip_level: u32, array_layer: u32) -> Option<u32> {
            if self.view_dimension == GpuTextureViewDimension::D3 {
                let (_, _, md) = self.mip_dims_3d(mip_level);
                return (mip_level < self.mip_level_count && array_layer < md).then_some(mip_level);
            }
            if mip_level >= self.mip_level_count || array_layer >= self.array_layers {
                return None;
            }
            array_layer
                .checked_mul(self.mip_level_count)?
                .checked_add(mip_level)
        }
    }

    struct D3dQuerySet {
        query_type: GpuQueryType,
        resolved: Vec<u64>,
        pending_occlusion: Vec<Vec<ID3D11Query>>,
        pending_timestamps: Vec<Option<(ID3D11Query, ID3D11Query, u64)>>,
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
        rasterizer: Option<ID3D11RasterizerState>,
        target_formats: Vec<GpuTextureFormat>,
        depth_stencil: Option<ID3D11DepthStencilState>,
        depth_format: Option<GpuTextureFormat>,
        sample_count: u32,
        uniform_binding: Option<(u32, u32)>,
        ps_uav_bindings: Vec<(u32, u32)>,
        uses_texture: bool,
        expected_texture_dim: Option<GpuTextureViewDimension>,
    }

    pub(super) struct D3d11Backend {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        rasterizer: ID3D11RasterizerState,
        rasterizer_msaa: ID3D11RasterizerState,
        sampler: ID3D11SamplerState,
        buffers: HashMap<u64, D3dBuffer>,
        textures: HashMap<u64, D3dTexture>,
        samplers: HashMap<u64, ID3D11SamplerState>,
        query_sets: HashMap<u64, D3dQuerySet>,
        compute_pipelines: HashMap<u64, D3dComputePipeline>,
        render_pipelines: HashMap<u64, D3dRenderPipeline>,
        clock_origin: std::time::Instant,
        last_timestamp_ns: u64,
        cached_timestamp_period_ns: Option<f64>,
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

            let rs_msaa_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: true.into(),
                MultisampleEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer_msaa = None;
            // safety: creates multisampled rasterizer state for msaa render targets
            unsafe { device.CreateRasterizerState(&rs_msaa_desc, Some(&mut rasterizer_msaa)) }
                .map_err(|e| format!("CreateRasterizerState msaa failed: {e}"))?;
            let rasterizer_msaa =
                rasterizer_msaa.ok_or("CreateRasterizerState msaa returned none")?;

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
                rasterizer_msaa,
                sampler,
                buffers: HashMap::new(),
                textures: HashMap::new(),
                samplers: HashMap::new(),
                query_sets: HashMap::new(),
                compute_pipelines: HashMap::new(),
                render_pipelines: HashMap::new(),
                clock_origin: std::time::Instant::now(),
                last_timestamp_ns: 0,
                cached_timestamp_period_ns: None,
            })
        }

        fn make_blend(&self, targets: &[GpuColorTargetState]) -> Result<ID3D11BlendState, String> {
            let mut desc = D3D11_BLEND_DESC {
                IndependentBlendEnable: true.into(),
                ..Default::default()
            };
            for (i, target) in targets.iter().take(4).enumerate() {
                let write_mask = target.write_mask.bits() & 0x0f;
                desc.RenderTarget[i] = match target.blend {
                    GpuBlendState::Replace => D3D11_RENDER_TARGET_BLEND_DESC {
                        BlendEnable: false.into(),
                        RenderTargetWriteMask: write_mask,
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
                        RenderTargetWriteMask: write_mask,
                    },
                };
            }
            let mut blend = None;
            // safety: creates blend state on owned d3d11 device
            unsafe { self.device.CreateBlendState(&desc, Some(&mut blend)) }
                .map_err(|e| format!("CreateBlendState failed: {e}"))?;
            blend.ok_or_else(|| "CreateBlendState returned none".to_string())
        }

        fn make_rasterizer(
            &self,
            sample_count: u32,
            ds: Option<GpuDepthStencilExState>,
        ) -> Result<Option<ID3D11RasterizerState>, String> {
            let Some(ds) = ds else {
                return Ok(None);
            };
            if ds.depth_bias == 0 && ds.depth_bias_slope_scale == 0.0 && ds.depth_bias_clamp == 0.0
            {
                return Ok(None);
            }
            let rs_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthBias: ds.depth_bias,
                DepthBiasClamp: ds.depth_bias_clamp,
                SlopeScaledDepthBias: ds.depth_bias_slope_scale,
                DepthClipEnable: true.into(),
                ScissorEnable: true.into(),
                MultisampleEnable: (sample_count > 1).into(),
                ..Default::default()
            };
            let mut rs = None;
            // safety: creates solid no-cull scissor-enabled rasterizer with configured depth bias
            unsafe { self.device.CreateRasterizerState(&rs_desc, Some(&mut rs)) }
                .map_err(|e| format!("CreateRasterizerState depth bias failed: {e}"))?;
            Ok(Some(rs.ok_or_else(|| {
                "CreateRasterizerState returned none".to_string()
            })?))
        }

        fn make_depth_stencil(
            &self,
            state: GpuDepthStencilExState,
        ) -> Result<ID3D11DepthStencilState, String> {
            let has_stencil = state.format.has_stencil();
            let desc = D3D11_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: if state.depth_write_enabled {
                    D3D11_DEPTH_WRITE_MASK_ALL
                } else {
                    D3D11_DEPTH_WRITE_MASK_ZERO
                },
                DepthFunc: d3d_compare(state.depth_compare),
                StencilEnable: has_stencil.into(),
                StencilReadMask: (state.stencil_read_mask & 0xff) as u8,
                StencilWriteMask: (state.stencil_write_mask & 0xff) as u8,
                FrontFace: d3d_stencil_face(state.stencil_front),
                BackFace: d3d_stencil_face(state.stencil_back),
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
            let null_rtvs: [Option<ID3D11RenderTargetView>; 4] = Default::default();
            let null_uavs: [Option<ID3D11UnorderedAccessView>; MAX_UAV_SLOTS] = Default::default();
            // safety: detaches render targets, ps uavs, depth-stencil, index buffer, and shader slots
            unsafe {
                self.context.OMSetRenderTargetsAndUnorderedAccessViews(
                    Some(&null_rtvs[..1]),
                    None,
                    1,
                    (MAX_UAV_SLOTS - 1) as u32,
                    Some(null_uavs.as_ptr()),
                    None,
                );
                self.context.OMSetRenderTargets(Some(&null_rtvs), None);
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
            let (logical_size, needs_shadow_cb, byte_width) = {
                let buf = self
                    .buffers
                    .get(&buf_id)
                    .ok_or_else(|| format!("unknown uniform buffer {buf_id}"))?;
                (
                    buf.logical_size,
                    buf.usage.contains(GpuBufferUsage::STORAGE)
                        || buf.usage.contains(GpuBufferUsage::INDIRECT),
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
            if offset == 0 && !needs_shadow_cb && (size.is_none() || end == logical_size) {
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
            let is_indirect = desc.usage.contains(GpuBufferUsage::INDIRECT);
            let staging_only = desc.usage.contains(GpuBufferUsage::MAP_READ)
                && !is_storage
                && !is_uniform
                && !is_vertex
                && !is_index
                && !is_indirect;
            let is_pure_cb = is_uniform && !is_storage && !is_indirect;
            let indirect_misc = if is_indirect {
                D3D11_RESOURCE_MISC_DRAWINDIRECT_ARGS.0 as u32
            } else {
                0u32
            };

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
                    (D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32) | indirect_misc,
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
                if flags == 0 && !is_indirect {
                    // default copyable gpu buffer needs at least one bind flag on d3d11
                    flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
                (D3D11_USAGE_DEFAULT, flags, 0u32, indirect_misc)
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

        #[cfg_attr(debug_assertions, inline(never))]
        fn create_texture_ex(
            &mut self,
            id: u64,
            desc: &GpuTextureExDescriptor,
        ) -> Result<(), String> {
            let is_depth = desc.format.is_depth();
            let fmt = dxgi_format(desc.format);
            if desc.view_dimension == GpuTextureViewDimension::D3 {
                let mut bind_flags = 0u32;
                if desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
                    bind_flags |= D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
                if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
                    bind_flags |= D3D11_BIND_UNORDERED_ACCESS.0 as u32;
                }
                if bind_flags == 0 {
                    bind_flags = D3D11_BIND_SHADER_RESOURCE.0 as u32;
                }
                let tex3d_desc = D3D11_TEXTURE3D_DESC {
                    Width: desc.width,
                    Height: desc.height,
                    Depth: desc.depth_or_array_layers,
                    MipLevels: desc.mip_level_count,
                    Format: fmt,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: bind_flags,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut resource = None;
                // safety: creates default 3d texture on owned d3d11 device
                unsafe {
                    self.device
                        .CreateTexture3D(&tex3d_desc, None, Some(&mut resource))
                }
                .map_err(|e| format!("d3d11 CreateTexture3D failed: {e}"))?;
                let resource = resource.ok_or("d3d11 CreateTexture3D returned none")?;
                let srv = if desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING) {
                    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE3D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture3D: D3D11_TEX3D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: desc.mip_level_count,
                            },
                        },
                    };
                    let mut srv_out = None;
                    // safety: 3d texture created with shader_resource bind flag
                    unsafe {
                        self.device.CreateShaderResourceView(
                            &resource,
                            Some(&srv_desc),
                            Some(&mut srv_out),
                        )
                    }
                    .map_err(|e| format!("d3d11 CreateShaderResourceView 3d failed: {e}"))?;
                    srv_out
                } else {
                    None
                };
                let uav = if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING) {
                    let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE3D,
                        Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Texture3D: D3D11_TEX3D_UAV {
                                MipSlice: 0,
                                FirstWSlice: 0,
                                WSize: desc.depth_or_array_layers,
                            },
                        },
                    };
                    let mut uav_out = None;
                    // safety: 3d texture created with unordered_access bind flag
                    unsafe {
                        self.device.CreateUnorderedAccessView(
                            &resource,
                            Some(&uav_desc),
                            Some(&mut uav_out),
                        )
                    }
                    .map_err(|e| format!("d3d11 CreateUnorderedAccessView 3d failed: {e}"))?;
                    uav_out
                } else {
                    None
                };
                self.textures.insert(
                    id,
                    D3dTexture {
                        resource: D3dTextureResource::Tex3D(resource),
                        width: desc.width,
                        height: desc.height,
                        mip_level_count: desc.mip_level_count,
                        array_layers: desc.depth_or_array_layers,
                        view_dimension: GpuTextureViewDimension::D3,
                        format: desc.format,
                        usage: desc.usage,
                        sample_count: 1,
                        rtv: None,
                        dsv: None,
                        srv,
                        uav,
                        #[cfg(feature = "windowed")]
                        shared_export: None,
                    },
                );
                return Ok(());
            }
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
            let quality = if desc.sample_count > 1 {
                // safety: queries device multisample support before requesting standard pattern
                let levels = unsafe {
                    self.device
                        .CheckMultisampleQualityLevels(fmt, desc.sample_count)
                }
                .map_err(|e| format!("CheckMultisampleQualityLevels failed: {e}"))?;
                if levels == 0 {
                    return Err(format!(
                        "d3d11 format {:?} does not support sample_count {}",
                        desc.format, desc.sample_count
                    ));
                }
                D3D11_STANDARD_MULTISAMPLE_PATTERN.0 as u32
            } else {
                0
            };
            let misc_flags = if desc.view_dimension == GpuTextureViewDimension::Cube {
                D3D11_RESOURCE_MISC_TEXTURECUBE.0 as u32
            } else {
                0
            };
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.width,
                Height: desc.height,
                MipLevels: desc.mip_level_count,
                ArraySize: desc.depth_or_array_layers,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: desc.sample_count,
                    Quality: quality,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: bind_flags,
                MiscFlags: misc_flags,
                ..Default::default()
            };
            let mut resource = None;
            // safety: creates default 2d/array/cube texture on owned d3d11 device
            unsafe {
                self.device
                    .CreateTexture2D(&tex_desc, None, Some(&mut resource))
            }
            .map_err(|e| format!("d3d11 CreateTexture2D failed: {e}"))?;
            let resource = resource.ok_or("d3d11 CreateTexture2D returned none")?;

            let dsv = if is_depth {
                let mut dsv_out = None;
                let dsv_desc = (desc.sample_count > 1).then_some(D3D11_DEPTH_STENCIL_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_DSV_DIMENSION_TEXTURE2DMS,
                    Flags: 0,
                    Anonymous: D3D11_DEPTH_STENCIL_VIEW_DESC_0 {
                        Texture2DMS: D3D11_TEX2DMS_DSV {
                            UnusedField_NothingToDefine: 0,
                        },
                    },
                });
                // safety: depth texture created with depth_stencil bind flag
                unsafe {
                    self.device.CreateDepthStencilView(
                        &resource,
                        dsv_desc.as_ref().map(|d| d as *const _),
                        Some(&mut dsv_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateDepthStencilView failed: {e}"))?;
                dsv_out
            } else {
                None
            };
            let rtv = if !is_depth
                && desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                && desc.depth_or_array_layers == 1
            {
                let mut rtv_out = None;
                let rtv_desc = (desc.sample_count > 1).then_some(D3D11_RENDER_TARGET_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2DMS,
                    Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                        Texture2DMS: D3D11_TEX2DMS_RTV {
                            UnusedField_NothingToDefine: 0,
                        },
                    },
                });
                // safety: texture created with render_target bind flag
                unsafe {
                    self.device.CreateRenderTargetView(
                        &resource,
                        rtv_desc.as_ref().map(|d| d as *const _),
                        Some(&mut rtv_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateRenderTargetView failed: {e}"))?;
                rtv_out
            } else {
                None
            };
            let srv = if !is_depth
                && desc.sample_count == 1
                && desc.usage.contains(GpuTextureUsage::TEXTURE_BINDING)
            {
                let srv_desc = match desc.view_dimension {
                    GpuTextureViewDimension::D2 => D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: desc.mip_level_count,
                            },
                        },
                    },
                    GpuTextureViewDimension::D2Array => D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2DArray: D3D11_TEX2D_ARRAY_SRV {
                                MostDetailedMip: 0,
                                MipLevels: desc.mip_level_count,
                                FirstArraySlice: 0,
                                ArraySize: desc.depth_or_array_layers,
                            },
                        },
                    },
                    GpuTextureViewDimension::Cube => D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: fmt,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURECUBE,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            TextureCube: D3D11_TEXCUBE_SRV {
                                MostDetailedMip: 0,
                                MipLevels: desc.mip_level_count,
                            },
                        },
                    },
                    GpuTextureViewDimension::D3 => unreachable!(),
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
            let uav = if !is_depth
                && desc.sample_count == 1
                && desc.depth_or_array_layers == 1
                && desc.usage.contains(GpuTextureUsage::STORAGE_BINDING)
            {
                let uav_desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
                    Format: fmt,
                    ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                    },
                };
                let mut uav_out = None;
                // safety: texture created with unordered_access bind flag
                unsafe {
                    self.device.CreateUnorderedAccessView(
                        &resource,
                        Some(&uav_desc),
                        Some(&mut uav_out),
                    )
                }
                .map_err(|e| format!("d3d11 CreateTexture2D UAV failed: {e}"))?;
                uav_out
            } else {
                None
            };
            self.textures.insert(
                id,
                D3dTexture {
                    resource: D3dTextureResource::Tex2D(resource),
                    width: desc.width,
                    height: desc.height,
                    mip_level_count: desc.mip_level_count,
                    array_layers: desc.depth_or_array_layers,
                    view_dimension: desc.view_dimension,
                    format: desc.format,
                    usage: desc.usage,
                    sample_count: desc.sample_count,
                    rtv,
                    dsv,
                    srv,
                    uav,
                    #[cfg(feature = "windowed")]
                    shared_export: None,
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
            self.write_texture_subresource(id, 0, 0, data, bytes_per_row)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn write_texture_subresource(
            &mut self,
            id: u64,
            mip_level: u32,
            array_layer: u32,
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
            if tex.sample_count != 1 {
                return Err("cannot write_texture directly to a multisampled texture".to_string());
            }
            let subresource = tex.subresource(mip_level, array_layer).ok_or_else(|| {
                format!("texture subresource mip={mip_level} layer={array_layer} out of range")
            })?;
            let (mw, mh) = tex.mip_dims(mip_level);
            let row_bytes = mw
                .checked_mul(tex.format.bytes_per_pixel())
                .ok_or_else(|| "write_texture row byte size overflow".to_string())?;
            if bytes_per_row != 0 && bytes_per_row < row_bytes {
                return Err(format!(
                    "write_texture bytes_per_row {bytes_per_row} smaller than row size {row_bytes}"
                ));
            }
            let pitch = bytes_per_row.max(row_bytes);
            let needed = (pitch as usize)
                .checked_mul(mh as usize)
                .ok_or_else(|| "write_texture byte size overflow".to_string())?;
            if data.len() < needed {
                return Err(format!(
                    "write_texture data length {} smaller than required {needed}",
                    data.len()
                ));
            }
            let res = tex.resource.as_resource()?;
            if tex.view_dimension == GpuTextureViewDimension::D3 {
                let dst_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: array_layer,
                    right: mw,
                    bottom: mh,
                    back: array_layer + 1,
                };
                // safety: data slice has at least pitch * mh readable bytes for one 3d z slice
                unsafe {
                    self.context.UpdateSubresource(
                        &res,
                        subresource,
                        Some(&dst_box),
                        data.as_ptr().cast(),
                        pitch,
                        needed as u32,
                    );
                }
            } else {
                // safety: data slice has at least pitch * mh readable bytes
                unsafe {
                    self.context.UpdateSubresource(
                        &res,
                        subresource,
                        None,
                        data.as_ptr().cast(),
                        pitch,
                        0,
                    );
                }
            }
            Ok(())
        }

        fn read_texture(&mut self, id: u64) -> Result<Vec<u8>, String> {
            self.read_texture_subresource(id, 0, 0)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn read_texture_subresource(
            &mut self,
            id: u64,
            mip_level: u32,
            array_layer: u32,
        ) -> Result<Vec<u8>, String> {
            let tex = self
                .textures
                .get(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.format.is_depth() {
                return Err("cannot read_texture directly from a depth texture".to_string());
            }
            if tex.sample_count != 1 {
                return Err("cannot read_texture directly from a multisampled texture".to_string());
            }
            if !tex.usage.contains(GpuTextureUsage::COPY_SRC) {
                return Err("gpu texture missing COPY_SRC usage for readback".to_string());
            }
            let subresource = tex.subresource(mip_level, array_layer).ok_or_else(|| {
                format!("texture subresource mip={mip_level} layer={array_layer} out of range")
            })?;
            let (mw, mh) = tex.mip_dims(mip_level);
            let bpp = tex.format.bytes_per_pixel() as usize;
            let src_res = tex.resource.as_resource()?;
            if tex.view_dimension == GpuTextureViewDimension::D3 {
                let staging_desc = D3D11_TEXTURE3D_DESC {
                    Width: mw,
                    Height: mh,
                    Depth: 1,
                    MipLevels: 1,
                    Format: dxgi_format(tex.format),
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                };
                let mut staging = None;
                // safety: creates cpu-readable 3d staging slice matching mip dimensions
                unsafe {
                    self.device
                        .CreateTexture3D(&staging_desc, None, Some(&mut staging))
                }
                .map_err(|e| format!("staging 3d texture creation failed: {e}"))?;
                let staging = staging.ok_or("staging 3d texture returned none")?;
                let src_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: array_layer,
                    right: mw,
                    bottom: mh,
                    back: array_layer + 1,
                };
                // safety: copies one validated z slice into staging and maps row-by-row
                unsafe {
                    self.context.CopySubresourceRegion(
                        &staging,
                        0,
                        0,
                        0,
                        0,
                        &src_res,
                        subresource,
                        Some(&src_box),
                    );
                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                    self.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .map_err(|e| format!("staging 3d texture Map failed: {e}"))?;
                    let row_bytes = mw as usize * bpp;
                    let pitch = mapped.RowPitch as usize;
                    let mut out = vec![0u8; row_bytes * mh as usize];
                    for y in 0..mh as usize {
                        let src = std::slice::from_raw_parts(
                            mapped.pData.cast::<u8>().add(y * pitch),
                            row_bytes,
                        );
                        out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(src);
                    }
                    self.context.Unmap(&staging, 0);
                    return Ok(out);
                }
            }
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: mw,
                Height: mh,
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
            // safety: creates cpu-readable staging texture matching the requested mip dimensions
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            }
            .map_err(|e| format!("staging texture creation failed: {e}"))?;
            let staging = staging.ok_or("staging texture returned none")?;
            // safety: copies requested subresource into staging and maps row-by-row
            unsafe {
                self.context.CopySubresourceRegion(
                    &staging,
                    0,
                    0,
                    0,
                    0,
                    &src_res,
                    subresource,
                    None,
                );
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                self.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .map_err(|e| format!("staging texture Map failed: {e}"))?;
                let row_bytes = mw as usize * bpp;
                let pitch = mapped.RowPitch as usize;
                let mut out = vec![0u8; row_bytes * mh as usize];
                for y in 0..mh as usize {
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

        #[cfg_attr(debug_assertions, inline(never))]
        fn import_shared_d3d11_texture(
            &mut self,
            id: u64,
            shared_handle: isize,
            width: u32,
            height: u32,
        ) -> Result<Option<GpuTextureFormat>, String> {
            if shared_handle == 0 || width == 0 || height == 0 {
                return Ok(None);
            }
            let Ok(dev1) = self.device.cast::<ID3D11Device1>() else {
                return Ok(None);
            };
            // safety: shared_handle is a caller-owned nt handle to a keyed-mutex d3d11 texture
            let opened: ID3D11Texture2D =
                match unsafe { dev1.OpenSharedResource1(HANDLE(shared_handle as *mut c_void)) } {
                    Ok(tex) => tex,
                    Err(_) => return Ok(None),
                };
            let mut src_desc = D3D11_TEXTURE2D_DESC::default();
            // safety: reads texture descriptor from valid opened com interface
            unsafe { opened.GetDesc(&mut src_desc) };
            let format = match src_desc.Format {
                DXGI_FORMAT_B8G8R8A8_UNORM => GpuTextureFormat::Bgra8Unorm,
                DXGI_FORMAT_R8G8B8A8_UNORM => GpuTextureFormat::Rgba8Unorm,
                DXGI_FORMAT_R16G16B16A16_FLOAT => GpuTextureFormat::Rgba16Float,
                DXGI_FORMAT_R10G10B10A2_UNORM => GpuTextureFormat::Rgb10a2Unorm,
                _ => return Ok(None),
            };
            if src_desc.Width != width
                || src_desc.Height != height
                || src_desc.SampleDesc.Count != 1
            {
                return Ok(None);
            }
            let usage = GpuTextureUsage::TEXTURE_BINDING
                | GpuTextureUsage::COPY_SRC
                | GpuTextureUsage::COPY_DST;
            let local_desc = GpuTextureExDescriptor::from_2d(&GpuTextureDescriptor {
                label: Some("external-video-texture".to_string()),
                width,
                height,
                format,
                usage,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            });
            self.create_texture_ex(id, &local_desc)?;
            let local_res = self.textures.get(&id).unwrap().resource.as_tex2d()?.clone();
            if let Ok(mutex) = opened.cast::<IDXGIKeyedMutex>() {
                // safety: acquires key 0 for gpu-to-gpu resource copy without cpu readback
                unsafe {
                    if mutex.AcquireSync(0, 1000).is_err() {
                        self.textures.remove(&id);
                        return Ok(None);
                    }
                    self.context.CopyResource(&local_res, &opened);
                    self.context.Flush();
                    let _ = mutex.ReleaseSync(0);
                }
            } else {
                // safety: gpu-to-gpu copy when shared resource has no keyed mutex
                unsafe {
                    self.context.CopyResource(&local_res, &opened);
                }
            }
            Ok(Some(format))
        }

        fn create_query_set(
            &mut self,
            id: u64,
            desc: &GpuQuerySetDescriptor,
        ) -> Result<(), String> {
            let n = desc.count as usize;
            self.query_sets.insert(
                id,
                D3dQuerySet {
                    query_type: desc.query_type,
                    resolved: vec![0u64; n],
                    pending_occlusion: vec![Vec::new(); n],
                    pending_timestamps: vec![None; n],
                },
            );
            Ok(())
        }

        fn destroy_query_set(&mut self, id: u64) {
            self.query_sets.remove(&id);
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn timestamp_period_ns(&mut self) -> Result<f64, String> {
            if let Some(period) = self.cached_timestamp_period_ns {
                return Ok(period);
            }
            let disjoint = self.create_d3d_query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
            let ts = self.create_d3d_query(D3D11_QUERY_TIMESTAMP)?;
            // safety: runs a bracketed disjoint query to calibrate hardware timestamp frequency
            unsafe {
                self.context.Begin(&disjoint);
                self.context.End(&ts);
                self.context.End(&disjoint);
                self.context.Flush();
            }
            let disj: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT = self.poll_query_data(&disjoint)?;
            let _ticks: u64 = self.poll_query_data(&ts)?;
            let period = if !disj.Disjoint.as_bool() && disj.Frequency > 0 {
                let p = 1_000_000_000.0 / (disj.Frequency as f64);
                if p.is_finite() && p > 0.0 { p } else { 1.0 }
            } else {
                1.0
            };
            self.cached_timestamp_period_ns = Some(period);
            Ok(period)
        }

        #[cfg(feature = "windowed")]
        #[cfg_attr(debug_assertions, inline(never))]
        fn export_shared_texture(
            &mut self,
            id: u64,
        ) -> Result<Option<SharedD3d11TextureHandle>, String> {
            let tex = self
                .textures
                .get_mut(&id)
                .ok_or_else(|| format!("unknown gpu texture {id}"))?;
            if tex.sample_count != 1 {
                return Err("cannot present multisampled texture directly".to_string());
            }
            if !tex.format.is_presentable() {
                return Err(format!(
                    "presentable gpu texture requires Rgba8Unorm, Bgra8Unorm, Rgba16Float, or Rgb10a2Unorm, got {:?}",
                    tex.format
                ));
            }
            if tex.shared_export.is_none() {
                let shared_desc = D3D11_TEXTURE2D_DESC {
                    Width: tex.width,
                    Height: tex.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: dxgi_format(tex.format),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                        | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0)
                        as u32,
                    ..Default::default()
                };
                let mut created = None;
                // safety: allocates a keyed-mutex shared texture on the same d3d11 device
                unsafe {
                    self.device
                        .CreateTexture2D(&shared_desc, None, Some(&mut created))
                }
                .map_err(|e| format!("d3d11 shared export CreateTexture2D failed: {e}"))?;
                let shared_tex = created.ok_or("d3d11 shared export returned none")?;
                let mutex: IDXGIKeyedMutex = shared_tex
                    .cast()
                    .map_err(|e| format!("shared export missing keyed mutex: {e}"))?;
                tex.shared_export = Some((shared_tex, mutex));
            }
            let (export_tex, mutex) = tex.shared_export.as_ref().unwrap();
            let src_2d = tex.resource.as_tex2d()?;
            // safety: acquires key 0 for gpu-to-gpu CopyResource, flushes, and releases key 0
            unsafe {
                mutex
                    .AcquireSync(0, 1000)
                    .map_err(|e| format!("shared export AcquireSync failed: {e}"))?;
                self.context.CopyResource(export_tex, src_2d);
                self.context.Flush();
                let _ = mutex.ReleaseSync(0);
            }
            let dxgi_res: IDXGIResource1 = export_tex
                .cast()
                .map_err(|e| format!("shared export missing IDXGIResource1: {e}"))?;
            // safety: creates an owned nt handle released by SharedD3d11TextureHandle::drop
            let handle = unsafe {
                dxgi_res.CreateSharedHandle(
                    None,
                    DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                    PCWSTR::null(),
                )
            }
            .map_err(|e| format!("CreateSharedHandle failed: {e}"))?;
            Ok(Some(SharedD3d11TextureHandle {
                handle: handle.0 as usize,
                width: tex.width,
                height: tex.height,
            }))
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
                AddressW: d3d_address_mode(desc.address_mode_w),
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
            desc: &GpuRenderPipelineExDescriptor,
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
            const VERTEX_COLOR_VS: &str = r#"
struct VSIn { float2 pos : POSITION; float4 color : COLOR0; };
struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };
VSOut vs_main(VSIn i) {
    VSOut o;
    o.pos = float4(i.pos, 0.0f, 1.0f);
    o.color = i.color;
    return o;
}
"#;
            const VERTEX_COLOR_3D_VS: &str = r#"
struct VSIn { float3 pos : POSITION; float4 color : COLOR0; };
struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };
VSOut vs_main(VSIn i) {
    VSOut o;
    o.pos = float4(i.pos, 1.0f);
    o.color = i.color;
    return o;
}
"#;
            let target_count = desc.targets.len().clamp(1, 4);
            let wrap_broadcast_ps = |header: &str, in_struct: &str, body_expr: &str| -> String {
                use std::fmt::Write;
                let mut src = String::new();
                src.push_str(header);
                src.push_str(in_struct);
                if target_count == 1 {
                    let _ = write!(
                        src,
                        "float4 ps_main(VSOut i) : SV_Target0 {{ {body_expr} }}"
                    );
                } else {
                    src.push_str("struct PSOut {\n");
                    for t in 0..target_count {
                        let _ = writeln!(src, "    float4 c{t} : SV_Target{t};");
                    }
                    src.push_str("};\nPSOut ps_main(VSOut i) {\n");
                    let _ = writeln!(src, "    float4 _c = ({body_expr});");
                    src.push_str("    PSOut _o;\n");
                    for t in 0..target_count {
                        let _ = writeln!(src, "    _o.c{t} = _c;");
                    }
                    src.push_str("    return _o;\n}\n");
                }
                src
            };
            let mrt_solid_ps = |colors: &[[f32; 4]]| -> String {
                use std::fmt::Write;
                let mut src = String::from(
                    "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                );
                if target_count == 1 {
                    let c = colors.first().copied().unwrap_or([1.0, 1.0, 1.0, 1.0]);
                    let _ = write!(
                        src,
                        "float4 ps_main(VSOut i) : SV_Target0 {{ return float4({:.7}f, {:.7}f, {:.7}f, {:.7}f); }}",
                        c[0], c[1], c[2], c[3]
                    );
                } else {
                    src.push_str("struct PSOut {\n");
                    for t in 0..target_count {
                        let _ = writeln!(src, "    float4 c{t} : SV_Target{t};");
                    }
                    src.push_str("};\nPSOut ps_main(VSOut i) {\n    PSOut _o;\n");
                    for t in 0..target_count {
                        let c = colors
                            .get(t)
                            .or_else(|| colors.first())
                            .copied()
                            .unwrap_or([1.0, 1.0, 1.0, 1.0]);
                        let _ = writeln!(
                            src,
                            "    _o.c{t} = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);",
                            c[0], c[1], c[2], c[3]
                        );
                    }
                    src.push_str("    return _o;\n}\n");
                }
                src
            };

            let mut ps_uav_bindings: Vec<(u32, u32)> = Vec::new();
            let (vs_bc, ps_bc, vertex_stride, uniform_binding, uses_texture, expected_texture_dim) =
                match artifact {
                    ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenSolid(c)) => {
                        let ps_src = mrt_solid_ps(&[*c]);
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            None,
                            false,
                            None,
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenMrtSolid(colors)) => {
                        if colors.is_empty() || colors.len() > 4 {
                            return Err(format!(
                                "FullscreenMrtSolid color count {} outside 1..=4",
                                colors.len()
                            ));
                        }
                        let ps_src = mrt_solid_ps(colors);
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            None,
                            false,
                            None,
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::FullscreenGradient {
                        top_left: a,
                        bottom_right: b,
                    }) => {
                        let body = if target_count == 1 {
                            format!(
                                "float t = 0.5f * (saturate(i.uv.x) + saturate(i.uv.y));\n\
                                 float4 a = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);\n\
                                 float4 b = float4({:.7}f, {:.7}f, {:.7}f, {:.7}f);\n\
                                 return lerp(a, b, t);",
                                a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]
                            )
                        } else {
                            format!(
                                "lerp(float4({:.7}f, {:.7}f, {:.7}f, {:.7}f), float4({:.7}f, {:.7}f, {:.7}f, {:.7}f), 0.5f * (saturate(i.uv.x) + saturate(i.uv.y)))",
                                a[0], a[1], a[2], a[3], b[0], b[1], b[2], b[3]
                            )
                        };
                        let ps_src = wrap_broadcast_ps(
                            "",
                            "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                            &body,
                        );
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            None,
                            false,
                            None,
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles) => {
                        let ps_src = wrap_broadcast_ps(
                            "",
                            "struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };\n",
                            if target_count == 1 {
                                "return i.color;"
                            } else {
                                "i.color"
                            },
                        );
                        (
                            compile_hlsl(VERTEX_COLOR_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            24u32,
                            None,
                            false,
                            None,
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::VertexColoredTriangles3d) => {
                        let ps_src = wrap_broadcast_ps(
                            "",
                            "struct VSOut { float4 pos : SV_Position; float4 color : COLOR0; };\n",
                            if target_count == 1 {
                                "return i.color;"
                            } else {
                                "i.color"
                            },
                        );
                        (
                            compile_hlsl(VERTEX_COLOR_3D_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            28u32,
                            None,
                            false,
                            None,
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuad) => {
                        let ps_src = wrap_broadcast_ps(
                            "Texture2D src_tex : register(t0);\nSamplerState src_samp : register(s0);\n",
                            "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                            if target_count == 1 {
                                "return src_tex.Sample(src_samp, i.uv);"
                            } else {
                                "src_tex.Sample(src_samp, i.uv)"
                            },
                        );
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            None,
                            true,
                            Some(GpuTextureViewDimension::D2),
                        )
                    }
                    ShaderArtifact::RenderProgram(GpuRenderProgram::TexturedQuadUv {
                        uv_scale,
                        uv_offset,
                    }) => {
                        let expr = format!(
                            "src_tex.Sample(src_samp, i.uv * float2({:.7}f, {:.7}f) + float2({:.7}f, {:.7}f))",
                            uv_scale[0], uv_scale[1], uv_offset[0], uv_offset[1]
                        );
                        let body = if target_count == 1 {
                            format!("return {expr};")
                        } else {
                            expr
                        };
                        let ps_src = wrap_broadcast_ps(
                            "Texture2D src_tex : register(t0);\nSamplerState src_samp : register(s0);\n",
                            "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                            &body,
                        );
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            None,
                            true,
                            Some(GpuTextureViewDimension::D2),
                        )
                    }
                    ShaderArtifact::RenderProgram(
                        prog @ (GpuRenderProgram::SampleTextureMip { .. }
                        | GpuRenderProgram::SampleTextureArray { .. }
                        | GpuRenderProgram::SampleTextureCube { .. }
                        | GpuRenderProgram::SampleTexture3d { .. }),
                    ) => {
                        let (ps_bc, dim) = Self::compile_extended_sample_ps(prog, target_count)?;
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            ps_bc,
                            0u32,
                            None,
                            true,
                            Some(dim),
                        )
                    }
                    ShaderArtifact::Wgsl(wgsl::ParsedModule::RenderSolid {
                        vertex_entry,
                        fragment_entry,
                        colors,
                        uniform_binding,
                        pos_param,
                        bindings,
                        stmts,
                    }) => {
                        if vertex_entry != &desc.vertex_entry
                            || fragment_entry != &desc.fragment_entry
                        {
                            return Err("render entry point mismatch in wgsl module".to_string());
                        }
                        let ps_src = if !stmts.is_empty() {
                            let (src, uavs) = wgsl::lower_fragment_to_hlsl(
                                colors,
                                target_count,
                                *uniform_binding,
                                pos_param.as_deref(),
                                bindings,
                                stmts,
                            )?;
                            ps_uav_bindings = uavs;
                            src
                        } else if let Some((_, bind)) = uniform_binding {
                            if *bind >= wgsl::MAX_CB_SLOTS {
                                return Err(format!(
                                    "render uniform binding {bind} exceeds d3d11 cb slot limit {}",
                                    wgsl::MAX_CB_SLOTS
                                ));
                            }
                            wrap_broadcast_ps(
                                &format!("cbuffer _u : register(b{bind}) {{ float4 u_color; }};\n"),
                                "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                                if target_count == 1 {
                                    "return u_color;"
                                } else {
                                    "u_color"
                                },
                            )
                        } else {
                            mrt_solid_ps(colors)
                        };
                        (
                            compile_hlsl(FULLSCREEN_VS, "vs_main", "vs_5_0")?,
                            compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                            0u32,
                            *uniform_binding,
                            false,
                            None,
                        )
                    }
                    _ => {
                        return Err(
                            "unsupported shader module for d3d11 render pipeline".to_string()
                        );
                    }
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
            let blend = self.make_blend(&desc.targets)?;
            let rasterizer = self.make_rasterizer(desc.sample_count, desc.depth_stencil)?;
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
                    rasterizer,
                    target_formats: desc.targets.iter().map(|t| t.format).collect(),
                    depth_stencil,
                    depth_format: desc.depth_stencil.map(|ds| ds.format),
                    sample_count: desc.sample_count,
                    uniform_binding,
                    ps_uav_bindings,
                    uses_texture,
                    expected_texture_dim,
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
                        self.submit_compute(
                            *pipeline,
                            bound,
                            ComputeDispatch::Direct(*workgroups),
                            bind_groups,
                        )?;
                    }
                    GpuCommand::ComputeDispatchIndirect {
                        pipeline,
                        bind_groups: bound,
                        indirect_buffer,
                        indirect_offset,
                    } => {
                        self.submit_compute(
                            *pipeline,
                            bound,
                            ComputeDispatch::Indirect(*indirect_buffer, *indirect_offset),
                            bind_groups,
                        )?;
                    }
                    GpuCommand::RenderPass {
                        color_attachments,
                        depth_stencil,
                        ops,
                        occlusion_resets,
                    } => {
                        self.submit_render_pass(
                            color_attachments,
                            *depth_stencil,
                            ops,
                            occlusion_resets,
                            bind_groups,
                        )?;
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
                    GpuCommand::CopyBufferToTextureEx {
                        src,
                        layout,
                        dst,
                        size,
                    } => {
                        self.submit_copy_buffer_to_texture_ex(*src, *layout, *dst, *size)?;
                    }
                    GpuCommand::CopyTextureToTexture { src, dst, size } => {
                        self.submit_copy_texture_to_texture(*src, *dst, *size)?;
                    }
                    GpuCommand::CopyTextureToBufferEx {
                        src,
                        dst,
                        layout,
                        size,
                    } => {
                        self.submit_copy_texture_to_buffer_ex(*src, *dst, *layout, *size)?;
                    }
                    GpuCommand::WriteTimestamp {
                        query_set,
                        query_index,
                    } => {
                        self.submit_write_timestamp(*query_set, *query_index)?;
                    }
                    GpuCommand::ResolveQuerySet {
                        query_set,
                        first_query,
                        query_count,
                        destination,
                        destination_offset,
                    } => {
                        self.submit_resolve_query_set(
                            *query_set,
                            *first_query,
                            *query_count,
                            *destination,
                            *destination_offset,
                        )?;
                    }
                }
            }
            Ok(())
        }
    }

    enum ComputeDispatch {
        Direct([u32; 3]),
        Indirect(GpuBuffer, u64),
    }

    impl D3d11Backend {
        #[cfg_attr(debug_assertions, inline(never))]
        fn compile_extended_sample_ps(
            prog: &GpuRenderProgram,
            target_count: usize,
        ) -> Result<(Vec<u8>, GpuTextureViewDimension), String> {
            use std::fmt::Write;
            let emit_ps = |tex_decl: &str, body_lines: &str, ret_expr: &str| -> String {
                let mut src = String::new();
                src.push_str(tex_decl);
                src.push_str("SamplerState src_samp : register(s0);\n");
                src.push_str(
                    "struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };\n",
                );
                if target_count <= 1 {
                    let _ = write!(
                        src,
                        "float4 ps_main(VSOut i) : SV_Target0 {{\n{body_lines}    return {ret_expr};\n}}\n"
                    );
                } else {
                    src.push_str("struct PSOut {\n");
                    for t in 0..target_count {
                        let _ = writeln!(src, "    float4 c{t} : SV_Target{t};");
                    }
                    src.push_str("};\nPSOut ps_main(VSOut i) {\n");
                    src.push_str(body_lines);
                    let _ = writeln!(src, "    float4 _c = {ret_expr};");
                    src.push_str("    PSOut _o;\n");
                    for t in 0..target_count {
                        let _ = writeln!(src, "    _o.c{t} = _c;");
                    }
                    src.push_str("    return _o;\n}\n");
                }
                src
            };
            match prog {
                GpuRenderProgram::SampleTextureMip { mip_level } => {
                    let ps_src = emit_ps(
                        "Texture2D src_tex : register(t0);\n",
                        "",
                        &format!(
                            "src_tex.SampleLevel(src_samp, i.uv, {:.7}f)",
                            mip_level.max(0.0)
                        ),
                    );
                    Ok((
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        GpuTextureViewDimension::D2,
                    ))
                }
                GpuRenderProgram::SampleTextureArray {
                    array_layer,
                    mip_level,
                } => {
                    let ps_src = emit_ps(
                        "Texture2DArray src_tex : register(t0);\n",
                        "",
                        &format!(
                            "src_tex.SampleLevel(src_samp, float3(i.uv, {:.1}f), {:.7}f)",
                            *array_layer as f32,
                            mip_level.max(0.0)
                        ),
                    );
                    Ok((
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        GpuTextureViewDimension::D2Array,
                    ))
                }
                GpuRenderProgram::SampleTextureCube { face, mip_level } => {
                    let dir_expr = match (*face).min(5) {
                        0 => "float3(1.0f, tc, -sc)",
                        1 => "float3(-1.0f, tc, sc)",
                        2 => "float3(sc, 1.0f, -tc)",
                        3 => "float3(sc, -1.0f, tc)",
                        4 => "float3(sc, tc, 1.0f)",
                        _ => "float3(-sc, tc, -1.0f)",
                    };
                    let ps_src = emit_ps(
                        "TextureCube src_tex : register(t0);\n",
                        "    float sc = 2.0f * i.uv.x - 1.0f;\n    float tc = 1.0f - 2.0f * i.uv.y;\n",
                        &format!(
                            "src_tex.SampleLevel(src_samp, {dir_expr}, {:.7}f)",
                            mip_level.max(0.0)
                        ),
                    );
                    Ok((
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        GpuTextureViewDimension::Cube,
                    ))
                }
                GpuRenderProgram::SampleTexture3d {
                    depth_coord,
                    mip_level,
                } => {
                    let ps_src = emit_ps(
                        "Texture3D src_tex : register(t0);\n",
                        "",
                        &format!(
                            "src_tex.SampleLevel(src_samp, float3(i.uv, {:.7}f), {:.7}f)",
                            *depth_coord,
                            mip_level.max(0.0)
                        ),
                    );
                    Ok((
                        compile_hlsl(&ps_src, "ps_main", "ps_5_0")?,
                        GpuTextureViewDimension::D3,
                    ))
                }
                _ => Err("unsupported extended sample render program".to_string()),
            }
        }

        fn create_d3d_query(
            &self,
            query_type: windows::Win32::Graphics::Direct3D11::D3D11_QUERY,
        ) -> Result<ID3D11Query, String> {
            let desc = D3D11_QUERY_DESC {
                Query: query_type,
                MiscFlags: 0,
            };
            let mut out = None;
            // safety: creates a d3d11 query on the owned device
            unsafe { self.device.CreateQuery(&desc, Some(&mut out)) }
                .map_err(|e| format!("d3d11 CreateQuery failed: {e}"))?;
            out.ok_or_else(|| "d3d11 CreateQuery returned none".to_string())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn poll_query_data<T: Default>(&self, query: &ID3D11Query) -> Result<T, String> {
            let async_q: ID3D11Asynchronous = query
                .cast()
                .map_err(|e| format!("d3d11 query cast to ID3D11Asynchronous failed: {e}"))?;
            let mut value = T::default();
            let size = std::mem::size_of::<T>() as u32;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            loop {
                // safety: raw vtable get_data preserves s_ok vs s_false distinction
                let hr = unsafe {
                    (Interface::vtable(&self.context).GetData)(
                        self.context.as_raw(),
                        async_q.as_raw(),
                        (&mut value as *mut T).cast(),
                        size,
                        0,
                    )
                };
                if hr == S_OK {
                    return Ok(value);
                }
                if hr != S_FALSE {
                    return Err(format!("d3d11 GetData failed: {hr:?}"));
                }
                if std::time::Instant::now() >= deadline {
                    return Err("d3d11 query GetData timed out".to_string());
                }
                std::thread::yield_now();
            }
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_buffer_to_texture_ex(
            &mut self,
            src: GpuBuffer,
            layout: GpuTexelCopyBufferLayout,
            dst: GpuTexelCopyTextureInfo,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.usage().contains(GpuBufferUsage::COPY_SRC) {
                return Err("copy_buffer_to_texture source missing COPY_SRC".to_string());
            }
            if !dst.texture.usage().contains(GpuTextureUsage::COPY_DST) {
                return Err("copy_buffer_to_texture destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (bpp, dst_res, dst_is_3d, mip_count) = {
                let tex = self
                    .textures
                    .get(&dst.texture.id())
                    .ok_or_else(|| format!("unknown copy dest texture {}", dst.texture.id()))?;
                if tex.format.is_depth() || tex.sample_count != 1 {
                    return Err(
                        "copy_buffer_to_texture requires single-sampled color texture".to_string(),
                    );
                }
                if dst.mip_level >= tex.mip_level_count {
                    return Err(format!(
                        "copy dest mip_level {} out of range",
                        dst.mip_level
                    ));
                }
                let (mw, mh, md) = tex.mip_dims_3d(dst.mip_level);
                let layer_end = dst.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy dest layer range overflow".to_string())?;
                if layer_end > md {
                    return Err("copy_buffer_to_texture array layers out of range".to_string());
                }
                if dst.origin[0].checked_add(size.width).is_none_or(|e| e > mw)
                    || dst.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > mh)
                {
                    return Err("copy_buffer_to_texture region out of bounds".to_string());
                }
                (
                    tex.format.bytes_per_pixel(),
                    tex.resource.as_resource()?,
                    tex.view_dimension == GpuTextureViewDimension::D3,
                    tex.mip_level_count,
                )
            };
            let row_bytes = size
                .width
                .checked_mul(bpp)
                .ok_or_else(|| "copy_buffer_to_texture row byte overflow".to_string())?;
            if layout.bytes_per_row != 0 && layout.bytes_per_row < row_bytes {
                return Err(format!(
                    "copy_buffer_to_texture bytes_per_row {} smaller than row size {row_bytes}",
                    layout.bytes_per_row
                ));
            }
            let pitch = layout.bytes_per_row.max(row_bytes);
            let rows_per_image = layout.rows_per_image.unwrap_or(size.height);
            if rows_per_image < size.height {
                return Err(format!(
                    "copy_buffer_to_texture rows_per_image {rows_per_image} smaller than height {}",
                    size.height
                ));
            }
            let slice_bytes = (pitch as usize)
                .checked_mul(rows_per_image as usize)
                .ok_or_else(|| "copy_buffer_to_texture slice byte overflow".to_string())?;
            let last_slice_bytes = (pitch as usize)
                .checked_mul((size.height - 1) as usize)
                .and_then(|v| v.checked_add(row_bytes as usize))
                .ok_or_else(|| "copy_buffer_to_texture byte size overflow".to_string())?;
            let read_len = slice_bytes
                .checked_mul((size.depth_or_array_layers - 1) as usize)
                .and_then(|v| v.checked_add(last_slice_bytes))
                .ok_or_else(|| "copy_buffer_to_texture total byte overflow".to_string())?;
            let data = self.read_buffer(src.id(), layout.offset, read_len as u64)?;
            if dst_is_3d {
                let dst_box = D3D11_BOX {
                    left: dst.origin[0],
                    top: dst.origin[1],
                    front: dst.origin[2],
                    right: dst.origin[0] + size.width,
                    bottom: dst.origin[1] + size.height,
                    back: dst.origin[2] + size.depth_or_array_layers,
                };
                // safety: bounds validated against data length and 3d mip dimensions
                unsafe {
                    self.context.UpdateSubresource(
                        &dst_res,
                        dst.mip_level,
                        Some(&dst_box),
                        data.as_ptr().cast(),
                        pitch,
                        slice_bytes as u32,
                    );
                }
            } else {
                let dst_box = D3D11_BOX {
                    left: dst.origin[0],
                    top: dst.origin[1],
                    front: 0,
                    right: dst.origin[0] + size.width,
                    bottom: dst.origin[1] + size.height,
                    back: 1,
                };
                for l in 0..size.depth_or_array_layers {
                    let sub = (dst.origin[2] + l) * mip_count + dst.mip_level;
                    let ptr = unsafe { data.as_ptr().add(l as usize * slice_bytes) };
                    // safety: bounds validated against data length and dst mip dimensions
                    unsafe {
                        self.context.UpdateSubresource(
                            &dst_res,
                            sub,
                            Some(&dst_box),
                            ptr.cast(),
                            pitch,
                            0,
                        );
                    }
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_texture(
            &mut self,
            src: GpuTexelCopyTextureInfo,
            dst: GpuTexelCopyTextureInfo,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.texture.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_texture source missing COPY_SRC".to_string());
            }
            if !dst.texture.usage().contains(GpuTextureUsage::COPY_DST) {
                return Err("copy_texture_to_texture destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (src_res, dst_res, src_is_3d, dst_is_3d, src_mips, dst_mips) = {
                let stex = self
                    .textures
                    .get(&src.texture.id())
                    .ok_or_else(|| format!("unknown copy source texture {}", src.texture.id()))?;
                let dtex = self
                    .textures
                    .get(&dst.texture.id())
                    .ok_or_else(|| format!("unknown copy dest texture {}", dst.texture.id()))?;
                if stex.format != dtex.format {
                    return Err(format!(
                        "copy_texture_to_texture format mismatch {:?} vs {:?}",
                        stex.format, dtex.format
                    ));
                }
                if stex.format.is_depth() || stex.sample_count != 1 || dtex.sample_count != 1 {
                    return Err(
                        "copy_texture_to_texture requires single-sampled color textures"
                            .to_string(),
                    );
                }
                if src.mip_level >= stex.mip_level_count || dst.mip_level >= dtex.mip_level_count {
                    return Err("copy_texture_to_texture mip_level out of range".to_string());
                }
                let (smw, smh, smd) = stex.mip_dims_3d(src.mip_level);
                let (dmw, dmh, dmd) = dtex.mip_dims_3d(dst.mip_level);
                let src_layer_end = src.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy source layer overflow".to_string())?;
                let dst_layer_end = dst.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy dest layer overflow".to_string())?;
                if src_layer_end > smd || dst_layer_end > dmd {
                    return Err("copy_texture_to_texture array layers out of range".to_string());
                }
                if src.origin[0]
                    .checked_add(size.width)
                    .is_none_or(|e| e > smw)
                    || src.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > smh)
                    || dst.origin[0]
                        .checked_add(size.width)
                        .is_none_or(|e| e > dmw)
                    || dst.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > dmh)
                {
                    return Err("copy_texture_to_texture region out of bounds".to_string());
                }
                (
                    stex.resource.as_resource()?,
                    dtex.resource.as_resource()?,
                    stex.view_dimension == GpuTextureViewDimension::D3,
                    dtex.view_dimension == GpuTextureViewDimension::D3,
                    stex.mip_level_count,
                    dtex.mip_level_count,
                )
            };
            let same_3d_sub = src_is_3d
                && dst_is_3d
                && src.texture.id() == dst.texture.id()
                && src.mip_level == dst.mip_level;
            if src_is_3d && dst_is_3d && !same_3d_sub {
                let src_box = D3D11_BOX {
                    left: src.origin[0],
                    top: src.origin[1],
                    front: src.origin[2],
                    right: src.origin[0] + size.width,
                    bottom: src.origin[1] + size.height,
                    back: src.origin[2] + size.depth_or_array_layers,
                };
                // safety: gpu-to-gpu 3d box copy with validated bounds and matching format
                unsafe {
                    self.context.CopySubresourceRegion(
                        &dst_res,
                        dst.mip_level,
                        dst.origin[0],
                        dst.origin[1],
                        dst.origin[2],
                        &src_res,
                        src.mip_level,
                        Some(&src_box),
                    );
                }
            } else if !src_is_3d && !dst_is_3d {
                let src_box = D3D11_BOX {
                    left: src.origin[0],
                    top: src.origin[1],
                    front: 0,
                    right: src.origin[0] + size.width,
                    bottom: src.origin[1] + size.height,
                    back: 1,
                };
                for l in 0..size.depth_or_array_layers {
                    let src_sub = (src.origin[2] + l) * src_mips + src.mip_level;
                    let dst_sub = (dst.origin[2] + l) * dst_mips + dst.mip_level;
                    // safety: gpu-to-gpu subresource copy with validated bounds and matching format
                    unsafe {
                        self.context.CopySubresourceRegion(
                            &dst_res,
                            dst_sub,
                            dst.origin[0],
                            dst.origin[1],
                            0,
                            &src_res,
                            src_sub,
                            Some(&src_box),
                        );
                    }
                }
            } else {
                // cross-dimension 2d<->3d or same-subresource overlapping 3d copy via staged slices
                let (bpp, smw) = {
                    let stex = self.textures.get(&src.texture.id()).unwrap();
                    (
                        stex.format.bytes_per_pixel() as usize,
                        stex.mip_dims(src.mip_level).0 as usize,
                    )
                };
                let row_bytes = size.width as usize * bpp;
                let src_stride = smw * bpp;
                let sx_off = src.origin[0] as usize * bpp;
                let mut staged_slices = Vec::with_capacity(size.depth_or_array_layers as usize);
                for l in 0..size.depth_or_array_layers {
                    let slice = self.read_texture_subresource(
                        src.texture.id(),
                        src.mip_level,
                        src.origin[2] + l,
                    )?;
                    let mut packed = Vec::with_capacity(row_bytes * size.height as usize);
                    for y in 0..size.height as usize {
                        let at = (src.origin[1] as usize + y) * src_stride + sx_off;
                        packed.extend_from_slice(&slice[at..at + row_bytes]);
                    }
                    staged_slices.push(packed);
                }
                for (l_idx, packed) in staged_slices.into_iter().enumerate() {
                    let l = l_idx as u32;
                    let dst_box = D3D11_BOX {
                        left: dst.origin[0],
                        top: dst.origin[1],
                        front: if dst_is_3d { dst.origin[2] + l } else { 0 },
                        right: dst.origin[0] + size.width,
                        bottom: dst.origin[1] + size.height,
                        back: if dst_is_3d { dst.origin[2] + l + 1 } else { 1 },
                    };
                    let dst_sub = if dst_is_3d {
                        dst.mip_level
                    } else {
                        (dst.origin[2] + l) * dst_mips + dst.mip_level
                    };
                    // safety: packed slice matches dst_box dimensions
                    unsafe {
                        self.context.UpdateSubresource(
                            &dst_res,
                            dst_sub,
                            Some(&dst_box),
                            packed.as_ptr().cast(),
                            row_bytes as u32,
                            packed.len() as u32,
                        );
                    }
                }
            }
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_copy_texture_to_buffer_ex(
            &mut self,
            src: GpuTexelCopyTextureInfo,
            dst: GpuBuffer,
            layout: GpuTexelCopyBufferLayout,
            size: GpuExtent3d,
        ) -> Result<(), String> {
            if !src.texture.usage().contains(GpuTextureUsage::COPY_SRC) {
                return Err("copy_texture_to_buffer source missing COPY_SRC".to_string());
            }
            if !dst.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("copy_texture_to_buffer destination missing COPY_DST".to_string());
            }
            if size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
                return Ok(());
            }
            let (bpp, src_mw) = {
                let stex = self
                    .textures
                    .get(&src.texture.id())
                    .ok_or_else(|| format!("unknown copy source texture {}", src.texture.id()))?;
                if stex.format.is_depth() || stex.sample_count != 1 {
                    return Err(
                        "copy_texture_to_buffer requires single-sampled color texture".to_string(),
                    );
                }
                if src.mip_level >= stex.mip_level_count {
                    return Err("copy_texture_to_buffer mip_level out of range".to_string());
                }
                let (smw, smh, smd) = stex.mip_dims_3d(src.mip_level);
                let layer_end = src.origin[2]
                    .checked_add(size.depth_or_array_layers)
                    .ok_or_else(|| "copy source layer overflow".to_string())?;
                if layer_end > smd {
                    return Err("copy_texture_to_buffer array layers out of range".to_string());
                }
                if src.origin[0]
                    .checked_add(size.width)
                    .is_none_or(|e| e > smw)
                    || src.origin[1]
                        .checked_add(size.height)
                        .is_none_or(|e| e > smh)
                {
                    return Err("copy_texture_to_buffer region out of bounds".to_string());
                }
                (stex.format.bytes_per_pixel() as usize, smw as usize)
            };
            let row_bytes = (size.width as usize)
                .checked_mul(bpp)
                .ok_or_else(|| "copy_texture_to_buffer row byte overflow".to_string())?;
            if layout.bytes_per_row != 0 && (layout.bytes_per_row as usize) < row_bytes {
                return Err(format!(
                    "copy_texture_to_buffer bytes_per_row {} smaller than row size {row_bytes}",
                    layout.bytes_per_row
                ));
            }
            let pitch = (layout.bytes_per_row as usize).max(row_bytes);
            let rows_per_image = layout.rows_per_image.unwrap_or(size.height);
            if rows_per_image < size.height {
                return Err(format!(
                    "copy_texture_to_buffer rows_per_image {rows_per_image} smaller than height {}",
                    size.height
                ));
            }
            let slice_bytes = pitch
                .checked_mul(rows_per_image as usize)
                .ok_or_else(|| "copy_texture_to_buffer slice byte overflow".to_string())?;
            let last_slice_bytes = pitch
                .checked_mul((size.height - 1) as usize)
                .and_then(|v| v.checked_add(row_bytes))
                .ok_or_else(|| "copy_texture_to_buffer byte size overflow".to_string())?;
            let total_bytes = slice_bytes
                .checked_mul((size.depth_or_array_layers - 1) as usize)
                .and_then(|v| v.checked_add(last_slice_bytes))
                .ok_or_else(|| "copy_texture_to_buffer total byte overflow".to_string())?;
            let dst_size = self
                .buffers
                .get(&dst.id())
                .ok_or_else(|| format!("unknown copy dest buffer {}", dst.id()))?
                .logical_size;
            if layout
                .offset
                .checked_add(total_bytes as u64)
                .is_none_or(|end| end > dst_size)
            {
                return Err(format!(
                    "copy_texture_to_buffer requires {total_bytes} bytes at offset {} but buffer holds {dst_size}",
                    layout.offset
                ));
            }
            let mut out = vec![0u8; total_bytes];
            let src_stride = src_mw * bpp;
            let sx_off = src.origin[0] as usize * bpp;
            for l in 0..size.depth_or_array_layers as usize {
                let sub_bytes = self.read_texture_subresource(
                    src.texture.id(),
                    src.mip_level,
                    src.origin[2] + l as u32,
                )?;
                let d_layer = l * slice_bytes;
                for y in 0..size.height as usize {
                    let s_at = (src.origin[1] as usize + y) * src_stride + sx_off;
                    let d_at = d_layer + y * pitch;
                    out[d_at..d_at + row_bytes].copy_from_slice(&sub_bytes[s_at..s_at + row_bytes]);
                }
            }
            self.write_buffer(dst.id(), layout.offset, &out)
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_write_timestamp(
            &mut self,
            query_set: GpuQuerySet,
            query_index: u32,
        ) -> Result<(), String> {
            {
                let qs = self
                    .query_sets
                    .get(&query_set.id())
                    .ok_or_else(|| format!("unknown gpu query set {}", query_set.id()))?;
                if qs.query_type != GpuQueryType::Timestamp {
                    return Err("write_timestamp requires a Timestamp query set".to_string());
                }
                if (query_index as usize) >= qs.resolved.len() {
                    return Err(format!(
                        "timestamp query index {query_index} exceeds count {}",
                        qs.resolved.len()
                    ));
                }
            }
            let disjoint = self.create_d3d_query(D3D11_QUERY_TIMESTAMP_DISJOINT)?;
            let ts = self.create_d3d_query(D3D11_QUERY_TIMESTAMP)?;
            // safety: brackets timestamp query with disjoint begin and end on the immediate context
            unsafe {
                self.context.Begin(&disjoint);
                self.context.End(&ts);
                self.context.End(&disjoint);
            }
            let fallback_ns =
                (self.clock_origin.elapsed().as_nanos() as u64).max(self.last_timestamp_ns);
            let qs = self.query_sets.get_mut(&query_set.id()).unwrap();
            qs.pending_timestamps[query_index as usize] = Some((ts, disjoint, fallback_ns));
            Ok(())
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_resolve_query_set(
            &mut self,
            query_set: GpuQuerySet,
            first_query: u32,
            query_count: u32,
            destination: GpuBuffer,
            destination_offset: u64,
        ) -> Result<(), String> {
            if !destination.usage().contains(GpuBufferUsage::COPY_DST) {
                return Err("resolve_query_set destination missing COPY_DST".to_string());
            }
            if !destination_offset.is_multiple_of(8) {
                return Err(format!(
                    "resolve_query_set destination_offset {destination_offset} must be 8-byte aligned"
                ));
            }
            let end_query = first_query
                .checked_add(query_count)
                .ok_or_else(|| "resolve_query_set query range overflow".to_string())?;
            let (qtype, pending_occ, pending_ts, mut values) = {
                let qs = self
                    .query_sets
                    .get_mut(&query_set.id())
                    .ok_or_else(|| format!("unknown gpu query set {}", query_set.id()))?;
                if (end_query as usize) > qs.resolved.len() {
                    return Err(format!(
                        "resolve_query_set range {first_query}..{end_query} exceeds count {}",
                        qs.resolved.len()
                    ));
                }
                let start = first_query as usize;
                let end = end_query as usize;
                let occ: Vec<Vec<ID3D11Query>> = (start..end)
                    .map(|i| std::mem::take(&mut qs.pending_occlusion[i]))
                    .collect();
                let ts: Vec<Option<(ID3D11Query, ID3D11Query, u64)>> = (start..end)
                    .map(|i| qs.pending_timestamps[i].take())
                    .collect();
                (qs.query_type, occ, ts, qs.resolved[start..end].to_vec())
            };
            let has_pending =
                pending_occ.iter().any(|v| !v.is_empty()) || pending_ts.iter().any(Option::is_some);
            if has_pending {
                // safety: flushes submitted queries so query readback completes promptly
                unsafe {
                    self.context.Flush();
                }
            }
            match qtype {
                GpuQueryType::Occlusion => {
                    for (slot_val, queries) in values.iter_mut().zip(pending_occ) {
                        for q in queries {
                            let samples: u64 = self.poll_query_data(&q)?;
                            *slot_val = slot_val.saturating_add(samples);
                        }
                    }
                }
                GpuQueryType::Timestamp => {
                    for (slot_val, entry) in values.iter_mut().zip(pending_ts) {
                        if let Some((ts_q, disj_q, fallback_ns)) = entry {
                            let disj: D3D11_QUERY_DATA_TIMESTAMP_DISJOINT =
                                self.poll_query_data(&disj_q)?;
                            let ticks: u64 = self.poll_query_data(&ts_q)?;
                            let ns = if !disj.Disjoint.as_bool() && disj.Frequency > 0 {
                                ((u128::from(ticks) * 1_000_000_000u128)
                                    / u128::from(disj.Frequency))
                                    as u64
                            } else {
                                fallback_ns
                            };
                            let mono = ns.max(self.last_timestamp_ns);
                            self.last_timestamp_ns = mono;
                            *slot_val = mono;
                        }
                    }
                }
            }
            if let Some(qs) = self.query_sets.get_mut(&query_set.id()) {
                qs.resolved[first_query as usize..end_query as usize].copy_from_slice(&values);
            }
            if values.is_empty() {
                return Ok(());
            }
            let mut bytes = Vec::with_capacity(values.len() * 8);
            for v in values {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            self.write_buffer(destination.id(), destination_offset, &bytes)
        }
        fn resolve_indirect_buffer(
            &self,
            buffer: GpuBuffer,
            offset: u64,
            byte_len: u64,
        ) -> Result<(ID3D11Buffer, u32), String> {
            if !buffer.usage().contains(GpuBufferUsage::INDIRECT) {
                return Err("indirect buffer missing INDIRECT usage".to_string());
            }
            if !offset.is_multiple_of(4) {
                return Err(format!("indirect offset {offset} must be 4-byte aligned"));
            }
            let buf = self
                .buffers
                .get(&buffer.id())
                .ok_or_else(|| format!("unknown indirect buffer {}", buffer.id()))?;
            let end = offset
                .checked_add(byte_len)
                .ok_or_else(|| "indirect buffer range overflow".to_string())?;
            if end > buf.logical_size {
                return Err(format!(
                    "indirect buffer range {offset}..{end} exceeds buffer size {}",
                    buf.logical_size
                ));
            }
            let offset_u32 = u32::try_from(offset)
                .map_err(|_| "indirect buffer offset overflows u32".to_string())?;
            Ok((buf.resource.clone(), offset_u32))
        }

        #[cfg_attr(debug_assertions, inline(never))]
        fn submit_compute(
            &mut self,
            pipeline: GpuComputePipeline,
            bound: &[(u32, GpuBindGroup)],
            dispatch: ComputeDispatch,
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            let indirect = match dispatch {
                ComputeDispatch::Direct(_) => None,
                ComputeDispatch::Indirect(buf, offset) => Some(self.resolve_indirect_buffer(
                    buf,
                    offset,
                    GpuDispatchIndirectArgs::BYTE_SIZE,
                )?),
            };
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
            let mut samps: Vec<(u32, Option<ID3D11SamplerState>)> = Vec::new();

            if decls.is_empty() {
                // raw hlsl compute shader: bind all group-0 resources by slot and usage
                if let Some((_, gid)) = bound.iter().find(|(g, _)| *g == 0)
                    && let Some(entries) = bind_groups.get(&gid.id())
                {
                    for entry in entries {
                        match entry.resource {
                            GpuBindingResource::Buffer {
                                buffer,
                                offset,
                                size,
                            } => {
                                let (has_uav, is_uniform) = self
                                    .buffers
                                    .get(&buffer.id())
                                    .map(|b| {
                                        (b.uav.is_some(), b.usage.contains(GpuBufferUsage::UNIFORM))
                                    })
                                    .ok_or_else(|| {
                                        format!("unknown bound buffer {}", buffer.id())
                                    })?;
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
                            GpuBindingResource::Texture(tex) => {
                                if entry.binding >= wgsl::MAX_SRV_SLOTS {
                                    return Err(format!(
                                        "compute srv slot {} exceeds d3d11 limit {}",
                                        entry.binding,
                                        wgsl::MAX_SRV_SLOTS
                                    ));
                                }
                                let srv = self
                                    .textures
                                    .get(&tex.id())
                                    .and_then(|t| t.srv.clone())
                                    .ok_or_else(|| {
                                        "bound texture missing TEXTURE_BINDING srv".to_string()
                                    })?;
                                srvs.push((entry.binding, Some(srv)));
                            }
                            GpuBindingResource::StorageTexture(tex) => {
                                if entry.binding >= wgsl::MAX_UAV_SLOTS {
                                    return Err(format!(
                                        "compute uav slot {} exceeds d3d11 limit {}",
                                        entry.binding,
                                        wgsl::MAX_UAV_SLOTS
                                    ));
                                }
                                let uav = self
                                    .textures
                                    .get(&tex.id())
                                    .and_then(|t| t.uav.clone())
                                    .ok_or_else(|| {
                                        "bound storage texture missing STORAGE_BINDING uav"
                                            .to_string()
                                    })?;
                                uavs.push((entry.binding, Some(uav)));
                            }
                            GpuBindingResource::Sampler(samp) => {
                                if entry.binding >= wgsl::MAX_SAMPLER_SLOTS {
                                    return Err(format!(
                                        "compute sampler slot {} exceeds d3d11 limit {}",
                                        entry.binding,
                                        wgsl::MAX_SAMPLER_SLOTS
                                    ));
                                }
                                let state =
                                    self.samplers.get(&samp.id()).cloned().ok_or_else(|| {
                                        format!("unknown bound sampler {}", samp.id())
                                    })?;
                                samps.push((entry.binding, Some(state)));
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
                    match &decl.kind {
                        wgsl::BindingKind::Texture2dF32 => {
                            if decl.binding >= wgsl::MAX_SRV_SLOTS {
                                return Err(format!(
                                    "compute srv slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_SRV_SLOTS
                                ));
                            }
                            let GpuBindingResource::Texture(tex_handle) = entry.resource else {
                                return Err("compute texture_2d binding expects Texture resource"
                                    .to_string());
                            };
                            let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                                format!("unknown bound texture {}", tex_handle.id())
                            })?;
                            if tex.sample_count != 1
                                || tex.format.is_depth()
                                || tex.view_dimension == GpuTextureViewDimension::D3
                            {
                                return Err(
                                    "compute texture_2d requires non-MSAA 2d color texture"
                                        .to_string(),
                                );
                            }
                            let srv = tex.srv.clone().ok_or_else(|| {
                                "compute texture_2d missing TEXTURE_BINDING usage".to_string()
                            })?;
                            srvs.push((decl.binding, Some(srv)));
                        }
                        wgsl::BindingKind::Texture3dF32 => {
                            if decl.binding >= wgsl::MAX_SRV_SLOTS {
                                return Err(format!(
                                    "compute srv slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_SRV_SLOTS
                                ));
                            }
                            let GpuBindingResource::Texture(tex_handle) = entry.resource else {
                                return Err("compute texture_3d binding expects Texture resource"
                                    .to_string());
                            };
                            let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                                format!("unknown bound texture {}", tex_handle.id())
                            })?;
                            if tex.sample_count != 1
                                || tex.format.is_depth()
                                || tex.view_dimension != GpuTextureViewDimension::D3
                            {
                                return Err(
                                    "compute texture_3d requires non-MSAA 3d color texture"
                                        .to_string(),
                                );
                            }
                            let srv = tex.srv.clone().ok_or_else(|| {
                                "compute texture_3d missing TEXTURE_BINDING usage".to_string()
                            })?;
                            srvs.push((decl.binding, Some(srv)));
                        }
                        wgsl::BindingKind::StorageTexture2dRgba8Write => {
                            if decl.binding >= wgsl::MAX_UAV_SLOTS {
                                return Err(format!(
                                    "compute uav slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_UAV_SLOTS
                                ));
                            }
                            let GpuBindingResource::StorageTexture(tex_handle) = entry.resource
                            else {
                                return Err(
                                    "compute texture_storage_2d binding expects StorageTexture resource"
                                        .to_string(),
                                );
                            };
                            let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                                format!("unknown bound storage texture {}", tex_handle.id())
                            })?;
                            if tex.sample_count != 1
                                || tex.format != GpuTextureFormat::Rgba8Unorm
                                || tex.view_dimension != GpuTextureViewDimension::D2
                            {
                                return Err(
                                    "compute texture_storage_2d requires non-MSAA 2D Rgba8Unorm texture"
                                        .to_string(),
                                );
                            }
                            let uav = tex.uav.clone().ok_or_else(|| {
                                "compute storage texture missing STORAGE_BINDING usage".to_string()
                            })?;
                            uavs.push((decl.binding, Some(uav)));
                        }
                        wgsl::BindingKind::StorageTexture3dRgba8Write => {
                            if decl.binding >= wgsl::MAX_UAV_SLOTS {
                                return Err(format!(
                                    "compute uav slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_UAV_SLOTS
                                ));
                            }
                            let GpuBindingResource::StorageTexture(tex_handle) = entry.resource
                            else {
                                return Err(
                                    "compute texture_storage_3d binding expects StorageTexture resource"
                                        .to_string(),
                                );
                            };
                            let tex = self.textures.get(&tex_handle.id()).ok_or_else(|| {
                                format!("unknown bound storage texture {}", tex_handle.id())
                            })?;
                            if tex.sample_count != 1
                                || tex.format != GpuTextureFormat::Rgba8Unorm
                                || tex.view_dimension != GpuTextureViewDimension::D3
                            {
                                return Err(
                                    "compute texture_storage_3d requires non-MSAA 3D Rgba8Unorm texture"
                                        .to_string(),
                                );
                            }
                            let uav = tex.uav.clone().ok_or_else(|| {
                                "compute storage texture missing STORAGE_BINDING usage".to_string()
                            })?;
                            uavs.push((decl.binding, Some(uav)));
                        }
                        wgsl::BindingKind::Sampler => {
                            if decl.binding >= wgsl::MAX_SAMPLER_SLOTS {
                                return Err(format!(
                                    "compute sampler slot {} exceeds d3d11 limit {}",
                                    decl.binding,
                                    wgsl::MAX_SAMPLER_SLOTS
                                ));
                            }
                            let GpuBindingResource::Sampler(samp_handle) = entry.resource else {
                                return Err(
                                    "compute sampler binding expects Sampler resource".to_string()
                                );
                            };
                            let state =
                                self.samplers
                                    .get(&samp_handle.id())
                                    .cloned()
                                    .ok_or_else(|| {
                                        format!("unknown bound sampler {}", samp_handle.id())
                                    })?;
                            samps.push((decl.binding, Some(state)));
                        }
                        _ => {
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
                                wgsl::BindingKind::StorageReadWrite(_)
                                | wgsl::BindingKind::StorageAtomicU32 => {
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
                                wgsl::BindingKind::UniformVec4(_)
                                | wgsl::BindingKind::UniformStruct(_) => {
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
                                _ => {}
                            }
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
                for (slot, samp) in &samps {
                    self.context
                        .CSSetSamplers(*slot, Some(std::slice::from_ref(samp)));
                }
                match (dispatch, &indirect) {
                    (ComputeDispatch::Direct(wg), _) => {
                        self.context.Dispatch(wg[0], wg[1], wg[2]);
                    }
                    (_, Some((ind_buf, offset))) => {
                        self.context.DispatchIndirect(ind_buf, *offset);
                    }
                    _ => {}
                }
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
                if t.sample_count != 1 {
                    return Err(
                        "cannot copy_texture_to_buffer from a multisampled texture".to_string()
                    );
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
            color_attachments: &[GpuRenderPassColorAttachment],
            depth_stencil: Option<GpuRenderPassDepthStencilExAttachment>,
            ops: &[RenderDrawOp],
            occlusion_resets: &[(GpuQuerySet, u32)],
            bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
        ) -> Result<(), String> {
            if color_attachments.is_empty() || color_attachments.len() > 4 {
                return Err(format!(
                    "render pass color attachment count {} outside 1..=4",
                    color_attachments.len()
                ));
            }
            for &(qs, idx) in occlusion_resets {
                let set = self
                    .query_sets
                    .get_mut(&qs.id())
                    .ok_or_else(|| format!("unknown gpu occlusion query set {}", qs.id()))?;
                if set.query_type != GpuQueryType::Occlusion {
                    return Err(
                        "render pass occlusion query requires Occlusion query set".to_string()
                    );
                }
                if (idx as usize) >= set.resolved.len() {
                    return Err(format!(
                        "occlusion query index {idx} exceeds count {}",
                        set.resolved.len()
                    ));
                }
                set.resolved[idx as usize] = 0;
                set.pending_occlusion[idx as usize].clear();
            }
            let mut used_ids: Vec<u64> = Vec::with_capacity(color_attachments.len() * 2 + 1);
            let mut rtvs: Vec<Option<ID3D11RenderTargetView>> =
                Vec::with_capacity(color_attachments.len());
            struct D3dColorSlot {
                rtv: ID3D11RenderTargetView,
                color_res: ID3D11Texture2D,
                format: GpuTextureFormat,
                resolve_res: Option<ID3D11Texture2D>,
                load_op: GpuLoadOp,
                store_op: GpuStoreOp,
            }
            let mut color_slots: Vec<D3dColorSlot> = Vec::with_capacity(color_attachments.len());
            let mut pass_dims: Option<(u32, u32, u32)> = None;
            for att in color_attachments {
                let tid = att.texture.id();
                if used_ids.contains(&tid) {
                    return Err("color attachments cannot alias each other".to_string());
                }
                let tex = self
                    .textures
                    .get(&tid)
                    .ok_or_else(|| format!("unknown render target texture {tid}"))?;
                if tex.format.is_depth() || tex.view_dimension == GpuTextureViewDimension::D3 {
                    return Err(
                        "color attachment cannot use a depth or 3d texture format".to_string()
                    );
                }
                let rtv = tex.rtv.clone().ok_or_else(|| {
                    "render target texture missing RENDER_ATTACHMENT usage".to_string()
                })?;
                let color_res = tex.resource.as_tex2d()?.clone();
                let dims = (tex.width, tex.height, tex.sample_count);
                if let Some(expected) = pass_dims {
                    if dims != expected {
                        return Err(
                            "all render pass color attachments must share dimensions and sample_count"
                                .to_string(),
                        );
                    }
                } else {
                    pass_dims = Some(dims);
                }
                let target_fmt = tex.format;
                let target_sc = tex.sample_count;
                let (tw_cur, th_cur) = (tex.width, tex.height);
                used_ids.push(tid);
                let resolve_res = if let Some(res_handle) = att.resolve_target {
                    let rid = res_handle.id();
                    if target_sc <= 1 {
                        return Err(
                            "resolve_target requires a multisampled color attachment".to_string()
                        );
                    }
                    if used_ids.contains(&rid) {
                        return Err("resolve_target cannot alias another attachment".to_string());
                    }
                    let rtex = self
                        .textures
                        .get(&rid)
                        .ok_or_else(|| format!("unknown resolve target texture {rid}"))?;
                    if rtex.format.is_depth()
                        || rtex.sample_count != 1
                        || rtex.width != tw_cur
                        || rtex.height != th_cur
                        || rtex.format != target_fmt
                        || !rtex.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT)
                    {
                        return Err(
                            "resolve_target must be a single-sampled RENDER_ATTACHMENT matching color dimensions and format"
                                .to_string(),
                        );
                    }
                    used_ids.push(rid);
                    Some(rtex.resource.as_tex2d()?.clone())
                } else {
                    None
                };
                rtvs.push(Some(rtv.clone()));
                color_slots.push(D3dColorSlot {
                    rtv,
                    color_res,
                    format: target_fmt,
                    resolve_res,
                    load_op: att.load_op,
                    store_op: att.store_op,
                });
            }
            let (tw, th, target_sc) = pass_dims.unwrap();
            let dsv_info = if let Some(ds_att) = depth_stencil {
                if used_ids.contains(&ds_att.texture.id()) {
                    return Err(
                        "depth attachment cannot alias color or resolve attachment".to_string()
                    );
                }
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
                if dtex.width != tw || dtex.height != th || dtex.sample_count != target_sc {
                    return Err(
                        "depth attachment dimensions and sample_count must match color attachment"
                            .to_string(),
                    );
                }
                if let GpuDepthLoadOp::Clear(clear_z) = ds_att.depth_load_op
                    && (!clear_z.is_finite() || !(0.0..=1.0).contains(&clear_z))
                {
                    return Err(format!(
                        "depth clear value {clear_z} must be finite and within 0.0..=1.0"
                    ));
                }
                let dsv = dtex
                    .dsv
                    .clone()
                    .ok_or_else(|| "depth texture missing depth-stencil view".to_string())?;
                Some((
                    dsv,
                    dtex.format,
                    ds_att.depth_load_op,
                    ds_att.depth_store_op,
                    ds_att.stencil_load_op,
                    ds_att.stencil_store_op,
                ))
            } else {
                None
            };
            let dsv_ref = dsv_info.as_ref().map(|(dsv, _, _, _, _, _)| dsv);
            let rs = if target_sc > 1 {
                self.rasterizer_msaa.clone()
            } else {
                self.rasterizer.clone()
            };
            // safety: binds render targets, optional dsv, and rasterizer for this pass
            unsafe {
                self.context.OMSetRenderTargets(Some(&rtvs), dsv_ref);
                self.context.RSSetState(&rs);
                for slot in &color_slots {
                    if let GpuLoadOp::Clear(rgba) = slot.load_op {
                        self.context.ClearRenderTargetView(&slot.rtv, &rgba);
                    }
                }
                if let Some((dsv, dfmt, d_load, _, s_load, _)) = &dsv_info {
                    let mut flags = 0u32;
                    let mut clear_z = 1.0f32;
                    let mut clear_s = 0u8;
                    if let GpuDepthLoadOp::Clear(z) = *d_load {
                        flags |= D3D11_CLEAR_DEPTH.0;
                        clear_z = z;
                    }
                    if dfmt.has_stencil()
                        && let Some(GpuStencilLoadOp::Clear(s)) = *s_load
                    {
                        flags |= D3D11_CLEAR_STENCIL.0;
                        clear_s = (s & 0xff) as u8;
                    }
                    if flags != 0 {
                        self.context
                            .ClearDepthStencilView(dsv, flags, clear_z, clear_s);
                    }
                }
            }
            let draw_res = (|| -> Result<(), String> {
                let mut had_ps_uavs = false;
                for op in ops {
                    let (
                        vs,
                        ps,
                        layout,
                        vertex_stride,
                        blend,
                        pipe_rs,
                        target_formats,
                        ds_state,
                        ds_fmt,
                        pipe_sc,
                        uniform_binding,
                        ps_uav_bindings,
                        uses_texture,
                        expected_texture_dim,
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
                            p.rasterizer.clone(),
                            p.target_formats.clone(),
                            p.depth_stencil.clone(),
                            p.depth_format,
                            p.sample_count,
                            p.uniform_binding,
                            p.ps_uav_bindings.clone(),
                            p.uses_texture,
                            p.expected_texture_dim,
                        )
                    };
                    if pipe_sc != target_sc {
                        return Err(format!(
                            "render pipeline sample_count {pipe_sc} does not match color attachment {target_sc}"
                        ));
                    }
                    if target_formats.len() != color_slots.len() {
                        return Err(format!(
                            "render pipeline color target count {} does not match pass {}",
                            target_formats.len(),
                            color_slots.len()
                        ));
                    }
                    for (idx, (pf, slot)) in
                        target_formats.iter().zip(color_slots.iter()).enumerate()
                    {
                        if *pf != slot.format {
                            return Err(format!(
                                "render pipeline color target {idx} format {pf:?} does not match attachment {:?}",
                                slot.format
                            ));
                        }
                    }
                    if let Some(expected_fmt) = ds_fmt {
                        let Some((_, actual_fmt, _, _, _, _)) = &dsv_info else {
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
                    let ib_binding = if matches!(
                        op.draw,
                        RenderDrawKind::Indexed { .. } | RenderDrawKind::IndexedIndirect { .. }
                    ) {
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
                    let indirect_binding = match op.draw {
                        RenderDrawKind::Indirect { buffer, offset } => {
                            Some(self.resolve_indirect_buffer(
                                buffer,
                                offset,
                                GpuDrawIndirectArgs::BYTE_SIZE,
                            )?)
                        }
                        RenderDrawKind::IndexedIndirect { buffer, offset } => {
                            Some(self.resolve_indirect_buffer(
                                buffer,
                                offset,
                                GpuDrawIndexedIndirectArgs::BYTE_SIZE,
                            )?)
                        }
                        _ => None,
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
                        let tex_entry = self
                            .textures
                            .get(&tex_handle.id())
                            .ok_or_else(|| format!("unknown bound texture {}", tex_handle.id()))?;
                        if let Some(expected_dim) = expected_texture_dim
                            && tex_entry.view_dimension != expected_dim
                        {
                            return Err(format!(
                                "render pipeline expects {expected_dim:?} texture, got {:?}",
                                tex_entry.view_dimension
                            ));
                        }
                        let srv = tex_entry.srv.clone().ok_or_else(|| {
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

                    let occ_query = if let Some((qs, idx)) = op.occlusion_query {
                        let set = self.query_sets.get(&qs.id()).ok_or_else(|| {
                            format!("unknown gpu occlusion query set {}", qs.id())
                        })?;
                        if set.query_type != GpuQueryType::Occlusion
                            || (idx as usize) >= set.resolved.len()
                        {
                            return Err("invalid occlusion query set or index".to_string());
                        }
                        Some((qs.id(), idx, self.create_d3d_query(D3D11_QUERY_OCCLUSION)?))
                    } else {
                        None
                    };

                    let mut ps_uavs: Vec<Option<ID3D11UnorderedAccessView>> = Vec::new();
                    for &(grp, bind) in &ps_uav_bindings {
                        let gid = op
                            .bind_groups
                            .iter()
                            .find(|(g, _)| *g == grp)
                            .map(|(_, id)| id.id())
                            .ok_or_else(|| format!("missing fragment uav bind group {grp}"))?;
                        let entries = bind_groups
                            .get(&gid)
                            .ok_or_else(|| format!("unknown fragment bind group {gid}"))?;
                        let GpuBindingResource::Buffer { buffer, .. } = entries
                            .iter()
                            .find(|e| e.binding == bind)
                            .map(|e| &e.resource)
                            .ok_or_else(|| {
                                format!("missing fragment uav binding {bind} in group {grp}")
                            })?
                        else {
                            return Err(
                                "fragment uav binding requires storage buffer resource".to_string()
                            );
                        };
                        let uav = self
                            .buffers
                            .get(&buffer.id())
                            .and_then(|b| b.uav.clone())
                            .ok_or_else(|| "fragment storage buffer missing uav".to_string())?;
                        ps_uavs.push(Some(uav));
                    }

                    // safety: binds validated render pipeline state and issues draw
                    unsafe {
                        if !ps_uavs.is_empty() {
                            self.context.OMSetRenderTargetsAndUnorderedAccessViews(
                                Some(&rtvs),
                                dsv_ref,
                                rtvs.len() as u32,
                                ps_uavs.len() as u32,
                                Some(ps_uavs.as_ptr()),
                                None,
                            );
                            had_ps_uavs = true;
                        } else if had_ps_uavs {
                            self.context.OMSetRenderTargets(Some(&rtvs), dsv_ref);
                            had_ps_uavs = false;
                        }
                        self.context.RSSetState(pipe_rs.as_ref().unwrap_or(&rs));
                        self.context.RSSetViewports(Some(&[vp]));
                        self.context.RSSetScissorRects(Some(&[scissor]));
                        self.context.OMSetBlendState(&blend, None, u32::MAX);
                        self.context
                            .OMSetDepthStencilState(ds_state.as_ref(), op.stencil_reference & 0xff);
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
                        if let Some((_, _, q)) = &occ_query {
                            self.context.Begin(q);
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
                            RenderDrawKind::Indirect { .. } => {
                                if let Some((ind_buf, offset)) = &indirect_binding {
                                    self.context.DrawInstancedIndirect(ind_buf, *offset);
                                }
                            }
                            RenderDrawKind::IndexedIndirect { .. } => {
                                if let Some((ind_buf, offset)) = &indirect_binding {
                                    self.context.DrawIndexedInstancedIndirect(ind_buf, *offset);
                                }
                            }
                        }
                        if let Some((_, _, q)) = &occ_query {
                            self.context.End(q);
                        }
                    }
                    if let Some((qs_id, idx, q)) = occ_query
                        && let Some(set) = self.query_sets.get_mut(&qs_id)
                    {
                        set.pending_occlusion[idx as usize].push(q);
                    }
                }
                Ok(())
            })();
            self.unbind_render();
            if draw_res.is_ok() {
                // resolve msaa color before applying color or depth store discard
                for slot in &color_slots {
                    if let Some(dst_res) = &slot.resolve_res {
                        // safety: color_res and dst_res are validated matching msaa src and 1x dst textures
                        unsafe {
                            self.context.ResolveSubresource(
                                dst_res,
                                0,
                                &slot.color_res,
                                0,
                                dxgi_format(slot.format),
                            );
                        }
                    }
                    if slot.store_op == GpuStoreOp::Discard {
                        // safety: clears discarded color target deterministically after msaa resolve
                        unsafe {
                            self.context
                                .ClearRenderTargetView(&slot.rtv, &[0.0f32, 0.0, 0.0, 0.0]);
                        }
                    }
                }
                if let Some((dsv, dfmt, _, d_store, _, s_store)) = &dsv_info {
                    let mut flags = 0u32;
                    if *d_store == GpuStoreOp::Discard {
                        flags |= D3D11_CLEAR_DEPTH.0;
                    }
                    if dfmt.has_stencil() && *s_store == Some(GpuStoreOp::Discard) {
                        flags |= D3D11_CLEAR_STENCIL.0;
                    }
                    if flags != 0 {
                        // safety: clears discarded depth or stencil target deterministically after pass end
                        unsafe {
                            self.context.ClearDepthStencilView(dsv, flags, 1.0, 0);
                        }
                    }
                }
            }
            draw_res
        }
    }
}

struct BufferMapEntry {
    size: u64,
    usage: GpuBufferUsage,
    state: GpuBufferMapState,
    mode: Option<GpuMapMode>,
    offset: u64,
    len: u64,
    generation: u64,
    writable: bool,
    staging: Vec<u8>,
}

const MAX_PIPELINE_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum RenderProgramCacheKey {
    FullscreenSolid([u32; 4]),
    FullscreenMrtSolid(Vec<[u32; 4]>),
    FullscreenGradient([u32; 4], [u32; 4]),
    VertexColoredTriangles,
    VertexColoredTriangles3d,
    TexturedQuad,
    TexturedQuadUv([u32; 2], [u32; 2]),
    SampleTextureMip(u32),
    SampleTextureArray(u32, u32),
    SampleTextureCube(u32, u32),
    SampleTexture3d(u32, u32),
}

impl RenderProgramCacheKey {
    fn from_program(prog: &GpuRenderProgram) -> Self {
        match prog {
            GpuRenderProgram::FullscreenSolid(c) => Self::FullscreenSolid(c.map(f32::to_bits)),
            GpuRenderProgram::FullscreenMrtSolid(cs) => {
                Self::FullscreenMrtSolid(cs.iter().map(|c| c.map(f32::to_bits)).collect())
            }
            GpuRenderProgram::FullscreenGradient {
                top_left,
                bottom_right,
            } => {
                Self::FullscreenGradient(top_left.map(f32::to_bits), bottom_right.map(f32::to_bits))
            }
            GpuRenderProgram::VertexColoredTriangles => Self::VertexColoredTriangles,
            GpuRenderProgram::VertexColoredTriangles3d => Self::VertexColoredTriangles3d,
            GpuRenderProgram::TexturedQuad => Self::TexturedQuad,
            GpuRenderProgram::TexturedQuadUv {
                uv_scale,
                uv_offset,
            } => Self::TexturedQuadUv(uv_scale.map(f32::to_bits), uv_offset.map(f32::to_bits)),
            GpuRenderProgram::SampleTextureMip { mip_level } => {
                Self::SampleTextureMip(mip_level.to_bits())
            }
            GpuRenderProgram::SampleTextureArray {
                array_layer,
                mip_level,
            } => Self::SampleTextureArray(*array_layer, mip_level.to_bits()),
            GpuRenderProgram::SampleTextureCube { face, mip_level } => {
                Self::SampleTextureCube(*face, mip_level.to_bits())
            }
            GpuRenderProgram::SampleTexture3d {
                depth_coord,
                mip_level,
            } => Self::SampleTexture3d(depth_coord.to_bits(), mip_level.to_bits()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ShaderCacheKey {
    Wgsl(String),
    Hlsl {
        source: String,
        entry_point: String,
        target: String,
    },
    RenderProgram(RenderProgramCacheKey),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ComputePipelineCacheKey {
    shader: ShaderCacheKey,
    entry_point: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DepthStencilCacheKey {
    format: GpuTextureFormat,
    depth_write_enabled: bool,
    depth_compare: GpuCompareFunction,
    stencil_front: GpuStencilFaceState,
    stencil_back: GpuStencilFaceState,
    stencil_read_mask: u32,
    stencil_write_mask: u32,
    depth_bias: i32,
    depth_bias_slope_scale_bits: u32,
    depth_bias_clamp_bits: u32,
}

impl DepthStencilCacheKey {
    fn from_state(ds: GpuDepthStencilExState) -> Self {
        let canon = |v: f32| {
            if v == 0.0 {
                0.0f32.to_bits()
            } else {
                v.to_bits()
            }
        };
        Self {
            format: ds.format,
            depth_write_enabled: ds.depth_write_enabled,
            depth_compare: ds.depth_compare,
            stencil_front: ds.stencil_front,
            stencil_back: ds.stencil_back,
            stencil_read_mask: ds.stencil_read_mask,
            stencil_write_mask: ds.stencil_write_mask,
            depth_bias: ds.depth_bias,
            depth_bias_slope_scale_bits: canon(ds.depth_bias_slope_scale),
            depth_bias_clamp_bits: canon(ds.depth_bias_clamp),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RenderPipelineCacheKey {
    shader: ShaderCacheKey,
    vertex_entry: String,
    fragment_entry: String,
    targets: Vec<GpuColorTargetState>,
    topology: GpuPrimitiveTopology,
    depth_stencil: Option<DepthStencilCacheKey>,
    sample_count: u32,
}

struct DeviceState {
    info: GpuAdapterInfo,
    limits: GpuLimits,
    next_id: u64,
    shaders: HashMap<u64, ShaderArtifact>,
    shader_keys: HashMap<u64, ShaderCacheKey>,
    compute_pipeline_cache: HashMap<ComputePipelineCacheKey, GpuComputePipeline>,
    render_pipeline_cache: HashMap<RenderPipelineCacheKey, GpuRenderPipeline>,
    pipeline_cache_stats: GpuPipelineCacheStats,
    bind_groups: HashMap<u64, Vec<GpuBindGroupEntry>>,
    buffer_maps: HashMap<u64, BufferMapEntry>,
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
    pub fn probe_linux_surface_caps() -> GpuLinuxSurfaceCaps {
        #[cfg(target_os = "linux")]
        {
            use std::ffi::{CStr, c_char, c_int, c_void};
            const RTLD_NOW: c_int = 2;
            const EGL_EXTENSIONS: c_int = 0x3055;
            type EglQueryStringFn = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
            unsafe extern "C" {
                fn dlopen(name: *const c_char, flags: c_int) -> *mut c_void;
                fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
            }
            let open_lib = |name: &CStr| -> *mut c_void {
                // safety: dlopen probes optional shared graphics libraries without unloading them
                unsafe { dlopen(name.as_ptr(), RTLD_NOW) }
            };
            let egl_handle = open_lib(c"libEGL.so.1");
            let egl = !egl_handle.is_null();
            let egl_exts = if egl {
                // safety: egl query string with null display is headless-safe per egl 1.5
                unsafe {
                    let sym = dlsym(egl_handle, c"eglQueryString".as_ptr());
                    if sym.is_null() {
                        LinuxEglExtensions::default()
                    } else {
                        let query: EglQueryStringFn = std::mem::transmute(sym);
                        let raw = query(std::ptr::null_mut(), EGL_EXTENSIONS);
                        if raw.is_null() {
                            LinuxEglExtensions::default()
                        } else {
                            parse_egl_extensions(&CStr::from_ptr(raw).to_string_lossy())
                        }
                    }
                }
            } else {
                LinuxEglExtensions::default()
            };
            let render_nodes = enumerate_linux_render_nodes_in(std::path::Path::new("/dev/dri"));
            GpuLinuxSurfaceCaps {
                egl,
                opengl: !open_lib(c"libGL.so.1").is_null(),
                vulkan: !open_lib(c"libvulkan.so.1").is_null(),
                wayland_egl: !open_lib(c"libwayland-egl.so.1").is_null(),
                gbm_dmabuf: !open_lib(c"libgbm.so.1").is_null() && !render_nodes.is_empty(),
                dmabuf_import: egl_exts.dmabuf_import,
                dmabuf_export: egl_exts.dmabuf_export,
                egl_platform_wayland: egl_exts.platform_wayland,
                egl_platform_x11: egl_exts.platform_x11,
                egl_platform_gbm: egl_exts.platform_gbm,
                vaapi: !open_lib(c"libva.so.2").is_null() && !open_lib(c"libva-drm.so.2").is_null(),
                render_nodes,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            GpuLinuxSurfaceCaps::default()
        }
    }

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
            shader_keys: HashMap::new(),
            compute_pipeline_cache: HashMap::new(),
            render_pipeline_cache: HashMap::new(),
            pipeline_cache_stats: GpuPipelineCacheStats::default(),
            bind_groups: HashMap::new(),
            buffer_maps: HashMap::new(),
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

    pub fn get_timestamp_period_ns(&self) -> Result<f64, String> {
        self.lock().backend.timestamp_period_ns()
    }

    pub fn pipeline_cache_stats(&self) -> GpuPipelineCacheStats {
        let state = self.lock();
        let mut stats = state.pipeline_cache_stats;
        stats.entries = state.compute_pipeline_cache.len() + state.render_pipeline_cache.len();
        stats
    }

    pub fn invalidate_pipeline_cache(&self) {
        let mut state = self.lock();
        state.compute_pipeline_cache.clear();
        state.render_pipeline_cache.clear();
        state.pipeline_cache_stats.entries = 0;
        state.pipeline_cache_stats.invalidations =
            state.pipeline_cache_stats.invalidations.saturating_add(1);
    }

    pub fn preferred_canvas_format(&self) -> GpuTextureFormat {
        match self.lock().info.backend {
            GpuBackendKind::D3d11Hardware | GpuBackendKind::D3d11Warp => {
                GpuTextureFormat::Bgra8Unorm
            }
            GpuBackendKind::Software => GpuTextureFormat::Rgba8Unorm,
        }
    }

    pub fn create_canvas_surface(&self, label: Option<&str>) -> GpuCanvasSurface {
        GpuCanvasSurface::new(self.clone(), label)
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
        // callers such as script/webgpu manage their own mapped_at_creation staging; use
        // create_buffer_mapped when the host device owns the mapped_at_creation lifecycle
        state.buffer_maps.insert(
            id,
            BufferMapEntry {
                size: desc.size,
                usage: desc.usage,
                state: GpuBufferMapState::Unmapped,
                mode: None,
                offset: 0,
                len: 0,
                generation: 0,
                writable: false,
                staging: Vec::new(),
            },
        );
        Ok(GpuBuffer {
            id,
            size: desc.size,
            usage: desc.usage,
        })
    }

    pub fn create_buffer_mapped(&self, desc: &GpuBufferDescriptor) -> Result<GpuBuffer, String> {
        if !desc.size.is_multiple_of(4) {
            return Err(format!(
                "mapped_at_creation buffer size {} must be 4-byte aligned",
                desc.size
            ));
        }
        let staging_len = usize::try_from(desc.size)
            .map_err(|_| "mapped_at_creation buffer size overflow".to_string())?;
        let mut owned = desc.clone();
        owned.mapped_at_creation = true;
        let buffer = self.create_buffer(&owned)?;
        let mut state = self.lock();
        if let Some(entry) = state.buffer_maps.get_mut(&buffer.id()) {
            entry.state = GpuBufferMapState::Mapped;
            entry.mode = Some(GpuMapMode::WRITE);
            entry.offset = 0;
            entry.len = desc.size;
            entry.generation = 1;
            entry.writable = true;
            entry.staging = vec![0u8; staging_len];
        }
        Ok(buffer)
    }

    pub fn destroy_buffer(&self, buffer: GpuBuffer) {
        let mut state = self.lock();
        state.buffer_maps.remove(&buffer.id());
        state.backend.destroy_buffer(buffer.id());
    }

    pub fn buffer_map_state(&self, buffer: GpuBuffer) -> Result<GpuBufferMapState, String> {
        let state = self.lock();
        state
            .buffer_maps
            .get(&buffer.id())
            .map(|entry| entry.state)
            .ok_or_else(|| format!("unknown gpu buffer {}", buffer.id()))
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn map_buffer_async(
        &self,
        buffer: GpuBuffer,
        mode: GpuMapMode,
        offset: u64,
        size: Option<u64>,
    ) -> Result<GpuMapTicket, String> {
        let is_read = mode == GpuMapMode::READ;
        let is_write = mode == GpuMapMode::WRITE;
        if !is_read && !is_write {
            return Err("map_buffer_async requires exactly one of READ or WRITE mode".to_string());
        }
        if !offset.is_multiple_of(8) {
            return Err(format!(
                "map_buffer_async offset {offset} must be 8-byte aligned"
            ));
        }
        let mut state = self.lock();
        let entry = state
            .buffer_maps
            .get_mut(&buffer.id())
            .ok_or_else(|| format!("unknown gpu buffer {}", buffer.id()))?;
        if entry.state != GpuBufferMapState::Unmapped {
            return Err(format!(
                "gpu buffer {} cannot be mapped while in {:?} state",
                buffer.id(),
                entry.state
            ));
        }
        if is_read && !entry.usage.contains(GpuBufferUsage::MAP_READ) {
            return Err("map_buffer_async(READ) requires MAP_READ buffer usage".to_string());
        }
        if is_write && !entry.usage.contains(GpuBufferUsage::MAP_WRITE) {
            return Err("map_buffer_async(WRITE) requires MAP_WRITE buffer usage".to_string());
        }
        if offset > entry.size {
            return Err(format!(
                "map_buffer_async offset {offset} exceeds buffer size {}",
                entry.size
            ));
        }
        let len = size.unwrap_or(entry.size - offset);
        if !len.is_multiple_of(4) {
            return Err(format!(
                "map_buffer_async size {len} must be 4-byte aligned"
            ));
        }
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "map_buffer_async range overflow".to_string())?;
        if end > entry.size {
            return Err(format!(
                "map_buffer_async range {offset}..{end} exceeds buffer size {}",
                entry.size
            ));
        }
        entry.generation = entry.generation.wrapping_add(1).max(1);
        entry.state = GpuBufferMapState::Pending;
        entry.mode = Some(mode);
        entry.offset = offset;
        entry.len = len;
        entry.writable = is_write;
        entry.staging.clear();
        Ok(GpuMapTicket {
            buffer_id: buffer.id(),
            generation: entry.generation,
        })
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn poll_buffer_map(&self, ticket: &GpuMapTicket) -> Result<GpuBufferMapState, String> {
        let mut state = self.lock();
        let (state_now, mode, offset, len) = {
            let entry = state
                .buffer_maps
                .get(&ticket.buffer_id)
                .ok_or_else(|| format!("unknown gpu buffer {}", ticket.buffer_id))?;
            if entry.generation != ticket.generation {
                return Err(format!(
                    "map ticket for buffer {} was cancelled or superseded",
                    ticket.buffer_id
                ));
            }
            (entry.state, entry.mode, entry.offset, entry.len)
        };
        if state_now != GpuBufferMapState::Pending {
            return Ok(state_now);
        }
        let data = match mode {
            Some(GpuMapMode::READ) => state.backend.read_buffer(ticket.buffer_id, offset, len)?,
            Some(GpuMapMode::WRITE) => {
                let cap = usize::try_from(len)
                    .map_err(|_| "map_buffer_async staging size overflow".to_string())?;
                vec![0u8; cap]
            }
            _ => return Err("pending buffer map has invalid mode".to_string()),
        };
        if let Some(entry) = state.buffer_maps.get_mut(&ticket.buffer_id)
            && entry.generation == ticket.generation
        {
            entry.staging = data;
            entry.state = GpuBufferMapState::Mapped;
            return Ok(GpuBufferMapState::Mapped);
        }
        Err(format!(
            "map ticket for buffer {} was invalidated",
            ticket.buffer_id
        ))
    }

    pub fn poll_all_maps(&self) -> Result<usize, String> {
        let tickets: Vec<GpuMapTicket> = {
            let state = self.lock();
            state
                .buffer_maps
                .iter()
                .filter(|(_, e)| e.state == GpuBufferMapState::Pending)
                .map(|(&buffer_id, e)| GpuMapTicket {
                    buffer_id,
                    generation: e.generation,
                })
                .collect()
        };
        for ticket in &tickets {
            self.poll_buffer_map(ticket)?;
        }
        Ok(tickets.len())
    }

    pub fn with_mapped_range<R>(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        size: Option<u64>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R, String> {
        let state = self.lock();
        let entry = state
            .buffer_maps
            .get(&buffer.id())
            .ok_or_else(|| format!("unknown gpu buffer {}", buffer.id()))?;
        if entry.state != GpuBufferMapState::Mapped {
            return Err(format!(
                "gpu buffer {} is not mapped (state: {:?})",
                buffer.id(),
                entry.state
            ));
        }
        let map_end = entry.offset + entry.len;
        if offset < entry.offset || offset > map_end {
            return Err(format!(
                "mapped range offset {offset} outside mapped span {}..{map_end}",
                entry.offset
            ));
        }
        let len = size.unwrap_or(map_end - offset);
        let end = offset
            .checked_add(len)
            .ok_or_else(|| "mapped range overflow".to_string())?;
        if end > map_end {
            return Err(format!(
                "mapped range {offset}..{end} exceeds mapped span {}..{map_end}",
                entry.offset
            ));
        }
        let rel_start = (offset - entry.offset) as usize;
        let rel_end = rel_start + len as usize;
        Ok(f(&entry.staging[rel_start..rel_end]))
    }

    pub fn read_mapped_range(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        size: Option<u64>,
    ) -> Result<Vec<u8>, String> {
        self.with_mapped_range(buffer, offset, size, |slice| slice.to_vec())
    }

    pub fn write_mapped_range(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        data: &[u8],
    ) -> Result<(), String> {
        let mut state = self.lock();
        let entry = state
            .buffer_maps
            .get_mut(&buffer.id())
            .ok_or_else(|| format!("unknown gpu buffer {}", buffer.id()))?;
        if entry.state != GpuBufferMapState::Mapped {
            return Err(format!(
                "gpu buffer {} is not mapped (state: {:?})",
                buffer.id(),
                entry.state
            ));
        }
        if !entry.writable {
            return Err(format!(
                "gpu buffer {} is mapped read-only and cannot be written",
                buffer.id()
            ));
        }
        let map_end = entry.offset + entry.len;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| "write_mapped_range overflow".to_string())?;
        if offset < entry.offset || end > map_end {
            return Err(format!(
                "write_mapped_range {offset}..{end} outside mapped span {}..{map_end}",
                entry.offset
            ));
        }
        let rel_start = (offset - entry.offset) as usize;
        entry.staging[rel_start..rel_start + data.len()].copy_from_slice(data);
        Ok(())
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn unmap_buffer(&self, buffer: GpuBuffer) -> Result<(), String> {
        let mut state = self.lock();
        let commit = {
            let entry = state
                .buffer_maps
                .get_mut(&buffer.id())
                .ok_or_else(|| format!("unknown gpu buffer {}", buffer.id()))?;
            let prev = entry.state;
            let write_back = if prev == GpuBufferMapState::Mapped && entry.writable {
                Some((entry.offset, std::mem::take(&mut entry.staging)))
            } else {
                entry.staging.clear();
                None
            };
            if prev != GpuBufferMapState::Unmapped {
                entry.generation = entry.generation.wrapping_add(1).max(1);
            }
            entry.state = GpuBufferMapState::Unmapped;
            entry.mode = None;
            entry.offset = 0;
            entry.len = 0;
            entry.writable = false;
            write_back
        };
        if let Some((offset, bytes)) = commit {
            state.backend.write_buffer(buffer.id(), offset, &bytes)?;
        }
        Ok(())
    }

    pub fn create_texture(&self, desc: &GpuTextureDescriptor) -> Result<GpuTexture, String> {
        self.create_texture_ex(&GpuTextureExDescriptor::from_2d(desc))
    }

    pub fn create_texture_ex(&self, desc: &GpuTextureExDescriptor) -> Result<GpuTexture, String> {
        let mut state = self.lock();
        let is_3d = desc.view_dimension == GpuTextureViewDimension::D3;
        let max_dim = if is_3d {
            state.limits.max_texture_dimension_2d.min(2048)
        } else {
            state.limits.max_texture_dimension_2d
        };
        if desc.width == 0 || desc.height == 0 || desc.width > max_dim || desc.height > max_dim {
            return Err(format!(
                "gpu texture dimensions {}x{} outside 1..={max_dim}",
                desc.width, desc.height
            ));
        }
        if desc.usage.is_empty() {
            return Err("gpu texture usage must not be empty".to_string());
        }
        let max_depth_or_layers = if is_3d { max_dim } else { 256 };
        if desc.depth_or_array_layers == 0 || desc.depth_or_array_layers > max_depth_or_layers {
            return Err(format!(
                "gpu texture depth_or_array_layers {} outside 1..={max_depth_or_layers}",
                desc.depth_or_array_layers
            ));
        }
        let max_mips = if is_3d {
            max_mip_levels_3d(desc.width, desc.height, desc.depth_or_array_layers)
        } else {
            max_mip_levels(desc.width, desc.height)
        };
        if desc.mip_level_count == 0 || desc.mip_level_count > max_mips {
            return Err(format!(
                "gpu texture mip_level_count {} outside 1..={max_mips}",
                desc.mip_level_count
            ));
        }
        match desc.view_dimension {
            GpuTextureViewDimension::D2 if desc.depth_or_array_layers != 1 => {
                return Err("2d texture requires depth_or_array_layers == 1".to_string());
            }
            GpuTextureViewDimension::Cube
                if desc.depth_or_array_layers != 6 || desc.width != desc.height =>
            {
                return Err(
                    "cube texture requires square dimensions and depth_or_array_layers == 6"
                        .to_string(),
                );
            }
            GpuTextureViewDimension::D3 => {
                if desc.format.is_depth() {
                    return Err("3d texture cannot use a depth texture format".to_string());
                }
                if desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                    return Err("3d texture does not support RENDER_ATTACHMENT usage".to_string());
                }
            }
            _ => {}
        }
        if !matches!(desc.sample_count, 1 | 4) {
            return Err(format!(
                "gpu texture sample_count {} must be 1 or 4",
                desc.sample_count
            ));
        }
        if desc.sample_count > 1 {
            if desc.mip_level_count != 1
                || desc.depth_or_array_layers != 1
                || desc.view_dimension != GpuTextureViewDimension::D2
            {
                return Err(
                    "multisampled gpu texture requires 1 mip level, 1 layer, and D2 view"
                        .to_string(),
                );
            }
            if !desc.usage.contains(GpuTextureUsage::RENDER_ATTACHMENT) {
                return Err("multisampled gpu texture requires RENDER_ATTACHMENT usage".to_string());
            }
            let forbidden = GpuTextureUsage::STORAGE_BINDING
                | GpuTextureUsage::COPY_SRC
                | GpuTextureUsage::COPY_DST
                | GpuTextureUsage::TEXTURE_BINDING;
            if desc.usage.0 & forbidden.0 != 0 {
                return Err(
                    "multisampled gpu texture only supports RENDER_ATTACHMENT usage".to_string(),
                );
            }
        }
        if desc.usage.contains(GpuTextureUsage::STORAGE_BINDING)
            && desc.format != GpuTextureFormat::Rgba8Unorm
        {
            return Err(format!(
                "storage texture binding requires Rgba8Unorm format, got {:?}",
                desc.format
            ));
        }
        let id = state.alloc_id();
        state.backend.create_texture_ex(id, desc)?;
        Ok(GpuTexture {
            id,
            width: desc.width,
            height: desc.height,
            mip_level_count: desc.mip_level_count,
            array_layers: desc.depth_or_array_layers,
            view_dimension: desc.view_dimension,
            format: desc.format,
            usage: desc.usage,
            sample_count: desc.sample_count,
        })
    }

    pub fn destroy_texture(&self, texture: GpuTexture) {
        self.lock().backend.destroy_texture(texture.id());
    }

    pub fn create_query_set(&self, desc: &GpuQuerySetDescriptor) -> Result<GpuQuerySet, String> {
        const MAX_QUERY_COUNT: u32 = 4096;
        if desc.count == 0 || desc.count > MAX_QUERY_COUNT {
            return Err(format!(
                "gpu query set count {} outside 1..={MAX_QUERY_COUNT}",
                desc.count
            ));
        }
        let mut state = self.lock();
        let id = state.alloc_id();
        state.backend.create_query_set(id, desc)?;
        Ok(GpuQuerySet {
            id,
            query_type: desc.query_type,
            count: desc.count,
        })
    }

    pub fn destroy_query_set(&self, query_set: GpuQuerySet) {
        self.lock().backend.destroy_query_set(query_set.id());
    }

    // imports a decoded video frame as a gpu texture, using shared-handle gpu copy on windows when possible
    #[cfg_attr(debug_assertions, inline(never))]
    pub fn import_external_texture(
        &self,
        frame: &crate::video::VideoFrame,
    ) -> Result<GpuExternalTexture, String> {
        let max_dim = self.limits().max_texture_dimension_2d;
        if frame.width == 0 || frame.height == 0 || frame.width > max_dim || frame.height > max_dim
        {
            return Err(format!(
                "external video frame dimensions {}x{} outside 1..={max_dim}",
                frame.width, frame.height
            ));
        }
        let usage = GpuTextureUsage::TEXTURE_BINDING
            | GpuTextureUsage::COPY_SRC
            | GpuTextureUsage::COPY_DST;

        #[cfg(target_os = "windows")]
        if let Some(surface) = &frame.surface
            && !surface.hdr10()
            && surface.nv12_info().is_none()
        {
            let handle = surface.shared_handle();
            if handle != 0 {
                let mut state = self.lock();
                let id = state.alloc_id();
                if let Some(format) = state.backend.import_shared_d3d11_texture(
                    id,
                    handle,
                    frame.width,
                    frame.height,
                )? {
                    return Ok(GpuExternalTexture {
                        device: self.clone(),
                        texture: GpuTexture {
                            id,
                            width: frame.width,
                            height: frame.height,
                            mip_level_count: 1,
                            array_layers: 1,
                            view_dimension: GpuTextureViewDimension::D2,
                            format,
                            usage,
                            sample_count: 1,
                        },
                        source_width: frame.width,
                        source_height: frame.height,
                        timestamp_secs: frame.time,
                        zero_copy: true,
                        expired: false,
                    });
                }
            }
        }

        let expected = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| "external video frame byte size overflow".to_string())?;
        let owned;
        let bgra: &[u8] = if !frame.bgra.is_empty() {
            &frame.bgra
        } else if let Some(surface) = &frame.surface {
            owned = surface.read()?;
            &owned
        } else {
            return Err(
                "external video frame carries neither bgra pixels nor a gpu surface".into(),
            );
        };
        if bgra.len() < expected {
            return Err(format!(
                "external video frame bgra length {} smaller than required {expected}",
                bgra.len()
            ));
        }
        let texture = self.create_texture(&GpuTextureDescriptor {
            label: Some("external-video-texture".to_string()),
            width: frame.width,
            height: frame.height,
            format: GpuTextureFormat::Bgra8Unorm,
            usage,
            dimension: GpuTextureDimension::D2,
            sample_count: 1,
        })?;
        let row_bytes = frame.width * 4;
        if let Err(err) =
            self.lock()
                .backend
                .write_texture(texture.id(), &bgra[..expected], row_bytes)
        {
            self.destroy_texture(texture);
            return Err(err);
        }
        Ok(GpuExternalTexture {
            device: self.clone(),
            texture,
            source_width: frame.width,
            source_height: frame.height,
            timestamp_secs: frame.time,
            zero_copy: false,
            expired: false,
        })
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
        let (artifact, cache_key) = match source {
            GpuShaderSource::Wgsl(code) => {
                let parsed = wgsl::parse(&code)?;
                (ShaderArtifact::Wgsl(parsed), ShaderCacheKey::Wgsl(code))
            }
            GpuShaderSource::Render(prog) => {
                let key = ShaderCacheKey::RenderProgram(RenderProgramCacheKey::from_program(&prog));
                (ShaderArtifact::RenderProgram(prog), key)
            }
            #[cfg(target_os = "windows")]
            GpuShaderSource::Hlsl {
                source,
                entry_point,
                target,
            } => {
                let key = ShaderCacheKey::Hlsl {
                    source: source.clone(),
                    entry_point: entry_point.clone(),
                    target: target.clone(),
                };
                (
                    ShaderArtifact::RawHlsl {
                        source,
                        entry_point,
                        target,
                    },
                    key,
                )
            }
            #[cfg(not(target_os = "windows"))]
            GpuShaderSource::Hlsl {
                source,
                entry_point,
                target,
            } => (
                ShaderArtifact::RawHlslUnsupported,
                ShaderCacheKey::Hlsl {
                    source,
                    entry_point,
                    target,
                },
            ),
        };
        let mut state = self.lock();
        let id = state.alloc_id();
        state.shaders.insert(id, artifact);
        state.shader_keys.insert(id, cache_key);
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
            match entry.resource {
                GpuBindingResource::Buffer {
                    buffer,
                    offset,
                    size,
                } => {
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
                GpuBindingResource::StorageTexture(tex) => {
                    if !tex.usage().contains(GpuTextureUsage::STORAGE_BINDING)
                        || tex.format() != GpuTextureFormat::Rgba8Unorm
                        || tex.sample_count() != 1
                    {
                        return Err(
                            "bind group StorageTexture requires single-sampled Rgba8Unorm texture with STORAGE_BINDING"
                                .to_string(),
                        );
                    }
                }
                GpuBindingResource::Texture(tex) => {
                    if !tex.usage().contains(GpuTextureUsage::TEXTURE_BINDING)
                        || tex.sample_count() != 1
                    {
                        return Err(
                            "bind group Texture requires single-sampled texture with TEXTURE_BINDING"
                                .to_string(),
                        );
                    }
                }
                GpuBindingResource::Sampler(_) => {}
            }
        }
        let id = state.alloc_id();
        state.bind_groups.insert(id, desc.entries.clone());
        Ok(GpuBindGroup(id))
    }

    #[cfg_attr(debug_assertions, inline(never))]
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
        let cache_key =
            state
                .shader_keys
                .get(&desc.module.id())
                .map(|shader| ComputePipelineCacheKey {
                    shader: shader.clone(),
                    entry_point: desc.entry_point.clone(),
                });
        if let Some(key) = &cache_key
            && let Some(&cached) = state.compute_pipeline_cache.get(key)
        {
            state.pipeline_cache_stats.hits = state.pipeline_cache_stats.hits.saturating_add(1);
            return Ok(cached);
        }
        let id = state.alloc_id();
        state
            .backend
            .create_compute_pipeline(id, &artifact, &desc.entry_point)?;
        let pipeline = GpuComputePipeline(id);
        state.pipeline_cache_stats.misses = state.pipeline_cache_stats.misses.saturating_add(1);
        if let Some(key) = cache_key {
            let total = state.compute_pipeline_cache.len() + state.render_pipeline_cache.len();
            if total >= MAX_PIPELINE_CACHE_ENTRIES {
                state.compute_pipeline_cache.clear();
                state.render_pipeline_cache.clear();
            }
            state.compute_pipeline_cache.insert(key, pipeline);
            state.pipeline_cache_stats.entries =
                state.compute_pipeline_cache.len() + state.render_pipeline_cache.len();
        }
        Ok(pipeline)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn create_render_pipeline(
        &self,
        desc: &GpuRenderPipelineDescriptor,
    ) -> Result<GpuRenderPipeline, String> {
        let ex = GpuRenderPipelineExDescriptor::from_basic(desc);
        self.create_render_pipeline_ex(&ex)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    pub fn create_render_pipeline_ex(
        &self,
        desc: &GpuRenderPipelineExDescriptor,
    ) -> Result<GpuRenderPipeline, String> {
        if desc.targets.is_empty() || desc.targets.len() > 4 {
            return Err(format!(
                "render pipeline color target count {} outside 1..=4",
                desc.targets.len()
            ));
        }
        for (i, target) in desc.targets.iter().enumerate() {
            if target.format.is_depth() {
                return Err(format!(
                    "render pipeline color target {i} format cannot be a depth format"
                ));
            }
        }
        if !matches!(desc.sample_count, 1 | 4) {
            return Err(format!(
                "render pipeline sample_count {} must be 1 or 4",
                desc.sample_count
            ));
        }
        if let Some(ds) = desc.depth_stencil {
            if !ds.format.is_depth() {
                return Err(format!(
                    "render pipeline depth_stencil format {:?} is not a depth format",
                    ds.format
                ));
            }
            if !ds.depth_bias_slope_scale.is_finite() || !ds.depth_bias_clamp.is_finite() {
                return Err(
                    "render pipeline depth_bias_slope_scale and depth_bias_clamp must be finite"
                        .to_string(),
                );
            }
        }
        let mut state = self.lock();
        let artifact = state
            .shaders
            .get(&desc.module.id())
            .cloned()
            .ok_or_else(|| format!("unknown shader module {}", desc.module.id()))?;
        let cache_key =
            state
                .shader_keys
                .get(&desc.module.id())
                .map(|shader| RenderPipelineCacheKey {
                    shader: shader.clone(),
                    vertex_entry: desc.vertex_entry.clone(),
                    fragment_entry: desc.fragment_entry.clone(),
                    targets: desc.targets.clone(),
                    topology: desc.topology,
                    depth_stencil: desc.depth_stencil.map(DepthStencilCacheKey::from_state),
                    sample_count: desc.sample_count,
                });
        if let Some(key) = &cache_key
            && let Some(&cached) = state.render_pipeline_cache.get(key)
        {
            state.pipeline_cache_stats.hits = state.pipeline_cache_stats.hits.saturating_add(1);
            return Ok(cached);
        }
        let id = state.alloc_id();
        state.backend.create_render_pipeline(id, &artifact, desc)?;
        let pipeline = GpuRenderPipeline(id);
        state.pipeline_cache_stats.misses = state.pipeline_cache_stats.misses.saturating_add(1);
        if let Some(key) = cache_key {
            let total = state.compute_pipeline_cache.len() + state.render_pipeline_cache.len();
            if total >= MAX_PIPELINE_CACHE_ENTRIES {
                state.compute_pipeline_cache.clear();
                state.render_pipeline_cache.clear();
            }
            state.render_pipeline_cache.insert(key, pipeline);
            state.pipeline_cache_stats.entries =
                state.compute_pipeline_cache.len() + state.render_pipeline_cache.len();
        }
        Ok(pipeline)
    }

    pub fn create_command_encoder(&self) -> GpuCommandEncoder {
        GpuCommandEncoder {
            commands: Vec::new(),
        }
    }

    pub fn create_render_bundle_encoder(
        &self,
        desc: &GpuRenderBundleEncoderDescriptor,
    ) -> Result<GpuRenderBundleEncoder, String> {
        if desc.color_format.is_depth() {
            return Err("render bundle color_format cannot be a depth format".to_string());
        }
        if !matches!(desc.sample_count, 1 | 4) {
            return Err(format!(
                "render bundle sample_count {} must be 1 or 4",
                desc.sample_count
            ));
        }
        if let Some(ds) = desc.depth_stencil_format
            && !ds.is_depth()
        {
            return Err(format!(
                "render bundle depth_stencil_format {ds:?} is not a depth format"
            ));
        }
        Ok(GpuRenderBundleEncoder {
            color_format: desc.color_format,
            depth_stencil_format: desc.depth_stencil_format,
            sample_count: desc.sample_count,
            pipeline: None,
            bind_groups: Vec::new(),
            vertex_buffer: None,
            index_buffer: None,
            ops: Vec::new(),
        })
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

    pub fn read_texture_subresource(
        &self,
        texture: GpuTexture,
        mip_level: u32,
        array_layer: u32,
    ) -> Result<Vec<u8>, String> {
        self.lock()
            .backend
            .read_texture_subresource(texture.id(), mip_level, array_layer)
    }

    #[cfg(all(target_os = "windows", feature = "windowed"))]
    pub(crate) fn export_shared_d3d11_texture(
        &self,
        texture: GpuTexture,
    ) -> Result<Option<SharedD3d11TextureHandle>, String> {
        self.lock().backend.export_shared_texture(texture.id())
    }
}

#[cfg(any(target_os = "linux", test))]
fn enumerate_linux_render_nodes_in(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut nodes: Vec<(u32, String)> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = path.file_name()?.to_str()?;
            let suffix = name.strip_prefix("renderD")?;
            if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let number = suffix.parse::<u32>().ok()?;
            Some((number, path.to_string_lossy().into_owned()))
        })
        .collect();
    nodes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    nodes.into_iter().map(|(_, path)| path).collect()
}

fn ensure_buffer_unmapped(
    maps: &HashMap<u64, BufferMapEntry>,
    buffer_id: u64,
    context: &str,
) -> Result<(), String> {
    if let Some(entry) = maps.get(&buffer_id)
        && entry.state != GpuBufferMapState::Unmapped
    {
        return Err(format!(
            "gpu buffer {buffer_id} cannot be used in {context} while in {:?} map state",
            entry.state
        ));
    }
    Ok(())
}

#[cfg_attr(debug_assertions, inline(never))]
fn validate_no_mapped_buffers(
    maps: &HashMap<u64, BufferMapEntry>,
    command_buffers: &[GpuCommandBuffer],
    bind_groups: &HashMap<u64, Vec<GpuBindGroupEntry>>,
) -> Result<(), String> {
    let check_groups = |groups: &[(u32, GpuBindGroup)], ctx: &str| -> Result<(), String> {
        for (_, bg) in groups {
            if let Some(entries) = bind_groups.get(&bg.id()) {
                for entry in entries {
                    if let GpuBindingResource::Buffer { buffer, .. } = entry.resource {
                        ensure_buffer_unmapped(maps, buffer.id(), ctx)?;
                    }
                }
            }
        }
        Ok(())
    };
    for cb in command_buffers {
        for cmd in &cb.commands {
            match cmd {
                GpuCommand::ComputeDispatch {
                    bind_groups: bg, ..
                } => {
                    check_groups(bg, "compute dispatch")?;
                }
                GpuCommand::ComputeDispatchIndirect {
                    bind_groups: bg,
                    indirect_buffer,
                    ..
                } => {
                    check_groups(bg, "indirect compute dispatch")?;
                    ensure_buffer_unmapped(
                        maps,
                        indirect_buffer.id(),
                        "indirect compute dispatch",
                    )?;
                }
                GpuCommand::RenderPass { ops, .. } => {
                    for op in ops {
                        check_groups(&op.bind_groups, "render pass")?;
                        if let Some((vb, _)) = op.vertex_buffer {
                            ensure_buffer_unmapped(maps, vb.id(), "render pass vertex buffer")?;
                        }
                        if let Some((ib, _, _)) = op.index_buffer {
                            ensure_buffer_unmapped(maps, ib.id(), "render pass index buffer")?;
                        }
                        match op.draw {
                            RenderDrawKind::Indirect { buffer, .. }
                            | RenderDrawKind::IndexedIndirect { buffer, .. } => {
                                ensure_buffer_unmapped(
                                    maps,
                                    buffer.id(),
                                    "render pass indirect buffer",
                                )?;
                            }
                            _ => {}
                        }
                    }
                }
                GpuCommand::CopyBufferToBuffer { src, dst, .. } => {
                    ensure_buffer_unmapped(maps, src.id(), "copy_buffer_to_buffer")?;
                    ensure_buffer_unmapped(maps, dst.id(), "copy_buffer_to_buffer")?;
                }
                GpuCommand::CopyTextureToBuffer { dst, .. }
                | GpuCommand::CopyTextureToBufferEx { dst, .. } => {
                    ensure_buffer_unmapped(maps, dst.id(), "copy_texture_to_buffer")?;
                }
                GpuCommand::CopyBufferToTexture { src, .. }
                | GpuCommand::CopyBufferToTextureEx { src, .. } => {
                    ensure_buffer_unmapped(maps, src.id(), "copy_buffer_to_texture")?;
                }
                GpuCommand::ResolveQuerySet { destination, .. } => {
                    ensure_buffer_unmapped(maps, destination.id(), "resolve_query_set")?;
                }
                GpuCommand::CopyTextureToTexture { .. } | GpuCommand::WriteTimestamp { .. } => {}
            }
        }
    }
    Ok(())
}

impl GpuQueue {
    fn lock(&self) -> std::sync::MutexGuard<'_, DeviceState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn write_buffer(&self, buffer: GpuBuffer, offset: u64, data: &[u8]) -> Result<(), String> {
        if !buffer.usage().contains(GpuBufferUsage::COPY_DST) {
            return Err("write_buffer target missing COPY_DST usage".to_string());
        }
        let mut state = self.lock();
        ensure_buffer_unmapped(&state.buffer_maps, buffer.id(), "queue.write_buffer")?;
        state.backend.write_buffer(buffer.id(), offset, data)
    }

    pub fn write_draw_indirect_args(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        args: GpuDrawIndirectArgs,
    ) -> Result<(), String> {
        if !buffer.usage().contains(GpuBufferUsage::INDIRECT) {
            return Err("write_draw_indirect_args target missing INDIRECT usage".to_string());
        }
        if !offset.is_multiple_of(4) {
            return Err(format!("indirect offset {offset} must be 4-byte aligned"));
        }
        self.write_buffer(buffer, offset, &args.to_bytes())
    }

    pub fn write_draw_indexed_indirect_args(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        args: GpuDrawIndexedIndirectArgs,
    ) -> Result<(), String> {
        if !buffer.usage().contains(GpuBufferUsage::INDIRECT) {
            return Err(
                "write_draw_indexed_indirect_args target missing INDIRECT usage".to_string(),
            );
        }
        if !offset.is_multiple_of(4) {
            return Err(format!("indirect offset {offset} must be 4-byte aligned"));
        }
        self.write_buffer(buffer, offset, &args.to_bytes())
    }

    pub fn write_dispatch_indirect_args(
        &self,
        buffer: GpuBuffer,
        offset: u64,
        args: GpuDispatchIndirectArgs,
    ) -> Result<(), String> {
        if !buffer.usage().contains(GpuBufferUsage::INDIRECT) {
            return Err("write_dispatch_indirect_args target missing INDIRECT usage".to_string());
        }
        if !offset.is_multiple_of(4) {
            return Err(format!("indirect offset {offset} must be 4-byte aligned"));
        }
        self.write_buffer(buffer, offset, &args.to_bytes())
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

    pub fn write_texture_subresource(
        &self,
        texture: GpuTexture,
        mip_level: u32,
        array_layer: u32,
        data: &[u8],
        bytes_per_row: u32,
    ) -> Result<(), String> {
        if !texture.usage().contains(GpuTextureUsage::COPY_DST) {
            return Err("write_texture_subresource target missing COPY_DST usage".to_string());
        }
        self.lock().backend.write_texture_subresource(
            texture.id(),
            mip_level,
            array_layer,
            data,
            bytes_per_row,
        )
    }

    pub fn submit(&self, command_buffers: &[GpuCommandBuffer]) -> Result<(), String> {
        let mut state = self.lock();
        let limits = state.limits;
        validate_no_mapped_buffers(&state.buffer_maps, command_buffers, &state.bind_groups)?;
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
                sample_count: 1,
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
                sample_count: 1,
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
                sample_count: 1,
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
                resolve_target: None,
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
                sample_count: 1,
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
                sample_count: 1,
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
                sample_count: 1,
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
                resolve_target: None,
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
                sample_count: 1,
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
                sample_count: 1,
            })
            .expect("pipe");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: tex,
                resolve_target: None,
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
                sample_count: 1,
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
                sample_count: 1,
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
                sample_count: 1,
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
                    resolve_target: None,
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
                sample_count: 1,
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
                    sample_count: 1,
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
                    sample_count: 1,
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
                    resolve_target: None,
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
                address_mode_w: GpuAddressMode::ClampToEdge,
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
                address_mode_w: GpuAddressMode::ClampToEdge,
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
                address_mode_w: GpuAddressMode::ClampToEdge,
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

    fn run_storage_texture_and_workgroup_barrier_compute(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> (Vec<u8>, Vec<u32>) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        let (w, h) = (8u32, 4u32);
        let src_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("src-tex".to_string()),
                width: w,
                height: h,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::TEXTURE_BINDING,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("src_tex");
        let dst_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("dst-storage".to_string()),
                width: w,
                height: h,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::STORAGE_BINDING | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("dst_tex");
        let mut src_pixels = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let at = ((y * w + x) * 4) as usize;
                src_pixels[at] = (x * 32) as u8;
                src_pixels[at + 1] = (y * 64) as u8;
                src_pixels[at + 2] = ((x + y) * 20) as u8;
                src_pixels[at + 3] = 255;
            }
        }
        queue
            .write_texture(src_tex, &src_pixels, w * 4)
            .expect("write src_tex");

        let out_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("wg-out".to_string()),
                size: 32 * 4,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("out_buf");
        let rb_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("wg-rb".to_string()),
                size: 32 * 4,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("rb_buf");

        let wgsl_src = r#"
            @group(0) @binding(0) var src_tex: texture_2d<f32>;
            @group(0) @binding(1) var dst_tex: texture_storage_2d<rgba8unorm, write>;
            @group(0) @binding(2) var<storage, read_write> summary: array<u32>;
            var<workgroup> shared_lane: array<u32, 16>;

            @compute @workgroup_size(4, 4, 1)
            fn main(
                @builtin(global_invocation_id) gid: vec3<u32>,
                @builtin(local_invocation_id) lid: vec3<u32>,
                @builtin(local_invocation_index) lidx: u32,
                @builtin(workgroup_id) wid: vec3<u32>
            ) {
                let dims = textureDimensions(src_tex);
                let sample = textureLoad(src_tex, vec2<u32>(gid.x, gid.y), 0u);
                shared_lane[lidx] = gid.x * 10u + gid.y + wid.x * 100u;
                workgroupBarrier();
                let peer = shared_lane[15u - lidx];
                summary[wid.x * 16u + lidx] = peer + dims.x * 1000u + dims.y * 10000u + lid.x;
                let flipped = vec4<f32>(1.0 - sample.x, sample.y, 1.0 - sample.z, 1.0);
                textureStore(dst_tex, vec2<u32>(gid.x, gid.y), flipped);
            }
        "#;
        let module = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl_src.to_string()))
            .expect("compile storage-tex/workgroup wgsl");
        let pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("storage-wg".to_string()),
                module,
                entry_point: "main".to_string(),
            })
            .expect("pipe");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Texture(src_tex),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::StorageTexture(dst_tex),
                    },
                    GpuBindGroupEntry {
                        binding: 2,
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
            pass.dispatch_workgroups(2, 1, 1);
        }
        enc.copy_buffer_to_buffer(out_buf, 0, rb_buf, 0, 32 * 4);
        queue
            .submit(&[enc.finish()])
            .expect("submit storage-tex/workgroup");

        let dst_pixels = device.read_texture(dst_tex).expect("read dst_tex");
        let raw_summary = device.read_buffer(rb_buf, 0, 32 * 4).expect("read summary");
        let summary: Vec<u32> = raw_summary
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();

        for y in 0..h {
            for x in 0..w {
                let at = ((y * w + x) * 4) as usize;
                assert_eq!(dst_pixels[at], 255 - src_pixels[at], "r ({x},{y})");
                assert_eq!(dst_pixels[at + 1], src_pixels[at + 1], "g ({x},{y})");
                assert_eq!(dst_pixels[at + 2], 255 - src_pixels[at + 2], "b ({x},{y})");
                assert_eq!(dst_pixels[at + 3], 255, "a ({x},{y})");
            }
        }
        for wx in 0..2u32 {
            for ly in 0..4u32 {
                for lx in 0..4u32 {
                    let lidx = ly * 4 + lx;
                    let peer_lidx = 15 - lidx;
                    let peer_lx = peer_lidx % 4;
                    let peer_ly = peer_lidx / 4;
                    let peer_gx = wx * 4 + peer_lx;
                    let expected = (peer_gx * 10 + peer_ly + wx * 100) + w * 1000 + h * 10000 + lx;
                    assert_eq!(
                        summary[(wx * 16 + lidx) as usize],
                        expected,
                        "workgroup summary mismatch wx={wx} lidx={lidx}"
                    );
                }
            }
        }
        (dst_pixels, summary)
    }

    fn run_gpu_driven_indirect_dispatch_and_draw(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> (Vec<u32>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        // compute shader populates indirect dispatch (offset 0), draw (offset 16), indexed draw (offset 32)
        let args_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("indirect-args".to_string()),
                size: 64,
                usage: GpuBufferUsage::STORAGE
                    | GpuBufferUsage::INDIRECT
                    | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("args_buf");
        let out_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("ind-compute-out".to_string()),
                size: 8 * 4,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("out_buf");
        let rb_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("ind-rb".to_string()),
                size: 8 * 4,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("rb_buf");

        let write_args_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> args: array<u32>;
            @compute @workgroup_size(1, 1, 1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                // dispatch_workgroups_indirect at byte offset 0: (2, 1, 1)
                args[0u] = 2u;
                args[1u] = 1u;
                args[2u] = 1u;
                args[3u] = 0u;
                // draw_indirect at byte offset 16: vertex_count=3, instance_count=1, first_vertex=0, first_instance=0
                args[4u] = 3u;
                args[5u] = 1u;
                args[6u] = 0u;
                args[7u] = 0u;
                // draw_indexed_indirect at byte offset 32: index_count=6, instance_count=1, first_index=0, base_vertex=3, first_instance=0
                args[8u] = 6u;
                args[9u] = 1u;
                args[10u] = 0u;
                args[11u] = 3u;
                args[12u] = 0u;
            }
        "#;
        let fill_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(4, 1, 1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                out[gid.x] = gid.x * 7u + 3u;
            }
        "#;
        let args_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(write_args_wgsl.to_string()))
            .expect("args mod");
        let args_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: args_mod,
                entry_point: "main".to_string(),
            })
            .expect("args pipe");
        let fill_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(fill_wgsl.to_string()))
            .expect("fill mod");
        let fill_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: fill_mod,
                entry_point: "main".to_string(),
            })
            .expect("fill pipe");
        let args_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: args_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("args bg");
        let fill_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: out_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("fill bg");

        // render geometry: verts 0..3 = left-half green triangle; verts 3..7 = right-half blue quad
        let verts: [[f32; 6]; 7] = [
            [-1.0, 1.0, 0.0, 1.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0, 0.0, 1.0],
            [-1.0, -1.0, 0.0, 1.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 0.0, 1.0, 1.0],
            [1.0, 1.0, 0.0, 0.0, 1.0, 1.0],
            [1.0, -1.0, 0.0, 0.0, 1.0, 1.0],
            [0.0, -1.0, 0.0, 0.0, 1.0, 1.0],
        ];
        let vb_bytes: Vec<u8> = verts
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb");
        let ib_bytes: Vec<u8> = [0u16, 1, 2, 0, 2, 3]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let ib = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: ib_bytes.len() as u64,
                usage: GpuBufferUsage::INDEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("ib");
        queue.write_buffer(ib, 0, &ib_bytes).expect("write ib");

        let target = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("ind-rt".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("target");
        let r_mod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles,
            ))
            .expect("r_mod");
        let r_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: r_mod,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("r_pipe");

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(args_pipe);
            pass.set_bind_group(0, args_bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(fill_pipe);
            pass.set_bind_group(0, fill_bg);
            pass.dispatch_workgroups_indirect(args_buf, 0);
        }
        enc.copy_buffer_to_buffer(out_buf, 0, rb_buf, 0, 8 * 4);
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: target,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(r_pipe);
            pass.set_vertex_buffer(vb, 0);
            pass.set_index_buffer(ib, GpuIndexFormat::Uint16, 0);
            pass.draw_indirect(args_buf, 16);
            pass.draw_indexed_indirect(args_buf, 32);
        }
        queue.submit(&[enc.finish()]).expect("submit indirect");

        let raw = device.read_buffer(rb_buf, 0, 8 * 4).expect("read ind buf");
        let words: Vec<u32> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| u32::from_le_bytes(c))
            .collect();
        for (i, &w) in words.iter().enumerate() {
            assert_eq!(w, i as u32 * 7 + 3, "indirect compute word {i}");
        }
        let rgba = device.read_texture(target).expect("read ind rt");
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
        };
        assert_eq!(px(2, 2), [0, 255, 0, 255]);
        assert_eq!(px(12, 8), [0, 0, 255, 255]);
        assert_eq!(px(6, 14), [0, 0, 0, 255]);
        (words, rgba)
    }

    fn run_msaa4_resolve_render(
        options: GpuAdapterOptions,
        expected_backend: GpuBackendKind,
    ) -> Vec<u8> {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        assert_eq!(adapter.info().backend, expected_backend);
        let (device, queue) = adapter.request_device().expect("device");

        let msaa_color = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("msaa-color".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa_color");
        let msaa_depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("msaa-depth".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Depth32Float,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa_depth");
        let resolve_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("msaa-resolve".to_string()),
                width: 16,
                height: 16,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("resolve_tex");

        let shader = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("3d shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("msaa4-pipe".to_string()),
                module: shader,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: GpuTextureFormat::Depth32Float,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                }),
                sample_count: 4,
            })
            .expect("msaa4 pipe");

        // diagonal red triangle (z=0.5) spanning top-left to bottom-right with a non-45 slope
        // so edge pixels hit 1/4, 2/4, and 3/4 MSAA coverage, plus an occluded green triangle (z=0.8)
        let verts: [[f32; 7]; 6] = [
            [-0.9, 0.9, 0.5, 1.0, 0.0, 0.0, 1.0],
            [0.65, 0.9, 0.5, 1.0, 0.0, 0.0, 1.0],
            [-0.9, -0.85, 0.5, 1.0, 0.0, 0.0, 1.0],
            [-1.0, 1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [1.0, 1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
            [-1.0, -1.0, 0.8, 0.0, 1.0, 0.0, 1.0],
        ];
        let vb_bytes: Vec<u8> = verts
            .iter()
            .flatten()
            .flat_map(|f| f.to_le_bytes())
            .collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb");

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: msaa_color,
                    resolve_target: Some(resolve_tex),
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: msaa_depth,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            pass.set_pipeline(pipe);
            pass.set_vertex_buffer(vb, 0);
            pass.draw(3, 0);
            pass.draw(3, 3);
        }
        queue.submit(&[enc.finish()]).expect("submit msaa4");

        let rgba = device.read_texture(resolve_tex).expect("read resolved");
        let px = |x: usize, y: usize| -> [u8; 4] {
            let at = (y * 16 + x) * 4;
            [rgba[at], rgba[at + 1], rgba[at + 2], rgba[at + 3]]
        };
        // interior of red triangle beats occluded green
        assert_eq!(px(3, 3), [255, 0, 0, 255]);
        // outside diagonal stays clear black
        assert_eq!(px(14, 14), [0, 0, 0, 255]);
        // partial-coverage anti-aliased edge pixels exist (intermediate red between 1 and 254)
        let partial_edge_pixels = (0..16 * 16)
            .filter(|&i| {
                let r = rgba[i * 4];
                r > 0 && r < 255
            })
            .count();
        assert!(
            partial_edge_pixels >= 4,
            "expected anti-aliased MSAA edge pixels, found {partial_edge_pixels}"
        );
        rgba
    }

    fn verify_wave16_bounds_and_validation(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // oversized workgroup shared memory (> 16 KiB) rejected at parse time
        let big_wg = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            var<workgroup> huge: array<u32, 4097>;
            @compute @workgroup_size(1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                huge[0u] = gid.x;
                out[0u] = huge[0u];
            }
        "#;
        assert!(
            device
                .create_shader_module(GpuShaderSource::Wgsl(big_wg.to_string()))
                .is_err()
        );

        // invalid sample_count values rejected
        for bad_sc in [0u32, 2, 8] {
            assert!(
                device
                    .create_texture(&GpuTextureDescriptor {
                        label: None,
                        width: 4,
                        height: 4,
                        format: GpuTextureFormat::Rgba8Unorm,
                        usage: GpuTextureUsage::RENDER_ATTACHMENT,
                        dimension: GpuTextureDimension::D2,
                        sample_count: bad_sc,
                    })
                    .is_err()
            );
        }

        // msaa texture with forbidden copy/storage/sampled usages rejected
        for bad_usage in [
            GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
            GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::STORAGE_BINDING,
            GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::TEXTURE_BINDING,
        ] {
            assert!(
                device
                    .create_texture(&GpuTextureDescriptor {
                        label: None,
                        width: 4,
                        height: 4,
                        format: GpuTextureFormat::Rgba8Unorm,
                        usage: bad_usage,
                        dimension: GpuTextureDimension::D2,
                        sample_count: 4,
                    })
                    .is_err()
            );
        }

        // resolve_target on single-sampled target and pipeline sample_count mismatch rejected
        let single_rt = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("single_rt");
        let single_rt2 = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("single_rt2");
        let msaa_rt = device
            .create_texture(&GpuTextureDescriptor {
                label: None,
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa_rt");
        let mut enc = device.create_command_encoder();
        {
            let _pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: single_rt,
                resolve_target: Some(single_rt2),
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
        }
        assert!(queue.submit(&[enc.finish()]).is_err());

        let solid_mod = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [1.0, 0.0, 0.0, 1.0],
            )))
            .expect("solid mod");
        let pipe_1x = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: solid_mod,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("pipe_1x");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: msaa_rt,
                resolve_target: Some(single_rt),
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe_1x);
            pass.draw(3, 0);
        }
        assert!(queue.submit(&[enc.finish()]).is_err());

        // indirect dispatch/draw with missing INDIRECT usage, bad alignment, or OOB offset rejected
        let plain_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 32,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("plain_buf");
        let ind_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 16,
                usage: GpuBufferUsage::INDIRECT | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("ind_buf");
        let noop_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(
                "@group(0) @binding(0) var<storage, read_write> out: array<u32>;\n\
                 @compute @workgroup_size(1)\n\
                 fn main(@builtin(global_invocation_id) gid: vec3<u32>) { out[gid.x] = 1u; }"
                    .to_string(),
            ))
            .expect("noop_mod");
        let noop_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: noop_mod,
                entry_point: "main".to_string(),
            })
            .expect("noop_pipe");
        let noop_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: plain_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("noop_bg");
        for (buf, off) in [(plain_buf, 0u64), (ind_buf, 2), (ind_buf, 8)] {
            let mut enc = device.create_command_encoder();
            {
                let mut pass = enc.begin_compute_pass();
                pass.set_pipeline(noop_pipe);
                pass.set_bind_group(0, noop_bg);
                pass.dispatch_workgroups_indirect(buf, off);
            }
            assert!(
                queue.submit(&[enc.finish()]).is_err(),
                "expected indirect dispatch rejection for offset {off}"
            );
        }
        // storage texture bind group with missing STORAGE_BINDING rejected
        assert!(
            device
                .create_bind_group(&GpuBindGroupDescriptor {
                    label: None,
                    entries: vec![GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::StorageTexture(single_rt),
                    }],
                })
                .is_err()
        );
    }

    #[test]
    fn software_gpu_runs_storage_textures_workgroup_barriers_indirect_and_msaa4() {
        verify_wave16_bounds_and_validation(GpuAdapterOptions::software());
        let _ = run_storage_texture_and_workgroup_barrier_compute(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        let _ = run_gpu_driven_indirect_dispatch_and_draw(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        let _ = run_msaa4_resolve_render(GpuAdapterOptions::software(), GpuBackendKind::Software);

        // non-uniform workgroupBarrier() fails cleanly instead of deadlocking
        let adapter = HostGpu::request_adapter(&GpuAdapterOptions::software()).expect("sw");
        let (device, queue) = adapter.request_device().expect("sw dev");
        let bad_barrier = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(4, 1, 1)
            fn main(@builtin(local_invocation_id) lid: vec3<u32>) {
                if (lid.x == 0u) {
                    workgroupBarrier();
                }
                out[lid.x] = lid.x;
            }
        "#;
        let m = device
            .create_shader_module(GpuShaderSource::Wgsl(bad_barrier.to_string()))
            .expect("parse");
        let p = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: m,
                entry_point: "main".to_string(),
            })
            .expect("pipe");
        let b = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 16,
                usage: GpuBufferUsage::STORAGE,
                mapped_at_creation: false,
            })
            .expect("buf");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: b,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("bg");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(p);
            pass.set_bind_group(0, bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        let err = queue
            .submit(&[enc.finish()])
            .expect_err("non-uniform barrier must error");
        assert!(err.contains("non-uniform"), "unexpected err: {err}");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn d3d11_warp_matches_software_for_storage_textures_workgroup_indirect_and_msaa4() {
        verify_wave16_bounds_and_validation(GpuAdapterOptions::warp());

        let (w_tex, w_sum) = run_storage_texture_and_workgroup_barrier_compute(
            GpuAdapterOptions::warp(),
            GpuBackendKind::D3d11Warp,
        );
        let (s_tex, s_sum) = run_storage_texture_and_workgroup_barrier_compute(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        assert_eq!(w_tex, s_tex, "storage texture compute parity mismatch");
        assert_eq!(w_sum, s_sum, "workgroup barrier parity mismatch");

        let (w_words, w_rt) = run_gpu_driven_indirect_dispatch_and_draw(
            GpuAdapterOptions::warp(),
            GpuBackendKind::D3d11Warp,
        );
        let (s_words, s_rt) = run_gpu_driven_indirect_dispatch_and_draw(
            GpuAdapterOptions::software(),
            GpuBackendKind::Software,
        );
        assert_eq!(w_words, s_words, "indirect compute parity mismatch");
        assert_eq!(w_rt, s_rt, "indirect draw render parity mismatch");

        let w_msaa = run_msaa4_resolve_render(GpuAdapterOptions::warp(), GpuBackendKind::D3d11Warp);
        let s_msaa =
            run_msaa4_resolve_render(GpuAdapterOptions::software(), GpuBackendKind::Software);
        assert_eq!(w_msaa.len(), s_msaa.len());
        for i in 0..w_msaa.len() {
            assert!(
                w_msaa[i].abs_diff(s_msaa[i]) <= 1,
                "msaa4 resolve byte {i}: warp={} sw={}",
                w_msaa[i],
                s_msaa[i]
            );
        }
    }

    #[test]
    fn gpu_adapter_enumeration_and_linux_surface_caps_probe_cleanly() {
        let adapters = HostGpu::enumerate_adapters();
        assert!(
            adapters
                .iter()
                .any(|info| info.backend == GpuBackendKind::Software),
            "software fallback adapter must always be enumerated: {adapters:?}"
        );

        let dir = std::env::temp_dir().join(format!(
            "ceri-gpu-dri-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dri dir");
        for name in [
            "card0",
            "renderD1000",
            "renderD129",
            "renderD128",
            "renderDx",
        ] {
            std::fs::write(dir.join(name), b"").expect("write mock node");
        }
        let nodes = enumerate_linux_render_nodes_in(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        let names: Vec<&str> = nodes
            .iter()
            .filter_map(|p| std::path::Path::new(p).file_name()?.to_str())
            .collect();
        assert_eq!(names, vec!["renderD128", "renderD129", "renderD1000"]);

        let caps = HostGpu::probe_linux_surface_caps();
        #[cfg(not(target_os = "linux"))]
        assert_eq!(caps, GpuLinuxSurfaceCaps::default());
        #[cfg(target_os = "linux")]
        {
            if caps.render_nodes.is_empty() {
                assert!(!caps.gbm_dmabuf);
                assert!(!caps.supports_vulkan_present());
            }
            for node in &caps.render_nodes {
                assert!(node.contains("renderD"), "unexpected node {node}");
            }
        }

        // exact egl client extension token parsing avoids substring false positives
        let spoofed = parse_egl_extensions(
            "EGL_EXT_image_dma_buf_import_modifiers EGL_EXT_platform_wayland_extra",
        );
        assert_eq!(spoofed, LinuxEglExtensions::default());
        let full = parse_egl_extensions(
            "EGL_EXT_client_extensions EGL_EXT_image_dma_buf_import EGL_MESA_image_dma_buf_export EGL_KHR_platform_wayland EGL_EXT_platform_x11 EGL_MESA_platform_gbm",
        );
        assert!(full.dmabuf_import && full.dmabuf_export);
        assert!(full.platform_wayland && full.platform_x11 && full.platform_gbm);

        let full_caps = GpuLinuxSurfaceCaps {
            egl: true,
            opengl: false,
            vulkan: true,
            wayland_egl: false,
            gbm_dmabuf: true,
            dmabuf_import: full.dmabuf_import,
            dmabuf_export: full.dmabuf_export,
            egl_platform_wayland: full.platform_wayland,
            egl_platform_x11: full.platform_x11,
            egl_platform_gbm: full.platform_gbm,
            vaapi: false,
            render_nodes: vec!["/dev/dri/renderD128".to_string()],
        };
        assert!(full_caps.supports_wayland_dmabuf_zero_copy());
        assert!(full_caps.supports_wayland_egl());
        assert!(full_caps.supports_x11_egl());
        assert!(full_caps.supports_vulkan_present());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_canvas_surface_lifecycle(options: GpuAdapterOptions, expected_fmt: GpuTextureFormat) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");
        assert_eq!(device.preferred_canvas_format(), expected_fmt);

        let mut surface = device.create_canvas_surface(Some("main-canvas"));
        assert!(!surface.is_configured());
        assert!(surface.get_current_texture().is_err());
        assert!(surface.present_texture().is_err());

        // reject depth format, zero dimensions, and empty usage without mutating state
        assert!(
            surface
                .configure(GpuCanvasConfiguration::new(
                    8,
                    8,
                    GpuTextureFormat::Depth24Plus
                ))
                .is_err()
        );
        assert!(surface.configure_default(0, 8).is_err());
        assert!(
            surface
                .configure(GpuCanvasConfiguration {
                    width: 8,
                    height: 8,
                    format: expected_fmt,
                    usage: GpuTextureUsage::default(),
                    alpha_mode: GpuCanvasAlphaMode::Opaque,
                })
                .is_err()
        );
        assert!(!surface.is_configured());

        surface
            .configure_default(8, 8)
            .expect("configure default surface");
        assert!(surface.is_configured());
        assert_eq!(surface.alpha_mode(), GpuCanvasAlphaMode::Opaque);
        assert!(surface.present_texture().is_err());

        // repeated get_current_texture within the same frame is idempotent
        let t0a = surface.get_current_texture().expect("slot 0");
        let t0b = surface.get_current_texture().expect("slot 0 repeat");
        assert_eq!(t0a.id(), t0b.id());
        assert_eq!(t0a.format(), expected_fmt);
        assert_eq!(
            surface.present_texture().expect("present slot 0").id(),
            t0a.id()
        );

        // render solid color into slot 0 and present to rotate swapchain
        let sh = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [0.2, 0.4, 0.8, 0.5],
            )))
            .expect("shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: sh,
                vertex_entry: "vs_main".to_string(),
                fragment_entry: "ps_main".to_string(),
                target_format: expected_fmt,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("pipeline");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: t0a,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 0.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit slot 0");
        let pixels = device.read_texture(t0a).expect("read slot 0");
        assert_eq!(pixels.len(), 8 * 8 * 4);
        assert!(pixels[3].abs_diff(128) <= 2, "{:?}", &pixels[..4]);

        let rev1 = surface.mark_presented();
        assert_eq!(rev1, 1);
        assert!(!surface.has_acquired_frame());

        let t1 = surface.get_current_texture().expect("slot 1");
        assert_ne!(t1.id(), t0a.id());
        let rev2 = surface.mark_presented();
        assert_eq!(rev2, 2);
        let t2 = surface.get_current_texture().expect("slot 0 wrap");
        assert_eq!(t2.id(), t0a.id());

        // reconfigure allocates fresh backing textures and updates alpha mode
        surface
            .configure(GpuCanvasConfiguration {
                width: 12,
                height: 10,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                alpha_mode: GpuCanvasAlphaMode::Premultiplied,
            })
            .expect("reconfigure");
        assert_eq!(surface.alpha_mode(), GpuCanvasAlphaMode::Premultiplied);
        let t_new = surface.get_current_texture().expect("reconfigured slot");
        assert_eq!((t_new.width(), t_new.height()), (12, 10));
        assert_ne!(t_new.id(), t0a.id());
        assert_ne!(t_new.id(), t1.id());

        surface.unconfigure();
        assert!(!surface.is_configured());
        assert!(surface.get_current_texture().is_err());
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_canvas_surface_resize_and_msaa4_resolve(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");
        let fmt = device.preferred_canvas_format();
        let mut surface = device.create_canvas_surface(Some("msaa-stress"));
        let sizes = [(8u32, 8u32), (32, 16), (64, 48), (12, 24), (16, 16)];
        let colors = [
            [0.9f32, 0.1, 0.1, 1.0],
            [0.1, 0.8, 0.2, 1.0],
            [0.1, 0.2, 0.9, 1.0],
            [0.8, 0.7, 0.1, 1.0],
            [0.6, 0.2, 0.7, 1.0],
        ];
        for (&(w, h), &rgba) in sizes.iter().zip(&colors) {
            surface
                .configure(GpuCanvasConfiguration {
                    width: w,
                    height: h,
                    format: fmt,
                    usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                    alpha_mode: GpuCanvasAlphaMode::Opaque,
                })
                .expect("reconfigure resize");
            let msaa = device
                .create_texture(&GpuTextureDescriptor {
                    label: Some("msaa4-color".into()),
                    width: w,
                    height: h,
                    format: fmt,
                    usage: GpuTextureUsage::RENDER_ATTACHMENT,
                    dimension: GpuTextureDimension::D2,
                    sample_count: 4,
                })
                .expect("msaa4 texture");
            let sh = device
                .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                    rgba,
                )))
                .expect("solid shader");
            let pipe = device
                .create_render_pipeline(&GpuRenderPipelineDescriptor {
                    label: None,
                    module: sh,
                    vertex_entry: "vs_main".into(),
                    fragment_entry: "ps_main".into(),
                    target_format: fmt,
                    topology: GpuPrimitiveTopology::TriangleList,
                    blend: GpuBlendState::Replace,
                    depth_stencil: None,
                    sample_count: 4,
                })
                .expect("msaa4 pipeline");
            // render and resolve across both swapchain slots at this resolution
            let mut prev_id = None;
            for _ in 0..2 {
                let target = surface.get_current_texture().expect("current target");
                assert_eq!((target.width(), target.height()), (w, h));
                if let Some(prev) = prev_id {
                    assert_ne!(prev, target.id());
                }
                prev_id = Some(target.id());
                let mut enc = device.create_command_encoder();
                {
                    let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                        texture: msaa,
                        resolve_target: Some(target),
                        load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                        store_op: GpuStoreOp::Discard,
                    });
                    pass.set_pipeline(pipe);
                    pass.draw(3, 0);
                }
                queue.submit(&[enc.finish()]).expect("submit msaa4 resolve");
                let px = device.read_texture(target).expect("read resolved slot");
                assert_eq!(px.len(), (w * h * 4) as usize);
                let center = ((h as usize / 2) * w as usize + (w as usize / 2)) * 4;
                let (r, g, b, a) = if fmt == GpuTextureFormat::Bgra8Unorm {
                    (px[center + 2], px[center + 1], px[center], px[center + 3])
                } else {
                    (px[center], px[center + 1], px[center + 2], px[center + 3])
                };
                assert!(
                    r.abs_diff((rgba[0] * 255.0).round() as u8) <= 3
                        && g.abs_diff((rgba[1] * 255.0).round() as u8) <= 3
                        && b.abs_diff((rgba[2] * 255.0).round() as u8) <= 3
                        && a == 255,
                    "msaa4 resolve {w}x{h} mismatch: got ({r},{g},{b},{a}) expected {rgba:?}"
                );
                let _ = surface.mark_presented();
            }
            device.destroy_texture(msaa);
        }
        surface.unconfigure();
    }

    #[test]
    fn gpu_canvas_surface_configures_rotates_swapchain_and_unconfigures_cleanly() {
        assert_canvas_surface_lifecycle(
            GpuAdapterOptions::software(),
            GpuTextureFormat::Rgba8Unorm,
        );
        assert_canvas_surface_resize_and_msaa4_resolve(GpuAdapterOptions::software());
        #[cfg(target_os = "windows")]
        {
            assert_canvas_surface_lifecycle(
                GpuAdapterOptions::warp(),
                GpuTextureFormat::Bgra8Unorm,
            );
            assert_canvas_surface_resize_and_msaa4_resolve(GpuAdapterOptions::warp());
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn sample_program_center_rgba(
        device: &GpuDevice,
        queue: &GpuQueue,
        src: GpuTexture,
        prog: GpuRenderProgram,
    ) -> [u8; 4] {
        let target = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("sample-out".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("sample target");
        let sh = device
            .create_shader_module(GpuShaderSource::Render(prog))
            .expect("sample shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: sh,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("sample pipeline");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Texture(src),
                }],
            })
            .expect("sample bg");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: target,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, bg);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit sample pass");
        let px = device.read_texture(target).expect("read sample target");
        device.destroy_texture(target);
        let at = (2 * 4 + 2) * 4;
        [px[at], px[at + 1], px[at + 2], px[at + 3]]
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mipmaps_array_cube_and_subresource_copies(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("request adapter");
        let (device, queue) = adapter.request_device().expect("request device");
        let tex_usage = GpuTextureUsage::TEXTURE_BINDING
            | GpuTextureUsage::COPY_DST
            | GpuTextureUsage::COPY_SRC;

        // invalid descriptor bounds fail cleanly
        assert!(
            device
                .create_texture_ex(&GpuTextureExDescriptor {
                    label: None,
                    width: 8,
                    height: 4,
                    depth_or_array_layers: 6,
                    mip_level_count: 1,
                    format: GpuTextureFormat::Rgba8Unorm,
                    usage: tex_usage,
                    view_dimension: GpuTextureViewDimension::Cube,
                    sample_count: 1,
                })
                .is_err()
        );
        assert!(
            device
                .create_texture_ex(&GpuTextureExDescriptor::d2_mipmapped(
                    4,
                    4,
                    4,
                    GpuTextureFormat::Rgba8Unorm,
                    tex_usage,
                ))
                .is_err()
        );

        // 1. mipmapped 2d texture sampling across mip levels 0, 2, and 3
        let mip_tex = device
            .create_texture_ex(&GpuTextureExDescriptor::d2_mipmapped(
                8,
                8,
                4,
                GpuTextureFormat::Rgba8Unorm,
                tex_usage,
            ))
            .expect("mipmapped 2d texture");
        assert_eq!(mip_tex.mip_level_count(), 4);
        assert_eq!(mip_tex.mip_size(2), (2, 2));
        let mip_colors = [
            [240u8, 20, 20, 255],
            [20, 220, 20, 255],
            [20, 40, 240, 255],
            [230, 200, 30, 255],
        ];
        for (mip, &rgba) in mip_colors.iter().enumerate() {
            let (mw, mh) = mip_tex.mip_size(mip as u32);
            let data = rgba.repeat((mw * mh) as usize);
            queue
                .write_texture_subresource(mip_tex, mip as u32, 0, &data, mw * 4)
                .expect("upload mip");
        }
        for mip in [0u32, 2, 3] {
            let got = sample_program_center_rgba(
                &device,
                &queue,
                mip_tex,
                GpuRenderProgram::SampleTextureMip {
                    mip_level: mip as f32,
                },
            );
            assert_eq!(got, mip_colors[mip as usize], "mip {mip} mismatch");
        }

        // 2. texture_2d_array uploaded via copy_buffer_to_texture_ex and copied via copy_texture_to_texture
        let arr_src = device
            .create_texture_ex(&GpuTextureExDescriptor::d2_array(
                4,
                4,
                3,
                2,
                GpuTextureFormat::Rgba8Unorm,
                tex_usage,
            ))
            .expect("2d array src");
        let arr_dst = device
            .create_texture_ex(&GpuTextureExDescriptor::d2_array(
                4,
                4,
                3,
                2,
                GpuTextureFormat::Rgba8Unorm,
                tex_usage,
            ))
            .expect("2d array dst");
        let layer_colors = [[200u8, 30, 50, 255], [40, 210, 80, 255], [60, 90, 230, 255]];
        // pack 3 layers with 32-byte row pitch and 16-byte leading offset
        let mut upload_bytes = vec![0u8; 16 + 3 * 4 * 32];
        for (layer, &rgba) in layer_colors.iter().enumerate() {
            for y in 0..4usize {
                let off = 16 + layer * 4 * 32 + y * 32;
                for x in 0..4usize {
                    upload_bytes[off + x * 4..off + x * 4 + 4].copy_from_slice(&rgba);
                }
            }
        }
        let src_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("arr-upload".into()),
                size: upload_bytes.len() as u64,
                usage: GpuBufferUsage::COPY_SRC | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("upload buf");
        let rb_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("arr-readback".into()),
                size: 256,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("readback buf");
        queue
            .write_buffer(src_buf, 0, &upload_bytes)
            .expect("write upload buf");
        let mip1_layer2 = [180u8, 120, 210, 255].repeat(4);
        queue
            .write_texture_subresource(arr_src, 1, 2, &mip1_layer2, 8)
            .expect("write array mip 1");

        let mut enc = device.create_command_encoder();
        enc.copy_buffer_to_texture_ex(
            src_buf,
            GpuTexelCopyBufferLayout {
                offset: 16,
                bytes_per_row: 32,
                rows_per_image: Some(4),
            },
            GpuTexelCopyTextureInfo {
                texture: arr_src,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 3,
            },
        );
        // copy layers 1..3 mip 0 and a 2x2 subrect of layer 2 mip 1 into arr_dst
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: arr_src,
                mip_level: 0,
                origin: [0, 0, 1],
            },
            GpuTexelCopyTextureInfo {
                texture: arr_dst,
                mip_level: 0,
                origin: [0, 0, 1],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 2,
            },
        );
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: arr_src,
                mip_level: 1,
                origin: [0, 0, 2],
            },
            GpuTexelCopyTextureInfo {
                texture: arr_dst,
                mip_level: 1,
                origin: [0, 0, 2],
            },
            GpuExtent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
        );
        enc.copy_texture_to_buffer_ex(
            GpuTexelCopyTextureInfo {
                texture: arr_dst,
                mip_level: 1,
                origin: [0, 0, 2],
            },
            rb_buf,
            GpuTexelCopyBufferLayout {
                offset: 8,
                bytes_per_row: 16,
                rows_per_image: Some(2),
            },
            GpuExtent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(&[enc.finish()]).expect("submit array copies");
        let rb = device.read_buffer(rb_buf, 8, 32).expect("readback mip1");
        assert_eq!(&rb[0..8], &mip1_layer2[0..8]);
        assert_eq!(&rb[16..24], &mip1_layer2[8..16]);

        for layer in [1u32, 2] {
            let got = sample_program_center_rgba(
                &device,
                &queue,
                arr_dst,
                GpuRenderProgram::SampleTextureArray {
                    array_layer: layer,
                    mip_level: 0.0,
                },
            );
            assert_eq!(got, layer_colors[layer as usize], "array layer {layer}");
        }
        let got_mip1 = sample_program_center_rgba(
            &device,
            &queue,
            arr_dst,
            GpuRenderProgram::SampleTextureArray {
                array_layer: 2,
                mip_level: 1.0,
            },
        );
        assert_eq!(got_mip1, [180, 120, 210, 255]);

        // 3. texture_cube sampling across all 6 faces and mip 1
        let cube = device
            .create_texture_ex(&GpuTextureExDescriptor::cube(
                4,
                2,
                GpuTextureFormat::Rgba8Unorm,
                tex_usage,
            ))
            .expect("cube texture");
        let face_colors = [
            [250u8, 20, 20, 255],
            [20, 250, 20, 255],
            [20, 20, 250, 255],
            [250, 250, 20, 255],
            [20, 250, 250, 255],
            [250, 20, 250, 255],
        ];
        for (face, &rgba) in face_colors.iter().enumerate() {
            queue
                .write_texture_subresource(cube, 0, face as u32, &rgba.repeat(16), 16)
                .expect("write cube mip0");
            let mip1_col = [rgba[0] / 2, rgba[1] / 2, rgba[2] / 2, 255];
            queue
                .write_texture_subresource(cube, 1, face as u32, &mip1_col.repeat(4), 8)
                .expect("write cube mip1");
        }
        for face in 0..6u32 {
            let got0 = sample_program_center_rgba(
                &device,
                &queue,
                cube,
                GpuRenderProgram::SampleTextureCube {
                    face,
                    mip_level: 0.0,
                },
            );
            assert_eq!(got0, face_colors[face as usize], "cube face {face} mip0");
            let got1 = sample_program_center_rgba(
                &device,
                &queue,
                cube,
                GpuRenderProgram::SampleTextureCube {
                    face,
                    mip_level: 1.0,
                },
            );
            let exp1 = [
                face_colors[face as usize][0] / 2,
                face_colors[face as usize][1] / 2,
                face_colors[face as usize][2] / 2,
                255,
            ];
            assert_eq!(got1, exp1, "cube face {face} mip1");
        }
        let sub_rb = device
            .read_texture_subresource(cube, 0, 4)
            .expect("read cube face 4");
        assert_eq!(&sub_rb[0..4], &face_colors[4]);
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_external_video_texture_import(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("request adapter");
        let (device, queue) = adapter.request_device().expect("request device");
        // bgra pixels for rgba=(220, 80, 30, 255)
        let frame = crate::video::VideoFrame {
            time: 1.25,
            width: 4,
            height: 4,
            bgra: [30u8, 80, 220, 255].repeat(16),
            surface: None,
        };
        let mut ext = device
            .import_external_texture(&frame)
            .expect("import cpu video frame");
        assert!(!ext.is_zero_copy());
        assert!(!ext.is_expired());
        assert_eq!((ext.width(), ext.height()), (4, 4));
        assert!((ext.timestamp_secs() - 1.25).abs() < 1e-6);
        let got = sample_program_center_rgba(
            &device,
            &queue,
            ext.texture(),
            GpuRenderProgram::TexturedQuad,
        );
        assert_eq!(got, [220, 80, 30, 255]);
        ext.expire();
        assert!(ext.is_expired());

        // exercise true shared-handle zero-copy d3d11 import when windowed warp is active
        #[cfg(all(target_os = "windows", feature = "windowed"))]
        if adapter.info().backend == GpuBackendKind::D3d11Warp {
            struct SharedTestSurface {
                shared: SharedD3d11TextureHandle,
                fallback_bgra: Vec<u8>,
            }
            impl crate::video::VideoSurface for SharedTestSurface {
                fn shared_handle(&self) -> isize {
                    self.shared.raw_handle() as isize
                }
                fn read(&self) -> Result<Vec<u8>, String> {
                    Ok(self.fallback_bgra.clone())
                }
            }
            let src_tex = device
                .create_texture(&GpuTextureDescriptor {
                    label: Some("video-src".into()),
                    width: 4,
                    height: 4,
                    format: GpuTextureFormat::Bgra8Unorm,
                    usage: GpuTextureUsage::COPY_DST | GpuTextureUsage::COPY_SRC,
                    dimension: GpuTextureDimension::D2,
                    sample_count: 1,
                })
                .expect("video src tex");
            // bgra for rgba=(50, 200, 140, 255)
            queue
                .write_texture(src_tex, &[140u8, 200, 50, 255].repeat(16), 16)
                .expect("write video src");
            let shared = device
                .export_shared_d3d11_texture(src_tex)
                .expect("export shared")
                .expect("warp exports shared handle");
            let surface_frame = crate::video::VideoFrame {
                time: 2.5,
                width: 4,
                height: 4,
                bgra: Vec::new(),
                surface: Some(Arc::new(SharedTestSurface {
                    shared,
                    fallback_bgra: vec![0u8; 64],
                })),
            };
            let zc = device
                .import_external_texture(&surface_frame)
                .expect("import zero-copy video surface");
            assert!(zc.is_zero_copy(), "expected d3d11 zero-copy import");
            let got_zc = sample_program_center_rgba(
                &device,
                &queue,
                zc.texture(),
                GpuRenderProgram::TexturedQuad,
            );
            assert_eq!(got_zc, [50, 200, 140, 255]);
            device.destroy_texture(src_tex);
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_occlusion_and_timestamp_queries(options: GpuAdapterOptions) {
        let adapter = HostGpu::request_adapter(&options).expect("request adapter");
        let (device, queue) = adapter.request_device().expect("request device");
        let color = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("q-color".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("q color");
        let depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("q-depth".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth32Float,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("q depth");
        let sh = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("3d shader");
        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: None,
                module: sh,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: GpuTextureFormat::Depth32Float,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                }),
                sample_count: 1,
            })
            .expect("3d depth pipe");

        let make_quad = |z: f32, r: f32| -> Vec<u8> {
            let verts: [[f32; 7]; 6] = [
                [-1.0, -1.0, z, r, 0.2, 0.2, 1.0],
                [1.0, -1.0, z, r, 0.2, 0.2, 1.0],
                [1.0, 1.0, z, r, 0.2, 0.2, 1.0],
                [-1.0, -1.0, z, r, 0.2, 0.2, 1.0],
                [1.0, 1.0, z, r, 0.2, 0.2, 1.0],
                [-1.0, 1.0, z, r, 0.2, 0.2, 1.0],
            ];
            let mut out = Vec::with_capacity(6 * 28);
            for v in verts {
                for f in v {
                    out.extend_from_slice(&f.to_le_bytes());
                }
            }
            out
        };
        let mut vb_bytes = Vec::new();
        vb_bytes.extend_from_slice(&make_quad(0.5, 0.9));
        vb_bytes.extend_from_slice(&make_quad(0.8, 0.1));
        vb_bytes.extend_from_slice(&make_quad(0.2, 0.5));
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("q-vb".into()),
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("q vb");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb");

        let occ_qs = device
            .create_query_set(&GpuQuerySetDescriptor {
                label: Some("occ".into()),
                query_type: GpuQueryType::Occlusion,
                count: 4,
            })
            .expect("occ qs");
        let ts_qs = device
            .create_query_set(&GpuQuerySetDescriptor {
                label: Some("ts".into()),
                query_type: GpuQueryType::Timestamp,
                count: 2,
            })
            .expect("ts qs");
        let q_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("q-res".into()),
                size: 64,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("q buf");

        let mut enc = device.create_command_encoder();
        enc.write_timestamp(ts_qs, 0);
        {
            let mut pass = enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: color,
                    resolve_target: None,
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
            // query 0: fullscreen quad at z=0.5 -> 64 pixels pass
            pass.set_vertex_buffer(vb, 0);
            pass.begin_occlusion_query(occ_qs, 0);
            pass.draw(6, 0);
            pass.end_occlusion_query();
            // query 1: occluded quad at z=0.8 -> 0 pixels pass
            pass.set_vertex_buffer(vb, 6 * 28);
            pass.begin_occlusion_query(occ_qs, 1);
            pass.draw(6, 0);
            pass.end_occlusion_query();
            // query 2: empty scissor -> 0 pixels pass
            pass.set_vertex_buffer(vb, 12 * 28);
            pass.set_scissor_rect(0, 0, 0, 0);
            pass.begin_occlusion_query(occ_qs, 2);
            pass.draw(6, 0);
            pass.end_occlusion_query();
            // query 3: 4x3 scissored closer quad at z=0.2 -> 12 pixels pass
            pass.set_scissor_rect(2, 2, 4, 3);
            pass.begin_occlusion_query(occ_qs, 3);
            pass.draw(6, 0);
            pass.end_occlusion_query();
        }
        enc.write_timestamp(ts_qs, 1);
        enc.resolve_query_set(occ_qs, 0, 4, q_buf, 0);
        enc.resolve_query_set(ts_qs, 0, 2, q_buf, 32);
        queue.submit(&[enc.finish()]).expect("submit query pass");

        let raw = device.read_buffer(q_buf, 0, 48).expect("read query buf");
        let words: Vec<u64> = raw
            .as_chunks::<8>()
            .0
            .iter()
            .map(|chunk| u64::from_le_bytes(*chunk))
            .collect();
        assert_eq!(&words[0..4], &[64, 0, 0, 12], "occlusion counts mismatch");
        assert!(
            words[5] >= words[4],
            "timestamps must be monotonic: t0={} t1={}",
            words[4],
            words[5]
        );
        device.destroy_query_set(occ_qs);
        device.destroy_query_set(ts_qs);
    }

    #[test]
    fn gpu_mipmaps_arrays_cubes_external_textures_and_queries_match_across_backends() {
        assert_mipmaps_array_cube_and_subresource_copies(GpuAdapterOptions::software());
        assert_external_video_texture_import(GpuAdapterOptions::software());
        assert_occlusion_and_timestamp_queries(GpuAdapterOptions::software());
        #[cfg(target_os = "windows")]
        {
            assert_mipmaps_array_cube_and_subresource_copies(GpuAdapterOptions::warp());
            assert_external_video_texture_import(GpuAdapterOptions::warp());
            assert_occlusion_and_timestamp_queries(GpuAdapterOptions::warp());
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_gpu_driven_indirect_draw_and_dispatch(
        options: GpuAdapterOptions,
    ) -> (Vec<u32>, Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // stage 1 compute shader writes dispatch + draw + indexed-draw indirect descriptors on gpu
        let prep_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> args: array<u32>;
            @compute @workgroup_size(1, 1, 1)
            fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                if (id.x == 0u) {
                    args[0] = 3u; args[1] = 1u; args[2] = 1u; args[3] = 0u;
                    args[4] = 6u; args[5] = 1u; args[6] = 1u; args[7] = 0u;
                    args[8] = 6u; args[9] = 1u; args[10] = 0u; args[11] = 1u; args[12] = 0u;
                    args[13] = 6u; args[14] = 0u; args[15] = 0u; args[16] = 0u;
                }
            }
        "#;
        let work_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> out_buf: array<u32>;
            @compute @workgroup_size(4, 1, 1)
            fn main(@builtin(global_invocation_id) id: vec3<u32>) {
                if (id.x < arrayLength(&out_buf)) {
                    out_buf[id.x] = (id.x + 1u) * 11u;
                }
            }
        "#;
        let prep_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(prep_wgsl.to_string()))
            .expect("prep mod");
        let prep_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("prep-indirect".into()),
                module: prep_mod,
                entry_point: "main".into(),
            })
            .expect("prep pipe");
        let work_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(work_wgsl.to_string()))
            .expect("work mod");
        let work_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("work-indirect".into()),
                module: work_mod,
                entry_point: "main".into(),
            })
            .expect("work pipe");

        let indirect_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("indirect-args".into()),
                size: 80,
                usage: GpuBufferUsage::STORAGE
                    | GpuBufferUsage::INDIRECT
                    | GpuBufferUsage::COPY_SRC
                    | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("indirect buf");
        let out_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("compute-out".into()),
                size: 64,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("out buf");
        let readback = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("readback".into()),
                size: 64,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("readback");
        let non_indirect = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("no-ind".into()),
                size: 32,
                usage: GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("no-ind");

        let prep_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: indirect_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("prep bg");
        let work_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: out_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("work bg");

        // validate indirect argument byte round-trips
        let d_args = GpuDrawIndirectArgs {
            vertex_count: 6,
            instance_count: 1,
            first_vertex: 1,
            first_instance: 0,
        };
        assert_eq!(
            GpuDrawIndirectArgs::from_bytes(&d_args.to_bytes()),
            Some(d_args)
        );
        let di_args = GpuDrawIndexedIndirectArgs {
            index_count: 6,
            instance_count: 1,
            first_index: 0,
            base_vertex: -2,
            first_instance: 0,
        };
        assert_eq!(
            GpuDrawIndexedIndirectArgs::from_bytes(&di_args.to_bytes()),
            Some(di_args)
        );
        let disp_args = GpuDispatchIndirectArgs {
            workgroup_count_x: 3,
            workgroup_count_y: 1,
            workgroup_count_z: 1,
        };
        assert_eq!(
            GpuDispatchIndirectArgs::from_bytes(&disp_args.to_bytes()),
            Some(disp_args)
        );

        // reject missing indirect flag, unaligned offset, and out-of-bounds offset
        for (buf, off) in [
            (non_indirect, 0u64),
            (indirect_buf, 2u64),
            (indirect_buf, 72u64),
        ] {
            let mut bad = device.create_command_encoder();
            {
                let mut cp = bad.begin_compute_pass();
                cp.set_pipeline(work_pipe);
                cp.set_bind_group(0, work_bg);
                cp.dispatch_workgroups_indirect(buf, off);
            }
            assert!(queue.submit(&[bad.finish()]).is_err());
        }

        // vertex buffer: 1 dummy vertex followed by a solid green fullscreen quad (6 verts)
        let mut verts: Vec<f32> = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        let quad: [[f32; 6]; 6] = [
            [-1.0, -1.0, 0.0, 1.0, 0.25, 1.0],
            [1.0, -1.0, 0.0, 1.0, 0.25, 1.0],
            [1.0, 1.0, 0.0, 1.0, 0.25, 1.0],
            [-1.0, -1.0, 0.0, 1.0, 0.25, 1.0],
            [1.0, 1.0, 0.0, 1.0, 0.25, 1.0],
            [-1.0, 1.0, 0.0, 1.0, 0.25, 1.0],
        ];
        for v in quad {
            verts.extend_from_slice(&v);
        }
        let vb_bytes: Vec<u8> = verts.iter().flat_map(|f| f.to_le_bytes()).collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("ind-vb".into()),
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb");

        // indices 0..6 shifted by base_vertex=1 select the green quad
        let idx_bytes: Vec<u8> = [0u16, 1, 2, 3, 4, 5]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        let ib = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("ind-ib".into()),
                size: idx_bytes.len() as u64,
                usage: GpuBufferUsage::INDEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("ib");
        queue.write_buffer(ib, 0, &idx_bytes).expect("write ib");

        let rmod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles,
            ))
            .expect("rmod");
        let rpipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("ind-rpipe".into()),
                module: rmod,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("rpipe");
        let tex_a = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("ind-a".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("tex a");
        let tex_b = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("ind-b".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("tex b");
        let tex_zero = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("ind-zero".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("tex zero");

        let mut enc = device.create_command_encoder();
        {
            let mut cp = enc.begin_compute_pass();
            cp.set_pipeline(prep_pipe);
            cp.set_bind_group(0, prep_bg);
            cp.dispatch_workgroups(1, 1, 1);
            cp.set_pipeline(work_pipe);
            cp.set_bind_group(0, work_bg);
            cp.dispatch_workgroups_indirect(indirect_buf, 0);
        }
        enc.copy_buffer_to_buffer(out_buf, 0, readback, 0, 64);
        {
            let mut rp = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: tex_a,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            rp.set_pipeline(rpipe);
            rp.set_vertex_buffer(vb, 0);
            rp.draw_indirect(indirect_buf, 16);
        }
        {
            let mut rp = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: tex_b,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            rp.set_pipeline(rpipe);
            rp.set_vertex_buffer(vb, 0);
            rp.set_index_buffer(ib, GpuIndexFormat::Uint16, 0);
            rp.draw_indexed_indirect(indirect_buf, 32);
        }
        {
            // instance_count == 0 must leave the clear color untouched
            let mut rp = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: tex_zero,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.5, 0.0, 0.5, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            rp.set_pipeline(rpipe);
            rp.set_vertex_buffer(vb, 0);
            rp.draw_indirect(indirect_buf, 52);
        }
        queue.submit(&[enc.finish()]).expect("submit indirect");

        let raw_words = device.read_buffer(readback, 0, 64).expect("read out");
        let words: Vec<u32> = raw_words
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        // 3 workgroups * 4 threads = 12 lanes written, remaining 4 stay 0
        let expected_words: Vec<u32> = (0..16)
            .map(|i| if i < 12 { (i + 1) * 11 } else { 0 })
            .collect();
        assert_eq!(words, expected_words);

        let px_a = device.read_texture(tex_a).expect("read tex_a");
        let px_b = device.read_texture(tex_b).expect("read tex_b");
        let px_z = device.read_texture(tex_zero).expect("read tex_zero");
        assert_eq!(px_a, px_b);
        assert_eq!(&px_a[0..4], &[0, 255, 64, 255]);
        assert_eq!(&px_z[0..4], &[128, 0, 128, 255]);
        (words, px_a, px_b)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_hdr_swapchain_and_tonemap_parity(
        options: GpuAdapterOptions,
    ) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>) {
        // verify f16, rgb10a2, st2084 pq, and bt709/bt2020 color math round-trips
        for &v in &[0.0f32, 1.0, 2.5, -0.25, 12.5, 65504.0, 0.000_061_035_156] {
            let back = f16_to_f32(f32_to_f16(v));
            assert!((back - v).abs() < 0.01, "f16 roundtrip {v} -> {back}");
        }
        let packed10 = pack_rgb10a2_unorm([0.5, 1.0, 0.25, 1.0]);
        let unpacked10 = unpack_rgb10a2_unorm(packed10);
        assert!((unpacked10[0] - 0.5).abs() < 0.002);
        assert!((unpacked10[1] - 1.0).abs() < 0.001);
        assert!((unpacked10[2] - 0.25).abs() < 0.002);
        assert!((unpacked10[3] - 1.0).abs() < 0.001);
        for &lin in &[0.0f32, 0.008, 0.01, 0.1, 0.5, 1.0] {
            let pq = pq_oetf_st2084(lin);
            let back = pq_eotf_st2084(pq);
            assert!((back - lin).abs() < 1e-4, "pq roundtrip {lin} -> {back}");
        }
        let bt20 = bt709_to_bt2020([0.8, 0.4, 0.2]);
        let bt709 = bt2020_to_bt709(bt20);
        for i in 0..3 {
            assert!((bt709[i] - [0.8, 0.4, 0.2][i]).abs() < 1e-3);
        }

        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // scrgb rgba16float swapchain preserves hdr values > 1.0 without clamping
        let mut surface = device.create_canvas_surface(Some("hdr-scrgb"));
        assert!(
            surface
                .configure_hdr(GpuHdrCanvasConfiguration {
                    format: GpuTextureFormat::Rgba8Unorm,
                    color_space: GpuColorSpace::Hdr10Pq,
                    ..GpuHdrCanvasConfiguration::hdr10_rgb10a2(4, 4)
                })
                .is_err()
        );
        surface
            .configure_hdr(GpuHdrCanvasConfiguration::scrgb_f16(4, 4))
            .expect("configure scrgb hdr");
        assert!(surface.is_hdr());
        assert_eq!(surface.color_space(), GpuColorSpace::ScRgbLinear);
        assert_eq!(surface.tone_mapping(), GpuToneMappingMode::Extended);

        let cur = surface.get_current_texture().expect("acquire hdr frame");
        let mod_hdr = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::FullscreenSolid(
                [3.0, 1.5, 0.25, 1.0],
            )))
            .expect("hdr shader");
        let pipe_hdr = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("hdr-solid".into()),
                module: mod_hdr,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba16Float,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("hdr pipe");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: cur,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe_hdr);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit hdr");

        let scrgb = surface.present_scrgb_f16().expect("present scrgb");
        assert_eq!(scrgb.len(), 4 * 4 * 8);
        let px0 = decode_pixel_slice(GpuTextureFormat::Rgba16Float, &scrgb[0..8]);
        assert!((px0[0] - 3.0).abs() < 0.01 && (px0[1] - 1.5).abs() < 0.01);
        assert!((px0[2] - 0.25).abs() < 0.01 && (px0[3] - 1.0).abs() < 0.01);

        let sdr = surface.present_rgba8_sdr().expect("present sdr tonemapped");
        assert_eq!(sdr.len(), 4 * 4 * 4);
        // reinhard tone-mapping compresses 3.0 > 1.5 > 0.25 while preserving ordering and alpha=255
        assert!(sdr[0] > sdr[1] && sdr[1] > sdr[2] && sdr[3] == 255);
        let aces = tone_map_rgb([3.0, 1.5, 0.25], GpuToneMappingMode::AcesFilmic, 12.5);
        assert!(aces[0] > aces[1] && aces[1] > aces[2] && aces[0] <= 1.0);

        let hdr10 = surface.present_hdr10_rgb10a2().expect("present hdr10");
        assert_eq!(hdr10.len(), 4 * 4 * 4);
        let pq_px = decode_pixel_slice(GpuTextureFormat::Rgb10a2Unorm, &hdr10[0..4]);
        // 3.0 scrgb = 240 nits -> pq signal > 0.58; alpha = 1.0
        assert!(pq_px[0] > 0.55 && pq_px[0] > pq_px[2] && (pq_px[3] - 1.0).abs() < 0.01);
        assert_eq!(surface.mark_presented(), 1);

        // direct rgb10a2unorm render target parity
        let rt10 = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("rt-rgb10a2".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgb10a2Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rt10");
        let pipe10 = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("rt10-pipe".into()),
                module: device
                    .create_shader_module(GpuShaderSource::Render(
                        GpuRenderProgram::FullscreenSolid([0.75, 0.5, 0.25, 1.0]),
                    ))
                    .expect("m10"),
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgb10a2Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("pipe10");
        let mut enc10 = device.create_command_encoder();
        {
            let mut pass = enc10.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt10,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_pipeline(pipe10);
            pass.draw(3, 0);
        }
        queue.submit(&[enc10.finish()]).expect("submit rt10");
        let rt10_bytes = device.read_texture(rt10).expect("read rt10");
        let dec10 = decode_pixel_slice(GpuTextureFormat::Rgb10a2Unorm, &rt10_bytes[0..4]);
        assert!(
            (dec10[0] - 0.75).abs() < 0.01
                && (dec10[1] - 0.5).abs() < 0.01
                && (dec10[2] - 0.25).abs() < 0.01
        );

        (scrgb, sdr, hdr10, rt10_bytes)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_render_bundle_and_command_buffer_reuse(
        options: GpuAdapterOptions,
    ) -> (Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        let pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("bundle-pipe".into()),
                module: device
                    .create_shader_module(GpuShaderSource::Render(
                        GpuRenderProgram::FullscreenSolid([0.2, 0.8, 1.0, 1.0]),
                    ))
                    .expect("bundle mod"),
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("bundle pipe");

        let mut b_enc = device
            .create_render_bundle_encoder(&GpuRenderBundleEncoderDescriptor {
                label: Some("reusable-quad".into()),
                color_format: GpuTextureFormat::Rgba8Unorm,
                depth_stencil_format: None,
                sample_count: 1,
            })
            .expect("bundle enc");
        b_enc.set_pipeline(pipe);
        b_enc.draw(3, 0);
        let bundle = b_enc.finish();
        assert_eq!(bundle.draw_count(), 1);
        assert_eq!(bundle.color_format(), GpuTextureFormat::Rgba8Unorm);

        // mismatched format bundle must be rejected cleanly
        let wrong_bundle = device
            .create_render_bundle_encoder(&GpuRenderBundleEncoderDescriptor {
                label: Some("wrong".into()),
                color_format: GpuTextureFormat::Bgra8Unorm,
                depth_stencil_format: None,
                sample_count: 1,
            })
            .expect("wrong enc")
            .finish();

        let make_rt = |name: &str| {
            device
                .create_texture(&GpuTextureDescriptor {
                    label: Some(name.into()),
                    width: 4,
                    height: 4,
                    format: GpuTextureFormat::Rgba8Unorm,
                    usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                    dimension: GpuTextureDimension::D2,
                    sample_count: 1,
                })
                .expect("rt")
        };
        let rt1 = make_rt("rt1");
        let rt2 = make_rt("rt2");

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt1,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            assert!(pass.execute_bundles(&[&wrong_bundle]).is_err());
            pass.set_scissor_rect(0, 0, 2, 4);
            pass.execute_bundles(&[&bundle]).expect("exec bundle 1");
        }
        {
            let mut pass = enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt2,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([1.0, 0.0, 0.0, 1.0]),
                store_op: GpuStoreOp::Store,
            });
            pass.set_scissor_rect(2, 0, 2, 4);
            pass.execute_bundles(&[&bundle]).expect("exec bundle 2");
        }
        assert_eq!(enc.command_count(), 2);
        let cmd_buf = enc.finish();
        assert_eq!(cmd_buf.command_count(), 2);

        // submit the same command buffer twice to verify reuse safety
        queue
            .submit(std::slice::from_ref(&cmd_buf))
            .expect("submit 1");
        queue.submit(&[cmd_buf]).expect("submit 2");

        let px1 = device.read_texture(rt1).expect("read rt1");
        let px2 = device.read_texture(rt2).expect("read rt2");
        // rt1 left half cyan, right half black; rt2 left half red, right half cyan
        assert_eq!(&px1[0..4], &[51, 204, 255, 255]);
        assert_eq!(&px1[8..12], &[0, 0, 0, 255]);
        assert_eq!(&px2[0..4], &[255, 0, 0, 255]);
        assert_eq!(&px2[8..12], &[51, 204, 255, 255]);
        (px1, px2)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_async_buffer_map_lifecycle(options: GpuAdapterOptions) -> Vec<u32> {
        let adapter = HostGpu::request_adapter(&options).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // create_buffer_mapped starts mapped and blocks gpu submission until unmap
        let src_buf = device
            .create_buffer_mapped(&GpuBufferDescriptor {
                label: Some("mapped-src".into()),
                size: 32,
                usage: GpuBufferUsage::STORAGE
                    | GpuBufferUsage::COPY_SRC
                    | GpuBufferUsage::COPY_DST
                    | GpuBufferUsage::MAP_WRITE,
                mapped_at_creation: true,
            })
            .expect("mapped src");
        assert_eq!(
            device.buffer_map_state(src_buf).expect("state"),
            GpuBufferMapState::Mapped
        );
        let init_bytes: Vec<u8> = [10u32, 20, 30, 40, 50, 60, 70, 80]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        device
            .write_mapped_range(src_buf, 0, &init_bytes)
            .expect("write mapped_at_creation");
        assert!(queue.write_buffer(src_buf, 0, &[0; 4]).is_err());
        assert!(
            device
                .map_buffer_async(src_buf, GpuMapMode::WRITE, 0, None)
                .is_err()
        );

        let dst_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("mapped-dst".into()),
                size: 32,
                usage: GpuBufferUsage::COPY_DST | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("dst");

        let mut blocked = device.create_command_encoder();
        blocked.copy_buffer_to_buffer(src_buf, 0, dst_buf, 0, 32);
        let copy_cb = blocked.finish();
        assert!(
            queue.submit(std::slice::from_ref(&copy_cb)).is_err(),
            "submitting while source buffer is mapped must fail"
        );

        device.unmap_buffer(src_buf).expect("unmap src");
        assert_eq!(
            device.buffer_map_state(src_buf).expect("state"),
            GpuBufferMapState::Unmapped
        );
        assert!(device.read_mapped_range(src_buf, 0, None).is_err());

        queue
            .submit(std::slice::from_ref(&copy_cb))
            .expect("copy after unmap");

        // map_async -> pending -> cancel via unmap invalidates ticket
        let stale_ticket = device
            .map_buffer_async(dst_buf, GpuMapMode::READ, 0, None)
            .expect("map pending");
        assert_eq!(
            device.buffer_map_state(dst_buf).expect("state"),
            GpuBufferMapState::Pending
        );
        assert!(
            queue.submit(std::slice::from_ref(&copy_cb)).is_err(),
            "submitting while destination buffer map is pending must fail"
        );
        device.unmap_buffer(dst_buf).expect("cancel pending");
        assert!(device.poll_buffer_map(&stale_ticket).is_err());

        // aligned sub-range readback + read-only write rejection
        assert!(
            device
                .map_buffer_async(dst_buf, GpuMapMode::READ, 4, Some(8))
                .is_err(),
            "offset must be 8-byte aligned"
        );
        assert!(
            device
                .map_buffer_async(dst_buf, GpuMapMode::READ | GpuMapMode::WRITE, 0, None)
                .is_err()
        );
        let ticket = device
            .map_buffer_async(dst_buf, GpuMapMode::READ, 8, Some(16))
            .expect("map subrange");
        assert_eq!(
            device.poll_buffer_map(&ticket).expect("poll"),
            GpuBufferMapState::Mapped
        );
        assert!(
            device
                .write_mapped_range(dst_buf, 8, &[1, 2, 3, 4])
                .is_err()
        );
        let sub = device
            .read_mapped_range(dst_buf, 8, Some(16))
            .expect("read mapped");
        let words: Vec<u32> = sub
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(words, vec![30, 40, 50, 60]);
        device.unmap_buffer(dst_buf).expect("unmap dst");

        // map_async write -> poll -> write_mapped_range -> unmap commits new values
        let w_ticket = device
            .map_buffer_async(src_buf, GpuMapMode::WRITE, 8, Some(8))
            .expect("map write");
        assert_eq!(device.poll_all_maps().expect("poll all"), 1);
        assert_eq!(
            device.poll_buffer_map(&w_ticket).expect("idempotent poll"),
            GpuBufferMapState::Mapped
        );
        let patch: Vec<u8> = [999u32, 1001]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        device
            .write_mapped_range(src_buf, 8, &patch)
            .expect("write patch");
        device.unmap_buffer(src_buf).expect("commit write");
        queue.submit(&[copy_cb]).expect("copy updated");

        let t2 = device
            .map_buffer_async(dst_buf, GpuMapMode::READ, 8, Some(16))
            .expect("map updated");
        device.poll_buffer_map(&t2).expect("poll updated");
        let updated = device
            .with_mapped_range(dst_buf, 8, Some(16), |s| {
                s.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c))
                    .collect::<Vec<u32>>()
            })
            .expect("with_mapped_range");
        assert_eq!(updated, vec![999, 1001, 50, 60]);
        device.unmap_buffer(dst_buf).expect("final unmap");
        updated
    }

    #[test]
    fn gpu_indirect_hdr_render_bundles_and_async_map_match_across_backends() {
        let sw_ind = assert_gpu_driven_indirect_draw_and_dispatch(GpuAdapterOptions::software());
        let sw_hdr = assert_hdr_swapchain_and_tonemap_parity(GpuAdapterOptions::software());
        let sw_bun = assert_render_bundle_and_command_buffer_reuse(GpuAdapterOptions::software());
        let sw_map = assert_async_buffer_map_lifecycle(GpuAdapterOptions::software());
        let _ = (&sw_ind, &sw_hdr, &sw_bun, &sw_map);
        #[cfg(target_os = "windows")]
        {
            let warp_ind = assert_gpu_driven_indirect_draw_and_dispatch(GpuAdapterOptions::warp());
            assert_eq!(sw_ind, warp_ind, "indirect draw/dispatch sw vs warp");
            let warp_hdr = assert_hdr_swapchain_and_tonemap_parity(GpuAdapterOptions::warp());
            assert_eq!(sw_hdr.0, warp_hdr.0, "scrgb f16 sw vs warp");
            assert_eq!(sw_hdr.1, warp_hdr.1, "sdr tonemap sw vs warp");
            assert_eq!(sw_hdr.2, warp_hdr.2, "hdr10 rgb10a2 sw vs warp");
            assert_eq!(sw_hdr.3, warp_hdr.3, "direct rgb10a2 rt sw vs warp");
            let warp_bun = assert_render_bundle_and_command_buffer_reuse(GpuAdapterOptions::warp());
            assert_eq!(sw_bun, warp_bun, "render bundle reuse sw vs warp");
            let warp_map = assert_async_buffer_map_lifecycle(GpuAdapterOptions::warp());
            assert_eq!(sw_map, warp_map, "async buffer map sw vs warp");
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_compute_and_fragment_atomics_and_barriers(
        opts: GpuAdapterOptions,
    ) -> (Vec<u32>, Vec<u32>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&opts).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // compute atomics: add, min, max, compare-exchange, workgroup atomic and barriers
        let cs_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> stats: array<atomic<u32>>;
            var<workgroup> wg_sum: atomic<u32>;
            var<workgroup> wg_ext: array<atomic<u32>, 2>;

            @compute @workgroup_size(8)
            fn main(
                @builtin(global_invocation_id) gid: vec3<u32>,
                @builtin(local_invocation_id) lid: vec3<u32>,
                @builtin(workgroup_id) wid: vec3<u32>
            ) {
                if (lid.x == 0u) {
                    atomicStore(&wg_sum, 0u);
                    atomicStore(&wg_ext[0u], 9999u);
                    atomicStore(&wg_ext[1u], 0u);
                }
                workgroupBarrier();

                atomicAdd(&stats[0u], lid.x + 1u);
                atomicMin(&stats[1u], 100u - gid.x * 2u);
                atomicMax(&stats[2u], gid.x * 5u + 7u);
                let cas = atomicCompareExchangeWeak(&stats[3u], 42u, 777u);
                if (cas.exchanged && cas.old_value == 42u) {
                    atomicAdd(&stats[4u], 1u);
                }

                atomicAdd(&wg_sum, 1u);
                atomicMin(&wg_ext[0u], gid.x + 10u);
                atomicMax(&wg_ext[1u], gid.x + 10u);
                workgroupBarrier();

                if (lid.x == 0u) {
                    let group_total = atomicLoad(&wg_sum);
                    atomicAdd(&stats[5u], group_total);
                    atomicStore(&stats[6u + wid.x], atomicLoad(&wg_ext[0u]));
                    atomicStore(&stats[10u + wid.x], atomicLoad(&wg_ext[1u]));
                }
                storageBarrier();
            }
        "#;
        let cs_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(cs_wgsl.to_string()))
            .expect("atomic compute shader");
        let cs_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("atomic-cs".into()),
                module: cs_mod,
                entry_point: "main".into(),
            })
            .expect("atomic compute pipeline");

        let mut init_words = [0u32; 16];
        init_words[1] = u32::MAX;
        init_words[3] = 42;
        let init_bytes: Vec<u8> = init_words.iter().flat_map(|v| v.to_le_bytes()).collect();
        let cs_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("atomic-cs-buf".into()),
                size: init_bytes.len() as u64,
                usage: GpuBufferUsage::STORAGE
                    | GpuBufferUsage::COPY_DST
                    | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("cs buf");
        queue.write_buffer(cs_buf, 0, &init_bytes).expect("init cs");
        let cs_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: Some("atomic-cs-bg".into()),
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: cs_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("cs bg");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(cs_pipe);
            pass.set_bind_group(0, cs_bg);
            pass.dispatch_workgroups(4, 1, 1);
        }
        queue.submit(&[enc.finish()]).expect("submit atomic cs");
        let cs_raw = device
            .read_buffer(cs_buf, 0, init_bytes.len() as u64)
            .expect("read cs");
        let cs_words: Vec<u32> = cs_raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(cs_words[0], 144, "atomicAdd sum across 4x8 threads");
        assert_eq!(cs_words[1], 38, "atomicMin across 32 threads");
        assert_eq!(cs_words[2], 162, "atomicMax across 32 threads");
        assert_eq!(cs_words[3], 777, "atomicCompareExchangeWeak updated slot");
        assert_eq!(cs_words[4], 1, "exactly one thread won cas exchange");
        assert_eq!(
            cs_words[5], 32,
            "workgroup atomic sum reduced across 4 groups"
        );
        assert_eq!(&cs_words[6..10], &[10, 18, 26, 34]);
        assert_eq!(&cs_words[10..14], &[17, 25, 33, 41]);

        // fragment atomics with scissor clipping and early-depth rejection
        let fs_wgsl = r#"
            @group(0) @binding(0) var<storage, read_write> fstats: array<atomic<u32>>;
            @vertex fn vs_main(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
                return vec4<f32>(0.0, 0.0, 0.0, 1.0);
            }
            @fragment fn fs_main(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
                atomicAdd(&fstats[0u], 1u);
                atomicMin(&fstats[1u], u32(pos.x));
                atomicMax(&fstats[2u], u32(pos.x));
                let cas = atomicCompareExchangeWeak(&fstats[3u], 5u, 99u);
                if (cas.exchanged) {
                    atomicAdd(&fstats[4u], 1u);
                }
                return vec4<f32>(0.25, 0.5, 0.75, 1.0);
            }
        "#;
        let fs_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(fs_wgsl.to_string()))
            .expect("atomic fragment shader");
        let fs_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("atomic-fs".into()),
                module: fs_mod,
                vertex_entry: "vs_main".into(),
                fragment_entry: "fs_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: GpuTextureFormat::Depth32Float,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                }),
                sample_count: 1,
            })
            .expect("atomic fragment pipeline");
        let f_init = [0u32, 999, 0, 5, 0, 0, 0, 0];
        let f_init_bytes: Vec<u8> = f_init.iter().flat_map(|v| v.to_le_bytes()).collect();
        let fs_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("atomic-fs-buf".into()),
                size: f_init_bytes.len() as u64,
                usage: GpuBufferUsage::STORAGE
                    | GpuBufferUsage::COPY_DST
                    | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("fs buf");
        queue
            .write_buffer(fs_buf, 0, &f_init_bytes)
            .expect("init fs");
        let fs_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: Some("atomic-fs-bg".into()),
                entries: vec![GpuBindGroupEntry {
                    binding: 0,
                    resource: GpuBindingResource::Buffer {
                        buffer: fs_buf,
                        offset: 0,
                        size: None,
                    },
                }],
            })
            .expect("fs bg");
        let rt = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("atomic-rt".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rt");
        let depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("atomic-depth".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth32Float,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("depth");

        let mut enc2 = device.create_command_encoder();
        {
            // pass 1: depth clear 1.0 -> all 12 scissored fragments pass and run atomics
            let mut pass = enc2.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: rt,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: depth,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            pass.set_pipeline(fs_pipe);
            pass.set_bind_group(0, fs_bg);
            pass.set_scissor_rect(2, 1, 4, 3);
            pass.draw(3, 0);
        }
        {
            // pass 2: depth clear 0.0 with less compare rejects z=0.0 fragments before uav writes
            let mut pass = enc2.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: rt,
                    resolve_target: None,
                    load_op: GpuLoadOp::Load,
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: depth,
                    depth_load_op: GpuDepthLoadOp::Clear(0.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            pass.set_pipeline(fs_pipe);
            pass.set_bind_group(0, fs_bg);
            pass.set_scissor_rect(0, 0, 8, 8);
            pass.draw(3, 0);
        }
        queue.submit(&[enc2.finish()]).expect("submit atomic fs");

        let fs_raw = device
            .read_buffer(fs_buf, 0, f_init_bytes.len() as u64)
            .expect("read fs");
        let fs_words: Vec<u32> = fs_raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(fs_words[0], 12, "exact 4x3 scissored pixel count");
        assert_eq!(fs_words[1], 2, "min scissored x");
        assert_eq!(fs_words[2], 5, "max scissored x");
        assert_eq!(fs_words[3], 99, "fragment cas updated slot");
        assert_eq!(fs_words[4], 1, "exactly one fragment won cas");
        let pixels = device.read_texture(rt).expect("read atomic rt");
        (cs_words, fs_words, pixels)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_compute_mip_load_sample_level_and_store(
        opts: GpuAdapterOptions,
    ) -> (Vec<u32>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&opts).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        let src = device
            .create_texture_ex(&GpuTextureExDescriptor {
                label: Some("mip-src".into()),
                width: 8,
                height: 8,
                mip_level_count: 4,
                depth_or_array_layers: 1,
                view_dimension: GpuTextureViewDimension::D2,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::TEXTURE_BINDING | GpuTextureUsage::COPY_DST,
                sample_count: 1,
            })
            .expect("mip src");
        // mip 0 (8x8): pure red
        let mip0: Vec<u8> = [240u8, 16, 32, 255].repeat(64);
        queue
            .write_texture_subresource(src, 0, 0, &mip0, 8 * 4)
            .expect("write mip0");
        // mip 1 (4x4): distinct per-texel green/blue ramp
        let mut mip1 = Vec::with_capacity(16 * 4);
        for y in 0..4u8 {
            for x in 0..4u8 {
                mip1.extend_from_slice(&[x * 40, y * 60 + 20, 128, 255]);
            }
        }
        queue
            .write_texture_subresource(src, 1, 0, &mip1, 4 * 4)
            .expect("write mip1");
        // mip 2 (2x2): 4 distinct quadrant colors
        let mip2: Vec<u8> = vec![
            10, 20, 220, 255, // (0,0) blue
            220, 200, 10, 255, // (1,0) yellow
            20, 220, 180, 255, // (0,1) cyan
            200, 40, 200, 255, // (1,1) purple
        ];
        queue
            .write_texture_subresource(src, 2, 0, &mip2, 2 * 4)
            .expect("write mip2");
        // mip 3 (1x1): solid magenta
        queue
            .write_texture_subresource(src, 3, 0, &[255, 0, 255, 255], 4)
            .expect("write mip3");

        let dst = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("mip-dst".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::STORAGE_BINDING | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("mip dst");
        let meta_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("mip-meta".into()),
                size: 12 * 4,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("meta buf");
        let samp_nearest = device
            .create_sampler(&GpuSamplerDescriptor {
                label: None,
                min_filter: GpuFilterMode::Nearest,
                mag_filter: GpuFilterMode::Nearest,
                address_mode_u: GpuAddressMode::ClampToEdge,
                address_mode_v: GpuAddressMode::ClampToEdge,
                address_mode_w: GpuAddressMode::ClampToEdge,
            })
            .expect("nearest sampler");
        let samp_linear = device
            .create_sampler(&GpuSamplerDescriptor {
                label: None,
                min_filter: GpuFilterMode::Linear,
                mag_filter: GpuFilterMode::Linear,
                address_mode_u: GpuAddressMode::Repeat,
                address_mode_v: GpuAddressMode::Repeat,
                address_mode_w: GpuAddressMode::Repeat,
            })
            .expect("linear sampler");

        let wgsl = r#"
            @group(0) @binding(0) var src_tex: texture_2d<f32>;
            @group(0) @binding(1) var s_near: sampler;
            @group(0) @binding(2) var s_lin: sampler;
            @group(0) @binding(3) var dst_tex: texture_storage_2d<rgba8unorm, write>;
            @group(0) @binding(4) var<storage, read_write> meta: array<u32>;

            @compute @workgroup_size(4, 4, 1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let x = gid.x;
                let y = gid.y;
                if (x == 0u && y == 0u) {
                    let d0 = textureDimensions(src_tex, 0u);
                    let d1 = textureDimensions(src_tex, 1u);
                    let d2 = textureDimensions(src_tex, 2u);
                    let d3 = textureDimensions(src_tex, 3u);
                    meta[0u] = d0.x;
                    meta[1u] = d0.y;
                    meta[2u] = d1.x;
                    meta[3u] = d1.y;
                    meta[4u] = d2.x;
                    meta[5u] = d2.y;
                    meta[6u] = d3.x;
                    meta[7u] = d3.y;
                    let oob = textureLoad(src_tex, vec2<u32>(99u, 99u), 2u);
                    meta[8u] = u32(oob.r * 255.0);
                    meta[9u] = u32(oob.a * 255.0);
                    let m3 = textureLoad(src_tex, vec2<u32>(0u, 0u), 3u);
                    meta[10u] = u32(m3.r * 255.0);
                    meta[11u] = u32(m3.b * 255.0);
                }
                var out_c = vec4<f32>(0.0, 0.0, 0.0, 1.0);
                if (y == 0u) {
                    out_c = textureLoad(src_tex, vec2<u32>(x, 0u), 0u);
                } else if (y == 1u) {
                    out_c = textureLoad(src_tex, vec2<u32>(x, 2u), 1u);
                } else if (y == 2u) {
                    let u = (f32(x) + 0.5) / 4.0;
                    out_c = textureSampleLevel(src_tex, s_near, vec2<f32>(u, 0.75), 2.0);
                } else {
                    let u = (f32(x) + 0.5) / 4.0;
                    out_c = textureSampleLevel(src_tex, s_lin, vec2<f32>(u + 1.0, 0.5), 1.0);
                }
                textureStore(dst_tex, vec2<u32>(x, y), out_c);
            }
        "#;
        let sm = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl.to_string()))
            .expect("mip wgsl");
        let pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("mip-cs".into()),
                module: sm,
                entry_point: "main".into(),
            })
            .expect("mip pipe");
        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: Some("mip-bg".into()),
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Texture(src),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Sampler(samp_nearest),
                    },
                    GpuBindGroupEntry {
                        binding: 2,
                        resource: GpuBindingResource::Sampler(samp_linear),
                    },
                    GpuBindGroupEntry {
                        binding: 3,
                        resource: GpuBindingResource::StorageTexture(dst),
                    },
                    GpuBindGroupEntry {
                        binding: 4,
                        resource: GpuBindingResource::Buffer {
                            buffer: meta_buf,
                            offset: 0,
                            size: None,
                        },
                    },
                ],
            })
            .expect("mip bg");
        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(pipe);
            pass.set_bind_group(0, bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        queue.submit(&[enc.finish()]).expect("submit mip cs");
        let meta_raw = device.read_buffer(meta_buf, 0, 12 * 4).expect("read meta");
        let meta: Vec<u32> = meta_raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(meta, vec![8, 8, 4, 4, 2, 2, 1, 1, 0, 0, 255, 255]);
        let dst_px = device.read_texture(dst).expect("read mip dst");
        // row 0: mip 0 pure red
        assert_eq!(&dst_px[0..4], &[240, 16, 32, 255]);
        // row 1: mip 1 (x=3, y=2) -> r=120, g=140, b=128
        let r1_x3 = (4 + 3) * 4;
        assert_eq!(&dst_px[r1_x3..r1_x3 + 4], &[120, 140, 128, 255]);
        // row 2: mip 2 nearest at v=0.75 -> left cyan (20,220,180), right purple (200,40,200)
        let r2_x0 = (2 * 4) * 4;
        let r2_x3 = (2 * 4 + 3) * 4;
        assert_eq!(&dst_px[r2_x0..r2_x0 + 4], &[20, 220, 180, 255]);
        assert_eq!(&dst_px[r2_x3..r2_x3 + 4], &[200, 40, 200, 255]);
        (meta, dst_px)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_pipeline_cache_timestamps_and_msaa_depth_resolve(
        opts: GpuAdapterOptions,
    ) -> (Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&opts).expect("adapter");
        let (device, queue) = adapter.request_device().expect("device");

        // timestamp period calibration must be positive, finite, and deterministic across calls
        let period_a = device.get_timestamp_period_ns().expect("timestamp period");
        let period_b = device
            .get_timestamp_period_ns()
            .expect("cached timestamp period");
        assert!(period_a.is_finite() && period_a > 0.0, "period={period_a}");
        assert_eq!(period_a, period_b);

        // pipeline cache hit, miss, content-key isolation, and invalidation
        assert_eq!(
            device.pipeline_cache_stats(),
            GpuPipelineCacheStats::default()
        );
        let src_a = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(1) fn main() { out[0u] = 11u; }
        "#;
        let src_b = r#"
            @group(0) @binding(0) var<storage, read_write> out: array<u32>;
            @compute @workgroup_size(1) fn main() { out[0u] = 22u; }
        "#;
        let sm_a1 = device
            .create_shader_module(GpuShaderSource::Wgsl(src_a.to_string()))
            .expect("sm a1");
        let sm_a2 = device
            .create_shader_module(GpuShaderSource::Wgsl(src_a.to_string()))
            .expect("sm a2");
        let sm_b = device
            .create_shader_module(GpuShaderSource::Wgsl(src_b.to_string()))
            .expect("sm b");
        let p_a1 = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: sm_a1,
                entry_point: "main".into(),
            })
            .expect("p a1");
        let p_a2 = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: sm_a1,
                entry_point: "main".into(),
            })
            .expect("p a2");
        let p_a3 = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: sm_a2,
                entry_point: "main".into(),
            })
            .expect("p a3");
        assert_eq!(p_a1, p_a2);
        assert_eq!(p_a1, p_a3);
        let p_b = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: sm_b,
                entry_point: "main".into(),
            })
            .expect("p b");
        assert_ne!(p_a1, p_b);
        let st1 = device.pipeline_cache_stats();
        assert_eq!(st1.hits, 2);
        assert_eq!(st1.misses, 2);
        assert_eq!(st1.entries, 2);
        assert_eq!(st1.invalidations, 0);

        device.invalidate_pipeline_cache();
        let st2 = device.pipeline_cache_stats();
        assert_eq!(st2.entries, 0);
        assert_eq!(st2.invalidations, 1);
        let p_a4 = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: sm_a1,
                entry_point: "main".into(),
            })
            .expect("p a4 after invalidation");
        assert_ne!(p_a4, p_a1);
        assert_eq!(device.pipeline_cache_stats().misses, 3);

        // msaa 4x color + msaa 4x depth-stencil resolve edge cases
        let msaa_color = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("msaa4-color".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa color");
        let msaa_depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("msaa4-depth".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth24Plus,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 4,
            })
            .expect("msaa depth");
        let single_depth = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("single-depth".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth24Plus,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("single depth");
        let resolved_1x = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("resolve-1x".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("resolve target");

        // reject out-of-range / nan depth clear and mismatched sample count
        for bad_z in [f32::NAN, -0.25, 1.5] {
            let mut bad_enc = device.create_command_encoder();
            {
                let _pass = bad_enc.begin_render_pass_with_depth(
                    GpuRenderPassColorAttachment {
                        texture: msaa_color,
                        resolve_target: Some(resolved_1x),
                        load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                        store_op: GpuStoreOp::Store,
                    },
                    Some(GpuRenderPassDepthStencilAttachment {
                        texture: msaa_depth,
                        depth_load_op: GpuDepthLoadOp::Clear(bad_z),
                        depth_store_op: GpuStoreOp::Store,
                    }),
                );
            }
            assert!(queue.submit(&[bad_enc.finish()]).is_err());
        }
        let mut mismatch_enc = device.create_command_encoder();
        {
            let _pass = mismatch_enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: msaa_color,
                    resolve_target: Some(resolved_1x),
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: single_depth,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
        }
        assert!(queue.submit(&[mismatch_enc.finish()]).is_err());

        let tri_mod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("3d tri mod");
        let depth_write_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("msaa-dw".into()),
                module: tri_mod,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: GpuTextureFormat::Depth24Plus,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                }),
                sample_count: 4,
            })
            .expect("dw pipe");
        let depth_ro_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("msaa-ro".into()),
                module: tri_mod,
                vertex_entry: "vs_main".into(),
                fragment_entry: "ps_main".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: Some(GpuDepthStencilState {
                    format: GpuTextureFormat::Depth24Plus,
                    depth_write_enabled: false,
                    depth_compare: GpuCompareFunction::Less,
                }),
                sample_count: 4,
            })
            .expect("ro pipe");
        assert_ne!(depth_write_pipe, depth_ro_pipe);

        // 3 quads (2 triangles each, 7 f32 per vertex = 28 bytes)
        // quad 0 (green, right half x in 0..1, z=0.25)
        // quad 1 (red, fullscreen, z=0.60 -> behind green on right half)
        // quad 2 (blue, top-right corner x in 0..1, y in 0..1, z=0.10 -> in front of green)
        let make_quad = |x0: f32, y0: f32, x1: f32, y1: f32, z: f32, c: [f32; 4]| -> Vec<f32> {
            vec![
                x0, y0, z, c[0], c[1], c[2], c[3], x1, y0, z, c[0], c[1], c[2], c[3], x1, y1, z,
                c[0], c[1], c[2], c[3], x0, y0, z, c[0], c[1], c[2], c[3], x1, y1, z, c[0], c[1],
                c[2], c[3], x0, y1, z, c[0], c[1], c[2], c[3],
            ]
        };
        let mut verts = Vec::new();
        verts.extend(make_quad(0.0, -1.0, 1.0, 1.0, 0.25, [0.0, 1.0, 0.0, 1.0]));
        verts.extend(make_quad(-1.0, -1.0, 1.0, 1.0, 0.60, [1.0, 0.0, 0.0, 1.0]));
        verts.extend(make_quad(0.0, 0.0, 1.0, 1.0, 0.10, [0.0, 0.0, 1.0, 1.0]));
        let vbytes: Vec<u8> = verts.iter().flat_map(|v| v.to_le_bytes()).collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("msaa-vb".into()),
                size: vbytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        queue.write_buffer(vb, 0, &vbytes).expect("write vb");

        // pass 1 writes green right-half + depth 0.25; pass 2 loads depth + color, draws occluded red
        // and front blue (read-only depth), resolves msaa4 before discarding color and depth
        let mut enc = device.create_command_encoder();
        {
            let mut p1 = enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: msaa_color,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: msaa_depth,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            p1.set_pipeline(depth_write_pipe);
            p1.set_vertex_buffer(vb, 0);
            p1.draw(6, 0);
        }
        {
            let mut p2 = enc.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: msaa_color,
                    resolve_target: Some(resolved_1x),
                    load_op: GpuLoadOp::Load,
                    store_op: GpuStoreOp::Discard,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: msaa_depth,
                    depth_load_op: GpuDepthLoadOp::Load,
                    depth_store_op: GpuStoreOp::Discard,
                }),
            );
            p2.set_pipeline(depth_write_pipe);
            p2.set_vertex_buffer(vb, 0);
            p2.draw(6, 6);
            p2.set_pipeline(depth_ro_pipe);
            p2.set_vertex_buffer(vb, 0);
            p2.draw(6, 12);
        }
        queue.submit(&[enc.finish()]).expect("submit msaa resolve");
        let pass2_px = device.read_texture(resolved_1x).expect("read resolved");
        let px_at = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let o = (y * 8 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        // left half (x=1, y=2): red passed against clear depth 1.0
        assert_eq!(px_at(&pass2_px, 1, 2), [255, 0, 0, 255]);
        // bottom-right (x=6, y=6, ndc y < 0): green won depth (0.25 < 0.60)
        assert_eq!(px_at(&pass2_px, 6, 6), [0, 255, 0, 255]);
        // top-right (x=6, y=1, ndc y > 0): blue won depth (0.10 < 0.25)
        assert_eq!(px_at(&pass2_px, 6, 1), [0, 0, 255, 255]);

        // pass 3 loads discarded depth (now 1.0) and draws red at z=0.60 over entire frame
        let mut enc3 = device.create_command_encoder();
        {
            let mut p3 = enc3.begin_render_pass_with_depth(
                GpuRenderPassColorAttachment {
                    texture: msaa_color,
                    resolve_target: Some(resolved_1x),
                    load_op: GpuLoadOp::Load,
                    store_op: GpuStoreOp::Store,
                },
                Some(GpuRenderPassDepthStencilAttachment {
                    texture: msaa_depth,
                    depth_load_op: GpuDepthLoadOp::Load,
                    depth_store_op: GpuStoreOp::Store,
                }),
            );
            p3.set_pipeline(depth_write_pipe);
            p3.set_vertex_buffer(vb, 0);
            p3.draw(6, 6);
        }
        queue.submit(&[enc3.finish()]).expect("submit post-discard");
        let pass3_px = device.read_texture(resolved_1x).expect("read post-discard");
        assert_eq!(px_at(&pass3_px, 6, 6), [255, 0, 0, 255]);
        (pass2_px, pass3_px)
    }

    #[test]
    fn gpu_atomics_mip_sample_level_pipeline_cache_timestamps_and_depth_resolve_match_across_backends()
     {
        let sw_at = assert_compute_and_fragment_atomics_and_barriers(GpuAdapterOptions::software());
        let sw_mip = assert_compute_mip_load_sample_level_and_store(GpuAdapterOptions::software());
        let sw_msaa =
            assert_pipeline_cache_timestamps_and_msaa_depth_resolve(GpuAdapterOptions::software());
        let _ = (&sw_at, &sw_mip, &sw_msaa);
        #[cfg(target_os = "windows")]
        {
            let warp_at =
                assert_compute_and_fragment_atomics_and_barriers(GpuAdapterOptions::warp());
            assert_eq!(sw_at.0, warp_at.0, "compute atomics sw vs warp");
            assert_eq!(sw_at.1, warp_at.1, "fragment atomics sw vs warp");
            assert_eq!(sw_at.2, warp_at.2, "fragment atomic rt sw vs warp");

            let warp_mip =
                assert_compute_mip_load_sample_level_and_store(GpuAdapterOptions::warp());
            assert_eq!(sw_mip.0, warp_mip.0, "mip dimensions/load meta sw vs warp");
            for (idx, (&a, &b)) in sw_mip.1.iter().zip(&warp_mip.1).enumerate() {
                assert!(
                    a.abs_diff(b) <= 1,
                    "mip sample/load pixel diff at byte {idx}: sw={a} warp={b}"
                );
            }

            let warp_msaa =
                assert_pipeline_cache_timestamps_and_msaa_depth_resolve(GpuAdapterOptions::warp());
            assert_eq!(sw_msaa.0, warp_msaa.0, "msaa4 depth resolve sw vs warp");
            assert_eq!(sw_msaa.1, warp_msaa.1, "msaa4 post-discard sw vs warp");
        }
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_mrt_independent_blend_and_write_masks(
        options: GpuAdapterOptions,
    ) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let adapter = HostGpu::request_adapter(&options).expect("mrt adapter");
        let (device, queue) = adapter.request_device().expect("mrt device");

        let mk_rt = |label: &str, format: GpuTextureFormat| {
            device
                .create_texture(&GpuTextureDescriptor {
                    label: Some(label.into()),
                    width: 4,
                    height: 4,
                    format,
                    usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                    dimension: GpuTextureDimension::D2,
                    sample_count: 1,
                })
                .expect("mrt rt")
        };
        let rt0 = mk_rt("mrt-0", GpuTextureFormat::Rgba8Unorm);
        let rt1 = mk_rt("mrt-1", GpuTextureFormat::Bgra8Unorm);
        let rt2 = mk_rt("mrt-2", GpuTextureFormat::Rgba8Unorm);
        let rt3 = mk_rt("mrt-3", GpuTextureFormat::Rgba8Unorm);

        let solid_mod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::FullscreenMrtSolid(vec![
                    [1.0, 0.8, 0.6, 1.0],
                    [0.0, 1.0, 0.0, 0.5],
                    [0.2, 0.4, 1.0, 0.5],
                    [1.0, 1.0, 1.0, 1.0],
                ]),
            ))
            .expect("mrt solid mod");
        let solid_pipe = device
            .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                label: Some("mrt-solid-pipe".into()),
                module: solid_mod,
                vertex_entry: "vs".into(),
                fragment_entry: "fs".into(),
                targets: vec![
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::RED | GpuColorWrite::ALPHA,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Bgra8Unorm,
                        GpuBlendState::AlphaBlending,
                        GpuColorWrite::ALL,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::AlphaBlending,
                        GpuColorWrite::BLUE | GpuColorWrite::ALPHA,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::NONE,
                    ),
                ],
                topology: GpuPrimitiveTopology::TriangleList,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("mrt solid pipe");

        // validate invalid mrt pipeline and pass descriptors
        assert!(
            device
                .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                    label: None,
                    module: solid_mod,
                    vertex_entry: "vs".into(),
                    fragment_entry: "fs".into(),
                    targets: Vec::new(),
                    topology: GpuPrimitiveTopology::TriangleList,
                    depth_stencil: None,
                    sample_count: 1,
                })
                .is_err()
        );
        assert!(
            device
                .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                    label: None,
                    module: solid_mod,
                    vertex_entry: "vs".into(),
                    fragment_entry: "fs".into(),
                    targets: vec![
                        GpuColorTargetState::new(
                            GpuTextureFormat::Rgba8Unorm,
                            GpuBlendState::Replace,
                            GpuColorWrite::ALL
                        );
                        5
                    ],
                    topology: GpuPrimitiveTopology::TriangleList,
                    depth_stencil: None,
                    sample_count: 1,
                })
                .is_err()
        );

        let mut bad_enc = device.create_command_encoder();
        {
            let mut p = bad_enc.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![
                    GpuRenderPassColorAttachment {
                        texture: rt0,
                        resolve_target: None,
                        load_op: GpuLoadOp::Load,
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt0,
                        resolve_target: None,
                        load_op: GpuLoadOp::Load,
                        store_op: GpuStoreOp::Store,
                    },
                ],
                depth_stencil_attachment: None,
            });
            p.set_pipeline(solid_pipe);
            p.draw(3, 0);
        }
        assert!(
            queue.submit(&[bad_enc.finish()]).is_err(),
            "aliased mrt attachments must fail"
        );

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![
                    GpuRenderPassColorAttachment {
                        texture: rt0,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.2, 0.4, 0.6, 0.25]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt1,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([1.0, 0.0, 0.0, 1.0]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt2,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.2, 0.4, 0.2, 1.0]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt3,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.2, 0.4, 0.6, 0.8]),
                        store_op: GpuStoreOp::Store,
                    },
                ],
                depth_stencil_attachment: None,
            });
            pass.set_pipeline(solid_pipe);
            pass.draw(3, 0);
        }
        queue.submit(&[enc.finish()]).expect("submit mrt solid");

        let solid_reads = vec![
            device.read_texture(rt0).expect("read rt0"),
            device.read_texture(rt1).expect("read rt1"),
            device.read_texture(rt2).expect("read rt2"),
            device.read_texture(rt3).expect("read rt3"),
        ];
        // rt0: r=255, g=102 (kept), b=153 (kept), a=255
        assert_eq!(solid_reads[0][0], 255);
        assert!(
            solid_reads[0][1].abs_diff(102) <= 1,
            "{:?}",
            &solid_reads[0][..4]
        );
        assert!(
            solid_reads[0][2].abs_diff(153) <= 1,
            "{:?}",
            &solid_reads[0][..4]
        );
        assert_eq!(solid_reads[0][3], 255);
        // rt1 (bgra8): alpha-blended 50% green over red -> b=0, g~128, r~128, a=255
        assert_eq!(solid_reads[1][0], 0);
        assert!(
            solid_reads[1][1].abs_diff(128) <= 2,
            "{:?}",
            &solid_reads[1][..4]
        );
        assert!(
            solid_reads[1][2].abs_diff(128) <= 2,
            "{:?}",
            &solid_reads[1][..4]
        );
        assert!(solid_reads[1][3] >= 190, "{:?}", &solid_reads[1][..4]);
        // rt2: alpha blend with blue|alpha mask -> r=51 (kept), g=102 (kept), b~153 (0.5*1.0+0.5*0.2), a=255
        assert!(
            solid_reads[2][0].abs_diff(51) <= 1,
            "{:?}",
            &solid_reads[2][..4]
        );
        assert!(
            solid_reads[2][1].abs_diff(102) <= 1,
            "{:?}",
            &solid_reads[2][..4]
        );
        assert!(
            solid_reads[2][2].abs_diff(153) <= 2,
            "{:?}",
            &solid_reads[2][..4]
        );
        assert!(solid_reads[2][3] >= 190, "{:?}", &solid_reads[2][..4]);
        // rt3: write_mask NONE keeps clear [51, 102, 153, 204]
        assert!(
            solid_reads[3][0].abs_diff(51) <= 1,
            "{:?}",
            &solid_reads[3][..4]
        );
        assert!(
            solid_reads[3][1].abs_diff(102) <= 1,
            "{:?}",
            &solid_reads[3][..4]
        );
        assert!(
            solid_reads[3][2].abs_diff(153) <= 1,
            "{:?}",
            &solid_reads[3][..4]
        );
        assert!(
            solid_reads[3][3].abs_diff(204) <= 1,
            "{:?}",
            &solid_reads[3][..4]
        );

        // wgsl struct mrt fragment output to 4 targets
        let wgsl_mrt = r#"
            struct FragOut {
                @location(0) c0: vec4<f32>,
                @location(1) c1: vec4<f32>,
                @location(2) c2: vec4<f32>,
                @location(3) c3: vec4<f32>,
            };

            @vertex
            fn vs(@builtin(vertex_index) vid: u32) -> @builtin(position) vec4<f32> {
                return vec4<f32>(0.0, 0.0, 0.0, 1.0);
            }

            @fragment
            fn fs_mrt() -> FragOut {
                return FragOut(
                    vec4<f32>(0.25, 0.5, 0.75, 1.0),
                    vec4<f32>(1.0, 0.25, 0.0, 1.0),
                    vec4<f32>(0.0, 1.0, 0.5, 1.0),
                    vec4<f32>(0.5, 0.5, 1.0, 1.0)
                );
            }
        "#;
        let wgsl_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl_mrt.into()))
            .expect("wgsl mrt module");
        let wgsl_pipe = device
            .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                label: Some("wgsl-mrt-pipe".into()),
                module: wgsl_mod,
                vertex_entry: "vs".into(),
                fragment_entry: "fs_mrt".into(),
                targets: vec![
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::ALL,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Bgra8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::ALL,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::GREEN | GpuColorWrite::ALPHA,
                    ),
                    GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::ALL,
                    ),
                ],
                topology: GpuPrimitiveTopology::TriangleList,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("wgsl mrt pipe");

        let mut enc2 = device.create_command_encoder();
        {
            let mut pass = enc2.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![
                    GpuRenderPassColorAttachment {
                        texture: rt0,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.0; 4]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt1,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.0; 4]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt2,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.8, 0.0, 0.2, 1.0]),
                        store_op: GpuStoreOp::Store,
                    },
                    GpuRenderPassColorAttachment {
                        texture: rt3,
                        resolve_target: None,
                        load_op: GpuLoadOp::Clear([0.0; 4]),
                        store_op: GpuStoreOp::Store,
                    },
                ],
                depth_stencil_attachment: None,
            });
            pass.set_pipeline(wgsl_pipe);
            pass.draw(3, 0);
        }
        queue.submit(&[enc2.finish()]).expect("submit wgsl mrt");

        let wgsl_reads = vec![
            device.read_texture(rt0).expect("wgsl rt0"),
            device.read_texture(rt1).expect("wgsl rt1"),
            device.read_texture(rt2).expect("wgsl rt2"),
            device.read_texture(rt3).expect("wgsl rt3"),
        ];
        assert!(wgsl_reads[0][0].abs_diff(64) <= 1 && wgsl_reads[0][1].abs_diff(128) <= 1);
        assert_eq!(wgsl_reads[1][0], 0); // bgra blue
        assert!(wgsl_reads[1][1].abs_diff(64) <= 1); // bgra green
        assert_eq!(wgsl_reads[1][2], 255); // bgra red
        // rt2 wrote only green|alpha, preserving r~204 and b~51
        assert!(
            wgsl_reads[2][0].abs_diff(204) <= 1,
            "{:?}",
            &wgsl_reads[2][..4]
        );
        assert_eq!(wgsl_reads[2][1], 255);
        assert!(
            wgsl_reads[2][2].abs_diff(51) <= 1,
            "{:?}",
            &wgsl_reads[2][..4]
        );
        assert!(wgsl_reads[3][0].abs_diff(128) <= 1 && wgsl_reads[3][2] == 255);

        (solid_reads, wgsl_reads)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_stencil_ops_masks_and_faces(options: GpuAdapterOptions) -> (Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("stencil adapter");
        let (device, queue) = adapter.request_device().expect("stencil device");

        let color = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("stencil-color".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("stencil color");
        let ds = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("stencil-ds".into()),
                width: 8,
                height: 8,
                format: GpuTextureFormat::Depth24PlusStencil8,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("stencil ds");

        let tri_mod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("stencil tri3d");

        let mk_ds_pipe = |depth_write: bool,
                          depth_cmp: GpuCompareFunction,
                          front: GpuStencilFaceState,
                          back: GpuStencilFaceState,
                          read_mask: u32,
                          write_mask: u32,
                          color_mask: GpuColorWrite| {
            device
                .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                    label: None,
                    module: tri_mod,
                    vertex_entry: "vs".into(),
                    fragment_entry: "fs".into(),
                    targets: vec![GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        color_mask,
                    )],
                    topology: GpuPrimitiveTopology::TriangleList,
                    depth_stencil: Some(GpuDepthStencilExState {
                        format: GpuTextureFormat::Depth24PlusStencil8,
                        depth_write_enabled: depth_write,
                        depth_compare: depth_cmp,
                        stencil_front: front,
                        stencil_back: back,
                        stencil_read_mask: read_mask,
                        stencil_write_mask: write_mask,
                        depth_bias: 0,
                        depth_bias_slope_scale: 0.0,
                        depth_bias_clamp: 0.0,
                    }),
                    sample_count: 1,
                })
                .expect("stencil pipe")
        };

        let keep_face = GpuStencilFaceState::default();
        // front-facing (cw) replaces stencil and writes depth; back-facing (ccw) increments clamp
        let pipe_front_replace_back_inc = mk_ds_pipe(
            true,
            GpuCompareFunction::LessEqual,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Replace,
            },
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::IncrementClamp,
            },
            0xff,
            0xff,
            GpuColorWrite::NONE,
        );
        // depth-fail invert masked to low nibble (0x0f)
        let pipe_depth_fail_invert_low = mk_ds_pipe(
            false,
            GpuCompareFunction::Less,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Invert,
                pass_op: GpuStencilOperation::Keep,
            },
            keep_face,
            0xff,
            0x0f,
            GpuColorWrite::NONE,
        );
        // stencil-fail decrement wrap
        let pipe_fail_dec_wrap = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Never,
                fail_op: GpuStencilOperation::DecrementWrap,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Keep,
            },
            keep_face,
            0xff,
            0xff,
            GpuColorWrite::NONE,
        );
        // pass increment wrap
        let pipe_pass_inc_wrap = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::IncrementWrap,
            },
            keep_face,
            0xff,
            0xff,
            GpuColorWrite::NONE,
        );
        // pass decrement clamp
        let pipe_pass_dec_clamp = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::DecrementClamp,
            },
            keep_face,
            0xff,
            0xff,
            GpuColorWrite::NONE,
        );
        // pass zero
        let pipe_pass_zero = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Always,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Zero,
            },
            keep_face,
            0xff,
            0xff,
            GpuColorWrite::NONE,
        );
        // color readout gated by stencil Equal with configurable read_mask
        let pipe_color_eq_low = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Equal,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Keep,
            },
            keep_face,
            0x0f,
            0x00,
            GpuColorWrite::ALL,
        );
        let pipe_color_eq_full = mk_ds_pipe(
            false,
            GpuCompareFunction::Always,
            GpuStencilFaceState {
                compare: GpuCompareFunction::Equal,
                fail_op: GpuStencilOperation::Keep,
                depth_fail_op: GpuStencilOperation::Keep,
                pass_op: GpuStencilOperation::Keep,
            },
            keep_face,
            0xff,
            0x00,
            GpuColorWrite::ALL,
        );

        let mut verts = Vec::<f32>::new();
        // cw in screen space (y down) is front-facing in d3d11 default rasterizer
        let push_quad = |v: &mut Vec<f32>,
                         x0: f32,
                         y0: f32,
                         x1: f32,
                         y1: f32,
                         z: f32,
                         c: [f32; 4],
                         front_cw: bool| {
            let pts = if front_cw {
                [(x0, y1), (x1, y1), (x1, y0), (x0, y1), (x1, y0), (x0, y0)]
            } else {
                [(x0, y1), (x1, y0), (x1, y1), (x0, y1), (x0, y0), (x1, y0)]
            };
            for (x, y) in pts {
                v.extend_from_slice(&[x, y, z, c[0], c[1], c[2], c[3]]);
            }
        };
        // quad 0 (verts 0..6): top-left (x=0..4, y=0..4) cw at z=0.25
        push_quad(
            &mut verts,
            -1.0,
            0.0,
            0.0,
            1.0,
            0.25,
            [1.0, 0.0, 0.0, 1.0],
            true,
        );
        // quad 1 (verts 6..12): top-left cw at z=0.75 (fails depth against 0.25)
        push_quad(
            &mut verts,
            -1.0,
            0.0,
            0.0,
            1.0,
            0.75,
            [1.0, 0.0, 0.0, 1.0],
            true,
        );
        // quad 2 (verts 12..18): top-right (x=4..8, y=0..4) ccw back-facing at z=0.25
        push_quad(
            &mut verts,
            0.0,
            0.0,
            1.0,
            1.0,
            0.25,
            [0.0, 1.0, 0.0, 1.0],
            false,
        );
        // quad 3 (verts 18..24): bottom-left (x=0..4, y=4..8) cw at z=0.25
        push_quad(
            &mut verts,
            -1.0,
            -1.0,
            0.0,
            0.0,
            0.25,
            [0.0, 0.0, 1.0, 1.0],
            true,
        );
        // quad 4 (verts 24..30): bottom-right (x=4..8, y=4..8) cw at z=0.25
        push_quad(
            &mut verts,
            0.0,
            -1.0,
            1.0,
            0.0,
            0.25,
            [1.0, 1.0, 0.0, 1.0],
            true,
        );
        // quad 5 (verts 30..36): full-screen cw red
        push_quad(
            &mut verts,
            -1.0,
            -1.0,
            1.0,
            1.0,
            0.5,
            [1.0, 0.0, 0.0, 1.0],
            true,
        );
        // quad 6 (verts 36..42): full-screen cw green
        push_quad(
            &mut verts,
            -1.0,
            -1.0,
            1.0,
            1.0,
            0.5,
            [0.0, 1.0, 0.0, 1.0],
            true,
        );
        // quad 7 (verts 42..48): full-screen cw blue
        push_quad(
            &mut verts,
            -1.0,
            -1.0,
            1.0,
            1.0,
            0.5,
            [0.0, 0.0, 1.0, 1.0],
            true,
        );
        // quad 8 (verts 48..54): full-screen cw yellow
        push_quad(
            &mut verts,
            -1.0,
            -1.0,
            1.0,
            1.0,
            0.5,
            [1.0, 1.0, 0.0, 1.0],
            true,
        );

        let vb_bytes: Vec<u8> = verts.iter().flat_map(|f| f.to_le_bytes()).collect();
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("stencil-vb".into()),
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("stencil vb");
        queue.write_buffer(vb, 0, &vb_bytes).expect("write vb");

        // pass 1: build 4 distinct quadrant stencil values, exercising all 8 ops + masks + faces
        let mut enc = device.create_command_encoder();
        {
            let mut p = enc.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![GpuRenderPassColorAttachment {
                    texture: color,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: Some(GpuRenderPassDepthStencilExAttachment {
                    texture: ds,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                    stencil_load_op: Some(GpuStencilLoadOp::Clear(0x02)),
                    stencil_store_op: Some(GpuStoreOp::Store),
                }),
            });
            p.set_vertex_buffer(vb, 0);
            // top-left: replace with 0x25, then depth-fail invert low nibble -> 0x2a
            p.set_pipeline(pipe_front_replace_back_inc);
            p.set_stencil_reference(0x25);
            p.draw(6, 0);
            p.set_pipeline(pipe_depth_fail_invert_low);
            p.draw(6, 6);

            // top-right: back-facing ccw increments clear 0x02 -> 0x03 (IncrementClamp)
            p.set_pipeline(pipe_front_replace_back_inc);
            p.draw(6, 12);

            // bottom-left: clear 0x02 -> fail DecrementWrap x3 -> 255 -> pass IncrementWrap -> 0
            // -> fail DecrementWrap -> 255 -> pass Zero -> 0
            // -> replace 0x02 -> pass DecrementClamp x3 -> 0 -> fail DecrementWrap -> 0xff
            p.set_pipeline(pipe_fail_dec_wrap);
            p.draw(6, 18);
            p.draw(6, 18);
            p.draw(6, 18);
            p.set_pipeline(pipe_pass_inc_wrap);
            p.draw(6, 18);
            p.set_pipeline(pipe_fail_dec_wrap);
            p.draw(6, 18);
            p.set_pipeline(pipe_pass_zero);
            p.draw(6, 18);
            p.set_pipeline(pipe_front_replace_back_inc);
            p.set_stencil_reference(0x02);
            p.draw(6, 18);
            p.set_pipeline(pipe_pass_dec_clamp);
            p.draw(6, 18);
            p.draw(6, 18);
            p.draw(6, 18);
            p.set_pipeline(pipe_fail_dec_wrap);
            p.draw(6, 18);

            // bottom-right: replace 0xfe -> pass IncrementWrap x2 -> 0x00 -> replace 0x07
            p.set_pipeline(pipe_front_replace_back_inc);
            p.set_stencil_reference(0xfe);
            p.draw(6, 24);
            p.set_pipeline(pipe_pass_inc_wrap);
            p.draw(6, 24);
            p.draw(6, 24);
            p.set_pipeline(pipe_front_replace_back_inc);
            p.set_stencil_reference(0x07);
            p.draw(6, 24);
        }
        queue.submit(&[enc.finish()]).expect("submit stencil build");

        // pass 2: load persisted stencil, paint each quadrant using masked & full equality, then discard
        let mut enc2 = device.create_command_encoder();
        {
            let mut p = enc2.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![GpuRenderPassColorAttachment {
                    texture: color,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: Some(GpuRenderPassDepthStencilExAttachment {
                    texture: ds,
                    depth_load_op: GpuDepthLoadOp::Load,
                    depth_store_op: GpuStoreOp::Store,
                    stencil_load_op: Some(GpuStencilLoadOp::Load),
                    stencil_store_op: Some(GpuStoreOp::Discard),
                }),
            });
            p.set_vertex_buffer(vb, 0);
            // top-left holds 0x2a: match low nibble 0x0a using ref=0xfa & read_mask=0x0f -> red
            p.set_pipeline(pipe_color_eq_low);
            p.set_stencil_reference(0xfa);
            p.draw(6, 30);
            // top-right holds 0x03: full match -> green
            p.set_pipeline(pipe_color_eq_full);
            p.set_stencil_reference(0x03);
            p.draw(6, 36);
            // bottom-left holds 0xff: full match -> blue
            p.set_stencil_reference(0xff);
            p.draw(6, 42);
            // bottom-right holds 0x07: full match -> yellow
            p.set_stencil_reference(0x07);
            p.draw(6, 48);
        }
        queue
            .submit(&[enc2.finish()])
            .expect("submit stencil readout");
        let pass2_px = device.read_texture(color).expect("read stencil pass2");

        let px = |buf: &[u8], x: usize, y: usize| -> [u8; 4] {
            let o = (y * 8 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(&pass2_px, 1, 1), [255, 0, 0, 255], "top-left red");
        assert_eq!(px(&pass2_px, 6, 1), [0, 255, 0, 255], "top-right green");
        assert_eq!(px(&pass2_px, 1, 6), [0, 0, 255, 255], "bottom-left blue");
        assert_eq!(
            px(&pass2_px, 6, 6),
            [255, 255, 0, 255],
            "bottom-right yellow"
        );

        // pass 3: load discarded stencil (must now be 0 everywhere) and paint green where stencil == 0
        let mut enc3 = device.create_command_encoder();
        {
            let mut p = enc3.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![GpuRenderPassColorAttachment {
                    texture: color,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: Some(GpuRenderPassDepthStencilExAttachment {
                    texture: ds,
                    depth_load_op: GpuDepthLoadOp::Load,
                    depth_store_op: GpuStoreOp::Store,
                    stencil_load_op: Some(GpuStencilLoadOp::Load),
                    stencil_store_op: Some(GpuStoreOp::Store),
                }),
            });
            p.set_vertex_buffer(vb, 0);
            p.set_pipeline(pipe_color_eq_full);
            p.set_stencil_reference(0);
            p.draw(6, 36);
        }
        queue
            .submit(&[enc3.finish()])
            .expect("submit stencil discard check");
        let pass3_px = device.read_texture(color).expect("read stencil pass3");
        assert_eq!(px(&pass3_px, 1, 1), [0, 255, 0, 255]);
        assert_eq!(px(&pass3_px, 6, 6), [0, 255, 0, 255]);

        (pass2_px, pass3_px)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_texture_3d_compute_and_render(
        options: GpuAdapterOptions,
    ) -> (Vec<u32>, Vec<u8>, Vec<u8>) {
        let adapter = HostGpu::request_adapter(&options).expect("3d tex adapter");
        let (device, queue) = adapter.request_device().expect("3d tex device");

        // validation: 3d texture rejects RENDER_ATTACHMENT, STORAGE_BINDING, and depth formats
        assert!(
            device
                .create_texture_ex(&GpuTextureExDescriptor::d3(
                    4,
                    4,
                    4,
                    1,
                    GpuTextureFormat::Rgba8Unorm,
                    GpuTextureUsage::RENDER_ATTACHMENT,
                ))
                .is_err()
        );
        assert!(
            device
                .create_texture_ex(&GpuTextureExDescriptor::d3(
                    4,
                    4,
                    4,
                    1,
                    GpuTextureFormat::Depth32Float,
                    GpuTextureUsage::TEXTURE_BINDING,
                ))
                .is_err()
        );

        let vol = device
            .create_texture_ex(&GpuTextureExDescriptor::d3(
                4,
                4,
                4,
                3,
                GpuTextureFormat::Rgba8Unorm,
                GpuTextureUsage::TEXTURE_BINDING
                    | GpuTextureUsage::COPY_DST
                    | GpuTextureUsage::COPY_SRC,
            ))
            .expect("create 3d texture");
        assert_eq!(vol.depth(), 4);
        assert_eq!(vol.mip_size_3d(0), (4, 4, 4));
        assert_eq!(vol.mip_size_3d(1), (2, 2, 2));
        assert_eq!(vol.mip_size_3d(2), (1, 1, 1));

        // mip 0: 4 slices with distinct colors
        let slice_colors: [[u8; 4]; 4] = [
            [255, 0, 0, 255],
            [0, 255, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 0, 255],
        ];
        for (z, col) in slice_colors.iter().enumerate() {
            let mut slice = vec![0u8; 4 * 4 * 4];
            for px in slice.as_chunks_mut::<4>().0 {
                px.copy_from_slice(col);
            }
            // mark texel (1, 2, z) uniquely to verify exact textureLoad coordinates
            let at = (2 * 4 + 1) * 4;
            slice[at..at + 4].copy_from_slice(&[20 + (z as u8) * 50, 40, 60, 255]);
            queue
                .write_texture_subresource(vol, 0, z as u32, &slice, 4 * 4)
                .expect("write 3d mip0 slice");
        }
        // mip 1 (2x2x2)
        queue
            .write_texture_subresource(vol, 1, 0, &[10, 200, 200, 255].repeat(4), 2 * 4)
            .expect("write 3d mip1 z0");
        queue
            .write_texture_subresource(vol, 1, 1, &[200, 10, 200, 255].repeat(4), 2 * 4)
            .expect("write 3d mip1 z1");
        // mip 2 (1x1x1)
        queue
            .write_texture_subresource(vol, 2, 0, &[120, 160, 200, 255], 4)
            .expect("write 3d mip2 z0");

        let read_z2 = device
            .read_texture_subresource(vol, 0, 2)
            .expect("read 3d mip0 z2");
        assert_eq!(&read_z2[0..4], &[0, 0, 255, 255]);
        assert_eq!(
            &read_z2[(2 * 4 + 1) * 4..(2 * 4 + 1) * 4 + 4],
            &[120, 40, 60, 255]
        );

        // copy_texture_to_texture_ex on 3d textures
        let vol_copy = device
            .create_texture_ex(&GpuTextureExDescriptor::d3(
                4,
                4,
                4,
                3,
                GpuTextureFormat::Rgba8Unorm,
                GpuTextureUsage::TEXTURE_BINDING
                    | GpuTextureUsage::COPY_DST
                    | GpuTextureUsage::COPY_SRC,
            ))
            .expect("create 3d copy");
        let mut copy_enc = device.create_command_encoder();
        copy_enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_copy,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 4,
            },
        );
        copy_enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol,
                mip_level: 1,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_copy,
                mip_level: 1,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 2,
            },
        );
        copy_enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol,
                mip_level: 2,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_copy,
                mip_level: 2,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(&[copy_enc.finish()]).expect("submit 3d copy");
        assert_eq!(
            device
                .read_texture_subresource(vol_copy, 1, 1)
                .expect("read copy mip1"),
            [200, 10, 200, 255].repeat(4)
        );

        let dst_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("vol-compute-dst".into()),
                width: 4,
                height: 2,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::STORAGE_BINDING | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("compute dst");
        let meta_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("vol-meta".into()),
                size: 16 * 4,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::MAP_READ,
                mapped_at_creation: false,
            })
            .expect("vol meta");
        let samp_near = device
            .create_sampler(&GpuSamplerDescriptor {
                label: None,
                min_filter: GpuFilterMode::Nearest,
                mag_filter: GpuFilterMode::Nearest,
                address_mode_u: GpuAddressMode::ClampToEdge,
                address_mode_v: GpuAddressMode::ClampToEdge,
                address_mode_w: GpuAddressMode::Repeat,
            })
            .expect("near 3d sampler");
        let samp_lin = device
            .create_sampler(&GpuSamplerDescriptor {
                label: None,
                min_filter: GpuFilterMode::Linear,
                mag_filter: GpuFilterMode::Linear,
                address_mode_u: GpuAddressMode::ClampToEdge,
                address_mode_v: GpuAddressMode::ClampToEdge,
                address_mode_w: GpuAddressMode::ClampToEdge,
            })
            .expect("lin 3d sampler");

        let wgsl = r#"
            @group(0) @binding(0) var vol: texture_3d<f32>;
            @group(0) @binding(1) var s_near: sampler;
            @group(0) @binding(2) var s_lin: sampler;
            @group(0) @binding(3) var dst: texture_storage_2d<rgba8unorm, write>;
            @group(0) @binding(4) var<storage, read_write> meta: array<u32>;

            @compute @workgroup_size(4, 2, 1)
            fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
                let x = gid.x;
                let y = gid.y;
                if (x == 0u && y == 0u) {
                    let d0 = textureDimensions(vol);
                    let d1 = textureDimensions(vol, 1u);
                    let d2 = textureDimensions(vol, 2u);
                    meta[0u] = d0.x;
                    meta[1u] = d0.y;
                    meta[2u] = d0.z;
                    meta[3u] = d1.x;
                    meta[4u] = d1.y;
                    meta[5u] = d1.z;
                    meta[6u] = d2.x;
                    meta[7u] = d2.y;
                    meta[8u] = d2.z;
                    let t_mark = textureLoad(vol, vec3<u32>(1u, 2u, 2u), 0u);
                    meta[9u] = u32(t_mark.x * 255.0 + 0.5);
                    let t_m2 = textureLoad(vol, vec3<u32>(0u, 0u, 0u), 2u);
                    meta[10u] = u32(t_m2.x * 255.0 + 0.5);
                    meta[11u] = u32(t_m2.y * 255.0 + 0.5);
                }
                if (y == 0u) {
                    let w = (f32(x) + 0.5) * 0.25 + 1.0;
                    let c = textureSampleLevel(vol, s_near, vec3<f32>(0.125, 0.125, w), 0.0);
                    textureStore(dst, vec2<u32>(x, 0u), c);
                } else {
                    if (x == 0u) {
                        let c = textureSampleLevel(vol, s_lin, vec3<f32>(0.125, 0.125, 0.25), 0.0);
                        textureStore(dst, vec2<u32>(0u, 1u), c);
                    } else if (x == 1u) {
                        let c = textureSampleLevel(vol, s_near, vec3<f32>(0.25, 0.25, 0.25), 1.0);
                        textureStore(dst, vec2<u32>(1u, 1u), c);
                    } else if (x == 2u) {
                        let c = textureSampleLevel(vol, s_near, vec3<f32>(0.25, 0.25, 0.75), 1.0);
                        textureStore(dst, vec2<u32>(2u, 1u), c);
                    } else {
                        let c = textureSampleLevel(vol, s_near, vec3<f32>(0.5, 0.5, 0.5), 2.0);
                        textureStore(dst, vec2<u32>(3u, 1u), c);
                    }
                }
            }
        "#;
        let cs_mod = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl.into()))
            .expect("vol cs mod");
        let cs_pipe = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: Some("vol-cs-pipe".into()),
                module: cs_mod,
                entry_point: "main".into(),
            })
            .expect("vol cs pipe");
        let cs_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Texture(vol_copy),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Sampler(samp_near),
                    },
                    GpuBindGroupEntry {
                        binding: 2,
                        resource: GpuBindingResource::Sampler(samp_lin),
                    },
                    GpuBindGroupEntry {
                        binding: 3,
                        resource: GpuBindingResource::StorageTexture(dst_tex),
                    },
                    GpuBindGroupEntry {
                        binding: 4,
                        resource: GpuBindingResource::Buffer {
                            buffer: meta_buf,
                            offset: 0,
                            size: Some(16 * 4),
                        },
                    },
                ],
            })
            .expect("vol cs bg");
        let mut cs_enc = device.create_command_encoder();
        {
            let mut cp = cs_enc.begin_compute_pass();
            cp.set_pipeline(cs_pipe);
            cp.set_bind_group(0, cs_bg);
            cp.dispatch_workgroups(1, 1, 1);
        }
        queue.submit(&[cs_enc.finish()]).expect("submit 3d compute");

        let meta_bytes = device
            .read_buffer(meta_buf, 0, 12 * 4)
            .expect("read vol meta");
        let meta: Vec<u32> = meta_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(&meta[0..9], &[4, 4, 4, 2, 2, 2, 1, 1, 1]);
        assert_eq!(meta[9], 120);
        assert_eq!(meta[10], 120);
        assert_eq!(meta[11], 160);

        let compute_px = device.read_texture(dst_tex).expect("read vol compute dst");
        let px = |buf: &[u8], w: usize, x: usize, y: usize| -> [u8; 4] {
            let o = (y * w + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        assert_eq!(px(&compute_px, 4, 0, 0), [255, 0, 0, 255]);
        assert_eq!(px(&compute_px, 4, 1, 0), [0, 255, 0, 255]);
        assert_eq!(px(&compute_px, 4, 2, 0), [0, 0, 255, 255]);
        assert_eq!(px(&compute_px, 4, 3, 0), [255, 255, 0, 255]);
        let lin_mid = px(&compute_px, 4, 0, 1);
        assert!(lin_mid[0].abs_diff(128) <= 2 && lin_mid[1].abs_diff(128) <= 2 && lin_mid[2] == 0);
        assert_eq!(px(&compute_px, 4, 1, 1), [10, 200, 200, 255]);
        assert_eq!(px(&compute_px, 4, 2, 1), [200, 10, 200, 255]);
        assert_eq!(px(&compute_px, 4, 3, 1), [120, 160, 200, 255]);

        // render pass sampling 3d texture via SampleTexture3d
        let rt = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("vol-render-rt".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("vol render rt");
        let sample3d_mod = device
            .create_shader_module(GpuShaderSource::Render(GpuRenderProgram::SampleTexture3d {
                depth_coord: 0.25,
                mip_level: 0.0,
            }))
            .expect("sample3d mod");
        let sample3d_pipe = device
            .create_render_pipeline(&GpuRenderPipelineDescriptor {
                label: Some("sample-3d-pipe".into()),
                module: sample3d_mod,
                vertex_entry: "vs".into(),
                fragment_entry: "fs".into(),
                target_format: GpuTextureFormat::Rgba8Unorm,
                topology: GpuPrimitiveTopology::TriangleList,
                blend: GpuBlendState::Replace,
                depth_stencil: None,
                sample_count: 1,
            })
            .expect("sample3d pipe");
        let render_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::Texture(vol_copy),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Sampler(samp_lin),
                    },
                ],
            })
            .expect("vol render bg");
        let mut r_enc = device.create_command_encoder();
        {
            let mut rp = r_enc.begin_render_pass(GpuRenderPassColorAttachment {
                texture: rt,
                resolve_target: None,
                load_op: GpuLoadOp::Clear([0.0; 4]),
                store_op: GpuStoreOp::Store,
            });
            rp.set_pipeline(sample3d_pipe);
            rp.set_bind_group(0, render_bg);
            rp.draw(3, 0);
        }
        queue.submit(&[r_enc.finish()]).expect("submit 3d render");
        let render_px = device.read_texture(rt).expect("read 3d render");
        let r0 = px(&render_px, 4, 0, 0);
        assert!(
            r0[0].abs_diff(128) <= 2 && r0[1].abs_diff(128) <= 2 && r0[2] == 0,
            "{r0:?}"
        );

        (meta, compute_px, render_px)
    }

    #[test]
    fn gpu_mrt_stencil_and_texture_3d_match_across_backends() {
        let sw_mrt = assert_mrt_independent_blend_and_write_masks(GpuAdapterOptions::software());
        let sw_st = assert_stencil_ops_masks_and_faces(GpuAdapterOptions::software());
        let sw_3d = assert_texture_3d_compute_and_render(GpuAdapterOptions::software());
        let _ = (&sw_mrt, &sw_st, &sw_3d);
        #[cfg(target_os = "windows")]
        {
            let warp_mrt = assert_mrt_independent_blend_and_write_masks(GpuAdapterOptions::warp());
            for rt_idx in 0..4 {
                for (b_idx, (&a, &b)) in
                    sw_mrt.0[rt_idx].iter().zip(&warp_mrt.0[rt_idx]).enumerate()
                {
                    assert!(
                        a.abs_diff(b) <= 1,
                        "mrt solid rt{rt_idx} byte {b_idx}: sw={a} warp={b}"
                    );
                }
                for (b_idx, (&a, &b)) in
                    sw_mrt.1[rt_idx].iter().zip(&warp_mrt.1[rt_idx]).enumerate()
                {
                    assert!(
                        a.abs_diff(b) <= 1,
                        "mrt wgsl rt{rt_idx} byte {b_idx}: sw={a} warp={b}"
                    );
                }
            }

            let warp_st = assert_stencil_ops_masks_and_faces(GpuAdapterOptions::warp());
            assert_eq!(sw_st.0, warp_st.0, "stencil ops sw vs warp");
            assert_eq!(sw_st.1, warp_st.1, "stencil discard sw vs warp");

            let warp_3d = assert_texture_3d_compute_and_render(GpuAdapterOptions::warp());
            assert_eq!(sw_3d.0, warp_3d.0, "3d texture meta sw vs warp");
            for (i, (&a, &b)) in sw_3d.1.iter().zip(&warp_3d.1).enumerate() {
                assert!(a.abs_diff(b) <= 1, "3d compute byte {i}: sw={a} warp={b}");
            }
            for (i, (&a, &b)) in sw_3d.2.iter().zip(&warp_3d.2).enumerate() {
                assert!(a.abs_diff(b) <= 1, "3d render byte {i}: sw={a} warp={b}");
            }
        }
    }

    type Storage3dCopyOutput = (Vec<u32>, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_storage_texture_3d_and_copy_parity(opts: GpuAdapterOptions) -> Storage3dCopyOutput {
        let adapter = HostGpu::request_adapter(&opts).expect("gpu adapter");
        let (device, queue) = adapter.request_device().expect("gpu device");

        let vol_a = device
            .create_texture_ex(&GpuTextureExDescriptor {
                label: Some("storage-vol-a".into()),
                width: 4,
                height: 4,
                depth_or_array_layers: 4,
                mip_level_count: 2,
                view_dimension: GpuTextureViewDimension::D3,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::STORAGE_BINDING
                    | GpuTextureUsage::TEXTURE_BINDING
                    | GpuTextureUsage::COPY_SRC
                    | GpuTextureUsage::COPY_DST,
                sample_count: 1,
            })
            .expect("create 3d storage texture a");
        let vol_b = device
            .create_texture_ex(&GpuTextureExDescriptor {
                label: Some("storage-vol-b".into()),
                width: 4,
                height: 4,
                depth_or_array_layers: 4,
                mip_level_count: 2,
                view_dimension: GpuTextureViewDimension::D3,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_SRC | GpuTextureUsage::COPY_DST,
                sample_count: 1,
            })
            .expect("create 3d texture b");
        let slice_2d = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("slice-2d".into()),
                width: 4,
                height: 4,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::STORAGE_BINDING
                    | GpuTextureUsage::COPY_SRC
                    | GpuTextureUsage::COPY_DST,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("create 2d texture");
        let arr_2d = device
            .create_texture_ex(&GpuTextureExDescriptor {
                label: Some("arr-2d".into()),
                width: 4,
                height: 4,
                depth_or_array_layers: 2,
                mip_level_count: 1,
                view_dimension: GpuTextureViewDimension::D2Array,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::COPY_SRC | GpuTextureUsage::COPY_DST,
                sample_count: 1,
            })
            .expect("create 2d array");
        let meta_buf = device
            .create_buffer(&GpuBufferDescriptor {
                label: Some("vol3d-meta".into()),
                size: 16,
                usage: GpuBufferUsage::STORAGE | GpuBufferUsage::COPY_SRC,
                mapped_at_creation: false,
            })
            .expect("meta buf");

        // compute shader writes every voxel of a 4x4x4 texture_storage_3d and reports textureDimensions
        let wgsl_3d = r#"
@group(0) @binding(0) var dst_vol: texture_storage_3d<rgba8unorm, write>;
@group(0) @binding(1) var<storage, read_write> meta: array<u32>;

@compute @workgroup_size(4, 4, 4)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    let dims = textureDimensions(dst_vol);
    if (gid.x == 0u && gid.y == 0u && gid.z == 0u) {
        meta[0u] = dims.x;
        meta[1u] = dims.y;
        meta[2u] = dims.z;
        meta[3u] = 77u;
    }
    if (gid.x < dims.x && gid.y < dims.y && gid.z < dims.z) {
        let r = f32(gid.x * 60u + 15u) / 255.0;
        let g = f32(gid.y * 60u + 10u) / 255.0;
        let b = f32(gid.z * 60u + 25u) / 255.0;
        textureStore(dst_vol, vec3<u32>(gid.x, gid.y, gid.z), vec4<f32>(r, g, b, 1.0));
    }
}
"#;
        let mod_3d = device
            .create_shader_module(GpuShaderSource::Wgsl(wgsl_3d.into()))
            .expect("parse texture_storage_3d wgsl");
        let pipe_3d = device
            .create_compute_pipeline(&GpuComputePipelineDescriptor {
                label: None,
                module: mod_3d,
                entry_point: "main".into(),
            })
            .expect("create 3d storage compute pipeline");

        // binding a 2d texture to a texture_storage_3d slot must fail cleanly
        let bad_bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::StorageTexture(slice_2d),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Buffer {
                            buffer: meta_buf,
                            offset: 0,
                            size: Some(16),
                        },
                    },
                ],
            })
            .expect("bad bg");
        let mut bad_enc = device.create_command_encoder();
        {
            let mut pass = bad_enc.begin_compute_pass();
            pass.set_pipeline(pipe_3d);
            pass.set_bind_group(0, bad_bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        assert!(
            queue.submit(&[bad_enc.finish()]).is_err(),
            "2d texture bound to texture_storage_3d must error"
        );

        let bg = device
            .create_bind_group(&GpuBindGroupDescriptor {
                label: None,
                entries: vec![
                    GpuBindGroupEntry {
                        binding: 0,
                        resource: GpuBindingResource::StorageTexture(vol_a),
                    },
                    GpuBindGroupEntry {
                        binding: 1,
                        resource: GpuBindingResource::Buffer {
                            buffer: meta_buf,
                            offset: 0,
                            size: Some(16),
                        },
                    },
                ],
            })
            .expect("bg 3d");

        // seed vol_a mip 1 (2x2x2) via buffer-to-texture for 3d mip copy verification
        let mip1_stage = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: 256 * 4,
                usage: GpuBufferUsage::COPY_SRC | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("mip1 stage");
        let mut mip1_bytes = vec![0u8; 256 * 4];
        for z in 0..2usize {
            for y in 0..2usize {
                for x in 0..2usize {
                    let at = (z * 2 + y) * 256 + x * 4;
                    mip1_bytes[at..at + 4].copy_from_slice(&[
                        (x * 80 + 20) as u8,
                        (y * 80 + 30) as u8,
                        (z * 120 + 40) as u8,
                        255,
                    ]);
                }
            }
        }
        queue.write_buffer(mip1_stage, 0, &mip1_bytes).unwrap();

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_compute_pass();
            pass.set_pipeline(pipe_3d);
            pass.set_bind_group(0, bg);
            pass.dispatch_workgroups(1, 1, 1);
        }
        enc.copy_buffer_to_texture_ex(
            mip1_stage,
            GpuTexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: 256,
                rows_per_image: Some(2),
            },
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 1,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 2,
            },
        );
        // 3d -> 3d sub-box copy with non-zero xyz origin across 2 slices
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 0,
                origin: [1, 1, 1],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_b,
                mip_level: 0,
                origin: [0, 0, 2],
            },
            GpuExtent3d {
                width: 3,
                height: 2,
                depth_or_array_layers: 2,
            },
        );
        // 3d -> 3d mip 1 slice copy
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 1,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_b,
                mip_level: 1,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 2,
                height: 2,
                depth_or_array_layers: 2,
            },
        );
        // 3d -> 2d single slice copy (z=3) and 2d -> 3d injection back into vol_b z=0
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 0,
                origin: [0, 0, 3],
            },
            GpuTexelCopyTextureInfo {
                texture: slice_2d,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: slice_2d,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_b,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        // 3d -> 2d-array multi-slice copy (z=1..3 -> layers 0..2), then 2d-array -> 3d (vol_b z=1)
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 0,
                origin: [0, 0, 1],
            },
            GpuTexelCopyTextureInfo {
                texture: arr_2d,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 2,
            },
        );
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: arr_2d,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_b,
                mip_level: 0,
                origin: [0, 0, 1],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
        );
        // overlapping same-texture 3d self-copy: shift z=0..2 forward into z=1..3 on vol_a
        enc.copy_texture_to_texture(
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 0,
                origin: [0, 0, 0],
            },
            GpuTexelCopyTextureInfo {
                texture: vol_a,
                mip_level: 0,
                origin: [0, 0, 1],
            },
            GpuExtent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 2,
            },
        );
        queue
            .submit(&[enc.finish()])
            .expect("submit 3d storage/copy");

        let meta_bytes = device.read_buffer(meta_buf, 0, 16).expect("read meta");
        let meta: Vec<u32> = meta_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        assert_eq!(meta, vec![4, 4, 4, 77]);

        // verify overlapping self-copy preserved slice 0 into slice 1 and original slice 1 into slice 2
        let vol_a_s0 = device.read_texture_subresource(vol_a, 0, 0).unwrap();
        let vol_a_s1 = device.read_texture_subresource(vol_a, 0, 1).unwrap();
        let vol_a_s2 = device.read_texture_subresource(vol_a, 0, 2).unwrap();
        let vol_a_s3 = device.read_texture_subresource(vol_a, 0, 3).unwrap();
        assert_eq!(vol_a_s1, vol_a_s0, "self-copy z=0 -> z=1");
        assert_eq!(&vol_a_s2[0..4], &[15, 10, 85, 255], "self-copy z=1 -> z=2");
        assert_eq!(&vol_a_s3[0..4], &[15, 10, 205, 255], "untouched z=3");

        let mut vol_b_all = Vec::new();
        for z in 0..4 {
            vol_b_all.extend_from_slice(&device.read_texture_subresource(vol_b, 0, z).unwrap());
        }
        // vol_b z=0 came from vol_a z=3 via slice_2d
        assert_eq!(&vol_b_all[0..4], &[15, 10, 205, 255]);
        // vol_b z=2 (0,0) came from vol_a z=1 (1,1)
        let z2_off = 2 * 4 * 4 * 4;
        assert_eq!(&vol_b_all[z2_off..z2_off + 4], &[75, 70, 85, 255]);
        // vol_b z=3 (2,1) came from vol_a z=2 (3,2)
        let z3_off = 3 * 4 * 4 * 4 + (4 + 2) * 4;
        assert_eq!(&vol_b_all[z3_off..z3_off + 4], &[195, 130, 145, 255]);

        let vol_b_mip1_z1 = device.read_texture_subresource(vol_b, 1, 1).unwrap();
        assert_eq!(&vol_b_mip1_z1[0..4], &[20, 30, 160, 255]);

        let slice_2d_px = device.read_texture(slice_2d).unwrap();
        assert_eq!(slice_2d_px, vol_a_s3);

        let arr_l1 = device.read_texture_subresource(arr_2d, 0, 1).unwrap();
        assert_eq!(&arr_l1[0..4], &[15, 10, 145, 255]);

        let mut vol_a_all = Vec::new();
        vol_a_all.extend_from_slice(&vol_a_s0);
        vol_a_all.extend_from_slice(&vol_a_s1);
        vol_a_all.extend_from_slice(&vol_a_s2);
        vol_a_all.extend_from_slice(&vol_a_s3);
        (meta, vol_a_all, vol_b_all, vol_b_mip1_z1, arr_l1)
    }

    #[cfg_attr(debug_assertions, inline(never))]
    fn assert_depth_bias_rasterizer_parity(
        opts: GpuAdapterOptions,
        depth_format: GpuTextureFormat,
    ) -> Vec<u8> {
        let adapter = HostGpu::request_adapter(&opts).expect("gpu adapter");
        let (device, queue) = adapter.request_device().expect("gpu device");
        let w = 8u32;
        let h = 4u32;

        let rt = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("bias-rt".into()),
                width: w,
                height: h,
                format: GpuTextureFormat::Rgba8Unorm,
                usage: GpuTextureUsage::RENDER_ATTACHMENT | GpuTextureUsage::COPY_SRC,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("rt");
        let ds_tex = device
            .create_texture(&GpuTextureDescriptor {
                label: Some("bias-ds".into()),
                width: w,
                height: h,
                format: depth_format,
                usage: GpuTextureUsage::RENDER_ATTACHMENT,
                dimension: GpuTextureDimension::D2,
                sample_count: 1,
            })
            .expect("ds");

        let tri_mod = device
            .create_shader_module(GpuShaderSource::Render(
                GpuRenderProgram::VertexColoredTriangles3d,
            ))
            .expect("tri3d mod");

        // non-finite depth bias fields must fail validation cleanly
        let bad_pipe = device.create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
            label: None,
            module: tri_mod,
            vertex_entry: "vs".into(),
            fragment_entry: "fs".into(),
            targets: vec![GpuColorTargetState::new(
                GpuTextureFormat::Rgba8Unorm,
                GpuBlendState::Replace,
                GpuColorWrite::ALL,
            )],
            topology: GpuPrimitiveTopology::TriangleList,
            depth_stencil: Some(GpuDepthStencilExState {
                depth_bias_slope_scale: f32::NAN,
                ..GpuDepthStencilExState::from_depth(GpuDepthStencilState {
                    format: depth_format,
                    depth_write_enabled: true,
                    depth_compare: GpuCompareFunction::Less,
                })
            }),
            sample_count: 1,
        });
        assert!(bad_pipe.is_err(), "non-finite depth bias must be rejected");

        let mk_pipe = |cmp: GpuCompareFunction,
                       write: bool,
                       bias: i32,
                       slope: f32,
                       clamp: f32|
         -> GpuRenderPipeline {
            device
                .create_render_pipeline_ex(&GpuRenderPipelineExDescriptor {
                    label: None,
                    module: tri_mod,
                    vertex_entry: "vs".into(),
                    fragment_entry: "fs".into(),
                    targets: vec![GpuColorTargetState::new(
                        GpuTextureFormat::Rgba8Unorm,
                        GpuBlendState::Replace,
                        GpuColorWrite::ALL,
                    )],
                    topology: GpuPrimitiveTopology::TriangleList,
                    depth_stencil: Some(GpuDepthStencilExState {
                        depth_bias: bias,
                        depth_bias_slope_scale: slope,
                        depth_bias_clamp: clamp,
                        ..GpuDepthStencilExState::from_depth(GpuDepthStencilState {
                            format: depth_format,
                            depth_write_enabled: write,
                            depth_compare: cmp,
                        })
                    }),
                    sample_count: 1,
                })
                .expect("bias pipe")
        };

        let p_base = mk_pipe(GpuCompareFunction::Always, true, 0, 0.0, 0.0);
        // constant bias: +1000 pushes coplanar z=0.5 behind (Less fails); -1000 pulls in front (Less passes)
        let p_const_pos = mk_pipe(GpuCompareFunction::Less, false, 1000, 0.0, 0.0);
        let p_const_neg = mk_pipe(GpuCompareFunction::Less, false, -1000, 0.0, 0.0);
        // slope bias on sloped quad (dz/dx = 0.05): +2.0 pushes behind; -2.0 pulls in front
        let p_slope_pos = mk_pipe(GpuCompareFunction::Less, false, 0, 2.0, 0.0);
        let p_slope_neg = mk_pipe(GpuCompareFunction::Less, false, 0, -2.0, 0.0);
        // positive clamp caps huge positive bias at +0.05 (so z=0.50 + 0.05 = 0.55 < 0.60 passes Less)
        let p_clamp_pos = mk_pipe(GpuCompareFunction::Less, false, 50_000_000, 0.0, 0.05);
        // negative clamp floors huge negative bias at -0.05 (so z=0.50 - 0.05 = 0.45 > 0.40 fails Less)
        let p_clamp_neg = mk_pipe(GpuCompareFunction::Less, false, -50_000_000, 0.0, -0.05);

        let mut verts: Vec<f32> = Vec::new();
        let mut push_quad = |x0: f32, x1: f32, z0: f32, z1: f32, c: [f32; 4]| {
            let quad = [
                (x0, 1.0, z0),
                (x1, 1.0, z1),
                (x0, -1.0, z0),
                (x1, 1.0, z1),
                (x1, -1.0, z1),
                (x0, -1.0, z0),
            ];
            for (x, y, z) in quad {
                verts.extend_from_slice(&[x, y, z, c[0], c[1], c[2], c[3]]);
            }
        };
        let red = [1.0, 0.0, 0.0, 1.0];
        let green = [0.0, 1.0, 0.0, 1.0];
        let blue = [0.0, 0.0, 1.0, 1.0];
        let yellow = [1.0, 1.0, 0.0, 1.0];

        push_quad(-1.0, -0.5, 0.50, 0.50, red);
        push_quad(-1.0, -0.5, 0.50, 0.50, blue);
        push_quad(-1.0, -0.5, 0.50, 0.50, green);
        push_quad(-0.5, 0.0, 0.40, 0.60, red);
        push_quad(-0.5, 0.0, 0.40, 0.60, blue);
        push_quad(-0.5, 0.0, 0.40, 0.60, green);
        push_quad(0.0, 0.5, 0.60, 0.60, red);
        push_quad(0.0, 0.5, 0.50, 0.50, yellow);
        push_quad(0.5, 1.0, 0.40, 0.40, red);
        push_quad(0.5, 1.0, 0.50, 0.50, blue);

        let mut vb_bytes = Vec::with_capacity(verts.len() * 4);
        for v in &verts {
            vb_bytes.extend_from_slice(&v.to_le_bytes());
        }
        let vb = device
            .create_buffer(&GpuBufferDescriptor {
                label: None,
                size: vb_bytes.len() as u64,
                usage: GpuBufferUsage::VERTEX | GpuBufferUsage::COPY_DST,
                mapped_at_creation: false,
            })
            .expect("vb");
        queue.write_buffer(vb, 0, &vb_bytes).unwrap();

        let mut enc = device.create_command_encoder();
        {
            let mut pass = enc.begin_render_pass_ex(GpuRenderPassDescriptor {
                color_attachments: vec![GpuRenderPassColorAttachment {
                    texture: rt,
                    resolve_target: None,
                    load_op: GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]),
                    store_op: GpuStoreOp::Store,
                }],
                depth_stencil_attachment: Some(GpuRenderPassDepthStencilExAttachment {
                    texture: ds_tex,
                    depth_load_op: GpuDepthLoadOp::Clear(1.0),
                    depth_store_op: GpuStoreOp::Store,
                    stencil_load_op: None,
                    stencil_store_op: None,
                }),
            });
            pass.set_vertex_buffer(vb, 0);
            pass.set_pipeline(p_base);
            pass.draw(6, 0);
            pass.draw(6, 18);
            pass.draw(6, 36);
            pass.draw(6, 48);
            pass.set_pipeline(p_const_pos);
            pass.draw(6, 6);
            pass.set_pipeline(p_const_neg);
            pass.draw(6, 12);
            pass.set_pipeline(p_slope_pos);
            pass.draw(6, 24);
            pass.set_pipeline(p_slope_neg);
            pass.draw(6, 30);
            pass.set_pipeline(p_clamp_pos);
            pass.draw(6, 42);
            pass.set_pipeline(p_clamp_neg);
            pass.draw(6, 54);
        }
        queue.submit(&[enc.finish()]).expect("submit bias pass");

        let px = device.read_texture(rt).expect("read bias rt");
        let at = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * w as usize + x) * 4;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(
            at(0, 1),
            [0, 255, 0, 255],
            "const bias strip ({depth_format:?})"
        );
        assert_eq!(
            at(2, 1),
            [0, 255, 0, 255],
            "slope bias strip ({depth_format:?})"
        );
        assert_eq!(
            at(4, 1),
            [255, 255, 0, 255],
            "pos clamp strip ({depth_format:?})"
        );
        assert_eq!(
            at(6, 1),
            [255, 0, 0, 255],
            "neg clamp strip ({depth_format:?})"
        );
        px
    }

    #[test]
    fn gpu_depth_bias_storage_3d_and_copy_3d_match_across_backends() {
        let sw_3d = assert_storage_texture_3d_and_copy_parity(GpuAdapterOptions::software());
        let sw_d24 = assert_depth_bias_rasterizer_parity(
            GpuAdapterOptions::software(),
            GpuTextureFormat::Depth24PlusStencil8,
        );
        let sw_d32 = assert_depth_bias_rasterizer_parity(
            GpuAdapterOptions::software(),
            GpuTextureFormat::Depth32Float,
        );
        let _ = (&sw_3d, &sw_d24, &sw_d32);
        #[cfg(target_os = "windows")]
        {
            let warp_3d = assert_storage_texture_3d_and_copy_parity(GpuAdapterOptions::warp());
            assert_eq!(sw_3d.0, warp_3d.0, "storage 3d meta sw vs warp");
            assert_eq!(sw_3d.1, warp_3d.1, "storage 3d vol_a self-copy sw vs warp");
            assert_eq!(sw_3d.2, warp_3d.2, "storage 3d vol_b copies sw vs warp");
            assert_eq!(sw_3d.3, warp_3d.3, "storage 3d mip1 copy sw vs warp");
            assert_eq!(sw_3d.4, warp_3d.4, "storage 3d -> 2d array copy sw vs warp");

            let warp_d24 = assert_depth_bias_rasterizer_parity(
                GpuAdapterOptions::warp(),
                GpuTextureFormat::Depth24PlusStencil8,
            );
            assert_eq!(sw_d24, warp_d24, "depth bias d24s8 sw vs warp");

            let warp_d32 = assert_depth_bias_rasterizer_parity(
                GpuAdapterOptions::warp(),
                GpuTextureFormat::Depth32Float,
            );
            assert_eq!(sw_d32, warp_d32, "depth bias d32f sw vs warp");
        }
    }
}
