// without the media feature no microphone or camera is reached

use super::*;

pub(super) fn constraints() -> BTreeSet<&'static str> {
    BTreeSet::new()
}

#[derive(Default)]
pub(super) struct UserMedia {}

impl UserMedia {
    pub(super) fn is_idle(&self) -> bool {
        true
    }

    pub(super) fn trace(&self, _tracer: &mut heap::Tracer) {}
}

impl ScriptRuntime {
    pub(super) fn microphone_permission(&self) -> &'static str {
        "denied"
    }

    pub(super) fn camera_permission(&self) -> &'static str {
        "denied"
    }

    pub(super) fn list_devices(&mut self) -> Option<PromiseHandle> {
        None
    }

    pub(super) fn open_devices(
        &mut self,
        _audio: &Value,
        _video: &Value,
    ) -> Result<PromiseHandle, ScriptError> {
        let error = dom_exception("NotAllowedError", "Permission denied");
        Ok(self.rejected_promise_value(error))
    }

    pub(super) fn pump_user_media(&mut self) -> Result<(), ScriptError> {
        Ok(())
    }
}
