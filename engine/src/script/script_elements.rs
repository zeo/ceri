// script elements that script inserts: an inline classic script runs at once, while one
// with src, or a module, runs as a task once loaded and then fires load or error; the
// parser's scripts were started already, so moving them never runs them again, and
// document.currentScript names the classic script running

use super::realm::Native;
use super::*;
use crate::dom::ScriptSource;

impl ScriptRuntime {
    // marks the document as still loading, before the scripts of a page that is being
    // loaded run
    pub(crate) fn begin_loading(&mut self) {
        self.ready_state.set("loading");
    }

    // takes what follows each script out of the document until the parser would get to it, so
    // a script finds what stands before it and nothing else
    pub(crate) fn hold_unparsed(&mut self, scripts: &[NodeId]) {
        let mut document = self.document.borrow_mut();
        // the last script goes first, which leaves an earlier one only what lies between them
        for &script in scripts.iter().rev() {
            let mut held = Vec::new();
            let mut node = script;
            while let Some(parent) = document
                .parent(node)
                .or_else(|| Some(document.shadow_host(node)?.0))
            {
                let siblings = document.children(parent);
                if let Some(index) = siblings.iter().position(|&sibling| sibling == node) {
                    let rest = siblings[index + 1..].to_vec();
                    for &sibling in rest.iter().rev() {
                        document.remove(sibling);
                    }
                    held.extend(rest.into_iter().map(|sibling| (parent, sibling)));
                }
                node = parent;
            }
            self.unparsed.push(held);
        }
        // these are on their way in and not left behind
        document.take_orphans();
    }

    // puts the page's body in while a script in the head still holds it back, with what is left
    // of the head to go into it, then what it held itself
    pub(super) fn start_body(&mut self, root: NodeId, head: NodeId) -> Option<NodeId> {
        let mut document = self.document.borrow_mut();
        if root != document.root() {
            return None;
        }
        let html = document.document_element_of(root)?;
        let (group, index) = self.unparsed.iter().enumerate().find_map(|(group, held)| {
            let index = held.iter().position(|&(parent, node)| {
                parent == html && document.element(node).is_some_and(|it| it.name == "body")
            })?;
            Some((group, index))
        })?;
        let body = self.unparsed[group][index].1;
        self.retained_orphans.extend(document.take_orphans());
        let children = document.children(body).to_vec();
        for &child in &children {
            document.remove(child);
        }
        // these are on their way in and not left behind
        document.take_orphans();
        let children = children.into_iter().map(|child| (body, child));
        self.unparsed[group].splice(index..=index, children);
        for (parent, _) in &mut self.unparsed[group][..index] {
            if *parent == html {
                *parent = body;
            }
        }
        for (parent, _) in self.unparsed.iter_mut().flatten() {
            if *parent == head {
                *parent = body;
            }
        }
        document.append_child(html, body).ok()?;
        Some(body)
    }

    // puts back what the parser meets between a script that has run and the next one
    pub(crate) fn parse_on(&mut self) {
        let Some(held) = self.unparsed.pop() else {
            return;
        };
        let _heap = heap::enter(self.heap_id);
        let mut outcome = self.insert_parsed(&held);
        // what follows the last script leads up to the end of parsing, which comes first
        if outcome.is_ok() && !self.unparsed.is_empty() {
            outcome = self.drain_microtasks();
        }
        if let Err(error) = outcome {
            self.report(error.to_string());
        }
    }

    fn insert_parsed(&mut self, held: &[(NodeId, NodeId)]) -> Result<(), ScriptError> {
        // an observer or a custom element can tell that nodes come one at a time, each before
        // what is inside it
        let watched = self.has_custom_elements() || self.observes_mutations();
        let mut pending = held.iter().rev().copied().collect::<Vec<_>>();
        while let Some((parent, node)) = pending.pop() {
            {
                let mut document = self.document.borrow_mut();
                if watched && !document.children(node).is_empty() {
                    self.retained_orphans.extend(document.take_orphans());
                    for child in document.children(node).to_vec().into_iter().rev() {
                        document.remove(child);
                        pending.push((node, child));
                    }
                    document.take_orphans();
                }
                // a script did away with the parent, and what was to be in it goes as well
                if document.append_child(parent, node).is_err() {
                    self.retained_orphans.push(node);
                    continue;
                }
            }
            if watched {
                self.run_element_reactions()?;
            }
        }
        if self.document.borrow().has_iframes {
            let roots = held.iter().map(|&(_, node)| node).collect::<Vec<_>>();
            self.prepare_frame_trees(&roots);
        }
        Ok(())
    }

    pub(crate) fn set_current_script(&mut self, node: Option<NodeId>) {
        self.current_script = node;
    }

    pub(super) fn current_script_value(&self, root: NodeId) -> Value {
        self.current_script
            .filter(|&node| self.document.borrow().tree_root(node) == root)
            .map_or(Value::Null, |node| self.node_value(node))
    }

    // the script elements in what was just inserted, in tree order, each prepared once
    pub(super) fn prepare_inserted_scripts(
        &mut self,
        inserted: &[NodeId],
    ) -> Result<(), ScriptError> {
        let scripts: Vec<NodeId> = {
            let document = self.document.borrow();
            inserted
                .iter()
                .filter(|&&node| document.is_connected(node) || self.scripted_frame(node).is_some())
                .flat_map(|&node| document.subtree(node))
                .filter(|&node| {
                    document
                        .element(node)
                        .is_some_and(|element| element.name == "script")
                })
                .collect()
        };
        for script in scripts {
            self.prepare_script(script)?;
        }
        Ok(())
    }

    fn prepare_script(&mut self, node: NodeId) -> Result<(), ScriptError> {
        let source = {
            let document = self.document.borrow();
            let runs = document.is_connected(node) || self.scripted_frame(node).is_some();
            if !runs || document.script_started(node) {
                return Ok(());
            }
            document.script_source(node)
        };
        let Some(source) = source else {
            return Ok(());
        };
        // an empty inline script waits; it is not started, so it can run once it has text
        if let ScriptSource::Inline(text) | ScriptSource::InlineModule(text) = &source
            && text.is_empty()
        {
            return Ok(());
        }
        self.document.borrow_mut().mark_script_started(node);
        self.start_script(node, source);
        Ok(())
    }

    pub(crate) fn schedule_async_script(
        &mut self,
        id: Option<u64>,
        script: crate::navigation::AsyncScript,
    ) {
        let node = script.node;
        let callback = Value::builtin(Builtin::native(Native::AsyncScript(Rc::new(script))));
        self.schedule_after(id, Some(node), false, callback);
    }

    pub(super) fn start_script(&mut self, node: NodeId, source: ScriptSource) {
        if self.is_content_script {
            self.content_insertions.push((node, source));
            return;
        }
        // a classic script marked nomodule is for browsers without modules
        if matches!(source, ScriptSource::Inline(_) | ScriptSource::External(_))
            && self.document.borrow().attribute(node, "nomodule").is_some()
        {
            return;
        }
        match source {
            ScriptSource::Inline(text) => {
                if self.permits_script(node, Some(&text), None) {
                    self.run_classic_inline(node, &text);
                }
            }
            ScriptSource::ImportMap(text) => {
                if let Some(base) = self.base_url.clone()
                    && self.permits_script(node, Some(&text), None)
                {
                    self.add_import_map(&text, &base);
                }
            }
            _ => {
                let id = self.read_script_ahead(node, &source);
                let document = self.document.borrow();
                let ordered = !self.html_dom.runs_when_loaded(node)
                    && document.attribute(node, "async").is_none();
                drop(document);
                let task = Value::builtin(Builtin::native(Native::ScriptElement(node)));
                self.schedule_after(id, Some(node), ordered, task);
            }
        }
    }

    // sends for a script's file as soon as the element names it; a refusal is left for the load
    // itself to find and report
    pub(super) fn read_script_ahead(&self, node: NodeId, source: &ScriptSource) -> Option<u64> {
        let asks = cors::ElementLoad::of(&self.document.borrow(), node);
        let (reference, asks) = match source {
            ScriptSource::External(reference) => (reference, asks),
            ScriptSource::ExternalModule(reference) => (reference, asks.module()),
            _ => return None,
        };
        let url = self.node_base(node)?.resolve(reference.trim()).ok()?;
        self.read_link_or_script_ahead(node, crate::csp::Directive::ScriptElem, &url, &asks)
    }

    fn read_link_or_script_ahead(
        &self,
        node: NodeId,
        directive: crate::csp::Directive,
        url: &AppUrl,
        asks: &cors::ElementLoad,
    ) -> Option<u64> {
        if !self.web_mode || !url.is_web() {
            return None;
        }
        let nonce = self.element_nonce(node);
        let initiator = crate::csp::Initiator {
            nonce: nonce.as_deref(),
            parser_inserted: false,
        };
        self.script_policies(node)
            .url(directive, &url.to_string(), initiator)
            .ok()?;
        crate::navigation::read_element_ahead(
            self.provider_in(self.frame_around(node)).as_deref(),
            self.cors_page().as_deref(),
            url,
            asks,
            directive.into(),
        )
    }

    // the nonce a script last set, while the attribute is still the one it saw, else the
    // attribute's
    pub(super) fn element_nonce(&self, node: NodeId) -> Option<String> {
        let document = self.document.borrow();
        let attribute = document.attribute(node, "nonce");
        match self.nonces.get(&node) {
            Some((nonce, seen)) if seen.as_deref() == attribute => Some(nonce.clone()),
            _ => attribute.map(str::to_string),
        }
    }

    pub(super) fn permits_script(
        &mut self,
        node: NodeId,
        inline: Option<&str>,
        url: Option<&str>,
    ) -> bool {
        let nonce = self.element_nonce(node);
        let initiator = crate::csp::Initiator {
            nonce: nonce.as_deref(),
            parser_inserted: self.is_frame_markup_script(node),
        };
        let policies = self.script_policies(node);
        let check = match (inline, url) {
            (Some(text), _) => policies.inline(crate::csp::Directive::ScriptElem, text, initiator),
            (None, Some(url)) => policies.url(crate::csp::Directive::ScriptElem, url, initiator),
            (None, None) => Ok(()),
        };
        self.permits(check)
    }

    // runs inside the call that inserted it, so the microtasks wait for that script to end
    pub(super) fn run_classic_inline(&mut self, node: NodeId, text: &str) {
        let Some(realm) = self.node_realm(node) else {
            return;
        };
        self.with_realm(realm, |runtime| {
            let outer = runtime.current_script.replace(node);
            let outcome = compiler::compile_script_cached(text).and_then(|code| {
                if let Some(base) = runtime.node_base(node) {
                    code.set_url(&Rc::new(base));
                }
                runtime.register_script(&code, "", false);
                runtime.run_script_code(code)
            });
            runtime.current_script = outer;
            if let Err(error) = outcome {
                runtime.report_exception(error);
            }
        });
    }

    // the task that loads and runs a script with src, or a module, then reports how it went
    pub(super) fn run_script_element(&mut self, node: NodeId) -> Result<Value, ScriptError> {
        if self.is_content_script {
            return Ok(Value::Undefined);
        }
        let source = self.document.borrow().script_source(node);
        let Some(source) = source else {
            return Ok(Value::Undefined);
        };
        let external = matches!(
            source,
            ScriptSource::External(_) | ScriptSource::ExternalModule(_)
        );
        let Some(realm) = self.node_realm(node) else {
            return Ok(Value::Undefined);
        };
        let ran = self.with_realm(realm, |runtime| runtime.load_and_run(node, source));
        if external {
            let event_type = if ran { "load" } else { "error" };
            let event = self.new_event("Event", event_type.to_string(), false, false, false, true);
            self.dispatch(&event, events::ListenerTarget::Node(node))?;
        }
        Ok(Value::Undefined)
    }

    // whether the script's code could be had; an exception it throws is reported, and the
    // script still counts as loaded
    fn load_and_run(&mut self, node: NodeId, source: ScriptSource) -> bool {
        let Some(base) = self.node_base(node) else {
            return false;
        };
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.provider_in(self.frame_around(node));
        let policies = self.script_policies(node);
        let page = self.cors_page();
        let asks = cors::ElementLoad::of(&self.document.borrow(), node).added_later();
        let module = matches!(source, ScriptSource::ExternalModule(_));
        let nonce = self.element_nonce(node);
        let guard = policies.guard(
            crate::csp::Directive::ScriptElem,
            crate::csp::Initiator {
                nonce: nonce.as_deref(),
                parser_inserted: self.is_frame_markup_script(node),
            },
        );
        let load = |reference: &str,
                    asks: &cors::ElementLoad,
                    runtime: &mut Self|
         -> Option<(AppUrl, Option<String>, String, bool)> {
            let reference = reference.trim();
            let written = Resource::held_in(reference).or_else(|| {
                let (mime_type, body) = runtime.object_url(reference)?;
                Some(Resource::new(mime_type, body))
            });
            let url = match &written {
                Some(_) => base.clone(),
                None => base.resolve(reference).ok()?,
            };
            let shown = if written.is_some() {
                reference.to_string()
            } else {
                url.to_string()
            };
            if !runtime.permits_script(node, None, Some(&shown)) {
                return None;
            }
            let key = (module || written.is_some()).then_some(shown);
            let loaded = match written {
                Some(resource) => asks
                    .admit(&url, resource.body())
                    .map(|()| (url, resource, true))
                    .map_err(NavigationError::Refused),
                None => crate::navigation::load_for_element(
                    &resources,
                    provider.as_deref(),
                    page.as_deref(),
                    &url,
                    asks,
                    (ResourceDestination::Script, "script"),
                    guard.clone(),
                ),
            };
            let (url, resource, opaque) = match loaded {
                Ok(loaded) => loaded,
                Err(error) => {
                    runtime.report(format!("script failed to load: {error}"));
                    return None;
                }
            };
            let runs = match module {
                true => is_javascript(&resource),
                false => crate::navigation::runs_as_classic(&resource),
            };
            if !runs {
                runtime.report(format!(
                    "script {} has unsupported MIME type {}",
                    url.path(),
                    resource.mime_type()
                ));
                return None;
            }
            let text = match module {
                true => crate::encoding::utf8_text(resource.into_parts().1),
                false => resource.script_text(asks.script_charset()),
            };
            Some((url, key, text, opaque))
        };
        let mut loader = ModuleLoader {
            resources: &resources,
            provider: provider.as_deref(),
            policies: &policies,
            page: page.clone(),
            failed: false,
        };
        let outcome = match source {
            ScriptSource::External(reference) => {
                let Some((url, key, text, opaque)) = load(&reference, &asks, self) else {
                    return false;
                };
                self.set_script_origin(key.unwrap_or_else(|| url.to_string()), 0, 0);
                let outer = self.current_script.replace(node);
                let outcome =
                    self.execute_reporting_at(&text, Some(ScriptBase::external(url, opaque)));
                self.current_script = outer;
                outcome
            }
            ScriptSource::ExternalModule(reference) => {
                let Some((url, key, text, _)) = load(&reference, &asks.module(), self) else {
                    return false;
                };
                self.execute_module_reporting(&text, url, key, &mut loader)
            }
            ScriptSource::InlineModule(text) => {
                if !self.permits_script(node, Some(&text), None) {
                    return false;
                }
                let key = self.inline_module_key();
                self.execute_module_reporting(&text, base.clone(), Some(key), &mut loader)
            }
            ScriptSource::Inline(_) | ScriptSource::ImportMap(_) => Ok(()),
        };
        self.report_refusals();
        if let Err(error) = outcome {
            self.report(format!("script failed: {error}"));
        }
        !loader.failed
    }

    // the load or error event of a script the parser made, once it has run or could not
    pub(crate) fn announce_script(&mut self, node: NodeId, loaded: bool) {
        let _heap = heap::enter(self.heap_id);
        if let Err(error) = self.run_parsed_link(node, loaded) {
            self.report(error.to_string());
        }
    }

    // link elements inserted or updated while connected load external stylesheets and fire load or error
    pub(super) fn prepare_inserted_links(&mut self, inserted: &[NodeId]) {
        let links: Vec<NodeId> = {
            let document = self.document.borrow();
            inserted
                .iter()
                .filter(|&&node| document.is_connected(node))
                .flat_map(|&node| document.subtree(node))
                .filter(|&node| {
                    document
                        .element(node)
                        .is_some_and(|element| element.name == "link")
                })
                .collect()
        };
        for link in links {
            self.prepare_link(link);
        }
    }

    pub(super) fn prepare_link(&mut self, node: NodeId) {
        let (key, ahead) = {
            let document = self.document.borrow();
            if !document.is_connected(node) {
                return;
            }
            let Some(element) = document.element(node).filter(|el| el.name == "link") else {
                return;
            };
            let Some((directive, href)) = link_fetch(element) else {
                return;
            };
            let rel = element.attr("rel").unwrap_or_default().to_ascii_lowercase();
            let url = if href
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
            {
                href.to_string()
            } else if let Some(base) = self.node_base(node) {
                base.resolve(href)
                    .map(|url| url.to_string())
                    .unwrap_or_else(|_| href.to_string())
            } else {
                href.to_string()
            };
            let ahead = AppUrl::parse_web(&url)
                .ok()
                .map(|url| (directive, url, cors::ElementLoad::of(&document, node)));
            (format!("{directive:?} {rel} {url}"), ahead)
        };
        if self
            .link_loads
            .get(&node)
            .is_some_and(|(_, existing)| existing == &key)
        {
            return;
        }
        self.next_link_generation = self.next_link_generation.wrapping_add(1);
        let generation = self.next_link_generation;
        self.link_loads.insert(node, (generation, key));
        let id = ahead.and_then(|(directive, url, asks)| {
            self.read_link_or_script_ahead(node, directive, &url, &asks)
        });
        let task = Value::builtin(Builtin::native(Native::LinkElement(node, generation)));
        self.schedule_after(id, Some(node), false, task);
    }

    pub(super) fn run_link_element(
        &mut self,
        node: NodeId,
        generation: u64,
    ) -> Result<Value, ScriptError> {
        if self
            .link_loads
            .get(&node)
            .is_none_or(|(current, _)| *current != generation)
        {
            return Ok(Value::Undefined);
        }
        let loaded = self.load_link(node);
        self.report_refusals();
        self.run_parsed_link(node, loaded)
    }

    // the stylesheet links the parser made, each with whether its sheet loaded, fire load or
    // error once the page's scripts have had their turn, and its preload links after them
    pub(crate) fn announce_parsed_links(&mut self, links: Vec<(NodeId, bool)>) {
        for (node, loaded) in links {
            self.announce_parsed_link(node, loaded);
        }
        let preloads: Vec<NodeId> = {
            let document = self.document.borrow();
            document
                .connected_elements()
                .filter(|(_, element)| {
                    element.name == "link"
                        && !element.attr("rel").is_some_and(|rel| {
                            rel.split_ascii_whitespace()
                                .any(|token| token.eq_ignore_ascii_case("stylesheet"))
                        })
                })
                .map(|(node, _)| node)
                .collect()
        };
        for node in preloads {
            self.prepare_link(node);
        }
    }

    pub(crate) fn fire_sheet_events(&mut self, links: &mut Vec<(NodeId, bool)>) {
        if links.is_empty() {
            return;
        }
        let _heap = heap::enter(self.heap_id);
        for (node, loaded) in links.drain(..) {
            if self.connected_to_document(node)
                && let Err(error) = self
                    .run_parsed_link(node, loaded)
                    .and_then(|_| self.drain_microtasks())
            {
                self.report(error.to_string());
            }
        }
    }

    pub(crate) fn announce_parsed_link(&mut self, node: NodeId, loaded: bool) {
        self.schedule_native_task(Native::ParsedLink(node, loaded));
    }

    pub(super) fn run_parsed_link(
        &mut self,
        node: NodeId,
        loaded: bool,
    ) -> Result<Value, ScriptError> {
        let event_type = if loaded { "load" } else { "error" };
        let event = self.new_event("Event", event_type.to_string(), false, false, false, true);
        self.dispatch(&event, events::ListenerTarget::Node(node))?;
        Ok(Value::Undefined)
    }

    fn load_link(&mut self, node: NodeId) -> bool {
        let (directive, href, asks) = {
            let document = self.document.borrow();
            if !document.is_connected(node) {
                return false;
            }
            let Some((directive, href)) = document
                .element(node)
                .filter(|el| el.name == "link")
                .and_then(link_fetch)
            else {
                return false;
            };
            (
                directive,
                href.to_string(),
                cors::ElementLoad::of(&document, node),
            )
        };
        let nonce = self.element_nonce(node);
        let initiator = crate::csp::Initiator {
            nonce: nonce.as_deref(),
            parser_inserted: false,
        };
        let policies = self.content_security_policy();
        if href
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
        {
            let check = policies.url(directive, &href, initiator);
            if !self.permits(check) {
                return false;
            }
            return Resource::held_in(&href).is_some_and(|resource| {
                directive != crate::csp::Directive::StyleElem
                    || crate::navigation::is_css(&resource)
            });
        }
        let Some(base) = self.node_base(node) else {
            return false;
        };
        let Ok(url) = base.resolve(&href) else {
            return false;
        };
        let check = policies.url(directive, &url.to_string(), initiator);
        if !self.permits(check) {
            return false;
        }
        let resources = self.resources.clone().unwrap_or_default();
        let provider = self.provider_in(self.frame_around(node));
        match crate::navigation::load_for_element(
            &resources,
            provider.as_deref(),
            self.cors_page().as_deref(),
            &url,
            &asks,
            (directive.into(), "link"),
            policies.guard(directive, initiator),
        ) {
            Ok((url, resource, _)) => {
                directive != crate::csp::Directive::StyleElem
                    || asks.takes_sheet(self.cors_page().as_deref(), &url, &resource)
            }
            Err(error @ NavigationError::Refused(_)) => {
                self.report(format!("{href} failed to load: {error}"));
                false
            }
            Err(_) => false,
        }
    }
}

// what a link fetches, a stylesheet or a preload, as the policy directive that governs it and
// its address
fn link_fetch(element: &crate::dom::Element) -> Option<(crate::csp::Directive, &str)> {
    use crate::csp::Directive;
    let href = element
        .attr("href")
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let rel = element.attr("rel")?;
    let has = |kind: &str| {
        rel.split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case(kind))
    };
    let directive = if has("stylesheet") {
        Directive::StyleElem
    } else if has("modulepreload") {
        Directive::ScriptElem
    } else if has("preload") {
        // a preload whose as names no destination fetches nothing
        match element.attr("as")?.to_ascii_lowercase().as_str() {
            "style" => Directive::StyleElem,
            "script" => Directive::ScriptElem,
            "font" => Directive::Font,
            "image" => Directive::Img,
            "audio" | "video" | "track" => Directive::Media,
            "fetch" => Directive::Connect,
            _ => return None,
        }
    } else {
        return None;
    };
    Some((directive, href))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime() -> (Rc<RefCell<crate::dom::Document>>, ScriptRuntime) {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse(r#"<main><script id="page">window.pageRan = (window.pageRan || 0) + 1;</script></main><output id="out"></output>"#)
                .expect("document should parse"),
        ));
        let runtime = ScriptRuntime::new(document.clone());
        (document, runtime)
    }

    fn out(document: &Rc<RefCell<crate::dom::Document>>) -> String {
        let node = document.borrow().find_element_by_id("out").unwrap();
        document
            .borrow()
            .element_text_content(node)
            .unwrap_or_default()
    }

    #[test]
    fn inserted_inline_scripts_run_once_with_their_current_script() {
        let (document, mut runtime) = runtime();
        runtime
            .execute(
                r#"
                const seen = [];
                window.log = (entry) => seen.push(entry);
                const script = document.createElement("script");
                script.id = "made";
                script.textContent = "log('ran ' + document.currentScript.id); Promise.resolve().then(() => log('micro'));";
                document.body.appendChild(script);
                seen.push("after append");
                document.querySelector("main").appendChild(script);
                const page = document.getElementById("page");
                document.body.appendChild(page);
                const empty = document.createElement("script");
                document.body.appendChild(empty);
                const data = document.createElement("script");
                data.type = "application/json";
                data.textContent = "log('data')";
                document.body.appendChild(data);
                const holder = document.createElement("div");
                holder.innerHTML = "<script>log('from innerHTML')<\/script>";
                document.body.appendChild(holder);
                const inner = document.createElement("div");
                const nested = document.createElement("script");
                nested.textContent = "log('nested')";
                inner.appendChild(nested);
                seen.push("detached");
                document.body.appendChild(inner);
                setTimeout(() => {
                    document.getElementById("out").textContent = [...seen, String(window.pageRan), String(document.currentScript)].join("|");
                }, 0);
                "#,
            )
            .expect("script should run");
        runtime.advance_time(1).expect("timers should run");
        assert_eq!(
            out(&document),
            "ran made|after append|detached|nested|micro|undefined|null"
        );
    }

    #[test]
    fn a_copied_script_runs_only_when_the_original_never_did() {
        let mut runtime = ScriptRuntime::new(Rc::new(RefCell::new(
            Document::parse(
                "<div id=box><script>runs.push('page')</script></div>\
             <template id=mold><script>runs.push('template')</script></template>",
            )
            .expect("the page should parse"),
        )));
        runtime
            .evaluate_script(
                r#"globalThis.runs = [];
                const box = document.getElementById("box");
                const add = (node) => document.body.append(node);
                add(box.cloneNode(true));
                add(document.importNode(box, true));
                const range = document.createRange();
                range.selectNode(box);
                add(range.cloneContents());
                add(document.getElementById("mold").content.cloneNode(true));
                add(document.importNode(document.getElementById("mold").content, true));
                const fresh = document.createElement("script");
                fresh.text = "runs.push('fresh')";
                const copy = fresh.cloneNode(true);
                add(fresh);
                add(copy);
                add(fresh.cloneNode(true));
                const written = document.createElement("div");
                written.innerHTML = "<script>runs.push('written')<\/script>";
                add(written);
                add(written.cloneNode(true));
                const parsed = range.createContextualFragment("<script>runs.push('parsed')<\/script>");
                add(parsed.cloneNode(true));
                add(parsed);"#,
            )
            .unwrap();
        assert_eq!(
            runtime.evaluate_script("runs.join()").unwrap(),
            "template,template,fresh,fresh,parsed,parsed"
        );
    }

    #[test]
    fn inserted_scripts_load_written_urls_and_answer_for_their_digests() {
        let document = Rc::new(RefCell::new(
            crate::dom::Document::parse("<!DOCTYPE html><body></body>").unwrap(),
        ));
        let base = AppUrl::parse("https://app.ceri.invalid/").unwrap();
        let mut resources = ResourceBundle::default();
        resources
            .insert("/a.js", "text/javascript", r#"log("ran")"#)
            .unwrap();
        let mut runtime = ScriptRuntime::with_context(
            document,
            Some(resources),
            None,
            Some(base),
            None,
            None,
            None,
        );
        runtime
            .execute(
                r##"
                const seen = [];
                globalThis.log = text => seen.push(text);
                const digest = "sha256-F0OWGe6ZFMUSKFRHya8tZ2OTGns9Toe5JJBrANuycl8=", wrong = "sha256-" + "A".repeat(43) + "=";
                const blob = URL.createObjectURL(new Blob(['log("ran")'], { type: "text/javascript" }));
                (async () => {
                    for (const src of ["/a.js", 'data:text/javascript,log("ran")', blob]) {
                        for (const integrity of ["", digest, wrong]) {
                            const script = document.createElement("script");
                            Object.assign(script, { src, integrity });
                            const type = await new Promise(done => {
                                script.onload = script.onerror = e => done(e.type);
                                document.body.append(script);
                            });
                            log(type);
                        }
                    }
                    console.log(seen.join());
                })();
                "##,
            )
            .unwrap();
        for _ in 0..20 {
            runtime.advance_time(10).unwrap();
        }
        let each = "ran,load,ran,load,error";
        assert_eq!(
            runtime.logs().last().map(String::as_str),
            Some([each; 3].join(",").as_str())
        );
    }
}
