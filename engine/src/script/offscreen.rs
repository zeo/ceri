// OffscreenCanvas over a canvas element no document holds: its 2d context, exports and image
// bitmaps are the element's, and script sees only the OffscreenCanvas; one that took control of
// a page's canvas sends it each new picture, from whichever runtime it has been handed to

use super::canvas::Bitmap;
use super::object::{JsObject, ObjectClass, ObjectHandle, Property, Slot, new_object};
use super::operations::is_primitive;
use super::realm::{Builder, Native};
use super::*;
use crate::image::Image;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Clone)]
struct Picture {
    image: Option<Arc<Image>>,
    size: (u32, u32),
    tainted: bool,
}

// the way from an OffscreenCanvas to the page's canvas it stands in for
struct Screen {
    // the latest picture, until the page takes it
    arrived: Mutex<Option<Picture>>,
    wake: Option<crate::bridge::Waker>,
}

impl Screen {
    fn arrived(&self) -> MutexGuard<'_, Option<Picture>> {
        self.arrived.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Link {
    screen: Arc<Screen>,
    sent: Option<Arc<Image>>,
    size: (u32, u32),
}

// an OffscreenCanvas on its way to another runtime
pub(super) struct MovedCanvas {
    size: (u32, u32),
    link: Option<Link>,
}

struct Placeholder {
    screen: Arc<Screen>,
    shown: Option<Picture>,
}

#[derive(Default)]
pub(super) struct CanvasLinks {
    // by the element behind each OffscreenCanvas
    linked: HashMap<NodeId, Link>,
    detached: HashSet<NodeId>,
    // the page's canvases that gave up control
    placeholders: HashMap<NodeId, Placeholder>,
}

impl CanvasLinks {
    pub(super) fn is_detached(&self, node: NodeId) -> bool {
        self.detached.contains(&node)
    }

    pub(super) fn is_placeholder(&self, node: NodeId) -> bool {
        self.placeholders.contains_key(&node)
    }

    pub(super) fn is_tainted(&self, node: NodeId) -> bool {
        self.placeholders
            .get(&node)
            .and_then(|placeholder| placeholder.shown.as_ref())
            .is_some_and(|shown| shown.tainted)
    }

    pub(super) fn picture(&self, node: NodeId) -> Option<Arc<Image>> {
        self.placeholders.get(&node)?.shown.as_ref()?.image.clone()
    }

    pub(super) fn pictures(&self) -> impl Iterator<Item = (NodeId, Arc<Image>)> + '_ {
        self.placeholders
            .keys()
            .filter_map(|&node| Some((node, self.picture(node)?)))
    }

    pub(super) fn forget(&mut self, gone: &dyn Fn(NodeId) -> bool) {
        self.linked.retain(|node, _| !gone(*node));
        self.detached.retain(|node| !gone(*node));
        self.placeholders.retain(|node, _| !gone(*node));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum OffscreenMember {
    Constructor,
    Width,
    SetWidth,
    Height,
    SetHeight,
    GetContext,
    ConvertToBlob,
    TransferToImageBitmap,
}

pub(super) struct Offscreen {
    pub(super) element: ElementHandle,
    pub(super) target: u32,
}

pub(super) struct OffscreenInterfaces {
    prototype: ObjectHandle,
}

pub(super) fn create(
    build: &Builder,
    event_target: &ObjectHandle,
    globals: &mut Vec<(&'static str, Value)>,
) -> OffscreenInterfaces {
    let prototype = new_object(JsObject::with_prototype(
        Some(event_target.clone()),
        ObjectClass::Ordinary,
    ));
    for (name, get, set) in [
        ("width", OffscreenMember::Width, OffscreenMember::SetWidth),
        (
            "height",
            OffscreenMember::Height,
            OffscreenMember::SetHeight,
        ),
    ] {
        let getter = build.function(Native::Offscreen(get), &format!("get {name}"), 0);
        let setter = build.function(Native::Offscreen(set), &format!("set {name}"), 1);
        prototype.borrow_mut().define(
            name.to_string(),
            Property {
                slot: Slot::accessor(Some(Value::Object(getter)), Some(Value::Object(setter))),
                enumerable: true,
                writable: false,
                configurable: true,
            },
        );
    }
    for (name, member, length) in [
        ("getContext", OffscreenMember::GetContext, 1),
        ("convertToBlob", OffscreenMember::ConvertToBlob, 0),
        (
            "transferToImageBitmap",
            OffscreenMember::TransferToImageBitmap,
            0,
        ),
    ] {
        let function = build.function(Native::Offscreen(member), name, length);
        prototype
            .borrow_mut()
            .define(name.to_string(), Property::hidden(Value::Object(function)));
    }
    prototype.borrow_mut().define(
        symbol_key!(toStringTag).to_string(),
        Property {
            writable: false,
            ..Property::hidden(Value::String("OffscreenCanvas".into()))
        },
    );
    let constructor = build.constructor(
        Native::Offscreen(OffscreenMember::Constructor),
        "OffscreenCanvas",
        2,
        &prototype,
    );
    globals.push(("OffscreenCanvas", Value::Object(constructor)));
    OffscreenInterfaces { prototype }
}

impl ScriptRuntime {
    // the canvas element behind an OffscreenCanvas
    pub(super) fn offscreen_element(value: &Value) -> Option<ElementHandle> {
        match value {
            Value::Object(object) => match &object.borrow().class {
                ObjectClass::Offscreen(canvas) => Some(canvas.element.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    // canvas.transferControlToOffscreen()
    pub(super) fn transfer_control(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        let refusal = if self.canvas_links.is_placeholder(node) {
            Some("Cannot transfer control from a canvas for more than one time.")
        } else if self.canvas_has_context(node) {
            Some("Cannot transfer control from a canvas that has a rendering context.")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                &format!(
                    "Failed to execute 'transferControlToOffscreen' on 'HTMLCanvasElement': {refusal}"
                ),
            )));
        }
        let size = super::canvas::canvas_size(&self.document.borrow(), node);
        let screen = Arc::new(Screen {
            arrived: Mutex::new(None),
            wake: self.socket_waker(),
        });
        self.canvas_links.placeholders.insert(
            node,
            Placeholder {
                screen: screen.clone(),
                shown: None,
            },
        );
        Ok(self.adopt_canvas(MovedCanvas {
            size,
            link: Some(Link {
                screen,
                sent: None,
                size,
            }),
        }))
    }

    // whether a transfer list may hand the OffscreenCanvas over
    pub(super) fn check_canvas_moves(&mut self, node: NodeId) -> Result<(), ScriptError> {
        if self.canvas_links.is_detached(node) {
            return Err(data_clone_error(
                "An OffscreenCanvas could not be transferred because it was detached.",
            ));
        }
        if self.canvas_has_context(node) {
            return Err(self.throw_value(dom_exception(
                "InvalidStateError",
                "An OffscreenCanvas could not be transferred because it had a rendering context.",
            )));
        }
        Ok(())
    }

    pub(super) fn release_canvas(&mut self, node: NodeId) -> MovedCanvas {
        let mut document = self.document.borrow_mut();
        let size = super::canvas::canvas_size(&document, node);
        for name in ["width", "height"] {
            document.set_attribute(node, name, "0".to_string());
        }
        self.canvas_links.detached.insert(node);
        MovedCanvas {
            size,
            link: self.canvas_links.linked.remove(&node),
        }
    }

    pub(super) fn adopt_canvas(&mut self, canvas: MovedCanvas) -> Value {
        let prototype = self.intrinsics.offscreen.prototype.clone();
        let (node, object) = self.new_offscreen(canvas.size, prototype);
        if let Some(link) = canvas.link {
            self.canvas_links.linked.insert(node, link);
        }
        object
    }

    fn new_offscreen(
        &mut self,
        (width, height): (u32, u32),
        prototype: ObjectHandle,
    ) -> (NodeId, Value) {
        let node = {
            let mut document = self.document.borrow_mut();
            let node = document.create_element("canvas");
            document.set_attribute(node, "width", width.to_string());
            document.set_attribute(node, "height", height.to_string());
            node
        };
        let element = self.node_handle(node);
        let object = self.new_target_with_class(prototype, |target| {
            ObjectClass::Offscreen(Rc::new(Offscreen { element, target }))
        });
        (node, Value::Object(object))
    }

    // sends what was drawn since the last time to the canvases it is for, and shows what
    // arrived for this page's own; the count is of canvases with a new picture
    pub(super) fn present_offscreens(&mut self) -> usize {
        let mut linked = std::mem::take(&mut self.canvas_links.linked);
        for (&node, link) in &mut linked {
            // the page let go of its canvas
            if Arc::strong_count(&link.screen) == 1 {
                continue;
            }
            let image = self.present_canvas(node);
            let size = super::canvas::canvas_size(&self.document.borrow(), node);
            let same = match (&image, &link.sent) {
                (Some(image), Some(sent)) => Arc::ptr_eq(image, sent),
                (None, None) => true,
                _ => false,
            };
            if same && size == link.size {
                continue;
            }
            link.sent.clone_from(&image);
            link.size = size;
            *link.screen.arrived() = Some(Picture {
                image,
                size,
                tainted: self.canvas_is_tainted(node),
            });
            if let Some(wake) = &link.screen.wake {
                wake();
            }
        }
        self.canvas_links.linked = linked;
        let arrived: Vec<_> = self
            .canvas_links
            .placeholders
            .iter_mut()
            .filter_map(|(&node, placeholder)| {
                let picture = placeholder.screen.arrived().take()?;
                let size = picture.size;
                placeholder.shown = Some(picture);
                Some((node, size))
            })
            .collect();
        for &(node, (width, height)) in &arrived {
            if super::canvas::canvas_size(&self.document.borrow(), node) != (width, height) {
                let handle = self.node_handle(node);
                self.set_element_attribute(&handle, "width", width.to_string());
                self.set_element_attribute(&handle, "height", height.to_string());
            }
        }
        arrived.len()
    }

    fn offscreen_size(&mut self, value: Value) -> Result<u32, ScriptError> {
        let number = self.coerce_number(value)?;
        if !number.is_finite() || number < 0.0 || number > f64::from(u32::MAX) {
            return Err(self.type_error(
                "Failed to construct 'OffscreenCanvas': Value is outside the 'unsigned long long' value range.",
            ));
        }
        Ok(number.trunc() as u32)
    }

    pub(super) fn construct_offscreen(
        &mut self,
        arguments: Vec<Value>,
        new_target: Value,
    ) -> Result<Value, ScriptError> {
        let width = arguments.first().cloned().unwrap_or(Value::Undefined);
        let height = arguments.get(1).cloned().unwrap_or(Value::Undefined);
        let width = self.offscreen_size(width)?;
        let height = self.offscreen_size(height)?;
        let prototype = match &new_target {
            Value::Object(_) => self.prototype_from_constructor(&new_target)?,
            _ => self.intrinsics.offscreen.prototype.clone(),
        };
        Ok(self.new_offscreen((width, height), prototype).1)
    }

    pub(super) fn call_offscreen(
        &mut self,
        member: OffscreenMember,
        this: Value,
        arguments: Vec<Value>,
    ) -> Result<Value, ScriptError> {
        if member == OffscreenMember::Constructor {
            return Err(self.type_error("Constructor OffscreenCanvas requires 'new'"));
        }
        let Some(handle) = Self::offscreen_element(&this) else {
            return Err(self.type_error("Illegal invocation"));
        };
        let first = arguments.first().cloned().unwrap_or(Value::Undefined);
        let node = handle.id;
        if self.canvas_links.is_detached(node) {
            let refusal = match member {
                OffscreenMember::GetContext => {
                    "Failed to execute 'getContext' on 'OffscreenCanvas': OffscreenCanvas object is detached"
                }
                OffscreenMember::TransferToImageBitmap => {
                    "Failed to execute 'transferToImageBitmap' on 'OffscreenCanvas': Cannot transfer an ImageBitmap from a detached OffscreenCanvas"
                }
                OffscreenMember::ConvertToBlob => {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'convertToBlob' on 'OffscreenCanvas': OffscreenCanvas object is detached.",
                    ))));
                }
                _ => "",
            };
            if !refusal.is_empty() {
                return Err(self.throw_value(dom_exception("InvalidStateError", refusal)));
            }
        }
        match member {
            OffscreenMember::Width | OffscreenMember::Height => {
                let name = if member == OffscreenMember::Width {
                    "width"
                } else {
                    "height"
                };
                self.canvas_element_member(&handle, name, None)
            }
            OffscreenMember::SetWidth | OffscreenMember::SetHeight => {
                let name = if member == OffscreenMember::SetWidth {
                    "width"
                } else {
                    "height"
                };
                let size = self.offscreen_size(first)?;
                self.document
                    .borrow_mut()
                    .set_attribute(node, name, size.to_string());
                self.reset_canvas(node);
                Ok(Value::Undefined)
            }
            OffscreenMember::GetContext => {
                let kind = self.coerce_string(first)?;
                Ok(match kind.as_str() {
                    "2d" if !self.canvas_has_other_context(node) => {
                        let options = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                        return self.canvas_context_object(this.clone(), node, &options);
                    }
                    "webgl" | "webgl2" => {
                        let options = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                        return self.webgl_get_context(this.clone(), node, &kind, &options);
                    }
                    "webgpu" => {
                        return self.webgpu_get_context(this.clone(), node);
                    }
                    "bitmaprenderer" => {
                        let options = arguments.get(1).cloned().unwrap_or(Value::Undefined);
                        return self.bitmap_renderer(this.clone(), node, &options);
                    }
                    "2d" => Value::Null,
                    _ => {
                        return Err(self.type_error(format!(
                            "Failed to execute 'getContext' on 'OffscreenCanvas': The provided value '{kind}' is not a valid enum value of type OffscreenRenderingContextType."
                        )));
                    }
                })
            }
            OffscreenMember::ConvertToBlob => {
                let options = first;
                let (mut kind, mut quality) = (Value::Undefined, Value::Undefined);
                if !is_primitive(&options) {
                    kind = self.get_property(&options, "type")?;
                    quality = self.get_property(&options, "quality")?;
                }
                let (width, height) = super::canvas::canvas_size(&self.document.borrow(), node);
                if width == 0 || height == 0 {
                    return Ok(Value::Promise(self.rejected_promise_value(dom_exception(
                        "IndexSizeError",
                        "Failed to execute 'convertToBlob' on 'OffscreenCanvas': The size of the OffscreenCanvas is zero.",
                    ))));
                }
                self.canvas_blob(node, kind, quality)
            }
            _ => {
                let (width, height) = super::canvas::canvas_size(&self.document.borrow(), node);
                if width == 0 || height == 0 {
                    return Err(self.throw_value(dom_exception(
                        "InvalidStateError",
                        "Failed to execute 'transferToImageBitmap' on 'OffscreenCanvas': Cannot transfer an ImageBitmap from an OffscreenCanvas with no context or with a size of 0.",
                    )));
                }
                // the bitmap leaves with the ImageBitmap, and the canvas starts over blank
                let bitmap = self
                    .canvas_bitmap(node)
                    .unwrap_or_else(|| Bitmap::new(width, height));
                let tainted = self.source_is_tainted(&this);
                self.reset_canvas(node);
                self.blank_renderer(node);
                Ok(self.image_bitmap_object(bitmap, tainted))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(html: &str) -> ScriptRuntime {
        let document = crate::dom::Document::parse(html).expect("document should parse");
        ScriptRuntime::new(Rc::new(RefCell::new(document)))
    }

    #[test]
    fn offscreen_canvases_receive_their_own_events_and_webgl_notifications() {
        let mut runtime = page("");
        runtime.execute(r#"
            const c = new OffscreenCanvas(2, 2);
            const other = new OffscreenCanvas(1, 1);
            const seen = [c instanceof EventTarget, c.oncontextlost === null];
            c.oncontextlost = function(e) { seen.push(this === c && e.target === c); };
            c.addEventListener("contextlost", () => seen.push("once"), {once: true});
            const removed = () => seen.push("removed");
            c.addEventListener("contextlost", removed);
            c.removeEventListener("contextlost", removed);
            other.dispatchEvent(new Event("contextlost"));
            c.dispatchEvent(new Event("contextlost"));
            c.dispatchEvent(new Event("contextlost"));
            const ext = c.getContext("webgl2").getExtension("WEBGL_lose_context");
            c.addEventListener("webglcontextlost", e => {
                seen.push(e instanceof WebGLContextEvent, e.target === c, e.cancelable, e.statusMessage === "");
                e.preventDefault();
                ext.restoreContext();
            });
            c.addEventListener("webglcontextrestored", e => seen.push(e.type, e.currentTarget === c, e.cancelable));
            ext.loseContext();
            seen.push("queued");
        "#).unwrap();
        runtime.advance_time(10).unwrap();
        assert_eq!(
            runtime.evaluate_script("seen.join()").unwrap(),
            "true,true,true,once,true,queued,true,true,true,true,webglcontextrestored,true,false"
        );
    }

    #[test]
    fn a_canvas_shows_what_is_drawn_after_it_transfers_control() {
        let mut runtime = page(r#"<canvas id="c" width="20" height="10"></canvas>"#);
        runtime
            .execute(
                r##"
                const c = document.getElementById("c");
                const pixel = () => {
                    const probe = new OffscreenCanvas(1, 1).getContext("2d");
                    probe.drawImage(c, 0, 0);
                    return probe.getImageData(0, 0, 1, 1).data.join();
                };
                const attempt = (act) => { try { return String(act()); } catch (error) { return `${error.name}: ${error.message}`; } };
                const off = c.transferControlToOffscreen();
                console.log(off instanceof OffscreenCanvas, off.width, off.height);
                console.log(attempt(() => c.transferControlToOffscreen()));
                console.log(attempt(() => c.getContext("nonsense")));
                console.log(attempt(() => { c.width = 5; }));
                console.log(attempt(() => { c.height = 5; }));
                const drawn = document.createElement("canvas");
                drawn.getContext("2d");
                console.log(attempt(() => drawn.transferControlToOffscreen()));
                const context = off.getContext("2d");
                context.fillStyle = "#c80000";
                context.fillRect(0, 0, 20, 10);
                console.log(pixel());
                "##,
            )
            .expect("transfer");
        runtime.pump().expect("frame");
        runtime
            .execute("console.log(pixel()); off.width = 7; off.height = 3; console.log(c.width);")
            .expect("resize");
        runtime.pump().expect("frame");
        runtime
            .execute("console.log(c.width, c.height, pixel());")
            .expect("read");
        assert_eq!(runtime.pump().expect("nothing new"), 0);
        assert_eq!(
            runtime.logs(),
            [
                "true 20 10",
                "InvalidStateError: Failed to execute 'transferControlToOffscreen' on 'HTMLCanvasElement': Cannot transfer control from a canvas for more than one time.",
                "InvalidStateError: Failed to execute 'getContext' on 'HTMLCanvasElement': Cannot get context from a canvas that has transferred its control to offscreen.",
                "InvalidStateError: Failed to set the 'width' property on 'HTMLCanvasElement': Cannot resize canvas after call to transferControlToOffscreen().",
                "InvalidStateError: Failed to set the 'height' property on 'HTMLCanvasElement': Cannot resize canvas after call to transferControlToOffscreen().",
                "InvalidStateError: Failed to execute 'transferControlToOffscreen' on 'HTMLCanvasElement': Cannot transfer control from a canvas that has a rendering context.",
                "0,0,0,0",
                "200,0,0,255",
                "20",
                "7 3 0,0,0,0",
            ]
        );
    }

    #[test]
    fn a_transferred_offscreen_canvas_leaves_a_detached_one() {
        let mut runtime = page("<p></p>");
        runtime
            .execute(
                r##"
                const attempt = (act) => { try { return String(act()); } catch (error) { return `${error.name}: ${error.message}`; } };
                const off = new OffscreenCanvas(6, 4);
                console.log(attempt(() => structuredClone(off)));
                console.log(attempt(() => structuredClone(off, { transfer: [off, off] })));
                const moved = structuredClone({ a: off, b: [off] }, { transfer: [off] });
                console.log(moved.a === moved.b[0], moved.a instanceof OffscreenCanvas, moved.a.width, moved.a.height, off.width, off.height);
                console.log(attempt(() => off.getContext("2d")));
                console.log(attempt(() => off.transferToImageBitmap()));
                console.log(attempt(() => new OffscreenCanvas(1, 1).getContext("2d").drawImage(off, 0, 0)));
                console.log(attempt(() => structuredClone(off, { transfer: [off] })));
                off.convertToBlob().catch((error) => console.log(error.name));
                off.width = 5;
                console.log(off.width);
                console.log(!!moved.a.getContext("2d"));
                console.log(attempt(() => structuredClone(moved.a, { transfer: [moved.a] })));
                "##,
            )
            .expect("transfers");
        assert_eq!(
            runtime.logs(),
            [
                "DataCloneError: An OffscreenCanvas could not be cloned because it was not transferred.",
                "DataCloneError: OffscreenCanvas at index 1 is a duplicate of an earlier OffscreenCanvas",
                "true true 6 4 0 0",
                "InvalidStateError: Failed to execute 'getContext' on 'OffscreenCanvas': OffscreenCanvas object is detached",
                "InvalidStateError: Failed to execute 'transferToImageBitmap' on 'OffscreenCanvas': Cannot transfer an ImageBitmap from a detached OffscreenCanvas",
                "InvalidStateError: Failed to execute 'drawImage' on 'CanvasRenderingContext2D': The image source is detached.",
                "DataCloneError: An OffscreenCanvas could not be transferred because it was detached.",
                "5",
                "true",
                "InvalidStateError: An OffscreenCanvas could not be transferred because it had a rendering context.",
                "InvalidStateError",
            ]
        );
    }

    #[test]
    fn a_bitmaprenderer_context_shows_the_bitmaps_it_is_given() {
        let mut runtime = page(
            r#"<canvas id="a" width="20" height="10"></canvas><canvas id="b" width="4" height="4"></canvas>"#,
        );
        runtime
            .execute(
                r##"
                const attempt = (act) => { try { return String(act()); } catch (error) { return `${error.name}: ${error.message}`; } };
                const solid = (width, height, color) => {
                    const canvas = new OffscreenCanvas(width, height);
                    const pen = canvas.getContext("2d");
                    pen.fillStyle = color;
                    pen.fillRect(0, 0, width, height);
                    return canvas.transferToImageBitmap();
                };
                const pixel = (source) => {
                    const pen = new OffscreenCanvas(1, 1).getContext("2d");
                    pen.drawImage(source, 0, 0);
                    return pen.getImageData(0, 0, 1, 1).data.join();
                };
                const a = document.getElementById("a");
                const show = a.getContext("bitmaprenderer");
                console.log(String(show), show instanceof ImageBitmapRenderingContext, show.canvas === a, a.getContext("bitmaprenderer") === show);
                console.log(a.getContext("2d"), a.getContext("webgl"), attempt(() => a.transferControlToOffscreen()).split(":")[0]);
                const taken = document.createElement("canvas");
                taken.getContext("2d");
                console.log(taken.getContext("bitmaprenderer"));
                const red = solid(5, 4, "#c80000");
                show.transferFromImageBitmap(red);
                console.log(pixel(a), red.width, a.width);
                console.log(attempt(() => show.transferFromImageBitmap(red)));
                console.log(attempt(() => show.transferFromImageBitmap()));
                console.log(attempt(() => show.transferFromImageBitmap({})));
                console.log(attempt(() => show.transferFromImageBitmap.call({}, null)));
                console.log(pixel(a));
                show.transferFromImageBitmap(null);
                console.log(pixel(a));
                show.transferFromImageBitmap(solid(5, 4, "#00c800"));
                document.getElementById("b").getContext("bitmaprenderer", { alpha: false })
                    .transferFromImageBitmap(solid(2, 2, "rgba(200, 0, 0, 0.5)"));
                const off = new OffscreenCanvas(6, 6);
                off.getContext("bitmaprenderer").transferFromImageBitmap(solid(3, 3, "#0000c8"));
                const first = off.transferToImageBitmap(), second = off.transferToImageBitmap();
                console.log(first.width, pixel(first), second.width, pixel(second));
                "##,
            )
            .expect("bitmaps");
        assert_eq!(
            runtime.logs(),
            [
                "[object ImageBitmapRenderingContext] true true true",
                "null null InvalidStateError",
                "null",
                "200,0,0,255 0 20",
                "InvalidStateError: Failed to execute 'transferFromImageBitmap' on 'ImageBitmapRenderingContext': The input ImageBitmap has been detached",
                "TypeError: Failed to execute 'transferFromImageBitmap' on 'ImageBitmapRenderingContext': 1 argument required, but only 0 present.",
                "TypeError: Failed to execute 'transferFromImageBitmap' on 'ImageBitmapRenderingContext': parameter 1 is not of type 'ImageBitmap'.",
                "TypeError: Illegal invocation",
                "200,0,0,255",
                "0,0,0,0",
                "3 0,0,200,255 3 0,0,0,0",
            ]
        );
        let mut layers: Vec<_> = runtime
            .canvas_layers()
            .iter()
            .map(|layer| {
                let pixel = layer.image.pixels[0];
                (layer.image.width, pixel.red, pixel.green, pixel.alpha)
            })
            .collect();
        layers.sort_unstable();
        assert_eq!(layers, [(2, 100, 0, 255), (5, 0, 200, 255)]);
    }

    #[test]
    fn a_bitmaprenderer_context_lives_as_long_as_its_canvas() {
        let mut runtime = page(r#"<canvas id="a"></canvas>"#);
        runtime
            .execute(
                r##"
                document.getElementById("a").getContext("bitmaprenderer").mark = "kept";
                document.createElement("canvas").getContext("bitmaprenderer");
                "##,
            )
            .expect("contexts");
        runtime.collect_garbage();
        runtime
            .execute(
                r##"console.log(document.getElementById("a").getContext("bitmaprenderer").mark);"##,
            )
            .expect("mark");
        assert_eq!(runtime.logs(), ["kept"]);
        assert_eq!(runtime.bitmap_renderers.len(), 1);
    }

    #[test]
    fn a_context_alone_keeps_drawing_to_the_page() {
        let mut runtime = page(r#"<canvas id="c" width="4" height="4"></canvas>"#);
        runtime
            .execute(
                r#"globalThis.context = document.getElementById("c").transferControlToOffscreen().getContext("2d");"#,
            )
            .expect("transfer");
        runtime.collect_garbage();
        runtime.collect_garbage();
        runtime.pump().expect("frame");
        runtime
            .execute(r##"context.fillStyle = "#00ff00"; context.fillRect(0, 0, 4, 4);"##)
            .expect("draw");
        assert!(runtime.pump().expect("frame") > 0);
        let layers = runtime.canvas_layers();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].image.pixels[5].green, 255);
    }

    #[test]
    fn offscreen_canvases_draw_export_and_hand_off_bitmaps() {
        let document = crate::dom::Document::parse(
            r#"<canvas id="c" width="4" height="4"></canvas><p id="out"></p>"#,
        )
        .expect("document should parse");
        let document = Rc::new(RefCell::new(document));
        let mut runtime = ScriptRuntime::new(document.clone());
        runtime
            .execute(
                r##"
                const seen = [];
                const offscreen = new OffscreenCanvas(4, 2);
                const context = offscreen.getContext("2d");
                seen.push(offscreen instanceof OffscreenCanvas, context.canvas === offscreen, offscreen.width, offscreen.height);
                context.fillStyle = "#ff0000";
                context.fillRect(0, 0, 4, 2);
                const visible = document.getElementById("c").getContext("2d");
                visible.drawImage(offscreen, 0, 0);
                seen.push(Array.from(visible.getImageData(1, 1, 1, 1).data).join());
                const bitmap = offscreen.transferToImageBitmap();
                seen.push(bitmap instanceof ImageBitmap, bitmap.width, Array.from(context.getImageData(0, 0, 1, 1).data).join());
                offscreen.width = 8;
                seen.push(offscreen.width, offscreen.getContext("webgl"));
                try { offscreen.getContext("nope"); } catch (error) { seen.push(error.name); }
                offscreen.convertToBlob({ type: "image/jpeg" }).then((blob) => {
                    seen.push(blob.type, blob.size > 0);
                    return new OffscreenCanvas(0, 1).convertToBlob();
                }).catch((error) => {
                    seen.push(error.name);
                    document.getElementById("out").textContent = seen.join("|");
                });
                "##,
            )
            .expect("script should run");
        runtime.advance_time(1).expect("tasks should run");
        let out = document.borrow().find_element_by_id("out").unwrap();
        assert_eq!(
            document.borrow().element_text_content(out).as_deref(),
            Some(
                "true|true|4|2|255,0,0,255|true|4|0,0,0,0|8||TypeError|image/jpeg|true|IndexSizeError"
            )
        );
    }
}
