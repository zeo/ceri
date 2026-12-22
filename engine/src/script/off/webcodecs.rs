// what the rest of the script runtime sees of webcodecs in a build without the feature: no
// codec globals, and types with no values so their arms in the dispatchers compile to nothing

use super::object::ObjectHandle;
use super::realm::Builder;
use super::*;

pub(super) struct WebCodecsInterfaces;

impl WebCodecsInterfaces {
    pub(super) fn collect_roots(&self, _out: &mut Vec<ObjectHandle>) {}

    pub(super) fn matching_prototype(
        &self,
        _proto: &ObjectHandle,
        _other: &Self,
    ) -> Option<ObjectHandle> {
        None
    }
}

#[derive(Clone)]
pub(super) enum WebCodecsMember {}

impl WebCodecsMember {
    pub(super) fn is_constructor(&self) -> bool {
        match *self {}
    }
}

#[derive(Clone)]
pub(super) enum WebCodecsObject {}

impl WebCodecsObject {
    pub(super) fn event_target_id(&self) -> Option<u32> {
        match *self {}
    }

    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {
        match *self {}
    }
}

pub(super) fn create(
    _build: &Builder,
    _object_prototype: &ObjectHandle,
    _event_target_prototype: &ObjectHandle,
    _globals: &mut Vec<(&'static str, Value)>,
) -> WebCodecsInterfaces {
    WebCodecsInterfaces
}

impl ScriptRuntime {
    // no value is a VideoFrame here, so a canvas never draws one
    pub(super) fn video_frame_rgba(
        &self,
        _value: &Value,
    ) -> Result<Option<super::canvas::FramePicture>, ()> {
        Ok(None)
    }

    pub(super) fn codec_wake(&self) -> Option<u64> {
        None
    }

    pub(super) fn pump_codecs(&mut self) -> Result<(), ScriptError> {
        Ok(())
    }

    pub(super) fn construct_webcodecs(
        &mut self,
        member: &WebCodecsMember,
        _arguments: Vec<Value>,
        _new_target: Value,
    ) -> Result<Value, ScriptError> {
        match *member {}
    }

    pub(super) fn call_webcodecs(
        &mut self,
        member: &WebCodecsMember,
        _this: Value,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match *member {}
    }
}
