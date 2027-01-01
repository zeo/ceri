// a build that leaves a web api out keeps host code only that api reached, which the linker
// drops from the executable
#![cfg_attr(
    not(all(feature = "webgpu", feature = "media", feature = "webcodecs")),
    allow(dead_code, unused_imports)
)]

mod activity;
pub mod assets;
#[cfg(target_os = "linux")]
pub mod atspi;
pub mod autostart;
mod awake;
pub mod launch;
pub mod nsaccessibility;

#[cfg(feature = "media")]
mod audio;
#[cfg(all(windows, feature = "media"))]
mod cameras;
#[cfg(all(windows, feature = "media"))]
pub mod capture;
mod chromium;
mod commands;
pub mod crash;
mod custom;
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod dbus;
mod deep_link;
mod desktop;
mod dev;
mod dialog;
pub mod dirs;
mod files;
mod fonts;
mod gamepads;
mod http;
mod instance;
#[cfg(windows)]
mod media_controls;
mod menu;
#[cfg(all(windows, feature = "media"))]
mod microphones;
mod notification;
#[cfg(target_os = "macos")]
mod objc;
pub mod opener;
pub mod print;
pub mod renderer;
pub mod sandbox;
mod shortcut;
#[doc(hidden)]
pub mod signature;
mod taskbar;
mod tray;
mod update;
#[cfg(feature = "media")]
mod video;

pub use activity::{Activity, ActivityMonitor};
pub use ceri_engine::{
    APP_ORIGIN, AccessibilityDiff, AnalyserTap, AudioDecoderConfig, AudioDecoderQueue,
    AudioDecoderSupport, AudioEncoderConfig, AudioEncoderHost, AudioEncoderSupport, AudioGraph,
    AudioGraphNode, AudioSampleFormat, BiquadFilter, BiquadFilterType, BiquadParams, Capabilities,
    CodecCapabilities, CodecCapabilityDetail, CodecCapabilityMatrix, CommandCall, CommandError,
    DecodedAudioData, DecodedImageFrame, DecodedVideoFrame, DecoderQueueMetrics, DecoderQueueState,
    EncodedAudioChunk, EncodedAudioPacket, EncodedChunkKind, EncodedVideoChunk, EncodedVideoPacket,
    EncoderQueueMetrics, EncoderQueueState, ExternalRequest, GainStage, GpuAdapter, GpuAdapterInfo,
    GpuAdapterOptions, GpuAddressMode, GpuBackendKind, GpuBindGroup, GpuBindGroupDescriptor,
    GpuBindGroupEntry, GpuBindingResource, GpuBlendState, GpuBuffer, GpuBufferDescriptor,
    GpuBufferUsage, GpuCommandBuffer, GpuCommandEncoder, GpuCompareFunction, GpuComputePass,
    GpuComputePipeline, GpuComputePipelineDescriptor, GpuDepthLoadOp, GpuDepthStencilState,
    GpuDevice, GpuFilterMode, GpuIndexFormat, GpuLimits, GpuLinuxSurfaceCaps, GpuLoadOp,
    GpuPowerPreference, GpuPrimitiveTopology, GpuQueue, GpuRenderPass,
    GpuRenderPassColorAttachment, GpuRenderPassDepthStencilAttachment, GpuRenderPipeline,
    GpuRenderPipelineDescriptor, GpuRenderProgram, GpuSampler, GpuSamplerDescriptor,
    GpuShaderModule, GpuShaderSource, GpuStoreOp, GpuTexture, GpuTextureDescriptor,
    GpuTextureDimension, GpuTextureFormat, GpuTextureUsage, Grant, HardwareAcceleration, HostGpu,
    HostImageDecoder, ImageDecodeOptions, ImageDecoderConfig, ImageTrackInfo, LiveAnnouncement,
    LivePoliteness, MediaCodec, MediaEncoder, Monitor, NativeHandle, PrintDocument, PrintOptions,
    PrintPage, PrintProvider, ResourceResponse, VideoDecoderConfig, VideoDecoderQueue,
    VideoDecoderSupport, VideoEncodeOptions, VideoEncoderConfig, VideoEncoderHost,
    VideoEncoderSupport, WindowAction, WindowConfig, WindowControl, WindowState,
    diff_accessibility_snapshots, png_from_rgba,
};
#[cfg(feature = "media")]
pub use custom::with_desktop_media;
pub use custom::{App, AppHandle, has_font, run, system_font_set};
pub use desktop::{DesktopTimeZone, user_locale};
pub use dialog::{FileDialog, FileFilter, MessageButtons, MessageDialog, MessageLevel};
pub use files::FileScope;
pub use print::PdfPrintProvider;
pub use shortcut::{GlobalShortcuts, ShortcutState};
pub use taskbar::Progress;
pub use tray::{MenuItem, Tray, TrayConfig, TrayEvent};
pub use update::{Update, Updater};

// warms hardware video decoding on a background thread when an app knows a window will play
// video, keeping tray-only and non-video apps free of gpu and media libraries
pub fn warm_video() {
    #[cfg(feature = "media")]
    video::warm_gpu();
}

#[doc(hidden)]
pub mod __command {
    pub use crate::commands::{Answer, AnswerResult, AnswerValue, Arguments};
}

// a handler for App::json_command over named arguments, read by their camelCase names from
// the object a page passes, as a Tauri command reads them; the body answers with a value or a
// Result whose error is a CommandError or a message, and |call, ...| also hands it the call
#[macro_export]
macro_rules! command {
    (|| $body:expr) => {
        $crate::command!(|_call| $body)
    };
    (|$($argument:ident : $kind:ty),+ $(,)?| $body:expr) => {
        $crate::command!(|_call, $($argument: $kind),+| $body)
    };
    (|$call:ident $(, $argument:ident : $kind:ty)* $(,)?| $body:expr) => {
        move |$call: &$crate::CommandCall| -> ::std::result::Result<::std::string::String, $crate::CommandError> {
            #[allow(unused_imports)]
            use $crate::__command::{AnswerResult as _, AnswerValue as _};
            #[allow(unused_mut, unused_variables)]
            let mut arguments = $crate::__command::Arguments::of($call)?;
            $(let $argument: $kind = arguments.take(stringify!($argument))?;)*
            $crate::__command::Answer($body).answer()
        }
    };
}

// the files ceri_build::embed compiled into this crate, for App::assets
#[macro_export]
macro_rules! embedded_assets {
    () => {{
        const FILES: $crate::assets::EmbeddedAssets =
            include!(concat!(env!("OUT_DIR"), "/ceri-assets.rs"));
        FILES
    }};
}
