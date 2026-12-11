// what the rest of the script runtime sees of webgpu in a build without the feature: no
// navigator.gpu, a null "webgpu" canvas context, and types with no values so their arms in
// the dispatchers compile to nothing

use super::object::ObjectHandle;
use super::realm::Builder;
use super::*;

pub(super) struct WebGpuInterfaces;

impl WebGpuInterfaces {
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
pub(super) enum WebGpuMember {}

impl WebGpuMember {
    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {
        match *self {}
    }
}

pub(super) enum GpuCanvasContextState {}

impl GpuCanvasContextState {
    pub(super) fn trace(self: &Rc<Self>, _tracer: &mut super::heap::Tracer) {
        match **self {}
    }
}

pub(super) type WebGpuHandle = (ObjectHandle, Rc<GpuCanvasContextState>);

#[derive(Clone)]
pub(super) enum WebGpuObject {}

impl WebGpuObject {
    pub(super) fn trace(&self, _tracer: &mut super::heap::Tracer) {
        match *self {}
    }
}

pub(super) fn create(
    _build: &Builder,
    _object_prototype: &ObjectHandle,
    _globals: &mut Vec<(&'static str, Value)>,
) -> WebGpuInterfaces {
    WebGpuInterfaces
}

impl ScriptRuntime {
    pub(super) fn call_webgpu(
        &mut self,
        member: &WebGpuMember,
        _this: Value,
        _arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        match *member {}
    }

    pub(super) fn webgpu_get_context(
        &mut self,
        _canvas: Value,
        _node: NodeId,
    ) -> Result<Value, ScriptError> {
        Ok(Value::Null)
    }

    pub(super) fn has_webgpu_context(&self, _node: NodeId) -> bool {
        false
    }

    pub(super) fn resize_webgpu(&mut self, _node: NodeId) {}

    pub(super) fn webgpu_layers(&self) -> Vec<crate::layout::ImageLayer> {
        Vec::new()
    }

    pub(super) fn webgpu_image(&self, _node: NodeId) -> Option<crate::image::Image> {
        None
    }

    pub(super) fn forget_webgpu(&mut self, _gone: &dyn Fn(NodeId) -> bool) {}
}
