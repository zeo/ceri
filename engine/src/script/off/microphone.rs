// without the media feature no microphone is reached

use super::*;

pub(super) const CONSTRAINTS: &[&str] = &[];

#[derive(Default)]
pub(super) struct MicrophoneState {}

impl MicrophoneState {
    pub(super) fn trace(&self, _tracer: &mut heap::Tracer) {}
}

impl ScriptRuntime {
    pub(super) fn microphone_permission(&self) -> &'static str {
        "denied"
    }

    pub(super) fn list_microphones(&mut self) -> Option<PromiseHandle> {
        None
    }

    pub(super) fn open_microphone(
        &mut self,
        _audio: &Value,
    ) -> Result<Option<PromiseHandle>, ScriptError> {
        Ok(None)
    }

    pub(super) fn pump_microphones(&mut self) -> Result<(), ScriptError> {
        Ok(())
    }
}
