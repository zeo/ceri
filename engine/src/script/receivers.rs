// which interface the functions that read nothing of the object they are called on belong to, as
// they refuse any other object like the rest do

use super::object::ObjectHandle;
use super::operations::is_primitive;
use super::realm::{Intrinsics, Native};
use super::*;

type Pick = for<'a> fn(&'a Intrinsics) -> Option<&'a ObjectHandle>;

enum Receiver {
    // an object with this prototype somewhere up its chain
    Inherits(Pick),
    // the one object of its interface in a window
    Only(Pick),
}

impl Native {
    fn receiver(&self) -> Option<Receiver> {
        use super::encoding::CodecMethod as Codec;
        use super::filesystem::FileMember as File;
        use super::fontfaces::FontMember as Font;
        use super::geometry::WindowMethod as Window;
        use super::geometry_values::ShapeMember as Shape;
        use super::markup::MarkupMember as Markup;
        use super::navigator_apis::NavFunction as Nav;
        use super::perf_observers::ObserverMember as Observer;
        use super::streams::StreamFunction as Stream;
        #[cfg(feature = "webgpu")]
        use super::webgpu::WebGpuMember as Gpu;
        use Receiver::{Inherits, Only};
        Some(match self {
            Self::Shape(member) => match member {
                Shape::Top | Shape::Right | Shape::Bottom | Shape::Left | Shape::RectToJson => {
                    Inherits(|realm| Some(&realm.shapes.rect_read_only))
                }
                Shape::PointToJson => Inherits(|realm| Some(&realm.shapes.point_read_only)),
                Shape::QuadBounds | Shape::QuadToJson => Inherits(|realm| Some(&realm.shapes.quad)),
                _ => return None,
            },
            Self::Matrix(super::matrices::MatrixMember::PointTransform) => {
                Inherits(|realm| Some(&realm.shapes.point_read_only))
            }
            Self::Font(
                Font::Delete
                | Font::Clear
                | Font::Has
                | Font::ForEach
                | Font::Values
                | Font::Size
                | Font::Ready
                | Font::SetStatus
                | Font::SetLoad,
            ) => Inherits(|realm| Some(&realm.font_faces.set)),
            Self::Codec(Codec::Encode | Codec::EncoderEncoding) => {
                Inherits(|realm| Some(&realm.text_encoder_prototype))
            }
            Self::Cssom(super::cssom::CssomMember::Nothing) => {
                Inherits(|realm| Some(&realm.cssom.sheet))
            }
            Self::Stream(function) => match **function {
                Stream::StrategySize => Inherits(|realm| Some(&realm.streams.count_strategy)),
                Stream::ByteSize => Inherits(|realm| Some(&realm.streams.byte_strategy)),
                _ => return None,
            },
            Self::FileSystem(File::StreamMode) => {
                Inherits(|realm| Some(&realm.file_system.writable))
            }
            Self::FileSystem(File::Root) => Only(|realm| Some(&realm.navigator_apis.storage)),
            Self::TextTrack(super::media::TextTrackMember::CueAsHtml) => {
                Inherits(|realm| Some(&realm.text_tracks.vtt_cue))
            }
            Self::PerfObserver(
                Observer::ReportingObserve
                | Observer::ReportingDisconnect
                | Observer::ReportingTakeRecords,
            ) => Inherits(|realm| Some(&realm.perf_observers.reporting)),
            Self::AnimEffect(super::animations::EffectMember::TimelineTime) => {
                Only(|realm| Some(&realm.animations.timeline))
            }
            Self::Highlight(super::highlights::HighlightMember::FromPoint) => {
                Only(|realm| Some(&realm.highlights.registry))
            }
            #[cfg(feature = "webgpu")]
            Self::WebGpu(Gpu::GpuRequestAdapter | Gpu::GpuGetPreferredCanvasFormat) => {
                Only(|realm| Some(&realm.webgpu.gpu_instance))
            }
            Self::Markup(
                Markup::CreateHtmlDocument
                | Markup::CreateDocument
                | Markup::CreateDocumentType
                | Markup::HasFeature,
            ) => Inherits(|realm| realm.hosts.get("DOMImplementation")),
            Self::Window(Window::VisualViewport(_)) => {
                Inherits(|realm| realm.hosts.get("VisualViewport"))
            }
            Self::Window(Window::OrientationLock | Window::OrientationUnlock) => {
                Inherits(|realm| realm.hosts.get("ScreenOrientation"))
            }
            Self::Nav(function) => match &**function {
                Nav::PermissionsQuery => Only(|realm| Some(&realm.navigator_apis.permissions)),
                Nav::StorageEstimate | Nav::StoragePersisted => {
                    Only(|realm| Some(&realm.navigator_apis.storage))
                }
                Nav::LocksRequest | Nav::LocksQuery => {
                    Only(|realm| Some(&realm.navigator_apis.locks))
                }
                Nav::HasBeenActive | Nav::IsActive => {
                    Only(|realm| Some(&realm.navigator_apis.user_activation))
                }
                Nav::Connection(_) => Inherits(|realm| Some(&realm.navigator_apis.connection)),
                Nav::NoPlugins { mimes: false, .. } => {
                    Only(|realm| Some(&realm.navigator_apis.plugins))
                }
                Nav::NoPlugins { mimes: true, .. } => {
                    Only(|realm| Some(&realm.navigator_apis.mime_types))
                }
                Nav::EnumerateDevices
                | Nav::GetUserMedia
                | Nav::GetDisplayMedia
                | Nav::SupportedConstraints => {
                    Inherits(|realm| Some(&realm.navigator_apis.media_devices))
                }
                Nav::RegisterWorker | Nav::GetRegistration | Nav::GetRegistrations => {
                    Inherits(|realm| Some(&realm.navigator_apis.service_workers))
                }
                Nav::PostTask | Nav::Yield => {
                    Inherits(|realm| Some(&realm.navigator_apis.scheduler))
                }
                Nav::BarVisible => Inherits(|realm| Some(&realm.navigator_apis.bar)),
                _ => return None,
            },
            _ => return None,
        })
    }

    // whether a wrong receiver comes back as a rejected promise
    fn answers_later(&self) -> bool {
        use super::fontfaces::FontMember as Font;
        use super::geometry::WindowMethod as Window;
        use super::navigator_apis::NavFunction as Nav;
        match self {
            Self::Font(Font::Ready | Font::SetLoad)
            | Self::Window(Window::OrientationLock)
            | Self::FileSystem(super::filesystem::FileMember::Root) => true,
            #[cfg(feature = "webgpu")]
            Self::WebGpu(super::webgpu::WebGpuMember::GpuRequestAdapter) => true,
            Self::Nav(function) => !matches!(
                **function,
                Nav::HasBeenActive
                    | Nav::IsActive
                    | Nav::NoPlugins { .. }
                    | Nav::SupportedConstraints
                    | Nav::BarVisible
                    | Nav::Connection(_)
            ),
            _ => false,
        }
    }
}

impl ScriptRuntime {
    // what a function answers when called on an object that is not of its interface
    pub(super) fn wrong_receiver(
        &mut self,
        native: &Native,
        this: &Value,
    ) -> Option<Result<Value, ScriptError>> {
        let receiver = native.receiver()?;
        let this = this.resolve();
        let genuine = match receiver {
            Receiver::Only(pick) => {
                matches!(&this, Value::Object(object) if self.is_any_realms(object, pick))
            }
            Receiver::Inherits(_) if is_primitive(&this) => false,
            Receiver::Inherits(pick) => {
                let mut prototype = self.prototype_of(&this);
                let mut found = false;
                while let Some(current) = prototype.filter(|_| !found) {
                    found = self.is_any_realms(&current, pick);
                    prototype = current.borrow().prototype.clone();
                }
                found
            }
        };
        (!genuine).then(|| match native.answers_later() {
            true => Ok(Value::Promise(self.rejected_promise("Illegal invocation"))),
            false => Err(self.type_error("Illegal invocation")),
        })
    }
}
