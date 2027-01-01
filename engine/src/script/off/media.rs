// what the rest of the script runtime sees of media elements in a build without the media
// feature: audio and video elements are plain elements that load and play nothing

use super::object::ObjectHandle;
use super::realm::Builder;
use super::*;
use crate::image::Image;
use crate::layout::ImageLayer;
use crate::video::{MediaDecoder, MediaEncoder, VideoSurface};

pub(super) type Codecs = (Option<Arc<dyn MediaDecoder>>, Option<Arc<dyn MediaEncoder>>);

#[derive(Default)]
pub(super) struct MediaState {}

impl MediaState {
    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {}

    pub(super) fn nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::empty()
    }

    pub(super) fn take_reap_detached(
        &mut self,
        _candidates: &[NodeId],
        _document: &Document,
    ) -> bool {
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TextTrackMember {}

pub(super) struct TextTrackInterfaces;

#[derive(Clone, Debug)]
pub(super) enum Cue {}

pub(super) fn create_text_tracks(
    _build: &Builder,
    _event_target: &ObjectHandle,
    _object_prototype: &ObjectHandle,
    _globals: &mut Vec<(&'static str, Value)>,
) -> TextTrackInterfaces {
    TextTrackInterfaces
}

pub(super) mod picture_in_picture {
    #[derive(Default)]
    pub(in crate::script) struct PictureInPicture;

    impl PictureInPicture {
        pub(in crate::script) fn trace(&self, _: &mut super::super::heap::Tracer) {}
    }
}

impl ScriptRuntime {
    pub(super) fn can_play_type(&self, _mime: &str) -> &'static str {
        ""
    }

    pub(super) fn stream_type_supported(&self, _mime: &str) -> bool {
        false
    }

    pub(crate) fn set_media_decoder(
        &mut self,
        _decoder: Option<Arc<dyn MediaDecoder>>,
        _waker: Option<crate::bridge::Waker>,
    ) {
    }

    pub fn set_media_encoder(&mut self, _encoder: Option<Arc<dyn MediaEncoder>>) {}

    pub(super) fn media_codecs(&self) -> Codecs {
        (None, None)
    }

    pub(super) fn construct_audio_element(
        &mut self,
        _arguments: &[Value],
    ) -> Result<Value, ScriptError> {
        Err(self.type_error("Audio is not available in this build"))
    }

    pub(super) fn forget_media(&mut self, _gone: impl Fn(NodeId) -> bool) {}

    pub(super) fn plays_stream(&self, _node: NodeId) -> bool {
        false
    }

    pub(super) fn media_unreadable(&self, _node: NodeId) -> bool {
        false
    }

    pub(super) fn is_media_element(&self, _node: NodeId) -> bool {
        false
    }

    pub(crate) fn media_wake(&self, _: u64) -> Option<u64> {
        None
    }

    pub(super) fn plays_on(&self) -> bool {
        self.audio.is_playing_audio()
    }

    pub(super) fn hold_media(&mut self) {}

    pub(super) fn media_has_active_audio(&self) -> bool {
        false
    }

    pub(super) fn audible_media(&self) -> Vec<NodeId> {
        Vec::new()
    }

    pub(super) fn media_moment(&self, _node: NodeId) -> Option<media_session::MediaMoment> {
        None
    }

    pub(super) fn steer_media(&mut self, _node: NodeId, _play: bool) {}

    pub(super) fn move_media(&mut self, _node: NodeId, _time: f64) {}

    pub(super) fn sync_media_mute(&mut self) {}

    pub(crate) fn allow_picture_in_picture(&mut self, _allowed: bool) {}

    pub(super) fn picture_in_picture_enabled(&self) -> bool {
        false
    }

    pub(crate) fn picture_in_picture_element(&self) -> Option<NodeId> {
        None
    }

    pub(super) fn picture_in_picture_size(&mut self, _: &Value) -> Result<(u32, u32), ScriptError> {
        Err(self.type_error("Illegal invocation"))
    }

    pub(crate) fn leave_picture_in_picture(&mut self) -> Result<bool, ScriptError> {
        Ok(false)
    }

    pub(super) fn exit_picture_in_picture(&mut self) -> Result<Value, ScriptError> {
        Ok(Value::Promise(self.rejected_promise(
            "There is no Picture-in-Picture element in this document.",
        )))
    }

    pub(super) fn picture_in_picture_ended(&self) -> bool {
        false
    }

    pub(crate) fn picture_in_picture_action(
        &mut self,
        _: crate::video::PictureInPictureAction,
    ) -> Result<bool, ScriptError> {
        Ok(false)
    }

    pub(crate) fn picture_in_picture_frame(
        &mut self,
    ) -> Option<crate::video::PictureInPictureFrame> {
        None
    }

    pub(crate) fn video_layers(&self) -> Vec<ImageLayer> {
        Vec::new()
    }

    pub(super) fn video_layer(&self, _node: NodeId) -> Option<ImageLayer> {
        None
    }

    pub(crate) fn video_size(&self, _node: NodeId) -> (u32, u32) {
        (0, 0)
    }

    pub(crate) fn natural_video(&self, node: NodeId) -> crate::image::Natural {
        crate::image::Natural {
            ratio: None,
            ..crate::image::Natural::of(self.video_size(node))
        }
    }

    pub(crate) fn video_content(&self, _node: NodeId) -> Option<Arc<Image>> {
        None
    }

    pub(crate) fn video_surface(&self, _node: NodeId) -> Option<Arc<dyn VideoSurface>> {
        None
    }

    pub(crate) fn mark_planes(&self, _planes: &[crate::paint::Plane]) {}

    pub(super) fn deliver_media_cue(
        &mut self,
        _node: NodeId,
        _generation: u64,
        cue: Cue,
    ) -> Result<Value, ScriptError> {
        match cue {}
    }

    pub(super) fn load_media_if_referenced(&mut self, _node: NodeId) {}

    pub(super) fn load_media(&mut self, _node: NodeId) {}

    pub(super) fn start_track_load(&mut self, _node: NodeId) {}

    pub(super) fn track_src_changed(&mut self, _node: NodeId) {}

    pub(super) fn deliver_track_load(&mut self, _node: NodeId) -> Result<Value, ScriptError> {
        Ok(Value::Undefined)
    }

    pub(super) fn deliver_media_load(
        &mut self,
        _node: NodeId,
        _generation: u64,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Undefined)
    }

    pub(super) fn media_answered(
        &mut self,
        _node: NodeId,
        _generation: u64,
        _answer: PromiseOutcome,
    ) {
    }

    pub(super) fn pump_media(&mut self) -> usize {
        0
    }

    pub(super) fn media_member(
        &mut self,
        _node: NodeId,
        _name: &str,
        _access: interfaces::Access,
        _arguments: &[Value],
    ) -> Result<Option<Value>, ScriptError> {
        Ok(None)
    }

    pub(super) fn construct_vtt_cue(
        &mut self,
        _arguments: Vec<Value>,
        _new_target: Value,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Undefined)
    }

    pub(super) fn call_text_track(
        &mut self,
        member: TextTrackMember,
        _this: Value,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match member {}
    }
}
