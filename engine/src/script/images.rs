// img elements loading their source the way a browser does: a request starts when src is set
// or an element with one arrives, and its outcome is reported from a task as load or error

use super::pictures::Decoded;
use super::realm::Native;
use super::*;
use crate::dom::Namespace;
use crate::image::{Image, Natural, Picture};

pub(crate) type ImageCache = RefCell<HashMap<String, Option<Arc<Image>>>>;

const MAX_IMAGE_CACHE_BYTES: usize = 128 * 1024 * 1024;

// what an entry takes up, its key included, which for a data: url is the whole picture
fn cached_image_bytes(key: &str, entry: &Option<Arc<Image>>) -> usize {
    let pixels = entry.as_ref().map_or(0, |image| image.pixels.len());
    key.len() + pixels * std::mem::size_of::<crate::css::Color>()
}

#[derive(Default)]
pub(super) struct ImageLoad {
    generation: u64,
    ticket: Option<u64>,
    // the page delivers this node to all its worlds, even when its source changes again
    shared: bool,
    shared_picture: Option<Arc<Image>>,
    // the resolved source, None when src is missing or names nothing usable
    url: Option<String>,
    // the reference srcset or src chose and the density its pixels are drawn at
    chosen: Option<(String, f32)>,
    natural: Option<(u32, u32)>,
    // the width a lazy image that goes by it was laid out with when it came near
    laid_width: Option<f32>,
    pending: bool,
    // a lazy image not yet near enough the viewport to start loading, which layout leaves
    // unfetched
    deferred: bool,
    // a lazy image that came near once and loads whatever its position now
    released: bool,
    // the picture sent for has come, or failed to
    answered: bool,
    waiters: Vec<PromiseHandle>,
}

// how far outside the viewport a lazy image starts to load, chrome's distance on a fast
// connection
const LAZY_MARGIN: f32 = 1250.0;

impl ImageLoad {
    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub(super) fn trace(&self, tracer: &mut super::heap::Tracer) {
        for waiter in &self.waiters {
            tracer.trace_promise(waiter);
        }
    }
}

fn is_data_url(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("data:"))
}

fn is_extension_url(reference: &str) -> bool {
    reference
        .get(.."chrome-extension:".len())
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("chrome-extension:"))
}

// the key layout and script both cache a decoded image reference under
pub(crate) fn image_key(base: &AppUrl, reference: &str) -> Option<String> {
    let reference = reference.trim();
    if reference.get(..5).is_some_and(|scheme| {
        scheme.eq_ignore_ascii_case("data:") || scheme.eq_ignore_ascii_case("blob:")
    }) {
        return Some(reference.to_string());
    }
    if is_extension_url(reference) {
        return crate::script::extension_address(reference);
    }
    base.resolve(reference).ok().map(|url| url.to_string())
}

fn decode_failure() -> Value {
    dom_exception("EncodingError", "The source image cannot be decoded.")
}

impl ScriptRuntime {
    pub(crate) fn stale_extension_image(&self, url: &str, owner: Option<(NodeId, bool)>) -> bool {
        if !is_extension_url(url) || self.is_extension_page() {
            return false;
        }
        if let Some((node, background)) = owner {
            if self.frame_of_node(node).is_some() {
                return true;
            }
            // a picture already on the page stays visible, but a new load needs a current grant
            if !background
                && let Some(load) = self.image_loads.get(&node)
                && load.natural.is_some()
                && load.url() == Some(url)
            {
                return false;
            }
        }
        self.content_provider
            .as_ref()
            .is_none_or(|provider| provider.revision() != self.content_revision)
    }

    pub(crate) fn extension_picture(&self, url: &str) -> Option<Option<Arc<Image>>> {
        if !is_extension_url(url) {
            return None;
        }
        if self.is_extension_page() {
            let policies = self.content_security_policy();
            let check = policies.url(
                crate::csp::Directive::Img,
                url,
                crate::csp::Initiator::default(),
            );
            if !policies.permits(check) {
                return Some(None);
            }
        }
        let decoded = self
            .extension_resource(url)
            .and_then(|resource| Decoded::new(resource.body(), resource.mime_type()));
        Some(self.keep_picture(url, decoded, true))
    }

    pub(crate) fn image_cache(&self) -> &ImageCache {
        &self.images
    }

    // keeps a decoded picture, dropping others nothing uses once they take too much memory
    pub(crate) fn cache_image(&self, key: String, image: Option<Arc<Image>>, readable: bool) {
        let mut cache = self.images.borrow_mut();
        let mut open = self.readable_images.borrow_mut();
        if readable {
            open.insert(key.clone());
        } else if image.is_some()
            && open.contains(&key)
            && cache.get(&key).is_some_and(Option::is_some)
        {
            return;
        } else {
            open.remove(&key);
        }
        cache.insert(key, image);
        let total = cache
            .iter()
            .map(|(key, entry)| cached_image_bytes(key, entry))
            .sum::<usize>();
        let over = total.saturating_sub(MAX_IMAGE_CACHE_BYTES);
        if over > 0 {
            self.drop_unused_images(&mut cache, over);
        }
    }

    pub(super) fn holds_picture(&self, url: &str) -> bool {
        self.images.borrow().get(url).is_some_and(Option::is_some)
    }

    // whether the page may have the pixels of the picture held under an address
    fn may_read_picture(&self, url: &str) -> bool {
        self.readable_images.borrow().contains(url)
    }

    pub(super) fn trim_images(&mut self) {
        self.drop_unused_images(&mut self.images.borrow_mut(), usize::MAX);
    }

    // frees at least this many bytes if there are as many that no element or layout holds; one in
    // use would only be decoded again for the next frame
    fn drop_unused_images(
        &self,
        cache: &mut HashMap<String, Option<Arc<Image>>>,
        mut wanted: usize,
    ) {
        let live: crate::hashing::HashSet<&str> = self
            .image_loads
            .values()
            .filter_map(|load| load.url.as_deref())
            .collect();
        let before = cache.len();
        cache.retain(|url, entry| {
            let used = live.contains(url.as_str())
                || match entry {
                    Some(image) => Arc::strong_count(image) > 1,
                    // that a picture failed is kept so it is not fetched again, which one in
                    // its own url never is
                    None => !is_data_url(url),
                };
            if used || wanted == 0 {
                return true;
            }
            wanted = wanted.saturating_sub(cached_image_bytes(url, entry));
            false
        });
        if cache.len() < before {
            cache.shrink_to_fit();
        }
    }

    // the type and bytes behind a url createObjectURL made, until it is revoked
    pub(crate) fn object_url(&self, url: &str) -> Option<(String, Vec<u8>)> {
        self.object_urls.get(url)
    }

    pub(crate) fn start_eager_images(&mut self) {
        let nodes = {
            let document = self.document.borrow();
            if !self.web_mode || !document.has_images_or_media {
                return;
            }
            // leave room for imports the sheets have yet to name
            document
                .connected_elements()
                .filter(|&(node, element)| {
                    element.name == "img"
                        && element.namespace == Namespace::Html
                        && element
                            .attr("src")
                            .is_some_and(|src| !src.trim().is_empty())
                        && element.attr("srcset").is_none()
                        && !is_lazy(&document, node)
                        && !document
                            .parent(node)
                            .is_some_and(|parent| is_html(&document, parent, "picture"))
                })
                .take(2)
                .map(|(node, _)| node)
                .collect::<Vec<_>>()
        };
        let _heap = heap::enter(self.heap_id);
        for node in nodes {
            self.update_image(node);
        }
    }

    pub(crate) fn load_document_images(&mut self) {
        // a track element's text track is a script object made here
        let _heap = heap::enter(self.heap_id);
        let root = self.document_node();
        self.load_images_in(root);
    }

    // starts a load for every img, audio and video with a source in a tree that just came
    // into being
    pub(super) fn load_images_in(&mut self, root: NodeId) {
        let (image_nodes, media_nodes, track_nodes) = {
            let document = self.document.borrow();
            if !document.has_images_or_media || document.is_pageless(root) {
                return;
            }
            let mut image_nodes = Vec::new();
            let mut media_nodes = Vec::new();
            let mut track_nodes = Vec::new();
            let mut visit = |node: NodeId| {
                if is_image(&document, node) {
                    image_nodes.push(node);
                } else if let Some(el) = document.element(node)
                    && el.namespace == Namespace::Html
                {
                    if matches!(el.name.as_str(), "audio" | "video") {
                        media_nodes.push(node);
                    } else if el.name == "track" {
                        track_nodes.push(node);
                    }
                }
            };
            let mut stack = vec![root];
            while let Some(node) = stack.pop() {
                visit(node);
                stack.extend(document.children(node).iter().rev());
                stack.extend(document.shadow_root(node));
            }
            (image_nodes, media_nodes, track_nodes)
        };
        for node in image_nodes {
            // a script that ran before a frame's load may have started this one
            if self.image_loads.contains_key(&node) {
                continue;
            }
            self.update_image(node);
        }
        for node in media_nodes {
            self.load_media_if_referenced(node);
        }
        for node in track_nodes {
            self.start_track_load(node);
        }
    }

    // starts the loads of images that left a template's content for a tree of the page
    pub(super) fn load_arrived_images(&mut self) {
        let arrivals = self.document.borrow_mut().take_page_arrivals();
        for node in arrivals {
            self.load_images_in(node);
        }
    }

    // runs when src is set, even to the value it had, or removed
    pub(super) fn update_image(&mut self, node: NodeId) {
        {
            let document = self.document.borrow();
            let loads = is_image(&document, node) || self.image_loads.contains_key(&node);
            if !loads || document.is_pageless(node) {
                return;
            }
        }
        self.note_picture_source(node, false);
        let chosen = self.select_image_source(node);
        let source = chosen.as_ref().map(|(reference, _)| reference.clone());
        let density = chosen.as_ref().map_or(1.0, |&(_, density)| density);
        let url = source.as_deref().and_then(|source| {
            let base = self.node_base(node)?;
            image_key(&base, source).filter(|url| {
                !source.trim().is_empty()
                    && (!is_extension_url(url) || self.frame_around(node).is_none())
            })
        });
        let package = url.as_deref().is_some_and(is_extension_url);
        let cors = self.asks_with_cors(node);
        let cached = url
            .as_ref()
            .filter(|url| !package || !self.stale_extension_image(url, None))
            .filter(|url| !cors || self.may_read_picture(url))
            .and_then(|url| self.images.borrow().get(url).cloned().flatten());
        let lazy = is_lazy(&self.document.borrow(), node);
        let load = self.image_loads.entry(node).or_default();
        let previous = load.ticket.take();
        if let Some(ticket) = previous
            && let Some(url) = load.url.as_deref()
        {
            self.pictures.forget(url, ticket);
        }
        load.shared |= package;
        load.shared_picture = None;
        let shared = load.shared;
        let delegated = self.is_content_script && shared;
        load.generation += 1;
        let generation = load.generation;
        let abandoned = std::mem::take(&mut load.waiters);
        // an image this document already decoded is available at once, as in a browser
        load.natural = cached.as_ref().map(|image| natural_size(image, density));
        load.pending = source.is_some() && load.natural.is_none();
        load.deferred = !delegated && lazy && load.pending && url.is_some();
        load.released = false;
        load.answered = false;
        load.url = url;
        load.chosen = chosen;
        if let Some(image) = &cached {
            self.note_image(node, image, density);
        } else {
            self.note_missing_image(node);
        }
        self.settle_image_waiters(abandoned, false);
        if delegated {
            self.content_images.push(node);
        } else {
            if shared {
                self.share_image(node, cached.as_ref(), false);
            }
            // a missing src reports nothing, an empty or unusable one reports an error
            if source.is_some() && !self.image_sent(node) {
                self.schedule_native_task(Native::ImageDeliver(node, generation));
            }
        }
        if previous.is_some() {
            self.release_picture_waiters();
        }
    }

    pub(super) fn drain_content_images(&mut self) -> bool {
        let mut nodes = Vec::new();
        for world in &mut self.content_worlds {
            nodes.append(&mut world.runtime.content_images);
        }
        let mut seen = HashSet::default();
        for &node in &nodes {
            if seen.insert(node) {
                self.image_loads.entry(node).or_default().shared = true;
                self.update_image(node);
            }
        }
        !nodes.is_empty()
    }

    // only native image data crosses heaps, with decode promises settled in their own world
    fn share_image(&mut self, node: NodeId, image: Option<&Arc<Image>>, finished: bool) {
        let current = &self.image_loads[&node];
        for world in &mut self.content_worlds {
            let runtime = &mut world.runtime;
            let _heap = heap::enter(runtime.heap_id);
            let load = runtime.image_loads.entry(node).or_default();
            let changed = load.url != current.url || load.chosen != current.chosen;
            let previous = load.ticket.take();
            if let Some(ticket) = previous
                && let Some(url) = &load.url
            {
                runtime.pictures.forget(url, ticket);
            }
            load.generation += 1;
            load.shared = true;
            // storing the same arc in two caches pins both entries after the source changes
            load.shared_picture = image.cloned();
            load.url.clone_from(&current.url);
            load.chosen.clone_from(&current.chosen);
            load.natural = current.natural;
            load.pending = current.pending;
            load.deferred = false;
            if changed || finished {
                let waiters = std::mem::take(&mut load.waiters);
                runtime.settle_image_waiters(waiters, !changed && image.is_some());
            }
            if let Some(url) = current.url.as_ref()
                && image.is_some()
            {
                let mut open = runtime.readable_images.borrow_mut();
                match self.readable_images.borrow().contains(url) {
                    true => open.insert(url.clone()),
                    false => open.remove(url),
                };
            }
            if previous.is_some() {
                runtime.release_picture_waiters();
            }
        }
    }

    fn settle_image_waiters(&mut self, waiters: Vec<PromiseHandle>, loaded: bool) {
        for waiter in waiters {
            let outcome = match loaded {
                true => PromiseOutcome::Fulfilled(Value::Undefined),
                false => PromiseOutcome::Rejected(decode_failure()),
            };
            self.settle_promise(&waiter, outcome);
        }
    }

    // sends for the picture of an element that is wanted now, which is delivered once it has
    // come. false when it is not on its way
    fn image_sent(&mut self, node: NodeId) -> bool {
        let Some(load) =
            (self.image_loads.get(&node)).filter(|load| load.pending && !load.deferred)
        else {
            return false;
        };
        let holds_page = !is_lazy(&self.document.borrow(), node);
        let Some(url) = load.url.as_deref() else {
            return false;
        };
        if is_extension_url(url) {
            return false;
        }
        let ticket = self.send_for_image(node, load.generation, url, holds_page, load.ticket);
        self.image_loads
            .get_mut(&node)
            .expect("checked above")
            .ticket = ticket;
        ticket.is_some()
    }

    pub(super) fn image_answered(&mut self, node: NodeId, generation: u64) {
        if let Some(load) = (self.image_loads.get_mut(&node))
            .filter(|load| load.generation == generation && load.pending)
        {
            load.ticket = None;
            load.answered = true;
            self.schedule_native_task(Native::ImageDeliver(node, generation));
        }
    }

    // the images whose load or error event is still to come
    pub(super) fn loading_images(&self) -> impl Iterator<Item = NodeId> + '_ {
        (self.image_loads.iter())
            .filter(|(_, load)| load.pending && !load.deferred)
            .map(|(&node, _)| node)
    }

    pub(super) fn frame_images_coming(&self, owner: NodeId) -> bool {
        (self.image_loads.keys())
            .any(|&node| self.image_coming(node) && self.frame_of_node(node) == Some(owner))
    }

    pub(super) fn frame_images_pending(&self, owner: NodeId) -> bool {
        (self.image_loads.iter())
            .any(|(&node, load)| load.pending && self.frame_of_node(node) == Some(owner))
    }

    // script may measure a picture as soon as it has loaded, ahead of the frame that shows it
    fn note_natural_size(&self, node: NodeId, natural: Natural) {
        if let Some(inputs) = &self.layout_inputs {
            let mut inputs = inputs.borrow_mut();
            let sizes = &mut inputs.extras.image_sizes;
            if sizes.get(&node) != Some(&natural) {
                sizes.make_mut().insert(node, natural);
            }
        }
    }

    fn note_image(&self, node: NodeId, image: &Arc<Image>, density: f32) {
        if !is_svg_picture(&self.document.borrow(), node) {
            self.note_natural_size(node, image.natural(density));
        } else if let Some(inputs) = &self.layout_inputs {
            let mut inputs = inputs.borrow_mut();
            let pictures = inputs.extras.pictures.make_mut();
            pictures.insert(node, Picture(image.clone()));
        }
    }

    fn note_missing_image(&self, node: NodeId) {
        if is_svg_picture(&self.document.borrow(), node) {
            if let Some(inputs) = &self.layout_inputs {
                let mut inputs = inputs.borrow_mut();
                inputs.extras.pictures.make_mut().remove(&node);
            }
        } else if self.image_failed(node) {
            self.note_natural_size(node, Natural::FAILED);
        } else if let Some(inputs) = &self.layout_inputs {
            let mut inputs = inputs.borrow_mut();
            inputs.extras.image_sizes.make_mut().remove(&node);
        }
    }

    // there is no picture to show for it, for want of a source or because that did not load
    pub(crate) fn image_failed(&self, node: NodeId) -> bool {
        self.image_loads
            .get(&node)
            .is_some_and(|load| !load.pending && load.natural.is_none())
    }

    pub(super) fn known_image_sizes(&self, images: &[NodeId]) -> BTreeMap<NodeId, Natural> {
        images
            .iter()
            .filter_map(|&node| {
                let natural = match self.image_loads.get(&node)?.natural {
                    Some(size) => Natural::of(size),
                    None if self.image_failed(node) => Natural::FAILED,
                    None => return None,
                };
                Some((node, natural))
            })
            .collect()
    }

    pub(super) fn known_pictures(&self, images: &[NodeId]) -> BTreeMap<NodeId, Picture> {
        let document = self.document.borrow();
        let decoded = self.images.borrow();
        images
            .iter()
            .filter_map(|&node| {
                let load = self.image_loads.get(&node)?;
                if load.natural.is_none() || !is_svg_picture(&document, node) {
                    return None;
                }
                let image = decoded.get(load.url.as_ref()?)?.clone()?;
                Some((node, Picture(image)))
            })
            .collect()
    }

    // the size of a picture that needs no fetch: one decoded already, or held in its own url.
    // none when that is not known yet
    pub(super) fn held_image(&self, url: &str) -> Option<Option<Natural>> {
        let key = image_key(&self.document_base()?, url)?;
        if self.stale_extension_image(&key, None)
            || (is_extension_url(&key) && self.script_frame().is_some())
        {
            return Some(None);
        }
        if let Some(image) = self.images.borrow().get(&key) {
            return Some(image.as_ref().map(|image| image.natural(1.0)));
        }
        if let Some(image) = self.extension_picture(&key) {
            return Some(image.map(|image| image.natural(1.0)));
        }
        let (mime_type, bytes) =
            crate::image::decode_data_url(&key).or_else(|| self.object_url(&key))?;
        let policies = self.content_security_policy();
        let check = policies.url(
            crate::csp::Directive::Img,
            &key,
            crate::csp::Initiator::default(),
        );
        let image = policies
            .permits(check)
            .then(|| crate::image::decode_image(&bytes, &mime_type).ok())
            .flatten();
        Some(image.map(|image| image.natural(1.0)))
    }

    pub(crate) fn image_deferred(&self, node: NodeId) -> bool {
        self.image_loads
            .get(&node)
            .is_some_and(|load| load.deferred)
    }

    // starts the lazy images now within reach of the viewport; one with no box never loads
    pub(super) fn start_lazy_images(&mut self) {
        // how often a window looks while something scrolls or moves
        const PACE: u64 = 100;
        let mut deferred: Vec<NodeId> = self
            .image_loads
            .iter()
            .filter(|(_, load)| load.deferred)
            .map(|(&node, _)| node)
            .collect();
        if deferred.is_empty() {
            self.lazy_due = None;
            return;
        }
        let next = self.lazy_looked.map(|at| at.saturating_add(PACE));
        self.lazy_due = next.filter(|&due| self.page_time.live && self.clock < due);
        if self.lazy_due.is_some() {
            return;
        }
        self.lazy_looked = Some(self.clock);
        // in the order the elements were made, so their loads report in a stable order
        deferred.sort_unstable();
        let near: Vec<NodeId> = self.with_pinned_measure(|runtime| {
            runtime.look_up_boxes(deferred.clone());
            deferred
                .into_iter()
                .filter(|&node| runtime.near_viewport(node))
                .collect()
        });
        for node in near {
            self.start_deferred_image(node);
        }
    }

    // looks for them later, as what came since the last look may have brought one into reach
    pub(super) fn put_off_lazy_images(&mut self, due: u64) {
        let waits = self.image_loads.values().any(|load| load.deferred);
        let due = self.lazy_due.map_or(due, |other| other.max(due));
        self.lazy_due = waits.then_some(due);
    }

    // a frame does not scroll, so what it holds counts as in reach
    fn near_viewport(&self, node: NodeId) -> bool {
        if self.frame_of_node(node).is_some() {
            return true;
        }
        let (width, height) = (self.viewport.width, self.viewport.height);
        self.document.borrow().is_connected(node)
            && self.bounding_box(node).is_some_and(|rect| {
                rect.x <= width + LAZY_MARGIN
                    && rect.y <= height + LAZY_MARGIN
                    && rect.x + rect.width >= -LAZY_MARGIN
                    && rect.y + rect.height >= -LAZY_MARGIN
            })
    }

    // a delivery already queued is overtaken, as the load starts again under a new generation
    fn start_deferred_image(&mut self, node: NodeId) {
        if let Some(load) = self.image_loads.get_mut(&node).filter(|load| load.deferred) {
            load.deferred = false;
            load.released = true;
            load.generation += 1;
            let generation = load.generation;
            self.schedule_native_task(Native::ImageDeliver(node, generation));
        }
    }

    pub(super) fn deliver_image(
        &mut self,
        node: NodeId,
        generation: u64,
    ) -> Result<Value, ScriptError> {
        let (url, density, released, answered) = match self.image_loads.get(&node) {
            Some(load) if load.generation == generation => (
                load.url.clone(),
                load.chosen.as_ref().map_or(1.0, |&(_, density)| density),
                load.released || load.answered || !load.pending,
                load.answered,
            ),
            _ => return Ok(Value::Undefined),
        };
        // a lazy image is told apart here, once the attributes set along with its src are in,
        // as the update the image data steps do from a microtask
        let waits = url.is_some()
            && !released
            && is_lazy(&self.document.borrow(), node)
            && !self.near_viewport(node);
        if let Some(load) = self.image_loads.get_mut(&node) {
            load.deferred = waits;
        }
        if waits || !answered && self.choose_by_width(node) {
            return Ok(Value::Undefined);
        }
        let cors = self.asks_with_cors(node);
        let image = match url {
            Some(url) if answered => (self.images.borrow().get(&url).cloned().flatten())
                .filter(|_| !cors || self.may_read_picture(&url)),
            Some(url) => match self.held_picture(&url, cors) {
                None if self.image_sent(node) => return Ok(Value::Undefined),
                Some(image) => Some(image),
                None => self.decoded_image(node, &url),
            },
            None => None,
        };
        let load = self.image_loads.get_mut(&node).expect("checked above");
        load.natural = image.as_ref().map(|image| natural_size(image, density));
        load.pending = false;
        let loaded = load.natural.is_some();
        let waiters = std::mem::take(&mut load.waiters);
        if load.shared {
            self.share_image(node, image.as_ref(), true);
        }
        match image {
            Some(image) => self.note_image(node, &image, density),
            None => self.note_missing_image(node),
        }
        self.settle_image_waiters(waiters, loaded);
        if loaded && !self.observes_image_load(node) {
            return Ok(Value::Undefined);
        }
        let event_type = if loaded { "load" } else { "error" };
        let event = self.new_event("Event", event_type.to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(Value::Undefined)
    }

    // one decoded already, and checked if the load asks for that
    fn held_picture(&self, url: &str, cors: bool) -> Option<Arc<Image>> {
        if self.stale_extension_image(url, None) {
            return None;
        }
        let checked = !cors || is_extension_url(url) || self.may_read_picture(url);
        let image = self.images.borrow().get(url)?.clone()?;
        checked.then_some(image)
    }

    // decodes once per document; a failure is tried again on the next request for it, and a
    // cors load fetches again when the picture was only fetched without one
    pub(super) fn decoded_image(&mut self, node: NodeId, url: &str) -> Option<Arc<Image>> {
        let crossorigin = super::cors::crossorigin(&self.document.borrow(), node);
        let mut readable = true;
        if is_extension_url(url) && self.frame_around(node).is_some() {
            return None;
        }
        if let Some(image) = self.held_picture(url, crossorigin.is_some()) {
            return Some(image);
        }
        if self.stale_extension_image(url, None) {
            return None;
        }
        if let Some(image) = self.extension_picture(url) {
            return image;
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
                    .then(|| Decoded::new(&bytes, &mime_type))
                    .flatten()
            }
            None if url.starts_with("blob:") => None,
            None => {
                let init = self.image_referral(node);
                let promise = self.fetch(
                    &[Value::String(url.to_string().into()), init],
                    crate::csp::Directive::Img,
                    "Image",
                    crossorigin,
                );
                let response = match &promise.borrow().outcome {
                    PromiseOutcome::Fulfilled(Value::Response(response))
                        if (200..300).contains(&response.status) =>
                    {
                        Some(response.clone())
                    }
                    _ => None,
                };
                readable = (response.as_ref()).is_some_and(|it| it.response_type != "opaque");
                if response.is_none() && crossorigin.is_some() && self.holds_picture(url) {
                    return None;
                }
                response.and_then(|response| {
                    Decoded::new(&response.body.borrow().bytes, &response.mime_type)
                })
            }
        };
        self.keep_picture(url, decoded, readable)
    }

    fn asks_with_cors(&self, node: NodeId) -> bool {
        (self.document.borrow().attribute(node, "crossorigin")).is_some()
    }

    pub(super) fn loaded_package_image(&self, node: NodeId) -> bool {
        self.image_loads
            .get(&node)
            .is_some_and(|load| load.natural.is_some() && load.url().is_some_and(is_extension_url))
    }

    // whether an element shows a picture whose pixels the page may not have
    pub(super) fn image_unreadable(&self, node: NodeId) -> bool {
        (self.image_loads.get(&node))
            .and_then(|load| load.url.as_deref())
            .is_some_and(|url| !is_extension_url(url) && !self.may_read_picture(url))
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
        let image = load
            .shared_picture
            .clone()
            .or_else(|| self.images.borrow().get(url).cloned().flatten());
        match image {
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

    // new Option(text, value, defaultSelected, selected)
    pub(super) fn construct_option(&mut self, arguments: &[Value]) -> Result<Value, ScriptError> {
        let argument = |index: usize| arguments.get(index).cloned().unwrap_or(Value::Undefined);
        let text = match argument(0) {
            Value::Undefined => String::new(),
            value => self.coerce_string(value)?,
        };
        let value = match argument(1) {
            Value::Undefined => None,
            value => Some(self.coerce_string(value)?),
        };
        let node = self.document.borrow_mut().create_element("option");
        {
            let mut document = self.document.borrow_mut();
            if !text.is_empty() {
                let child = document.create_text(text);
                document
                    .append_child(node, child)
                    .expect("a new option takes a text child");
            }
            if let Some(value) = value {
                document.set_attribute(node, "value", value);
            }
            if argument(2).truthy() {
                document.set_attribute(node, "selected", String::new());
            }
        }
        // the selected argument alone decides whether it starts selected
        let selected = argument(3).truthy();
        if selected || argument(2).truthy() {
            self.set_option_selected_state(node, selected, true);
        }
        Ok(self.node_value(node))
    }
}

fn natural_size(image: &Image, density: f32) -> (u32, u32) {
    let scaled = |side: u32| (side as f32 / density).round() as u32;
    (scaled(image.width), scaled(image.height))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Descriptor {
    Density(f32),
    Width(f32),
}

// each candidate's url and its x or w descriptor; one with a descriptor it cannot read is dropped
fn parse_srcset(srcset: &str) -> Vec<(&str, Option<Descriptor>)> {
    let mut candidates = Vec::new();
    let mut rest = srcset;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return candidates;
        }
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        let (url, after) = rest.split_at(end);
        let trimmed = url.trim_end_matches(',');
        let descriptors = if trimmed.len() < url.len() {
            rest = after;
            ""
        } else {
            let end = after.find(',').unwrap_or(after.len());
            rest = &after[end..];
            &after[..end]
        };
        let mut descriptor = None;
        let mut valid = true;
        for word in descriptors.split_ascii_whitespace() {
            let Some((number, unit)) = word.char_indices().last().map(|(at, _)| word.split_at(at))
            else {
                continue;
            };
            let value = number
                .parse::<f32>()
                .ok()
                .filter(|value| value.is_finite() && *value > 0.0);
            match (unit, value, descriptor) {
                ("x", Some(value), None) => descriptor = Some(Descriptor::Density(value)),
                ("w", Some(value), None) => descriptor = Some(Descriptor::Width(value)),
                ("h", Some(_), _) => {}
                _ => valid = false,
            }
        }
        if valid {
            candidates.push((trimmed, descriptor));
        }
    }
}

fn decodable_type(mime: &str) -> bool {
    let mime = mime.split(';').next().unwrap_or_default().trim();
    [
        "image/png",
        "image/apng",
        "image/jpeg",
        "image/gif",
        "image/webp",
        "image/avif",
        "image/svg+xml",
    ]
    .iter()
    .any(|known| mime.eq_ignore_ascii_case(known))
}

impl ScriptRuntime {
    // the reference a picture's sources or the img's own srcset and src pick for this viewport,
    // and the density it is drawn at
    pub(crate) fn select_image_source(&self, node: NodeId) -> Option<(String, f32)> {
        let source = self.picture_source(node);
        let document = self.document.borrow();
        if let Some((file, _)) = document.element(node).and_then(crate::svg::reused_file) {
            // only a file of the page's own origin is drawn from
            let address = self.node_base(node)?.resolve(file).ok()?;
            let (page, _) = self.client(self.frame_around(node));
            return (address.origin() == page.origin()).then(|| (file.to_string(), 1.0));
        }
        if is_svg_picture(&document, node) {
            return image_reference(&document, node).map(|(href, _)| (href.to_string(), 1.0));
        }
        let (candidates, sizes) = match source {
            Some(source) => (
                parse_srcset(document.attribute(source, "srcset")?),
                document.attribute(source, "sizes"),
            ),
            None => {
                let mut candidates = document
                    .attribute(node, "srcset")
                    .map(parse_srcset)
                    .unwrap_or_default();
                let src = document
                    .attribute(node, "src")
                    .filter(|src| !src.is_empty());
                if let Some(src) = src
                    && !candidates.iter().any(|(_, descriptor)| {
                        matches!(
                            descriptor,
                            None | Some(Descriptor::Width(_) | Descriptor::Density(1.0))
                        )
                    })
                {
                    candidates.push((src, None));
                }
                if candidates.is_empty() {
                    return document
                        .attribute(node, "src")
                        .map(|src| (src.to_string(), 1.0));
                }
                (candidates, document.attribute(node, "sizes"))
            }
        };
        let laid_width = (self.image_loads.get(&node))
            .and_then(|load| load.laid_width)
            .filter(|_| goes_by_width(&document, node));
        let size = self.source_size(sizes, laid_width, self.frame_of_node(node));
        let densities = candidates.into_iter().map(|(url, descriptor)| {
            let density = match descriptor {
                None => 1.0,
                Some(Descriptor::Density(density)) => density,
                Some(Descriptor::Width(width)) => width / size,
            };
            (url, density)
        });
        // the smallest that covers the device's pixels, else the sharpest there is
        let ratio = self.viewport.device_pixel_ratio;
        let (url, density) =
            densities.fold(None, |best: Option<(&str, f32)>, (url, density)| {
                let better = best.is_none_or(|(_, best)| {
                    if best >= ratio {
                        density >= ratio && density < best
                    } else {
                        density > best
                    }
                });
                if better { Some((url, density)) } else { best }
            })?;
        Some((url.to_string(), density))
    }

    fn picture_source(&self, node: NodeId) -> Option<NodeId> {
        let document = self.document.borrow();
        let picture =
            (document.parent(node)).filter(|&parent| is_html(&document, parent, "picture"))?;
        document
            .element_children(picture)
            .take_while(|&child| child != node)
            .filter(|&child| is_html(&document, child, "source"))
            .find(|&source| {
                let attribute = |name| document.attribute(source, name);
                attribute("srcset").is_some_and(|srcset| !parse_srcset(srcset).is_empty())
                    && attribute("media")
                        .is_none_or(|media| self.media_matches(media, self.frame_of_node(node)))
                    && attribute("type").is_none_or(decodable_type)
            })
    }

    fn note_picture_source(&self, node: NodeId, resized: bool) {
        let source = self.picture_source(node);
        if resized && source.is_some() || self.document.borrow().picture_source(node) != source {
            (self.document.borrow_mut()).set_picture_source(node, source);
        }
    }

    // chooses again for a lazy image that goes by the width it is laid out with, which is known
    // once it is near, and says whether another picture loads for it now
    fn choose_by_width(&mut self, node: NodeId) -> bool {
        if !goes_by_width(&self.document.borrow(), node) {
            return false;
        }
        let sizes = self.in_frame(node, |rt| rt.box_sizes(node));
        let width = (sizes.unwrap_or_else(|| self.box_sizes(node)))
            .map(|(_, content)| content.width)
            .filter(|width| *width > 0.0);
        let Some(load) = self.image_loads.get_mut(&node) else {
            return false;
        };
        if load.laid_width == width {
            return false;
        }
        load.laid_width = width;
        let chosen = self.select_image_source(node);
        let changed = (self.image_loads.get(&node)).is_some_and(|load| load.chosen != chosen);
        if changed {
            self.update_image(node);
        }
        changed
    }

    // the width the first matching entry of sizes names, the viewport's when none does. an auto
    // stands for the width the image is laid out with, and for nothing where that is not known
    fn source_size(
        &self,
        sizes: Option<&str>,
        laid_width: Option<f32>,
        frame: Option<NodeId>,
    ) -> f32 {
        let size = self.viewport_of(frame);
        let viewport = crate::layout::Size {
            width: size.width,
            height: size.height,
        };
        let _environment = crate::css::use_layout_environment(crate::css::LayoutEnvironment {
            viewport,
            root_font_size: 16.0,
            root_line_height: crate::css::INITIAL_LINE_HEIGHT,
            zoom: None,
        });
        let length = |text: &str| {
            crate::css::parse_length(text)?
                .resolve(viewport.width, 16.0)
                .filter(|width| width.is_finite() && *width > 0.0)
        };
        sizes
            .into_iter()
            .flat_map(crate::css::split_top_level)
            .find_map(|entry| {
                let entry = entry.trim();
                if entry.eq_ignore_ascii_case("auto") {
                    return laid_width;
                }
                if let Some(width) = length(entry) {
                    return Some(width);
                }
                // the final size may be a whole math function, including its spaces
                let mut depth = 0usize;
                for (i, byte) in entry.bytes().enumerate().rev() {
                    if depth == 0
                        && i + 1 < entry.len()
                        && (byte == b')' || byte.is_ascii_whitespace())
                    {
                        let (condition, value) = entry.split_at(i + 1);
                        let width = length(value)?;
                        return self
                            .media_matches(condition.trim_end(), frame)
                            .then_some(width);
                    }
                    match byte {
                        b')' => depth += 1,
                        b'(' => depth = depth.checked_sub(1)?,
                        _ => {}
                    }
                }
                None
            })
            .unwrap_or(viewport.width.max(1.0))
    }

    // what layout draws for an img: the source chosen for it and the density it is drawn at
    pub(crate) fn chosen_image_source(&self, node: NodeId) -> Option<(&str, f32)> {
        let load = self.image_loads.get(&node)?;
        let (reference, density) = load.chosen.as_ref()?;
        // a later change to the document base does not replace the current request
        Some((load.url().unwrap_or(reference), *density))
    }

    // chooses again for every img once the viewport or a source it reads changes
    pub(super) fn reselect_images(&mut self) {
        let nodes: Vec<_> = self.image_loads.keys().copied().collect();
        for node in nodes {
            self.note_picture_source(node, false);
            let chosen = self.select_image_source(node);
            if self
                .image_loads
                .get(&node)
                .is_some_and(|load| load.chosen != chosen)
            {
                self.update_image(node);
            }
        }
    }

    // srcset, sizes, media and type on a picture's source choose for the img that follows
    pub(super) fn image_attribute_changed(&mut self, node: NodeId, name: &str) {
        if name.eq_ignore_ascii_case("src") && is_html(&self.document.borrow(), node, "track") {
            self.track_src_changed(node);
            return;
        }
        if name.eq_ignore_ascii_case("loading") {
            if !is_lazy(&self.document.borrow(), node) {
                self.start_deferred_image(node);
            } else if let Some(load) = self.image_loads.get_mut(&node) {
                load.deferred |= load.pending && !load.released && load.url.is_some();
            }
            return;
        }
        if matches!(name, "href" | "xlink:href") {
            if is_image(&self.document.borrow(), node) || self.image_loads.contains_key(&node) {
                self.update_image(node);
            }
            return;
        }
        if !matches!(name.len(), 4..=6) {
            return;
        }
        let named = |names: &[&str]| names.iter().any(|known| name.eq_ignore_ascii_case(known));
        let target = {
            let document = self.document.borrow();
            let Some(element) = document.element(node) else {
                return;
            };
            match element.name.as_str() {
                "img" if named(&["srcset", "sizes"]) => Some(node),
                "source" if named(&["srcset", "sizes", "media", "type", "width", "height"]) => {
                    document
                        .parent(node)
                        .filter(|&parent| is_html(&document, parent, "picture"))
                        .and_then(|picture| {
                            document
                                .element_children(picture)
                                .find(|&child| is_image(&document, child))
                        })
                }
                _ => None,
            }
        };
        match target {
            Some(target) if named(&["width", "height"]) => {
                if self.document.borrow().picture_source(target) == Some(node) {
                    self.note_picture_source(target, true);
                }
            }
            Some(target) => self.update_image(target),
            None => {}
        }
    }
}

// an svg image, which draws its picture among the shapes around it
pub(crate) fn is_drawn_image(document: &Document, node: NodeId) -> bool {
    document
        .element(node)
        .is_some_and(|element| element.name == "image" && element.namespace == Namespace::Svg)
}

// what draws a picture inside an svg: an image, or a use of something in another file
pub(crate) fn is_svg_picture(document: &Document, node: NodeId) -> bool {
    is_drawn_image(document, node)
        || document
            .element(node)
            .is_some_and(|element| element.name == "use" && element.namespace == Namespace::Svg)
}

// the picture an element names itself, before anything is chosen for it
pub(crate) fn image_reference(document: &Document, node: NodeId) -> Option<(&str, f32)> {
    let element = document.element(node)?;
    let reference = match element.namespace {
        Namespace::Svg if element.name == "use" => None,
        Namespace::Svg => crate::svg::href(element),
        _ => element.attr("src"),
    };
    reference.map(|reference| (reference, 1.0))
}

fn is_lazy(document: &Document, node: NodeId) -> bool {
    is_html(document, node, "img")
        && document
            .attribute(node, "loading")
            .is_some_and(|loading| loading.eq_ignore_ascii_case("lazy"))
}

fn goes_by_width(document: &Document, node: NodeId) -> bool {
    is_lazy(document, node)
        && document.attribute(node, "sizes").is_some_and(|sizes| {
            (sizes.split(',').next()).is_some_and(|first| first.trim().eq_ignore_ascii_case("auto"))
        })
}

fn is_html(document: &Document, node: NodeId, name: &str) -> bool {
    document
        .element(node)
        .is_some_and(|element| element.name == name && element.namespace == Namespace::Html)
}

fn is_image(document: &Document, node: NodeId) -> bool {
    is_html(document, node, "img")
        || is_drawn_image(document, node)
        || document
            .element(node)
            .is_some_and(|element| crate::svg::reused_file(element).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE: &str = r#"<img src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='32' height='32'/%3E">"#;

    fn loading(markup: &str) -> ScriptRuntime {
        let mut runtime = ScriptRuntime::with_resources(
            Rc::new(RefCell::new(Document::parse(markup).unwrap())),
            ResourceBundle::default(),
            AppUrl::parse("https://app.ceri.invalid/").unwrap(),
        );
        runtime.begin_loading();
        runtime.load_document_images();
        runtime
    }

    #[test]
    fn unobserved_image_loads_need_no_node_wrappers() {
        let mut runtime = loading(&IMAGE.repeat(256));
        runtime
            .execute(
                r#"
                window.addEventListener("load", () => console.log("window"), true);
                document.addEventListener("load", () => console.log("bubbled"));
                "#,
            )
            .unwrap();
        runtime.finish_parsing().unwrap();
        runtime.schedule_page_load().unwrap();
        runtime.advance_time(0).unwrap();
        assert_eq!(runtime.logs(), ["window"]);
        assert_eq!(runtime.image_loads.len(), 256);
        let handles = runtime.node_handles.borrow();
        for (node, load) in &runtime.image_loads {
            assert_eq!(load.natural, Some((32, 32)));
            assert!(!handles.contains_key(node));
        }
    }

    #[test]
    fn images_in_templates_load_once_they_leave_them() {
        let mut runtime = loading("<main></main>");
        let source = format!(
            r#"
            const template = document.createElement("template");
            template.innerHTML = `{IMAGE}`;
            const copy = template.content.cloneNode(true);
            "#
        );
        runtime.execute(&source).unwrap();
        assert_eq!(runtime.image_loads.len(), 0);
        for (step, loads) in [
            ("document.querySelector('main').append(copy)", 1),
            ("document.importNode(template.content, true)", 2),
            (
                "document.createElement('div').append(template.content.cloneNode(true))",
                3,
            ),
            ("document.adoptNode(template.content)", 4),
        ] {
            runtime.execute(step).unwrap();
            assert_eq!(runtime.image_loads.len(), loads, "{step}");
        }
    }

    #[test]
    fn each_image_checks_for_listeners_after_the_previous_decode() {
        let mut runtime = loading(&format!(
            "{IMAGE}{IMAGE}{IMAGE}{IMAGE}<section>{IMAGE}</section><img src=''>"
        ));
        runtime
            .execute(
                r#"
                const images = document.images;
                images[0].decode().then(() => {
                    console.log("decoded");
                    images[1].onload = () => console.log("property");
                    images[2].setAttribute("onload", "console.log('attribute')");
                    images[3].addEventListener("load", () => console.log("target"));
                    document.querySelector("section").addEventListener("load", () => console.log("capture"), true);
                });
                window.addEventListener("error", () => console.log("error"), true);
                "#,
            )
            .unwrap();
        runtime.advance_time(0).unwrap();
        assert_eq!(
            runtime.logs().join(","),
            "decoded,property,attribute,target,capture,error"
        );
    }

    #[test]
    fn isolated_capture_listeners_see_image_loads_the_page_ignores() {
        let mut runtime = loading(IMAGE);
        let mut world = Box::new(ScriptRuntime::new(runtime.document()));
        world.is_content_script = true;
        world
            .execute(r#"document.addEventListener("load", () => console.log("image"), true)"#)
            .unwrap();
        runtime.content_worlds.push(ContentWorld {
            id: "reader".into(),
            runtime: world,
        });
        runtime.advance_time(0).unwrap();
        assert_eq!(runtime.content_worlds[0].runtime.logs(), ["image"]);
    }

    #[test]
    fn a_full_picture_cache_drops_only_what_nothing_uses() {
        let document = Document::parse_markup("<p>x</p>").expect("document should parse");
        let runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        let side = 4096;
        let picture = || {
            Arc::new(Image {
                premultiplied: false,
                width: side,
                height: side,
                pixels: vec![crate::css::Color::BLACK; (side * side) as usize],
                levels: Default::default(),
                vector: None,
            })
        };
        let shown = [picture(), picture(), picture()];
        runtime.cache_image("broken".to_string(), None, false);
        runtime.cache_image("unused".to_string(), Some(picture()), true);
        for (at, image) in shown.iter().enumerate() {
            runtime.cache_image(at.to_string(), Some(image.clone()), true);
        }
        let cache = runtime.image_cache().borrow();
        assert!(!cache.contains_key("unused"));
        assert!(
            ["0", "1", "2", "broken"]
                .iter()
                .all(|key| cache.contains_key(*key))
        );
    }

    #[test]
    fn pictures_that_failed_do_not_keep_their_data_urls() {
        let document = Document::parse_markup("<p>x</p>").expect("document should parse");
        let runtime = ScriptRuntime::new(Rc::new(RefCell::new(document)));
        runtime.cache_image("https://site.test/broken.png".to_string(), None, false);
        for index in 0..5 {
            let url = format!(
                "data:image/png,{index}{}",
                "x".repeat(MAX_IMAGE_CACHE_BYTES / 4)
            );
            runtime.cache_image(url, None, false);
        }
        let cache = runtime.image_cache().borrow();
        assert!(cache.contains_key("https://site.test/broken.png"));
        assert!(cache.keys().map(String::len).sum::<usize>() <= MAX_IMAGE_CACHE_BYTES);
        assert!(cache.len() > 1);
    }
}
