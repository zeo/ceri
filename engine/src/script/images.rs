// img elements loading their source the way a browser does: a request starts when src is set
// or an element with one arrives, and its outcome is reported from a task as load or error

use super::realm::Native;
use super::*;
use crate::dom::Namespace;
use crate::image::Image;

pub(crate) type ImageCache = RefCell<HashMap<String, Option<Arc<Image>>>>;

#[derive(Default)]
pub(super) struct ImageLoad {
    generation: u64,
    // the resolved source, None when src is missing or names nothing usable
    url: Option<String>,
    natural: Option<(u32, u32)>,
    pending: bool,
    waiters: Vec<PromiseHandle>,
}

impl ImageLoad {
    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for waiter in &self.waiters {
            tracer.trace_promise(waiter);
        }
    }
}

// the key layout and script both cache a decoded image reference under
pub(crate) fn image_key(base: &AppUrl, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.get(..5).is_some_and(|scheme| {
        scheme.eq_ignore_ascii_case("data:") || scheme.eq_ignore_ascii_case("blob:")
    }) {
        return Some(reference.to_string());
    }
    base.resolve(reference).ok().map(|url| url.to_string())
}

fn decode_failure() -> Value {
    dom_exception("EncodingError", "The source image cannot be decoded.")
}

impl ScriptRuntime {
    pub(crate) fn image_cache(&self) -> &ImageCache {
        &self.images
    }

    // the type and bytes behind a url createObjectURL made, until it is revoked
    pub(crate) fn object_url(&self, url: &str) -> Option<(String, Vec<u8>)> {
        self.object_urls.get(url).cloned()
    }

    pub(crate) fn load_document_images(&mut self) {
        let root = self.document_node();
        self.load_images_in(root);
    }

    // starts a load for every img, audio and video with a source in a tree that just came
    // into being
    pub(super) fn load_images_in(&mut self, root: NodeId) {
        let (image_nodes, media_nodes) = {
            let document = self.document.borrow();
            let mut image_nodes = Vec::new();
            let mut media_nodes = Vec::new();
            let mut visit = |node: NodeId| {
                if let Some(el) = document.element(node)
                    && el.namespace == Namespace::Html
                {
                    if el.name == "img" && document.attribute(node, "src").is_some() {
                        image_nodes.push(node);
                    } else if matches!(el.name.as_str(), "audio" | "video") {
                        media_nodes.push(node);
                    }
                }
            };
            visit(root);
            let root_kids = document.children(root);
            if !root_kids.is_empty() {
                let mut stack = Vec::with_capacity(root_kids.len());
                for &child in root_kids.iter().rev() {
                    stack.push(child);
                }
                while let Some(node) = stack.pop() {
                    visit(node);
                    let kids = document.children(node);
                    if !kids.is_empty() {
                        for &child in kids.iter().rev() {
                            stack.push(child);
                        }
                    }
                }
            }
            (image_nodes, media_nodes)
        };
        for node in image_nodes {
            self.update_image(node);
        }
        for node in media_nodes {
            self.load_media_if_referenced(node);
        }
    }

    // runs when src is set, even to the value it had, or removed
    pub(super) fn update_image(&mut self, node: NodeId) {
        if !is_image(&self.document.borrow(), node) {
            return;
        }
        let source = self
            .document
            .borrow()
            .attribute(node, "src")
            .map(str::to_string);
        let url = source.as_deref().and_then(|source| {
            let base = self.base_url.as_ref()?;
            image_key(base, source).filter(|_| !source.trim().is_empty())
        });
        let cached = url
            .as_ref()
            .and_then(|url| self.images.borrow().get(url).cloned().flatten());
        let load = self.image_loads.entry(node).or_default();
        load.generation += 1;
        let generation = load.generation;
        let abandoned = std::mem::take(&mut load.waiters);
        // an image this document already decoded is available at once, as in a browser
        load.natural = cached.map(|image| (image.width, image.height));
        load.pending = source.is_some() && load.natural.is_none();
        load.url = url;
        for waiter in abandoned {
            self.settle_promise(&waiter, PromiseOutcome::Rejected(decode_failure()));
        }
        // a missing src reports nothing, an empty or unusable one reports an error
        if source.is_some() {
            self.schedule_native_task(Native::ImageDeliver(node, generation));
        }
    }

    pub(super) fn deliver_image(
        &mut self,
        node: NodeId,
        generation: u64,
    ) -> Result<Value, ScriptError> {
        let url = match self.image_loads.get(&node) {
            Some(load) if load.generation == generation => load.url.clone(),
            _ => return Ok(Value::Undefined),
        };
        let cors = self
            .document
            .borrow()
            .attribute(node, "crossorigin")
            .is_some();
        let image = url.and_then(|url| self.decoded_image(&url, cors));
        let load = self.image_loads.get_mut(&node).expect("checked above");
        load.natural = image.map(|image| (image.width, image.height));
        load.pending = false;
        let loaded = load.natural.is_some();
        for waiter in std::mem::take(&mut load.waiters) {
            let outcome = match loaded {
                true => PromiseOutcome::Fulfilled(Value::Undefined),
                false => PromiseOutcome::Rejected(decode_failure()),
            };
            self.settle_promise(&waiter, outcome);
        }
        let event_type = if loaded { "load" } else { "error" };
        let event = self.new_event("Event", event_type.to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(Value::Undefined)
    }

    // decodes once per document; a failure is tried again on the next request for it, and a
    // cors load fetches again when the picture was only fetched without one
    fn decoded_image(&mut self, url: &str, cors: bool) -> Option<Arc<Image>> {
        let checked = !cors || self.cors_images.contains_key(url);
        if let (true, Some(Some(image))) = (checked, self.images.borrow().get(url)) {
            return Some(image.clone());
        }
        let held = crate::image::decode_data_url(url).or_else(|| self.object_url(url));
        let decoded = match held {
            Some((mime_type, bytes)) => {
                let check = self.content_security_policy().url(
                    crate::csp::Directive::Img,
                    url,
                    crate::csp::Initiator::default(),
                );
                self.permits(check)
                    .then(|| crate::image::decode_image(&bytes, &mime_type).ok())
                    .flatten()
            }
            None if url.starts_with("blob:") => None,
            None => {
                let promise = self.fetch(
                    &[Value::String(url.to_string().into())],
                    crate::csp::Directive::Img,
                    "Image",
                    cors,
                );
                let response = match &promise.borrow().outcome {
                    PromiseOutcome::Fulfilled(Value::Response(response))
                        if (200..300).contains(&response.status) =>
                    {
                        Some(response.clone())
                    }
                    _ => None,
                };
                if let (true, Some(response)) = (cors, &response) {
                    let origin = self.location.borrow().origin().to_string();
                    let allowed = response
                        .headers
                        .borrow()
                        .values
                        .iter()
                        .find(|(name, _)| name.eq_ignore_ascii_case("access-control-allow-origin"))
                        .is_some_and(|(_, value)| value.trim() == "*" || value.trim() == origin);
                    self.cors_images.insert(url.to_string(), allowed);
                }
                response.and_then(|response| {
                    crate::image::decode_image(&response.body.borrow().bytes, &response.mime_type)
                        .ok()
                })
            }
        }
        .map(Arc::new);
        self.images
            .borrow_mut()
            .insert(url.to_string(), decoded.clone());
        decoded
    }

    // whether the image an element shows came from a cors load its server let this origin read
    pub(super) fn image_passed_cors(&self, node: NodeId) -> bool {
        self.image_loads
            .get(&node)
            .and_then(|load| load.url.as_ref())
            .is_some_and(|url| self.cors_images.get(url) == Some(&true))
    }

    // the decoded picture drawImage reads; Err when the load it made failed, which leaves
    // the element broken rather than merely empty
    pub(super) fn image_content(&self, node: NodeId) -> Result<Option<Arc<Image>>, ()> {
        let Some(load) = self.image_loads.get(&node).filter(|load| !load.pending) else {
            return Ok(None);
        };
        let Some(url) = &load.url else {
            return Ok(None);
        };
        match self.images.borrow().get(url).cloned().flatten() {
            Some(image) if load.natural.is_some() => Ok(Some(image)),
            _ => Err(()),
        }
    }

    pub(super) fn image_member(&mut self, node: NodeId, name: &str) -> Value {
        let load = self.image_loads.get(&node);
        let natural = load.and_then(|load| load.natural).unwrap_or_default();
        match name {
            "naturalWidth" => Value::Number(f64::from(natural.0)),
            "naturalHeight" => Value::Number(f64::from(natural.1)),
            "complete" => Value::Bool(!load.is_some_and(|load| load.pending)),
            "currentSrc" => Value::String(
                load.and_then(|load| load.url.clone())
                    .unwrap_or_default()
                    .into(),
            ),
            "decode" => {
                let promise = match load {
                    Some(load) if load.pending => {
                        let promise = Self::pending_promise();
                        self.image_loads
                            .get_mut(&node)
                            .expect("matched above")
                            .waiters
                            .push(promise.clone());
                        promise
                    }
                    Some(load) if load.natural.is_some() => {
                        self.fulfilled_promise(Value::Undefined)
                    }
                    _ => self.rejected_promise_value(decode_failure()),
                };
                Value::Promise(promise)
            }
            _ => Value::Undefined,
        }
    }

    // new Image(width, height)
    pub(super) fn construct_image(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let node = self.document.borrow_mut().create_element("img");
        for (name, value) in ["width", "height"].into_iter().zip(arguments) {
            if !matches!(value, Value::Undefined) {
                let size = self.coerce_uint32(value.clone())?;
                self.document
                    .borrow_mut()
                    .set_attribute(node, name, size.to_string());
            }
        }
        Ok(self.node_value(node))
    }
}

fn is_image(document: &Document, node: NodeId) -> bool {
    document
        .element(node)
        .is_some_and(|element| element.name == "img" && element.namespace == Namespace::Html)
}
