// what the rest of the script runtime sees of web audio in a build without the media feature:
// no audio globals, and types with no values so their arms in the dispatchers compile to nothing

use super::object::ObjectHandle;
use super::realm::Builder;
use super::*;
use crate::audio::AudioDevice;
use crate::bridge::Waker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioClass {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AudioMember {}

pub(super) struct AudioInterfaces;

pub(super) fn create(
    _build: &Builder,
    _event_target: &ObjectHandle,
    _object_prototype: &ObjectHandle,
    _message_port: &ObjectHandle,
    _globals: &mut Vec<(&'static str, Value)>,
) -> AudioInterfaces {
    AudioInterfaces
}

pub(super) fn class_name(class: AudioClass) -> &'static str {
    match class {}
}

#[derive(Default)]
pub(super) struct AudioState {}

impl AudioState {
    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {}

    pub(super) fn set_host_muted(&mut self, _muted: bool) {}

    pub(super) fn is_playing_audio(&self) -> bool {
        false
    }
}

impl ScriptRuntime {
    pub(crate) fn set_audio(
        &mut self,
        _device: Option<Rc<dyn AudioDevice>>,
        _waker: Option<Waker>,
    ) {
    }

    pub fn set_audio_device(&mut self, _device: Option<Rc<dyn AudioDevice>>) {}

    pub(super) fn call_audio_worklet_port_post(
        &mut self,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Undefined)
    }

    pub(super) fn prune_audio(&mut self) {}

    pub(super) fn construct_audio(
        &mut self,
        class: AudioClass,
        _arguments: Vec<Value>,
        _new_target: Value,
    ) -> Result<Value, ScriptError> {
        match class {}
    }

    pub(super) fn is_audio_buffer(&self, _value: &Value) -> bool {
        false
    }

    pub(super) fn deliver_audio_event(
        &mut self,
        _id: u32,
        _name: &'static str,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Undefined)
    }

    pub(super) fn pump_audio(&mut self) -> Result<usize, ScriptError> {
        Ok(0)
    }

    pub(super) fn call_audio(
        &mut self,
        member: AudioMember,
        _this: Value,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match member {}
    }
}
