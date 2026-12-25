// what the rest of the script runtime sees of media streams and recording in a build without
// the media feature: no stream or recorder globals and no canvas capture

use super::object::ObjectHandle;
use super::realm::Builder;
use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaRecorderMember {}

impl MediaRecorderMember {
    pub(super) fn is_constructor(self) -> bool {
        match self {}
    }
}

pub(super) struct MediaRecorderInterfaces;

impl MediaRecorderInterfaces {
    pub(super) fn collect_roots(&self, _out: &mut Vec<ObjectHandle>) {}

    pub(super) fn matching_prototype(
        &self,
        _proto: &ObjectHandle,
        _other: &Self,
    ) -> Option<ObjectHandle> {
        None
    }
}

#[derive(Default)]
pub(super) struct MediaRecorderRuntimeState {}

impl MediaRecorderRuntimeState {
    pub(super) fn is_idle(&self) -> bool {
        true
    }

    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {}
}

pub(super) fn create(
    _build: &Builder,
    _event_target_prototype: &ObjectHandle,
    _event_prototype: &ObjectHandle,
    _globals: &mut Vec<(&'static str, Value)>,
) -> MediaRecorderInterfaces {
    MediaRecorderInterfaces
}

impl ScriptRuntime {
    pub(super) fn prune_media_recorder(&mut self) {}

    pub(super) fn recorder_wake(&self, _frame_interval: u64) -> Option<u64> {
        None
    }

    pub(super) fn pump_media_recorders(&mut self, _delta_ms: u64) -> Result<(), ScriptError> {
        Ok(())
    }

    pub(super) fn construct_media_recorder(
        &mut self,
        member: MediaRecorderMember,
        _arguments: Vec<Value>,
        _new_target: Value,
    ) -> Result<Value, ScriptError> {
        match member {}
    }

    pub(super) fn call_media_recorder(
        &mut self,
        member: MediaRecorderMember,
        _this: Value,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match member {}
    }
}
